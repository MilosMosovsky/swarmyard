//! `paceyard install [--home DIR] [--db PATH] [--dry-run]` command.

use crate::cli::{CliEnv, CliError};
use crate::install::{self, InstallAdapters, InstallError, InstallReport};
use jiff::Timestamp;
use std::io::Write;
use std::path::{Path, PathBuf};

pub(crate) type RunInstallFn<'a> = &'a dyn Fn(
    &Path,
    &Path,
    &Path,
    Timestamp,
    Option<&mut dyn Write>,
) -> Result<InstallReport, InstallError>;

pub(crate) struct CliInstallDeps<'a> {
    pub(crate) executable_path: &'a dyn Fn() -> Result<PathBuf, CliError>,
    pub(crate) default_db_path: &'a dyn Fn() -> PathBuf,
    pub(crate) home_db_path: &'a dyn Fn(&Path) -> PathBuf,
    pub(crate) user_home_dir: &'a dyn Fn() -> Option<PathBuf>,
    pub(crate) run_install: RunInstallFn<'a>,
}

pub fn run(env: &mut CliEnv, args: &[String]) -> i32 {
    let run_install =
        |home: &Path, binary: &Path, db: &Path, now: Timestamp, diff: Option<&mut dyn Write>| {
            install::install(home, binary, db, now, diff)
        };
    let user_home = || {
        std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .map(PathBuf::from)
    };
    let deps = CliInstallDeps {
        executable_path: &crate::cli::executable_path,
        default_db_path: &crate::store::default_db_path,
        home_db_path: &crate::store::home_db_path,
        user_home_dir: &user_home,
        run_install: &run_install,
    };
    run_with(env, args, &deps)
}

enum ParseResult {
    Ok {
        home: Option<PathBuf>,
        db: Option<PathBuf>,
        dry_run: bool,
    },
    Help,
    Err(String),
}

fn parse_install_args(args: &[String]) -> ParseResult {
    let mut home = None;
    let mut db = None;
    let mut dry_run = false;
    let mut i = 0usize;
    let mut stop_flags = false;
    let mut positional = Vec::new();

    while i < args.len() {
        let arg = &args[i];
        if !stop_flags && arg == "--" {
            stop_flags = true;
            i += 1;
            continue;
        }
        if !stop_flags && arg.starts_with('-') && arg != "-" {
            if arg == "-h" || arg == "--help" {
                return ParseResult::Help;
            }
            if arg == "--dry-run" || arg == "-dry-run" {
                dry_run = true;
                i += 1;
                continue;
            }
            if let Some(val) = arg
                .strip_prefix("--dry-run=")
                .or_else(|| arg.strip_prefix("-dry-run="))
            {
                match val {
                    "true" | "1" => dry_run = true,
                    "false" | "0" => dry_run = false,
                    _ => {
                        return ParseResult::Err(format!(
                            "invalid boolean value {val:?} for --dry-run"
                        ));
                    }
                }
                i += 1;
                continue;
            }
            if arg == "--home" || arg == "-home" {
                i += 1;
                if i >= args.len() {
                    return ParseResult::Err("flag needs an argument: --home".to_string());
                }
                home = Some(PathBuf::from(&args[i]));
                i += 1;
                continue;
            }
            if let Some(val) = arg
                .strip_prefix("--home=")
                .or_else(|| arg.strip_prefix("-home="))
            {
                home = Some(PathBuf::from(val));
                i += 1;
                continue;
            }
            if arg == "--db" || arg == "-db" {
                i += 1;
                if i >= args.len() {
                    return ParseResult::Err("flag needs an argument: --db".to_string());
                }
                db = Some(PathBuf::from(&args[i]));
                i += 1;
                continue;
            }
            if let Some(val) = arg
                .strip_prefix("--db=")
                .or_else(|| arg.strip_prefix("-db="))
            {
                db = Some(PathBuf::from(val));
                i += 1;
                continue;
            }
            return ParseResult::Err(format!("flag provided but not defined: {arg}"));
        }
        positional.push(arg);
        i += 1;
    }

    if !positional.is_empty() {
        return ParseResult::Err("usage: paceyard install [--home DIR] [--dry-run]".to_string());
    }
    ParseResult::Ok { home, db, dry_run }
}

pub(crate) fn run_with(env: &mut CliEnv, args: &[String], deps: &CliInstallDeps<'_>) -> i32 {
    let (home_flag, db_flag, dry_run) = match parse_install_args(args) {
        ParseResult::Ok { home, db, dry_run } => (home, db, dry_run),
        ParseResult::Help => {
            let _ = writeln!(
                env.stderr,
                "usage: paceyard install [--home DIR] [--db PATH] [--dry-run]"
            );
            return 0;
        }
        ParseResult::Err(msg) => {
            let _ = writeln!(env.stderr, "{msg}");
            return 2;
        }
    };

    let custom_home = home_flag.is_some();
    let binary = match (deps.executable_path)() {
        Ok(b) => b,
        Err(e) => {
            let _ = writeln!(env.stderr, "install: {e}");
            return 1;
        }
    };
    let home = match home_flag {
        Some(h) => h,
        None => match (deps.user_home_dir)() {
            Some(h) => h,
            None => {
                let _ = writeln!(env.stderr, "install: resolve user home: HOME is not set");
                return 1;
            }
        },
    };
    let db = match db_flag {
        Some(d) => d,
        None if custom_home => (deps.home_db_path)(&home),
        None => (deps.default_db_path)(),
    };
    let db_abs = match install::abs_path(&db) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(env.stderr, "install: {e}");
            return 1;
        }
    };
    let diff = if dry_run {
        Some(&mut *env.stdout as &mut dyn Write)
    } else {
        None
    };
    let now = (env.now)();
    let report = match (deps.run_install)(&home, &binary, &db_abs, now, diff) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(env.stderr, "install: {e}");
            return 1;
        }
    };
    if !dry_run {
        let _ = report.write_to(&mut env.stdout);
    }
    0
}

/// Helper used by `install_test` to wire `install_with` without calling unported `runner` functions.
#[allow(dead_code)]
pub(crate) fn run_with_adapters(
    env: &mut CliEnv,
    args: &[String],
    binary: &Path,
    adapters: &InstallAdapters<'_>,
) -> i32 {
    let run_install =
        |home: &Path, bin: &Path, db: &Path, now: Timestamp, diff: Option<&mut dyn Write>| {
            install::install_with(home, bin, db, now, diff, adapters)
        };
    let binary_owned = binary.to_path_buf();
    let executable_path = move || Ok(binary_owned.clone());
    let home_db_path = |home: &Path| home.join(".local/state/paceyard/paceyard.db");
    let default_db_path = || PathBuf::from("/unused/paceyard.db");
    let user_home_dir = || None;
    let deps = CliInstallDeps {
        executable_path: &executable_path,
        default_db_path: &default_db_path,
        home_db_path: &home_db_path,
        user_home_dir: &user_home_dir,
        run_install: &run_install,
    };
    run_with(env, args, &deps)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::BoxFuture;
    use crate::advice::AdviceError;
    use crate::advice::Notifier;
    use crate::guard;
    use crate::provider::Reading;
    use crate::provider::codex::{CodexApi, CodexError};
    use crate::skills;
    use serde_json::value::RawValue;
    use std::collections::BTreeMap;
    use std::io::Cursor;
    use std::sync::{Arc, Mutex};

    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    const CLAUDE_SETTINGS: &str = ".claude/settings.json";
    const CLAUDE_SKILL: &str = ".claude/skills/paceyard/SKILL.md";
    const CODEX_SKILL: &str = ".codex/skills/paceyard/SKILL.md";
    const CODEX_HOOKS: &str = ".codex/hooks.json";
    const CODEX_CONFIG: &str = ".codex/config.toml";
    const AGY_SKILL: &str = ".gemini/skills/paceyard/SKILL.md";
    const AGY_HOOKS: &str = ".gemini/config/hooks.json";
    const AGY_SERVER: &str = ".gemini/config/mcp_config.json";
    const AGY_SETTINGS: &str = ".gemini/antigravity-cli/settings.json";

    struct NoopCodex;
    impl CodexApi for NoopCodex {
        fn read(&self) -> BoxFuture<'_, Reading> {
            Box::pin(async { unreachable!() })
        }
        fn redeem<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<String, CodexError>> {
            Box::pin(async { unreachable!() })
        }
    }

    struct NoopNotifier;
    impl Notifier for NoopNotifier {
        fn notify(&self, _: &str, _: &str) -> Result<(), AdviceError> {
            Ok(())
        }
    }

    #[derive(Clone)]
    struct SharedBuf(Arc<Mutex<Vec<u8>>>);
    impl Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn fake_shell_cmd(binary: &str, args: &str) -> String {
        let plain = !binary.is_empty()
            && binary
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-'));
        if plain {
            format!("{binary} {args}")
        } else {
            format!("'{}' {args}", binary.replace('\'', "'\"'\"'"))
        }
    }

    fn fake_hook_cmd(binary: &str, cli: &str) -> String {
        fake_shell_cmd(binary, &format!("hook {cli}"))
    }

    fn fake_hash(override_cfg: &str, _key: &str) -> Result<String, InstallError> {
        if override_cfg.starts_with("hooks.PreToolUse=")
            && override_cfg.contains(" guard codex\",timeout=5")
        {
            Ok("sha256:guard".to_string())
        } else if override_cfg.starts_with("hooks.PostToolUse=") {
            Ok("fixture-hash".to_string())
        } else {
            Err(InstallError::Message(format!(
                "unexpected override: {override_cfg}"
            )))
        }
    }

    fn fake_trust_path(_bin: &Path, db: &Path) -> PathBuf {
        db.parent()
            .expect("db parent")
            .join("codex-hook-trust.json")
    }

    fn fake_codex_trust(_bin: &Path, _db: &Path) -> Result<Vec<u8>, InstallError> {
        let mut map = BTreeMap::new();
        map.insert(
            "/<session-flags>/config.toml:post_tool_use:0:0",
            "fixture-hash",
        );
        let mut out = serde_json::to_vec(&map).unwrap();
        out.push(b'\n');
        Ok(out)
    }

    fn test_adapters() -> InstallAdapters<'static> {
        InstallAdapters {
            shell_command: &fake_shell_cmd,
            hook_command: &fake_hook_cmd,
            codex_hook_hash: &fake_hash,
            trust_path: &fake_trust_path,
            codex_trust: &fake_codex_trust,
        }
    }

    fn test_binary() -> PathBuf {
        PathBuf::from("/usr/local/bin/paceyard")
    }

    fn run_cli_install(args: &[&str], now: Timestamp) -> (i32, String, String) {
        let out_buf = Arc::new(Mutex::new(Vec::new()));
        let err_buf = Arc::new(Mutex::new(Vec::new()));
        let mut env = CliEnv {
            config_path: PathBuf::new(),
            db_path: PathBuf::new(),
            stdin: Box::new(Cursor::new(Vec::new())),
            stdout: Box::new(SharedBuf(out_buf.clone())),
            stderr: Box::new(SharedBuf(err_buf.clone())),
            readers: BTreeMap::new().into_iter().collect(),
            codex: Arc::new(NoopCodex),
            notifier: Arc::new(NoopNotifier),
            now: Arc::new(move || now),
            guard_online: Arc::new(|_| Arc::new(|| Ok(true))),
        };
        let owned: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
        let code = run_with_adapters(&mut env, &owned, &test_binary(), &test_adapters());
        let out = String::from_utf8(out_buf.lock().unwrap().clone()).unwrap();
        let err = String::from_utf8(err_buf.lock().unwrap().clone()).unwrap();
        (code, out, err)
    }

    fn apply_install(home: &Path) {
        let home_str = home.to_string_lossy();
        let (code, _, err) = run_cli_install(&["--home", &home_str], Timestamp::UNIX_EPOCH);
        assert_eq!(code, 0, "install exit {code}: {err}");
    }

    fn install_fixture(home: &Path, name: &str, data: &str) {
        let path = home.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, data).unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
    }

    fn compact_json(raw: &[u8]) -> String {
        let mut out = Vec::with_capacity(raw.len());
        let mut in_string = false;
        let mut escape = false;
        for &b in raw {
            if in_string {
                out.push(b);
                if escape {
                    escape = false;
                } else if b == b'\\' {
                    escape = true;
                } else if b == b'"' {
                    in_string = false;
                }
            } else if !b.is_ascii_whitespace() {
                if b == b'"' {
                    in_string = true;
                }
                out.push(b);
            }
        }
        String::from_utf8(out).unwrap()
    }

    fn compact_raw(raw: &RawValue) -> String {
        compact_json(raw.get().as_bytes())
    }

    fn install_tree(root: &Path) -> BTreeMap<String, Vec<u8>> {
        fn walk(base: &Path, cur: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
            let mut entries: Vec<_> = std::fs::read_dir(cur)
                .unwrap()
                .map(|e| e.unwrap())
                .collect();
            entries.sort_by_key(|e| e.file_name());
            for entry in entries {
                let path = entry.path();
                let rel = path.strip_prefix(base).unwrap().to_string_lossy();
                let ft = entry.file_type().unwrap();
                if ft.is_dir() {
                    out.insert(format!("{rel}/"), Vec::new());
                    walk(base, &path, out);
                } else if ft.is_symlink() {
                    let target = std::fs::read_link(&path).unwrap();
                    out.insert(
                        format!("{rel}@"),
                        target.to_string_lossy().as_bytes().to_vec(),
                    );
                } else {
                    out.insert(rel.into_owned(), std::fs::read(&path).unwrap());
                }
            }
        }
        let mut out = BTreeMap::new();
        if root.exists() {
            walk(root, root, &mut out);
        }
        out
    }

    #[test]
    fn install_merges_claude_hook_idempotently() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join(".codex")).unwrap();
        let existing_post = r#"{"matcher":"*","hooks":[{"type":"command","command":"echo after","timeout":8},{"type":"prompt","prompt":"keep this","extra":true}]}"#;
        let existing_pre =
            r#"{"matcher":"Write","hooks":[{"type":"command","command":"echo before"}]}"#;
        install_fixture(
            home.path(),
            CLAUDE_SETTINGS,
            &format!(
                r#"{{"env":{{"KEEP":"yes"}},"custom":9007199254740993,"hooks":{{"PreToolUse":[{existing_pre}],"PostToolUse":[{existing_post}]}}}}"#
            ),
        );
        let home_str = home.path().to_string_lossy().into_owned();
        let (code, _, diag) = run_cli_install(&["--home", &home_str], Timestamp::UNIX_EPOCH);
        assert_eq!(code, 0, "install exit {code}: {diag}");

        for path in [CLAUDE_SKILL, CODEX_SKILL] {
            assert_eq!(
                std::fs::read_to_string(home.path().join(path)).unwrap(),
                skills::paceyard_skill()
            );
        }
        let first = std::fs::read_to_string(home.path().join(CLAUDE_SETTINGS)).unwrap();
        let settings: BTreeMap<String, Box<RawValue>> = serde_json::from_str(&first).unwrap();
        let hooks: BTreeMap<String, Box<RawValue>> =
            serde_json::from_str(settings["hooks"].get()).unwrap();
        let pre: Vec<Box<RawValue>> = serde_json::from_str(hooks["PreToolUse"].get()).unwrap();
        let post: Vec<Box<RawValue>> = serde_json::from_str(hooks["PostToolUse"].get()).unwrap();
        assert_eq!(post.len(), 2);
        assert_eq!(compact_raw(&post[0]), existing_post);
        assert_eq!(pre.len(), 2);
        assert_eq!(compact_raw(&pre[0]), existing_pre);
        assert_eq!(compact_raw(&settings["env"]), r#"{"KEEP":"yes"}"#);
        assert_eq!(settings["custom"].get(), "9007199254740993");

        let binary = test_binary();
        let command =
            serde_json::to_string(&fake_hook_cmd(&binary.to_string_lossy(), "claude")).unwrap();
        let want_post = format!(
            r#"{{"matcher":"*","hooks":[{{"type":"command","command":{command},"timeout":2}}]}}"#
        );
        assert_eq!(compact_raw(&post[1]), want_post);
        let pre_str = compact_raw(&pre[1]);
        assert!(pre_str.starts_with(r#"{"matcher":"Agent|Task|Workflow","#));
        assert!(pre_str.contains(r#" guard","timeout":5}"#));

        let before = install_tree(home.path());
        let (code, _, diag) = run_cli_install(&["--home", &home_str], Timestamp::UNIX_EPOCH);
        assert_eq!(code, 0, "repeat install: {diag}");
        let (code, out, diag) =
            run_cli_install(&["--home", &home_str, "--dry-run"], Timestamp::UNIX_EPOCH);
        assert_eq!(code, 0, "dry run: {diag}");
        assert!(out.is_empty(), "installed dry run output: {out:?}");
        assert_eq!(install_tree(home.path()), before);
    }

    #[test]
    fn install_writes_dated_backups_of_every_replaced_file() {
        let home = tempfile::tempdir().unwrap();
        let now: Timestamp = "2026-12-17T12:11:20Z".parse().unwrap();
        let before = [
            (
                CLAUDE_SETTINGS,
                "{\n  \"permissions\": {\"allow\": []}\n}\n",
            ),
            (CLAUDE_SKILL, ""),
            (CODEX_SKILL, "old Codex skill\n"),
            (CODEX_CONFIG, "# keep this comment\n"),
            (CODEX_HOOKS, ""),
            (AGY_SKILL, "old agy skill"),
            (AGY_SERVER, ""),
            (AGY_HOOKS, ""),
            (AGY_SETTINGS, ""),
            (".agents/INSTRUCTIONS.md", "Keep this dispatch rule.\n"),
            (".local/state/paceyard/codex-hook-trust.json", "old trust"),
        ];
        for (path, content) in before {
            install_fixture(home.path(), path, content);
        }
        let home_str = home.path().to_string_lossy().into_owned();
        let (code, _, diag) = run_cli_install(&["--home", &home_str], now);
        assert_eq!(code, 0, "install exit {code}: {diag}");

        for (name, content) in before {
            let path = home.path().join(name);
            let parent = path.parent().unwrap();
            let prefix = format!(
                "{}.20261217T121120Z.",
                path.file_name().unwrap().to_string_lossy()
            );
            let backups: Vec<_> = std::fs::read_dir(parent)
                .unwrap()
                .filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| {
                    let fname = p.file_name().unwrap().to_string_lossy();
                    fname.starts_with(&prefix) && fname.ends_with(".bak")
                })
                .collect();
            assert_eq!(backups.len(), 1, "backups for {name}: {backups:?}");
            assert_eq!(std::fs::read_to_string(&backups[0]).unwrap(), content);
            #[cfg(unix)]
            for f in [&path, &backups[0]] {
                let mode = std::fs::metadata(f).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o640, "{} mode = {mode:o}, want 640", f.display());
            }
        }
    }

    #[test]
    fn install_dry_run_shows_every_change_without_writing() {
        for existing in [false, true] {
            let parent = tempfile::tempdir().unwrap();
            let home = parent.path().join("custom home");
            if existing {
                install_fixture(&home, CLAUDE_SETTINGS, "{}\n");
                install_fixture(&home, CODEX_SKILL, "old Codex skill");
                install_fixture(&home, AGY_SETTINGS, "");
            }
            let before = install_tree(parent.path());
            let home_str = home.to_string_lossy().into_owned();
            let (code, diff, diag) =
                run_cli_install(&["--home", &home_str, "--dry-run"], Timestamp::UNIX_EPOCH);
            assert_eq!(code, 0, "dry run exit {code}: {diag}");

            let mut files = vec![
                CLAUDE_SKILL,
                CLAUDE_SETTINGS,
                ".agents/INSTRUCTIONS.md",
                ".local/state/paceyard/codex-hook-trust.json",
            ];
            if existing {
                files.extend([
                    CODEX_SKILL,
                    CODEX_CONFIG,
                    CODEX_HOOKS,
                    AGY_SKILL,
                    AGY_SERVER,
                    AGY_HOOKS,
                    AGY_SETTINGS,
                ]);
            }
            for name in files {
                let header = format!("+++ {}\n@@ ", home.join(name).display());
                assert!(
                    diff.contains(&header),
                    "missing change for {name} in {diff:?}"
                );
            }
            assert!(diff.contains("--- /dev/null\n"));
            assert!(diff.contains("+name: paceyard\n"));
            assert!(diff.contains("+        \"matcher\": \"*\",\n"));
            if existing {
                assert!(
                    diff.contains("-old Codex skill\n\\ No newline at end of file\n"),
                    "dry run missing removed line: {diff}"
                );
            }
            assert_eq!(install_tree(parent.path()), before);
        }
    }

    #[test]
    fn install_rejects_malformed_settings_before_changing_any_file() {
        for settings in [
            r#"{"hooks":"#,
            r#"{"hooks":[]}"#,
            r#"{"hooks":{"PostToolUse":{}}}"#,
        ] {
            let home = tempfile::tempdir().unwrap();
            install_fixture(home.path(), CLAUDE_SETTINGS, settings);
            let before = install_tree(home.path());
            let home_str = home.path().to_string_lossy().into_owned();
            let (code, _, diag) = run_cli_install(&["--home", &home_str], Timestamp::UNIX_EPOCH);
            assert_eq!(code, 1, "settings {settings}");
            assert!(diag.contains(CLAUDE_SETTINGS), "stderr: {diag}");
            assert_eq!(install_tree(home.path()), before);
        }
    }

    #[test]
    fn install_dispatch_and_custom_database_trust() {
        let home = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        install_fixture(
            home.path(),
            ".agents/INSTRUCTIONS.md",
            "Existing worker instructions.\n",
        );
        let home_str = home.path().to_string_lossy().into_owned();
        let db_str = state
            .path()
            .join("custom.db")
            .to_string_lossy()
            .into_owned();
        let (code, _, diag) = run_cli_install(
            &["--home", &home_str, "--db", &db_str],
            Timestamp::UNIX_EPOCH,
        );
        assert_eq!(code, 0, "stderr: {diag}");
        let instructions =
            std::fs::read_to_string(home.path().join(".agents/INSTRUCTIONS.md")).unwrap();
        assert!(instructions.starts_with("Existing worker instructions.\n"));
        assert!(instructions.contains("[paceyard run=... step=... token=...] First call"));
        assert!(instructions.contains("paceyard exec -- codex exec"));
        let trust = std::fs::read_to_string(state.path().join("codex-hook-trust.json")).unwrap();
        assert!(trust.contains("fixture-hash"));
    }

    #[test]
    fn install_keeps_settings_layout_and_adds_only_the_hook() {
        let home = tempfile::tempdir().unwrap();
        let before = "{\n  \"zeta\": 1,\n  \"hooks\": {\n    \"Stop\": [\n      {\n        \"hooks\": [\n          {\n            \"type\": \"command\",\n            \"command\": \"a > /dev/null && b < c\"\n          }\n        ]\n      }\n    ]\n  },\n  \"alpha\": true\n}\n";
        install_fixture(home.path(), CLAUDE_SETTINGS, before);
        apply_install(home.path());
        let after = std::fs::read_to_string(home.path().join(CLAUDE_SETTINGS)).unwrap();
        let prefix = &before[..before.find("\n    ]\n  },").unwrap()];
        assert!(after.starts_with(prefix), "after:\n{after}");
        assert!(
            after.ends_with("  },\n  \"alpha\": true\n}\n"),
            "after:\n{after}"
        );
        assert!(
            after.contains("\n    \"PostToolUse\": [\n      {\n        \"matcher\": \"*\","),
            "after:\n{after}"
        );
    }

    #[test]
    fn install_without_optional_hosts() {
        let home = tempfile::tempdir().unwrap();
        apply_install(home.path());
        for host in [".codex", ".gemini"] {
            assert!(
                !home.path().join(host).exists(),
                "{host} unexpectedly present"
            );
        }
        let before = install_tree(home.path());
        apply_install(home.path());
        assert_eq!(install_tree(home.path()), before);
    }

    #[test]
    fn install_coordinators() {
        let binary = test_binary();
        let bin_str = binary.to_string_lossy().into_owned();
        for existing in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let home = tmp.path().join("test home");
            for host in [".codex", ".gemini"] {
                std::fs::create_dir_all(home.join(host)).unwrap();
            }
            let (config, groups, other_hooks, other_server, permissions, allow, index) = if existing
            {
                let config = "# [mcp_servers.paceyard]\nmodel = 'my-model' # keep this\n\n[hooks.state.\"other\"]\ntrusted_hash = 'unchanged'";
                let groups = r#"{"matcher":"a","hooks":[{"type":"command","command":"a > b && c"}]},{"matcher":"b","hooks":[{"type":"command","command":"b","timeout":8}]},"#;
                let other_hooks = r#""paceyard":{"PostToolUse":[]},"custom":{"Stop":[]},"#;
                let other_server = r#""other":{"args":["--test"],"command":"my-server"},"#;
                let permissions = r#""deny":["shell(rm)"],"#;
                let allow = r#""mcp(existing/*)","#;
                install_fixture(&home, CODEX_CONFIG, config);
                install_fixture(
                    &home,
                    CODEX_HOOKS,
                    &format!(
                        r#"{{"hooks":{{"PreToolUse":[{}]}}}}"#,
                        groups.trim_end_matches(',')
                    ),
                );
                install_fixture(
                    &home,
                    AGY_HOOKS,
                    &format!("{{{}}}", other_hooks.trim_end_matches(',')),
                );
                install_fixture(
                    &home,
                    AGY_SERVER,
                    &format!(
                        r#"{{"mcpServers":{{{}}}}}"#,
                        other_server.trim_end_matches(',')
                    ),
                );
                install_fixture(
                    &home,
                    AGY_SETTINGS,
                    &format!(
                        r#"{{"permissions":{{{}"allow":[{}]}}}}"#,
                        permissions,
                        allow.trim_end_matches(',')
                    ),
                );
                (
                    config,
                    groups,
                    other_hooks,
                    other_server,
                    permissions,
                    allow,
                    "2",
                )
            } else {
                ("", "", "", "", "", "", "0")
            };

            apply_install(&home);
            let read = |name: &str| std::fs::read_to_string(home.join(name)).unwrap();
            for name in [CODEX_SKILL, AGY_SKILL] {
                assert_eq!(
                    read(name),
                    skills::paceyard_skill(),
                    "wrong skill in {name}"
                );
            }
            let group = |matcher: &str, cli: &str| -> String {
                let cmd = serde_json::to_string(&fake_shell_cmd(&bin_str, &format!("guard {cli}")))
                    .unwrap();
                format!(
                    r#"{{"matcher":"{matcher}","hooks":[{{"type":"command","command":{cmd},"timeout":5}}]}}"#
                )
            };
            let want_codex_hooks = format!(
                r#"{{"hooks":{{"PreToolUse":[{}{}]}}}}"#,
                groups,
                group(guard::CODEX_MATCHER, "codex")
            );
            let want_agy_hooks = format!(
                r#"{{{}"paceyard-guard":{{"PreToolUse":[{}]}}}}"#,
                other_hooks,
                group(guard::AGY_MATCHER, "agy")
            );
            let want_agy_server = format!(
                r#"{{"mcpServers":{{{}"paceyard":{{"command":"{bin_str}","args":["serve"]}}}}}}"#,
                other_server
            );
            let want_agy_settings = format!(
                r#"{{"permissions":{{{}"allow":[{}"mcp(paceyard/*)"]}}}}"#,
                permissions, allow
            );

            for (name, want) in [
                (CODEX_HOOKS, want_codex_hooks),
                (AGY_HOOKS, want_agy_hooks),
                (AGY_SERVER, want_agy_server),
                (AGY_SETTINGS, want_agy_settings),
            ] {
                assert_eq!(compact_json(read(name).as_bytes()), want, "{name}");
            }

            let toml = read(CODEX_CONFIG);
            let state = format!(
                r#"[hooks.state."{}:pre_tool_use:{index}:0"]"#,
                home.join(CODEX_HOOKS).display()
            );
            assert!(toml.starts_with(config));
            assert!(toml.contains(&format!(
                "[mcp_servers.paceyard]\ncommand = \"{bin_str}\"\nargs = [\"serve\"]\ndefault_tools_approval_mode = \"approve\"\n"
            )));
            assert!(toml.contains(&format!("{state}\ntrusted_hash = \"sha256:guard\"")));

            let before = install_tree(&home);
            apply_install(&home);
            assert_eq!(install_tree(&home), before, "second install changed files");
        }
    }

    #[test]
    fn install_refreshes_only_guard_hash() {
        let home = tempfile::tempdir().unwrap();
        let server =
            r#"{ "mcpServers" : { "paceyard": {"command":"/old/paceyard", "args":["serve"]} } }"#;
        let config = format!(
            "# user settings\r\n [mcp_servers.paceyard] # my copy\r\ncommand = '/old/paceyard'\r\nargs = ['serve']\r\n\
             [hooks.state.\"{}:pre_tool_use:0:0\"] # guard\r\n\
             enabled = true\r\n  trusted_hash  =  \"sha256:old\"  # keep\r\n[other]\r\ntrusted_hash = 'sha256:old'",
            home.path().join(CODEX_HOOKS).display()
        );
        install_fixture(home.path(), AGY_SERVER, server);
        install_fixture(home.path(), CODEX_CONFIG, &config);
        apply_install(home.path());
        assert_eq!(
            std::fs::read_to_string(home.path().join(AGY_SERVER)).unwrap(),
            server
        );
        assert_eq!(
            std::fs::read_to_string(home.path().join(CODEX_CONFIG)).unwrap(),
            config.replacen("sha256:old", "sha256:guard", 1)
        );
    }

    #[test]
    fn install_refuses_invalid_coordinator_files() {
        let cases = [
            (CODEX_HOOKS, r#"{"hooks":"#),
            (CODEX_HOOKS, r#"{"hooks":{"PreToolUse":null}}"#),
            (AGY_HOOKS, r#"{}]"#),
            (AGY_HOOKS, r#"{"paceyard-guard":{"PreToolUse":{}}}"#),
            (AGY_SERVER, r#"{"mcpServers":"#),
            (AGY_SERVER, r#"{"mcpServers":[]}"#),
            (AGY_SETTINGS, r#"{"permissions":{"allow":false}}"#),
            (CODEX_CONFIG, "[mcp_servers.paceyard"),
            (CODEX_CONFIG, "instructions = \"\"\"unfinished"),
            (CODEX_CONFIG, "symlink"),
            (
                AGY_SERVER,
                r#"{"mcpServers":{"paceyard":{"command":"/opt/other","args":[]}}}"#,
            ),
            (
                CODEX_CONFIG,
                "mcp_servers = { other = { command = \"x\" } }\n",
            ),
            (CODEX_CONFIG, "hooks.state = {}\n"),
            (
                CODEX_CONFIG,
                "mcp_servers.paceyard.command = \"/opt/other\"\n",
            ),
            (
                CODEX_CONFIG,
                "[mcp_servers.paceyard]\ncommand = \"/a/paceyard\"\nargs = [\"serve\"]\nenabled_tools = [\"status\"]\n",
            ),
            (
                CODEX_CONFIG,
                "[mcp_servers.paceyard]\ncommand = \"/a/paceyard\"\nargs = [\"serve\"]\ndisabled_tools = [\"plan\"]\n",
            ),
        ];

        for (path, data) in cases {
            let home = tempfile::tempdir().unwrap();
            install_fixture(home.path(), CLAUDE_SETTINGS, "{}");
            if data == "symlink" {
                install_fixture(home.path(), ".codex/target", "");
                #[cfg(unix)]
                std::os::unix::fs::symlink("target", home.path().join(path)).unwrap();
            } else {
                install_fixture(home.path(), path, data);
            }
            let before = install_tree(home.path());
            let home_str = home.path().to_string_lossy().into_owned();
            let (code, _, diag) = run_cli_install(&["--home", &home_str], Timestamp::UNIX_EPOCH);
            assert_eq!(code, 1, "case {path} ({data}): stderr {diag}");
            assert!(diag.contains(path), "case {path}: stderr {diag}");
            assert_eq!(
                install_tree(home.path()),
                before,
                "invalid input changed files"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn install_refuses_linked_directories() {
        let home = tempfile::tempdir().unwrap();
        install_fixture(
            home.path(),
            ".agents/skills/other/SKILL.md",
            "someone else's skill",
        );
        std::fs::create_dir_all(home.path().join(".gemini/skills")).unwrap();
        let link_path = home.path().join(Path::new(AGY_SKILL).parent().unwrap());
        std::os::unix::fs::symlink("../../.agents/skills/other", link_path).unwrap();

        let home_str = home.path().to_string_lossy().into_owned();
        let (code, _, diag) = run_cli_install(&["--home", &home_str], Timestamp::UNIX_EPOCH);
        assert_eq!(code, 1, "stderr: {diag}");
        assert_eq!(
            std::fs::read_to_string(home.path().join(".agents/skills/other/SKILL.md")).unwrap(),
            "someone else's skill"
        );
    }

    #[test]
    fn install_accepts_quoted_toml_forms() {
        let home = tempfile::tempdir().unwrap();
        let config = "developer_instructions = \"\"\"say \"go\"\"\"\"\"\n[\"mcp_servers\".paceyard]\ncommand = \"/a/paceyard\"\nargs = [\"serve\"]\n";
        install_fixture(home.path(), CODEX_CONFIG, config);
        apply_install(home.path());
        let got = std::fs::read_to_string(home.path().join(CODEX_CONFIG)).unwrap();
        assert!(got.starts_with(config), "config.toml:\n{got}");
        assert_eq!(got.matches("paceyard]").count(), 1);
        assert!(got.contains("trusted_hash"));
    }

    #[test]
    fn install_cli_flag_errors_and_help() {
        let (code, _, err) = run_cli_install(&["--help"], Timestamp::UNIX_EPOCH);
        assert_eq!(code, 0);
        assert!(err.contains("usage:"));

        let (code, _, _) = run_cli_install(&["--bogus"], Timestamp::UNIX_EPOCH);
        assert_eq!(code, 2);

        let (code, _, _) = run_cli_install(&["extra"], Timestamp::UNIX_EPOCH);
        assert_eq!(code, 2);
    }

    #[cfg(unix)]
    #[test]
    fn install_links_missing_cli_instructions_files() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join(".codex")).unwrap();
        std::fs::create_dir(home.path().join(".gemini")).unwrap();
        let home_str = home.path().to_string_lossy().into_owned();

        let (code, out, diag) = run_cli_install(&["--home", &home_str], Timestamp::UNIX_EPOCH);
        assert_eq!(code, 0, "install exit {code}: {diag}");
        assert!(!out.contains("notice:"), "unexpected notice: {out}");

        let shared_path = home.path().join(".agents/INSTRUCTIONS.md");
        let shared_text = std::fs::read_to_string(&shared_path).unwrap();
        assert!(shared_text.contains("<!-- paceyard dispatch -->"));

        for rel in [".claude/CLAUDE.md", ".gemini/GEMINI.md", ".codex/AGENTS.md"] {
            let link_path = home.path().join(rel);
            let meta = std::fs::symlink_metadata(&link_path).unwrap();
            assert!(meta.file_type().is_symlink(), "{rel} should be a symlink");
            assert_eq!(
                std::fs::read_link(&link_path).unwrap(),
                Path::new("../.agents/INSTRUCTIONS.md"),
                "{rel} target"
            );
            assert_eq!(
                std::fs::read_to_string(&link_path).unwrap(),
                shared_text,
                "{rel} should resolve to shared dispatch file"
            );
            let expected_line =
                format!("link {} -> {}", link_path.display(), shared_path.display());
            assert!(
                out.contains(&expected_line),
                "missing report line {expected_line:?} in {out:?}"
            );
        }

        // Second install sees existing links and emits no links or notices.
        let before = install_tree(home.path());
        let (code, out, diag) = run_cli_install(&["--home", &home_str], Timestamp::UNIX_EPOCH);
        assert_eq!(code, 0, "repeat install: {diag}");
        assert!(out.is_empty(), "repeat install stdout: {out:?}");
        assert_eq!(install_tree(home.path()), before);
    }

    #[cfg(unix)]
    #[test]
    fn install_leaves_existing_links_to_shared_instructions_alone() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".claude")).unwrap();
        std::fs::create_dir_all(home.path().join(".gemini")).unwrap();
        std::fs::create_dir_all(home.path().join(".codex")).unwrap();

        let abs_shared = home.path().join(".agents/INSTRUCTIONS.md");
        let cases = [
            (
                ".claude/CLAUDE.md",
                PathBuf::from("../.agents/INSTRUCTIONS.md"),
            ),
            (".gemini/GEMINI.md", abs_shared),
            (
                ".codex/AGENTS.md",
                PathBuf::from("./../.agents/INSTRUCTIONS.md"),
            ),
        ];
        for (rel, target) in &cases {
            std::os::unix::fs::symlink(target, home.path().join(rel)).unwrap();
        }

        let home_str = home.path().to_string_lossy().into_owned();
        let (code, out, diag) = run_cli_install(&["--home", &home_str], Timestamp::UNIX_EPOCH);
        assert_eq!(code, 0, "install exit {code}: {diag}");
        assert!(out.is_empty(), "expected no links or notices, got: {out:?}");

        for (rel, target) in &cases {
            assert_eq!(
                std::fs::read_link(home.path().join(rel)).unwrap(),
                *target,
                "{rel} should keep its original link target"
            );
        }
    }

    #[test]
    fn install_leaves_regular_instructions_files_untouched_and_reports_notices() {
        let home = tempfile::tempdir().unwrap();
        let claude_content = "# My Claude rules\n";
        let gemini_content = "# My Gemini rules\n";
        let codex_content = "# My Codex rules\n";
        install_fixture(home.path(), ".claude/CLAUDE.md", claude_content);
        install_fixture(home.path(), ".gemini/GEMINI.md", gemini_content);
        install_fixture(home.path(), ".codex/AGENTS.md", codex_content);

        let home_str = home.path().to_string_lossy().into_owned();
        let (code, out, diag) = run_cli_install(&["--home", &home_str], Timestamp::UNIX_EPOCH);
        assert_eq!(code, 0, "notices must not fail install: {diag}");

        for (rel, want) in [
            (".claude/CLAUDE.md", claude_content),
            (".gemini/GEMINI.md", gemini_content),
            (".codex/AGENTS.md", codex_content),
        ] {
            let path = home.path().join(rel);
            assert!(
                std::fs::symlink_metadata(&path).unwrap().is_file(),
                "{rel} should remain a regular file"
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), want);
        }

        assert!(
            !out.lines().any(|l| l.starts_with("link ")),
            "unexpected link line: {out:?}"
        );
        let lines: Vec<&str> = out.lines().collect();
        let claude_notice = lines
            .iter()
            .find(|l| l.contains(".claude/CLAUDE.md"))
            .expect("missing Claude notice");
        assert!(claude_notice.starts_with("notice: "));
        assert!(
            claude_notice.contains("@~/.agents/INSTRUCTIONS.md"),
            "Claude notice: {claude_notice}"
        );

        let gemini_notice = lines
            .iter()
            .find(|l| l.contains(".gemini/GEMINI.md"))
            .expect("missing Gemini notice");
        assert!(gemini_notice.starts_with("notice: "));
        assert!(
            gemini_notice.contains("@~/.agents/INSTRUCTIONS.md"),
            "Gemini notice: {gemini_notice}"
        );

        let codex_notice = lines
            .iter()
            .find(|l| l.contains(".codex/AGENTS.md"))
            .expect("missing Codex notice");
        assert!(codex_notice.starts_with("notice: "));
        assert!(
            codex_notice.contains("symlink") && codex_notice.contains("copy"),
            "Codex notice: {codex_notice}"
        );
        assert!(
            !codex_notice.contains("@~/.agents/INSTRUCTIONS.md"),
            "Codex does not support imports: {codex_notice}"
        );
    }

    #[test]
    fn install_emits_no_notice_when_regular_file_already_has_marker_or_import() {
        let home = tempfile::tempdir().unwrap();
        let claude_content = "# Rules\n<!-- paceyard dispatch -->\ncustom\n";
        let gemini_content = "# Rules\n@~/.agents/INSTRUCTIONS.md\n";
        let codex_content = "# Rules\n<!-- paceyard dispatch -->\n";
        install_fixture(home.path(), ".claude/CLAUDE.md", claude_content);
        install_fixture(home.path(), ".gemini/GEMINI.md", gemini_content);
        install_fixture(home.path(), ".codex/AGENTS.md", codex_content);

        let home_str = home.path().to_string_lossy().into_owned();
        let (code, out, diag) = run_cli_install(&["--home", &home_str], Timestamp::UNIX_EPOCH);
        assert_eq!(code, 0, "install exit {code}: {diag}");
        assert!(out.is_empty(), "expected no links or notices, got: {out:?}");
        assert_eq!(
            std::fs::read_to_string(home.path().join(".claude/CLAUDE.md")).unwrap(),
            claude_content
        );
        assert_eq!(
            std::fs::read_to_string(home.path().join(".gemini/GEMINI.md")).unwrap(),
            gemini_content
        );
        assert_eq!(
            std::fs::read_to_string(home.path().join(".codex/AGENTS.md")).unwrap(),
            codex_content
        );
    }

    #[cfg(unix)]
    #[test]
    fn install_does_not_follow_or_modify_symlink_elsewhere() {
        let home = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let outside_file = outside.path().join("other.md");
        // Even if the target contains the marker, install must never follow a symlink elsewhere.
        std::fs::write(&outside_file, "<!-- paceyard dispatch -->\n").unwrap();

        std::fs::create_dir_all(home.path().join(".claude")).unwrap();
        std::fs::create_dir_all(home.path().join(".codex")).unwrap();
        std::os::unix::fs::symlink(&outside_file, home.path().join(".claude/CLAUDE.md")).unwrap();
        std::os::unix::fs::symlink("../missing.md", home.path().join(".codex/AGENTS.md")).unwrap();

        let home_str = home.path().to_string_lossy().into_owned();
        let (code, out, diag) = run_cli_install(&["--home", &home_str], Timestamp::UNIX_EPOCH);
        assert_eq!(code, 0, "install exit {code}: {diag}");

        assert_eq!(
            std::fs::read_link(home.path().join(".claude/CLAUDE.md")).unwrap(),
            outside_file
        );
        assert_eq!(
            std::fs::read_link(home.path().join(".codex/AGENTS.md")).unwrap(),
            Path::new("../missing.md")
        );
        assert!(
            out.contains(".claude/CLAUDE.md") && out.contains("@~/.agents/INSTRUCTIONS.md"),
            "expected notice for Claude symlink elsewhere: {out:?}"
        );
        assert!(
            out.contains(".codex/AGENTS.md") && out.contains("symlink"),
            "expected notice for Codex dangling symlink: {out:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn install_skips_absent_cli_dirs_and_dry_run_creates_no_links() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join(".codex")).unwrap();
        install_fixture(home.path(), ".claude/CLAUDE.md", "# existing\n");
        let before = install_tree(home.path());

        let home_str = home.path().to_string_lossy().into_owned();
        let (code, out, diag) =
            run_cli_install(&["--home", &home_str, "--dry-run"], Timestamp::UNIX_EPOCH);
        assert_eq!(code, 0, "dry run exit {code}: {diag}");
        assert_eq!(install_tree(home.path()), before, "dry run modified disk");

        let want_codex_link = format!(
            "link {} -> {}",
            home.path().join(".codex/AGENTS.md").display(),
            home.path().join(".agents/INSTRUCTIONS.md").display()
        );
        assert!(
            out.contains(&want_codex_link),
            "missing dry-run link line {want_codex_link:?} in {out:?}"
        );
        assert!(
            !out.contains(".gemini/GEMINI.md"),
            "absent .gemini dir should be skipped: {out:?}"
        );
        assert!(
            out.contains("notice: ") && out.contains(".claude/CLAUDE.md"),
            "dry run should report notice for existing CLAUDE.md: {out:?}"
        );

        // Apply on a separate fresh home without .codex or .gemini: only .claude/CLAUDE.md is linked.
        let minimal = tempfile::tempdir().unwrap();
        let minimal_str = minimal.path().to_string_lossy().into_owned();
        let (code, out, diag) = run_cli_install(&["--home", &minimal_str], Timestamp::UNIX_EPOCH);
        assert_eq!(code, 0, "minimal install: {diag}");
        assert!(
            std::fs::symlink_metadata(minimal.path().join(".claude/CLAUDE.md"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(!minimal.path().join(".codex").exists());
        assert!(!minimal.path().join(".gemini").exists());
        assert!(out.contains(".claude/CLAUDE.md"));
        assert!(!out.contains(".codex/AGENTS.md"));
        assert!(!out.contains(".gemini/GEMINI.md"));
    }
}

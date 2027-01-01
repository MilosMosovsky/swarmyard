//! `swarmyard install [--home DIR] [--db PATH] [--dry-run]` command.

use crate::cli::{CliEnv, CliError};
#[cfg(test)]
use crate::install::InstallAdapters;
use crate::install::sync::{CliSync, SyncEnv};
use crate::install::{self, InstallError, InstallReport, SyncOptions, UltracodeChoice};
use crate::trigger::Host;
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

fn terminal_review(proposals: &[install::DispatchProposal]) -> install::DispatchDecision {
    use std::io::IsTerminal;
    let (input, output) = (std::io::stdin(), std::io::stderr());
    if !input.is_terminal() || !output.is_terminal() {
        return install::DispatchDecision::Defer;
    }
    review_in(proposals, input.lock(), output.lock()).unwrap_or(install::DispatchDecision::Defer)
}

fn review_in(
    proposals: &[install::DispatchProposal],
    mut input: impl std::io::BufRead,
    mut output: impl Write,
) -> std::io::Result<install::DispatchDecision> {
    // Don't interpret escape sequences from the file or model in the terminal.
    fn safe(s: &str) -> String {
        let mut out = String::new();
        for c in s.chars() {
            if install::unsafe_char(c) {
                out.extend(c.escape_default());
            } else {
                out.push(c);
            }
        }
        out
    }
    for p in proposals {
        writeln!(
            output,
            "{}\nCurrent section\n{}\nProposed section\n{}",
            p.file,
            safe(&p.before),
            safe(&p.after)
        )?;
        for why in &p.reasons {
            writeln!(output, "- {}", safe(why))?;
        }
    }
    write!(
        output,
        "Apply all proposed sections? Type yes to apply, keep to keep yours for this version, or press Enter to decide later. "
    )?;
    output.flush()?;
    let mut line = String::new();
    input.read_line(&mut line)?;
    Ok(match line.trim().to_ascii_lowercase().as_str() {
        "yes" => install::DispatchDecision::Accept,
        "keep" | "no" => install::DispatchDecision::Keep,
        _ => install::DispatchDecision::Defer,
    })
}

pub fn run(env: &mut CliEnv, args: &[String]) -> i32 {
    let run_install =
        |home: &Path, binary: &Path, db: &Path, now: Timestamp, diff: Option<&mut dyn Write>| {
            install::sync_review(
                home,
                binary,
                db,
                now,
                diff,
                SyncOptions::default(),
                terminal_review,
            )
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
        return ParseResult::Err("usage: swarmyard install [--home DIR] [--dry-run]".to_string());
    }
    ParseResult::Ok { home, db, dry_run }
}

pub(crate) fn run_with(env: &mut CliEnv, args: &[String], deps: &CliInstallDeps<'_>) -> i32 {
    let (home_flag, db_flag, dry_run) = match parse_install_args(args) {
        ParseResult::Ok { home, db, dry_run } => (home, db, dry_run),
        ParseResult::Help => {
            let _ = writeln!(
                env.stderr,
                "usage: swarmyard install [--home DIR] [--db PATH] [--dry-run]"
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
#[cfg(test)]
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
    let home_db_path = |home: &Path| home.join(".local/state/swarmyard/swarmyard.db");
    let default_db_path = || PathBuf::from("/unused/swarmyard.db");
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

const SYNC_USAGE: &str = "usage: swarmyard sync [--check] [--json] [--only claude|codex|agy] [--dry-run] [--ultracode swarmyard|claude] [--home DIR] [--db PATH]";

type SyncApplyFn<'a> = &'a dyn Fn(
    &Path,
    &Path,
    &Path,
    Timestamp,
    Option<&mut dyn Write>,
    SyncOptions,
) -> Result<InstallReport, InstallError>;

pub(crate) struct SyncDeps<'a> {
    pub(crate) executable_path: &'a dyn Fn() -> Result<PathBuf, CliError>,
    pub(crate) default_db_path: &'a dyn Fn() -> PathBuf,
    pub(crate) home_db_path: &'a dyn Fn(&Path) -> PathBuf,
    pub(crate) user_home_dir: &'a dyn Fn() -> Option<PathBuf>,
    pub(crate) path_dirs: &'a dyn Fn() -> Vec<PathBuf>,
    pub(crate) apply: SyncApplyFn<'a>,
    pub(crate) check: &'a dyn Fn(&SyncEnv) -> Vec<CliSync>,
}

/// `swarmyard sync`: the same engine as `install`, with a read-only `--check`.
pub fn run_sync(env: &mut CliEnv, args: &[String]) -> i32 {
    let user_home = || {
        std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .map(PathBuf::from)
    };
    let apply = |home: &Path,
                 bin: &Path,
                 db: &Path,
                 now: Timestamp,
                 diff: Option<&mut dyn Write>,
                 opts: SyncOptions| {
        install::sync_review(home, bin, db, now, diff, opts, terminal_review)
    };
    let deps = SyncDeps {
        executable_path: &crate::cli::executable_path,
        default_db_path: &crate::store::default_db_path,
        home_db_path: &crate::store::home_db_path,
        user_home_dir: &user_home,
        path_dirs: &crate::installed::path_dirs,
        apply: &apply,
        check: &install::sync::check,
    };
    run_sync_with(env, args, &deps)
}

pub(crate) fn run_sync_with(env: &mut CliEnv, args: &[String], deps: &SyncDeps<'_>) -> i32 {
    let mut home = None;
    let mut db = None;
    let (mut check, mut json, mut dry_run) = (false, false, false);
    let mut opts = SyncOptions::default();
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "-h" | "--help" => {
                let _ = writeln!(env.stderr, "{SYNC_USAGE}");
                return 0;
            }
            "--check" => check = true,
            "--json" => json = true,
            "--dry-run" => dry_run = true,
            "--home" | "--db" | "--only" | "--ultracode" => {
                i += 1;
                let Some(value) = args.get(i) else {
                    let _ = writeln!(env.stderr, "flag needs an argument: {arg}");
                    return 2;
                };
                match arg {
                    "--home" => home = Some(PathBuf::from(value)),
                    "--db" => db = Some(PathBuf::from(value)),
                    "--only" => match Host::parse(value) {
                        Some(h) => opts.only = Some(h),
                        None => {
                            let _ = writeln!(env.stderr, "--only takes claude, codex or agy");
                            return 2;
                        }
                    },
                    _ => match value.as_str() {
                        "swarmyard" => opts.ultracode = UltracodeChoice::Swarmyard,
                        "claude" => opts.ultracode = UltracodeChoice::Claude,
                        _ => {
                            let _ = writeln!(env.stderr, "--ultracode takes swarmyard or claude");
                            return 2;
                        }
                    },
                }
            }
            _ => {
                let _ = writeln!(env.stderr, "{SYNC_USAGE}");
                return 2;
            }
        }
        i += 1;
    }
    if json && !check {
        let _ = writeln!(env.stderr, "--json goes with --check");
        return 2;
    }
    let custom_home = home.is_some();
    let binary = match (deps.executable_path)() {
        Ok(b) => b,
        Err(e) => {
            let _ = writeln!(env.stderr, "sync: {e}");
            return 1;
        }
    };
    let Some(home) = home.or_else(|| (deps.user_home_dir)()) else {
        let _ = writeln!(env.stderr, "sync: resolve user home: HOME is not set");
        return 1;
    };
    let db = match db {
        Some(d) => d,
        None if custom_home => (deps.home_db_path)(&home),
        None => (deps.default_db_path)(),
    };
    let db = match install::abs_path(&db) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(env.stderr, "sync: {e}");
            return 1;
        }
    };

    if check {
        let results = (deps.check)(&SyncEnv {
            home,
            binary,
            db,
            path_dirs: (deps.path_dirs)(),
            opts,
        });
        if json {
            match serde_json::to_string_pretty(&results) {
                Ok(text) => {
                    let _ = writeln!(env.stdout, "{text}");
                }
                Err(e) => {
                    let _ = writeln!(env.stderr, "sync: {e}");
                    return 1;
                }
            }
        } else {
            let _ = install::sync::write_report(&results, &mut env.stdout);
        }
        return i32::from(install::sync::attention_needed(&results));
    }

    let now = (env.now)();
    let diff = if dry_run {
        Some(&mut *env.stdout as &mut dyn Write)
    } else {
        None
    };
    match (deps.apply)(&home, &binary, &db, now, diff, opts) {
        Ok(report) => {
            if !dry_run {
                for line in &report.changes {
                    let _ = writeln!(env.stdout, "{line}");
                }
                let _ = report.write_to(&mut env.stdout);
            }
            0
        }
        Err(e) => {
            let _ = writeln!(env.stderr, "sync: {e}");
            1
        }
    }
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
    const CLAUDE_SKILL: &str = ".claude/skills/swarmyard/SKILL.md";
    const CODEX_SKILL: &str = ".codex/skills/swarmyard/SKILL.md";
    const CODEX_HOOKS: &str = ".codex/hooks.json";
    const CODEX_CONFIG: &str = ".codex/config.toml";
    const AGY_SKILL: &str = ".gemini/skills/swarmyard/SKILL.md";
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
        } else if override_cfg.starts_with("hooks.UserPromptSubmit=")
            && override_cfg.contains(" prompt codex\",timeout=2")
        {
            Ok("sha256:prompt".to_string())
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

    /// Stands in for `claude mcp add`: writes the entry into the home's `.claude.json`.
    fn fake_mcp_add(home: &Path, binary: &Path) -> Result<install::McpAdd, InstallError> {
        let path = home.join(".claude.json");
        let mut value: serde_json::Value = std::fs::read(&path)
            .ok()
            .and_then(|d| serde_json::from_slice(&d).ok())
            .unwrap_or_else(|| serde_json::json!({}));
        value["mcpServers"]["swarmyard"] = serde_json::json!({
            "type": "stdio", "command": binary.to_string_lossy(), "args": ["serve"], "env": {}
        });
        std::fs::write(path, serde_json::to_vec_pretty(&value).unwrap()).unwrap();
        Ok(install::McpAdd::Added)
    }

    fn test_adapters() -> InstallAdapters<'static> {
        InstallAdapters {
            claude_mcp_add: &fake_mcp_add,
            shell_command: &fake_shell_cmd,
            hook_command: &fake_hook_cmd,
            codex_hook_hash: &fake_hash,
            trust_path: &fake_trust_path,
            codex_trust: &fake_codex_trust,
            path_dirs: None,
        }
    }

    fn test_binary() -> PathBuf {
        PathBuf::from("/usr/local/bin/swarmyard")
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
            guard_online: Arc::new(|_| Arc::new(|| Ok(crate::guard::Server::Session))),
            missing: Arc::new(Default::default),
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
    fn proposals_require_an_explicit_answer_and_escape_control_codes() {
        use install::DispatchDecision::*;
        for (line, decision) in [
            ("yes\n", Accept),
            ("keep\n", Keep),
            ("no\n", Keep),
            ("\n", Defer),
            ("", Defer),
            ("maybe\n", Defer),
        ] {
            let mut shown = Vec::new();
            let proposal = install::DispatchProposal {
                file: "~/rules".into(),
                before: "old\x1b[2J".into(),
                after: "new".into(),
                reasons: vec!["Keep your wording.".into()],
            };
            assert!(review_in(&[proposal], line.as_bytes(), &mut shown).unwrap() == decision);
            let out = String::from_utf8(shown).unwrap();
            assert!(
                out.contains("old") && out.contains("new") && out.contains("Keep your wording.")
            );
            assert!(!out.contains('\x1b'));
        }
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
                skills::swarmyard_skill()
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
            (".local/state/swarmyard/codex-hook-trust.json", "old trust"),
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
                ".local/state/swarmyard/codex-hook-trust.json",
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
            assert!(diff.contains("+name: swarmyard\n"));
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
        assert!(instructions.contains(skills::dispatch_summary()));
        assert!(
            !instructions.contains("swarmyard exec"),
            "the steps are in the skill, not in every session"
        );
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
        // Claude's own "ultracode" keyword is handed over, visibly, as a new last key.
        assert!(
            after.ends_with(
                "  },\n  \"alpha\": true,\n  \"workflowKeywordTriggerEnabled\": false\n}\n"
            ),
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
                let config = "# [mcp_servers.swarmyard]\nmodel = 'my-model' # keep this\n\n[hooks.state.\"other\"]\ntrusted_hash = 'unchanged'";
                let groups = r#"{"matcher":"a","hooks":[{"type":"command","command":"a > b && c"}]},{"matcher":"b","hooks":[{"type":"command","command":"b","timeout":8}]},"#;
                let other_hooks = r#""swarmyard":{"PostToolUse":[]},"custom":{"Stop":[]},"#;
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
                    skills::swarmyard_skill(),
                    "wrong skill in {name}"
                );
                assert_eq!(
                    read(&name.replace("/swarmyard/", "/swarm/")),
                    skills::swarm_skill(),
                    "wrong swarm skill beside {name}"
                );
                assert!(
                    read(&name.replace("/swarmyard/", "/review-loops/"))
                        .starts_with("---\nname: review-loops\n"),
                    "no review-loops skill beside {name}"
                );
            }
            let group = |matcher: &str, cli: &str| -> String {
                let cmd = serde_json::to_string(&fake_shell_cmd(&bin_str, &format!("guard {cli}")))
                    .unwrap();
                format!(
                    r#"{{"matcher":"{matcher}","hooks":[{{"type":"command","command":{cmd},"timeout":5}}]}}"#
                )
            };
            let prompt = |cli: &str| -> String {
                let cmd =
                    serde_json::to_string(&fake_shell_cmd(&bin_str, &format!("prompt {cli}")))
                        .unwrap();
                format!(r#"{{"type":"command","command":{cmd},"timeout":2}}"#)
            };
            let want_codex_hooks = format!(
                r#"{{"hooks":{{"PreToolUse":[{}{}],"UserPromptSubmit":[{{"hooks":[{}]}}]}}}}"#,
                groups,
                group(guard::CODEX_MATCHER, "codex"),
                prompt("codex")
            );
            let want_agy_hooks = format!(
                r#"{{{}"swarmyard-guard":{{"PreToolUse":[{}]}},"swarmyard-prompt":{{"PreInvocation":[{}]}}}}"#,
                other_hooks,
                group(guard::AGY_MATCHER, "agy"),
                prompt("agy")
            );
            let want_agy_server = format!(
                r#"{{"mcpServers":{{{}"swarmyard":{{"command":"{bin_str}","args":["serve"]}}}}}}"#,
                other_server
            );
            let want_agy_settings = format!(
                r#"{{"permissions":{{{}"allow":[{}{}]}}}}"#,
                permissions,
                allow,
                crate::server::preapproved_tools()
                    .iter()
                    .map(|t| format!("\"mcp(swarmyard/{t})\""))
                    .collect::<Vec<_>>()
                    .join(",")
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
                "[mcp_servers.swarmyard]\ncommand = \"{bin_str}\"\nargs = [\"serve\"]\ndefault_tools_approval_mode = \"approve\"\n"
            )));
            assert!(toml.contains(ASK_FIRST));
            assert!(!read(AGY_SETTINGS).contains("config_change"));
            assert!(toml.contains(&format!("{state}\ntrusted_hash = \"sha256:guard\"")));
            assert!(toml.contains(&format!(
                "[hooks.state.\"{}:user_prompt_submit:0:0\"]\ntrusted_hash = \"sha256:prompt\"",
                home.join(CODEX_HOOKS).display()
            )));

            let before = install_tree(&home);
            apply_install(&home);
            assert_eq!(install_tree(&home), before, "second install changed files");
        }
    }

    /// Codex asks the user before each of these, whatever the server's default is.
    const ASK_FIRST: &str = "[mcp_servers.swarmyard.tools.config_change]\napproval_mode = \"prompt\"\n\n\
                             [mcp_servers.swarmyard.tools.config_undo]\napproval_mode = \"prompt\"\n";

    #[test]
    fn install_refreshes_only_guard_hash() {
        let home = tempfile::tempdir().unwrap();
        let server =
            r#"{ "mcpServers" : { "swarmyard": {"command":"/old/swarmyard", "args":["serve"]} } }"#;
        let config = format!(
            "# user settings\r\n [mcp_servers.swarmyard] # my copy\r\ncommand = '/old/swarmyard'\r\nargs = ['serve']\r\n\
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
            format!(
                "{}\n\n{ASK_FIRST}\n[hooks.state.\"{}:user_prompt_submit:0:0\"]\ntrusted_hash = \"sha256:prompt\"\n",
                config.replacen("sha256:old", "sha256:guard", 1),
                home.path().join(CODEX_HOOKS).display()
            )
        );
    }

    #[test]
    fn install_refuses_invalid_coordinator_files() {
        let cases = [
            (CODEX_HOOKS, r#"{"hooks":"#),
            (CODEX_HOOKS, r#"{"hooks":{"PreToolUse":null}}"#),
            (AGY_HOOKS, r#"{}]"#),
            (AGY_HOOKS, r#"{"swarmyard-guard":{"PreToolUse":{}}}"#),
            (AGY_SERVER, r#"{"mcpServers":"#),
            (AGY_SERVER, r#"{"mcpServers":[]}"#),
            (AGY_SETTINGS, r#"{"permissions":{"allow":false}}"#),
            (CODEX_CONFIG, "[mcp_servers.swarmyard"),
            (CODEX_CONFIG, "instructions = \"\"\"unfinished"),
            (CODEX_CONFIG, "symlink"),
            (
                AGY_SERVER,
                r#"{"mcpServers":{"swarmyard":{"command":"/opt/other","args":[]}}}"#,
            ),
            (
                CODEX_CONFIG,
                "mcp_servers = { other = { command = \"x\" } }\n",
            ),
            (CODEX_CONFIG, "hooks.state = {}\n"),
            (
                CODEX_CONFIG,
                "mcp_servers.swarmyard.command = \"/opt/other\"\n",
            ),
            (
                CODEX_CONFIG,
                "[mcp_servers.swarmyard]\ncommand = \"/a/swarmyard\"\nargs = [\"serve\"]\nenabled_tools = [\"status\"]\n",
            ),
            (
                CODEX_CONFIG,
                "[mcp_servers.swarmyard]\ncommand = \"/a/swarmyard\"\nargs = [\"serve\"]\ndisabled_tools = [\"plan\"]\n",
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
        let config = "developer_instructions = \"\"\"say \"go\"\"\"\"\"\n[\"mcp_servers\".swarmyard]\ncommand = \"/a/swarmyard\"\nargs = [\"serve\"]\n";
        install_fixture(home.path(), CODEX_CONFIG, config);
        apply_install(home.path());
        let got = std::fs::read_to_string(home.path().join(CODEX_CONFIG)).unwrap();
        assert!(got.starts_with(config), "config.toml:\n{got}");
        assert_eq!(got.matches("swarmyard]").count(), 1);
        assert!(got.contains("trusted_hash"));
    }

    /// A folder for PATH holding only the `codex` command.
    fn only_codex() -> tempfile::TempDir {
        use std::os::unix::fs::PermissionsExt;
        let bin = tempfile::tempdir().unwrap();
        let file = bin.path().join("codex");
        std::fs::write(&file, "").unwrap();
        std::fs::set_permissions(&file, PermissionsExt::from_mode(0o755)).unwrap();
        bin
    }

    fn run_cli_sync(args: &[&str]) -> (i32, String, String) {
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
            now: Arc::new(|| Timestamp::UNIX_EPOCH),
            guard_online: Arc::new(|_| Arc::new(|| Ok(crate::guard::Server::Session))),
            missing: Arc::new(Default::default),
        };
        let adapters = test_adapters();
        let apply = |home: &Path,
                     bin: &Path,
                     db: &Path,
                     now: Timestamp,
                     diff: Option<&mut dyn Write>,
                     opts: SyncOptions| {
            install::apply_with(home, bin, db, now, diff, &adapters, opts)
        };
        let check = |e: &SyncEnv| {
            let cache = install::sync::HashCache::load(e.db.parent().unwrap(), "t".to_string());
            install::sync::check_with(e, &adapters, &cache)
        };
        let binary = test_binary();
        let executable_path = move || Ok(binary.clone());
        let home_db_path = |home: &Path| home.join(".local/state/swarmyard/swarmyard.db");
        let default_db_path = || PathBuf::from("/unused/swarmyard.db");
        let user_home_dir = || None;
        let bin = only_codex();
        let path_dirs = || vec![bin.path().to_path_buf()];
        let deps = SyncDeps {
            executable_path: &executable_path,
            default_db_path: &default_db_path,
            home_db_path: &home_db_path,
            user_home_dir: &user_home_dir,
            path_dirs: &path_dirs,
            apply: &apply,
            check: &check,
        };
        let owned: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
        let code = run_sync_with(&mut env, &owned, &deps);
        let out = String::from_utf8(out_buf.lock().unwrap().clone()).unwrap();
        let err = String::from_utf8(err_buf.lock().unwrap().clone()).unwrap();
        (code, out, err)
    }

    #[test]
    fn sync_check_reports_states_and_exits_nonzero_until_everything_is_in_place() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join(".codex")).unwrap();
        let home_str = home.path().to_string_lossy().into_owned();

        // Only Codex is installed.
        let (code, out, _) = run_cli_sync(&["--check", "--json", "--home", &home_str]);
        assert_eq!(code, 1);
        let states: serde_json::Value = serde_json::from_str(&out).unwrap();
        let by_cli = |cli: &str| {
            states
                .as_array()
                .unwrap()
                .iter()
                .find(|s| s["cli"] == cli)
                .unwrap()
                .clone()
        };
        assert_eq!(by_cli("claude")["state"], "not_installed");
        assert_eq!(by_cli("codex")["state"], "out_of_date");
        assert!(
            by_cli("codex")["changes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c.as_str().unwrap().contains("prompt check"))
        );
        assert_eq!(by_cli("agy")["state"], "not_installed");

        let before = install_tree(home.path());
        let (code, _, _) = run_cli_sync(&["--check", "--home", &home_str]);
        assert_eq!(code, 1);
        assert_eq!(install_tree(home.path()), before, "--check never writes");

        // Syncing only Codex, then checking only Codex.
        let (code, out, err) = run_cli_sync(&["--only", "codex", "--home", &home_str]);
        assert_eq!(code, 0, "{err}");
        assert!(
            out.contains("Add Swarmyard's prompt check to Codex"),
            "{out}"
        );
        assert!(!home.path().join(".claude/settings.json").exists());
        let (code, out, _) = run_cli_sync(&["--check", "--only", "codex", "--home", &home_str]);
        assert_eq!(code, 0, "{out}");
        assert!(out.contains("Codex: ready"));
    }

    #[test]
    fn sync_flag_errors() {
        for args in [
            vec!["--bogus"],
            vec!["--only", "nobody"],
            vec!["--ultracode", "maybe"],
            vec!["--json"],
            vec!["--only"],
        ] {
            let (code, _, err) = run_cli_sync(&args);
            assert_eq!(code, 2, "{args:?}: {err}");
        }
        let (code, _, err) = run_cli_sync(&["--help"]);
        assert_eq!(code, 0);
        assert!(err.contains("usage: swarmyard sync"));
    }

    #[test]
    fn the_real_check_starts_no_cli_and_says_codex_needs_confirming() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join(".codex")).unwrap();
        let db = home.path().join(".local/state/swarmyard/swarmyard.db");
        let bin = only_codex();
        let results = install::sync::check(&SyncEnv {
            home: home.path().to_path_buf(),
            binary: test_binary(),
            db,
            path_dirs: vec![bin.path().to_path_buf()],
            opts: SyncOptions::default(),
        });
        let codex = results.iter().find(|r| r.cli == Host::Codex).unwrap();
        assert_eq!(codex.state, install::sync::SyncState::OutOfDate);
        assert!(
            codex
                .changes
                .iter()
                .any(|c| c.contains("sync will confirm")),
            "{:?}",
            codex.changes
        );
        assert!(
            !home.path().join(".local").exists(),
            "check wrote something"
        );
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
        assert!(shared_text.contains("<!-- swarmyard dispatch -->"));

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
    fn install_adds_itself_to_regular_instructions_files_and_keeps_the_rest() {
        let home = tempfile::tempdir().unwrap();
        let files = [
            (".claude/CLAUDE.md", "# My Claude rules\n"),
            (".gemini/GEMINI.md", "# My Gemini rules, no line end"),
            (".codex/AGENTS.md", "# My Codex rules\n"),
        ];
        for (rel, text) in files {
            install_fixture(home.path(), rel, text);
        }
        let home_str = home.path().to_string_lossy().into_owned();
        let read = |rel: &str| std::fs::read_to_string(home.path().join(rel)).unwrap();
        for round in 0..2 {
            let (code, out, diag) = run_cli_install(&["--home", &home_str], Timestamp::UNIX_EPOCH);
            assert_eq!(code, 0, "{diag}");
            assert!(!out.contains("notice: "), "round {round}: {out}");
            assert_eq!(
                read(".claude/CLAUDE.md"),
                "# My Claude rules\n\n@~/.agents/INSTRUCTIONS.md\n"
            );
            assert_eq!(
                read(".gemini/GEMINI.md"),
                "# My Gemini rules, no line end\n\n@~/.agents/INSTRUCTIONS.md\n"
            );
            let codex = read(".codex/AGENTS.md");
            assert!(codex.starts_with("# My Codex rules\n\n<!-- swarmyard dispatch -->"));
            assert_eq!(codex.matches("## Swarmyard run dispatch").count(), 1);
            let shared = read(".agents/INSTRUCTIONS.md");
            for (file, _) in files {
                let text = read(file).replace("@~/.agents/INSTRUCTIONS.md", &shared);
                assert_eq!(text.matches("grok-wrapper").count(), 1, "{file}");
            }
        }
    }

    #[test]
    fn install_emits_no_notice_when_regular_file_already_has_marker_or_import() {
        let home = tempfile::tempdir().unwrap();
        let claude_content = "# Rules\n<!-- swarmyard dispatch -->\ncustom\n";
        let gemini_content = "# Rules\n@~/.agents/INSTRUCTIONS.md\n";
        let codex_content = "# Rules\n<!-- swarmyard dispatch -->\n";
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
        std::fs::write(&outside_file, "<!-- swarmyard dispatch -->\n").unwrap();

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
            out.contains("+@~/.agents/INSTRUCTIONS.md"),
            "dry run should show the line for an existing CLAUDE.md: {out:?}"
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

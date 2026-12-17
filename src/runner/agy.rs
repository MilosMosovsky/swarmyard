//! Antigravity (`agy`) isolated git worktree setup, plugin wiring, and binary diff output.

use crate::hub::Agent;
use crate::runner::agystream::{agy_prompt, agy_result};
use crate::runner::codex::create_dir_all_0700;
use crate::runner::{CommandSpec, Runner, RunnerError, hook_command};
use cap_std::ambient_authority;
use cap_std::fs::{Dir, DirBuilder, OpenOptions};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Cursor, ErrorKind, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use uuid::Uuid;

pub(crate) const AGY_HOOKS: &str = ".agents/hooks.json";
pub(crate) const AGY_PLUGIN: &str = ".agents/plugins/paceyard";

pub(crate) fn skill_content() -> &'static str {
    crate::skills::paceyard_skill()
}

pub(crate) fn agy_hook(event: &str, command: &str) -> Value {
    json!({
        event: [{
            "matcher": "*",
            "hooks": [{
                "type": "command",
                "command": command,
            }]
        }]
    })
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

fn resolve_add_dir(raw: &str) -> String {
    let p = Path::new(raw);
    let abs = if p.is_absolute() {
        normalize_path(p)
    } else if let Ok(cwd) = std::env::current_dir() {
        normalize_path(&cwd.join(p))
    } else {
        normalize_path(p)
    };
    let s = abs.to_string_lossy();
    if s.len() > 1 {
        s.trim_end_matches('/').to_string()
    } else {
        s.into_owned()
    }
}

impl Runner {
    pub(crate) fn agy(
        &mut self,
        token: &str,
        agent: &Agent,
        args: &[String],
    ) -> Result<(), RunnerError> {
        // The worker sees the plugin's server and, once installed, the global one.
        // Both run this binary with the worker's token, and it may pick either.
        let mut allow: Vec<String> = Vec::new();
        for server in ["paceyard_paceyard", "paceyard"] {
            for tool in &self.hub_tools {
                allow.push(format!("mcp({server}/{tool})"));
            }
        }

        // Also grant read_file for each directory passed with --add-dir
        // (agy headless denies reading them otherwise).
        let mut resolved_args = args.to_vec();
        let mut i = 0;
        while i < resolved_args.len() {
            if resolved_args[i] == "--add-dir" && i + 1 < resolved_args.len() {
                let resolved = resolve_add_dir(&resolved_args[i + 1]);
                resolved_args[i + 1] = resolved.clone();
                let rule = format!("read_file({resolved})");
                if !allow.contains(&rule) {
                    allow.push(rule);
                }
                i += 2;
                continue;
            }
            i += 1;
        }

        let settings = serde_json::to_string(&json!({
            "permissions": {
                "allow": allow,
            }
        }))
        .map_err(|e| RunnerError::Invalid(format!("encode agy settings: {e}")))?;

        let parent = self.state_dir().join("worktrees");
        create_dir_all_0700(&parent)
            .map_err(|e| RunnerError::Invalid(format!("create worktree parent: {e}")))?;
        let dir = reserve_worktree_dir(&parent, &format!("{}-{}-", agent.run_id(), agent.step()))
            .map_err(|e| RunnerError::Invalid(format!("reserve worktree: {e}")))?;

        if let Err(e) = git(
            None,
            &mut io::sink(),
            &[
                "worktree",
                "add",
                "--quiet",
                "--detach",
                &dir.to_string_lossy(),
                "HEAD",
            ],
        ) {
            let _ = fs::remove_dir(&dir);
            return Err(e);
        }

        let mut keep = false;
        let result = (|| -> Result<(), RunnerError> {
            let mut installed = BTreeMap::new();
            self.configure_agy(&dir, &mut installed)
                .map_err(|e| RunnerError::Invalid(format!("configure agy worktree: {e}")))?;

            let mut base_buf = Vec::new();
            git(Some(&dir), &mut base_buf, &["rev-parse", "HEAD"])?;
            let base = String::from_utf8_lossy(&base_buf).trim().to_string();

            let mut child_args = resolved_args;
            child_args.push("--settings".into());
            child_args.push(settings);

            let child_err = self.agy_child(token, &dir, &child_args);
            let diff_err = worktree_diff(&dir, &base, &installed, &mut *self.stdout);
            keep = child_err.is_err() || diff_err.is_err();

            match (child_err, diff_err) {
                (Ok(()), Ok(())) => Ok(()),
                (Err(e), Ok(())) => Err(e),
                (Ok(()), Err(e)) => Err(e),
                (Err(ce), Err(de)) => Err(RunnerError::Invalid(format!("{ce}; {de}"))),
            }
        })();

        if keep {
            let _ = writeln!(self.stderr, "agy worktree kept at {}", dir.display());
            return result;
        }

        let cleanup_err = git(
            None,
            &mut io::sink(),
            &["worktree", "remove", "--force", &dir.to_string_lossy()],
        )
        .map_err(|e| RunnerError::Invalid(format!("remove worktree {}: {e}", dir.display())));

        match (result, cleanup_err) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(e), Ok(())) => Err(e),
            (Ok(()), Err(e)) => Err(e),
            (Err(e), Err(ce)) => Err(RunnerError::Invalid(format!("{e}; {ce}"))),
        }
    }

    pub(crate) fn configure_agy(
        &self,
        dir: &Path,
        installed: &mut BTreeMap<String, Vec<u8>>,
    ) -> Result<(), RunnerError> {
        // All writes stay in the disposable checkout, including in repositories
        // containing symlinks under .agents.
        let root = Dir::open_ambient_dir(dir, ambient_authority())?;

        let mut db = DirBuilder::new();
        db.recursive(true);
        #[cfg(unix)]
        {
            use cap_std::fs::DirBuilderExt;
            db.mode(0o700);
        }
        root.create_dir_with(".agents/plugins", &db)?;

        let mut plugin_db = DirBuilder::new();
        #[cfg(unix)]
        {
            use cap_std::fs::DirBuilderExt;
            plugin_db.mode(0o700);
        }
        root.create_dir_with(AGY_PLUGIN, &plugin_db)?;

        let mut hooks: Map<String, Value> = match root.read(AGY_HOOKS) {
            Ok(raw) => {
                let parsed: Value = serde_json::from_slice(&raw)
                    .map_err(|e| RunnerError::Invalid(format!("parse {AGY_HOOKS}: {e}")))?;
                match parsed {
                    Value::Object(map) => map,
                    _ => {
                        return Err(RunnerError::Invalid(format!(
                            "expected an object in {AGY_HOOKS}"
                        )));
                    }
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => Map::new(),
            Err(e) => return Err(RunnerError::Io(e)),
        };

        if hooks.contains_key("paceyard") {
            return Err(RunnerError::Invalid(format!(
                "paceyard hook already exists in {AGY_HOOKS}"
            )));
        }
        hooks.insert(
            "paceyard".into(),
            agy_hook(
                "PostToolUse",
                &hook_command(&self.binary.to_string_lossy(), "agy"),
            ),
        );

        let files: Vec<(String, Value)> = vec![
            (AGY_HOOKS.into(), Value::Object(hooks)),
            (
                format!("{AGY_PLUGIN}/plugin.json"),
                json!({
                    "name": "paceyard",
                    "version": "1.0.0",
                    "description": "Paceyard run mailbox",
                }),
            ),
            (
                format!("{AGY_PLUGIN}/mcp_config.json"),
                json!({
                    "mcpServers": {
                        "paceyard": {
                            "command": self.binary.to_string_lossy(),
                            "args": ["serve"],
                        }
                    }
                }),
            ),
        ];

        for (name, value) in files {
            let data = serde_json::to_vec_pretty(&value)
                .map_err(|e| RunnerError::Invalid(format!("encode {name}: {e}")))?;
            write_root_file_0600(&root, &name, &data)?;
            installed.insert(name, data);
        }

        let skill_path = format!("{AGY_PLUGIN}/{}", crate::skills::SKILL_PATH);
        if let Some(parent) = Path::new(&skill_path).parent() {
            root.create_dir_with(parent, &db)?;
        }
        let skill = skill_content().as_bytes().to_vec();
        write_root_file_0600(&root, &skill_path, &skill)?;
        installed.insert(skill_path, skill);
        Ok(())
    }

    /// Runs `agy` with its prompt encoded as stream-json on stdin and writes only
    /// the final result JSON object to `self.stdout`, matching `--output-format json`.
    fn agy_child(&mut self, token: &str, dir: &Path, args: &[String]) -> Result<(), RunnerError> {
        let input = agy_prompt(&mut *self.stdin)?;
        let spec = CommandSpec {
            program: "agy".into(),
            args: args.to_vec(),
            dir: Some(dir.to_path_buf()),
            env_overrides: vec![
                (crate::TOKEN_ENV.into(), token.into()),
                (crate::DB_ENV.into(), self.db_path.to_string_lossy().into()),
                (
                    crate::CONFIG_ENV.into(),
                    self.config_path.to_string_lossy().into(),
                ),
            ],
            env_removals: Vec::new(),
            set_pgid: false,
            wait_delay: None,
        };
        let mut stream = Vec::new();
        let mut reader = Cursor::new(input);
        let exec_res = (self.exec)(spec, &mut reader, &mut stream, &mut *self.stderr);
        let child_err = match exec_res {
            Ok(status) if status.success() => Ok(()),
            Ok(status) => Err(RunnerError::Exit {
                cli: "agy".into(),
                status,
                message: format!("exit status {status}"),
            }),
            Err(e) => Err(e),
        };
        let (result, _outcome, res_err) = agy_result(&stream);
        if let Some(mut raw) = result {
            raw.push(b'\n');
            let _ = self.stdout.write_all(&raw);
        }
        child_err?;
        res_err
    }
}

fn write_root_file_0600(root: &Dir, path: &str, data: &[u8]) -> io::Result<()> {
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = root.open_with(path, &opts)?;
    f.write_all(data)?;
    Ok(())
}

fn reserve_worktree_dir(parent: &Path, prefix: &str) -> io::Result<PathBuf> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    let path = parent.join(format!("{prefix}{}", Uuid::new_v4().simple()));
    builder.create(&path)?;
    Ok(path)
}

pub(crate) fn git(
    dir: Option<&Path>,
    stdout: &mut dyn Write,
    args: &[&str],
) -> Result<(), RunnerError> {
    let mut cmd = Command::new("git");
    cmd.args(args);
    if let Some(d) = dir {
        cmd.current_dir(d);
    }
    cmd.stdin(Stdio::null());
    let output = cmd.output()?;
    stdout.write_all(&output.stdout)?;
    if !output.status.success() {
        let sub = args.first().copied().unwrap_or("");
        let msg = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(RunnerError::Exit {
            cli: format!("git {sub}"),
            status: output.status,
            message: msg,
        });
    }
    Ok(())
}

/// Includes staged, committed, and new source files before removing the checkout.
/// Omits only unchanged runner-generated files, so edits under `.agents` survive.
pub(crate) fn worktree_diff(
    dir: &Path,
    base: &str,
    installed: &BTreeMap<String, Vec<u8>>,
    out: &mut dyn Write,
) -> Result<(), RunnerError> {
    let root = Dir::open_ambient_dir(dir, ambient_authority())?;
    let mut paths: Vec<String> = vec!["--".into(), ".".into()];

    for (name, initial) in installed {
        let meta = match root.symlink_metadata(name) {
            Ok(m) => m,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(RunnerError::Io(e)),
        };
        if !meta.is_file() {
            continue;
        }
        let data = root.read(name)?;
        if data == *initial {
            paths.push(format!(":(exclude){name}"));
        }
    }

    let mut diff_args: Vec<&str> = vec!["diff", "--binary", base];
    diff_args.extend(paths.iter().map(String::as_str));
    git(Some(dir), out, &diff_args)?;

    let mut untracked = Vec::new();
    let mut ls_args: Vec<&str> = vec!["ls-files", "--others", "--exclude-standard", "-z"];
    ls_args.extend(paths.iter().map(String::as_str));
    git(Some(dir), &mut untracked, &ls_args)?;

    for raw_name in untracked.split(|&b| b == 0) {
        if raw_name.is_empty() {
            continue;
        }
        let name = String::from_utf8_lossy(raw_name);
        let res = git(
            Some(dir),
            out,
            &["diff", "--binary", "--no-index", "--", "/dev/null", &name],
        );
        match res {
            Ok(()) => {}
            Err(RunnerError::Exit { status, .. }) if status.code() == Some(1) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

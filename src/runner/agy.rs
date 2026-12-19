//! Antigravity (`agy`) isolated git worktree setup, plugin wiring, and binary diff output.

use crate::git::Git;
use crate::hub::Agent;
use crate::runner::agystream::{agy_prompt, agy_result};
use crate::runner::codex::create_dir_all_0700;
use crate::runner::lockdown::{
    AGY_AGENT_TOOLS, AGY_INSTRUCTIONS, AGY_PROJECT_DIRS, agy_other_servers, agy_settings,
    exec_env_removals, home_dir,
};
use crate::runner::user_mcp::AgyRules;
use crate::runner::{CommandSpec, Runner, RunnerError, hook_command};
use cap_std::ambient_authority;
use cap_std::fs::{Dir, DirBuilder, OpenOptions};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Cursor, ErrorKind, Write};
use std::path::{Component, Path, PathBuf};
use uuid::Uuid;

pub(crate) const AGY_HOOKS: &str = ".agents/hooks.json";
pub(crate) const AGY_PLUGIN: &str = ".agents/plugins/swarmyard";

pub(crate) fn skill_content() -> &'static str {
    crate::skills::swarmyard_skill()
}

pub(crate) fn agy_hook(event: &str, matcher: &str, command: &str) -> Value {
    json!({
        event: [{
            "matcher": matcher,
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

/// agy finds the mailbox's server twice: in the plugin that comes with the
/// worktree and, once installed, in the user's own configuration. Both run this
/// binary with the worker's token, and it may pick either.
pub(crate) fn mailbox_rules(tools: &[String]) -> Vec<String> {
    ["swarmyard_swarmyard", "swarmyard"]
        .iter()
        .flat_map(|server| {
            tools
                .iter()
                .map(move |tool| format!("mcp({server}/{tool})"))
        })
        .collect()
}

impl Runner {
    pub(crate) fn agy(
        &mut self,
        token: &str,
        agent: &Agent,
        args: &[String],
    ) -> Result<(), RunnerError> {
        let mut allow = mailbox_rules(&self.hub_tools);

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

        let parent = self.state_dir().join("worktrees");
        create_dir_all_0700(&parent)
            .map_err(|e| RunnerError::Invalid(format!("create worktree parent: {e}")))?;
        let dir = reserve_worktree_dir(&parent, &format!("{}-{}-", agent.run_id(), agent.step()))
            .map_err(|e| RunnerError::Invalid(format!("reserve worktree: {e}")))?;

        // Git must not run the project's hooks and filters: a worker may have
        // written what is checked out here.
        let added = Git::discover(&std::env::current_dir()?)
            .and_then(|repo| Ok((repo.add_worktree(&dir, "HEAD", None)?, repo)));
        let (tree, repo) = match added {
            Ok(added) => added,
            Err(e) => {
                let _ = fs::remove_dir(&dir);
                return Err(e.into());
            }
        };

        let mut keep = false;
        let result = (|| -> Result<(), RunnerError> {
            let home = home_dir()?;
            let user = if self.user_mcp {
                AgyRules::of_user(&home)?
            } else {
                AgyRules::default()
            };
            let mut deny = agy_other_servers(&home, &dir, &user.servers())?;
            allow.extend(user.allow);
            deny.extend(user.deny);
            let installed = configure_agy(&self.binary, &dir, AGY_AGENT_TOOLS)
                .map_err(|e| RunnerError::Invalid(format!("configure agy worktree: {e}")))?;
            let base = tree.text(&["rev-parse", "HEAD"])?;

            let mut child_args = resolved_args;
            child_args.push("--settings".into());
            child_args.push(agy_settings(&allow, &deny).to_string());

            self.add_instructions(&dir)?;
            let child_err = self.agy_child(token, &dir, &child_args);
            let diff_err = worktree_diff(&tree, &base, &installed, &mut *self.stdout);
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

        let cleanup_err = repo
            .remove_worktree(&dir)
            .map_err(|e| RunnerError::Invalid(format!("remove worktree {}: {e}", dir.display())));

        match (result, cleanup_err) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(e), Ok(())) => Err(e),
            (Ok(()), Err(e)) => Err(e),
            (Err(e), Err(ce)) => Err(RunnerError::Invalid(format!("{e}; {ce}"))),
        }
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
            env_removals: exec_env_removals(),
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
        let (result, outcome, res_err) = agy_result(&stream);
        if let Some(mut raw) = result {
            raw.push(b'\n');
            let _ = self.stdout.write_all(&raw);
        }
        child_err?;
        res_err?;
        match outcome.no_answer() {
            // Without a refusal, its edits may say enough.
            Some(why) if outcome.was_refused() => Err(RunnerError::Invalid(format!("agy {why}"))),
            _ => Ok(()),
        }
    }
}

/// Takes away what agy would load by itself from the copy of a project: hooks,
/// plugins and servers, which it runs outside its sandbox, and files with
/// instructions. Another worker may have written them. Goes from `dir` up to
/// `top`, and returns the names of files that got another one, for the worker.
pub(crate) fn disarm_project(dir: &Path, top: &Path) -> Result<Vec<String>, RunnerError> {
    let mut renamed = Vec::new();
    let missing = |e: &std::io::Error| e.kind() == ErrorKind::NotFound;
    for folder in dir.ancestors().take_while(|f| f.starts_with(top)) {
        // A link in it must not lead us to a folder of the user.
        let root = Dir::open_ambient_dir(folder, ambient_authority())?;
        for name in AGY_PROJECT_DIRS {
            let removed = match root.symlink_metadata(name) {
                Ok(meta) if meta.is_dir() => root.remove_dir_all(name),
                Ok(_) => root.remove_file(name),
                Err(e) => Err(e),
            };
            removed.or_else(|e| if missing(&e) { Ok(()) } else { Err(e) })?;
        }
        for name in AGY_INSTRUCTIONS {
            match root.rename(name, &root, format!("{name}.txt")) {
                Ok(()) => renamed.push(folder.join(name).to_string_lossy().into_owned()),
                Err(e) if missing(&e) => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
    Ok(renamed)
}

/// Writes the mailbox's server, hook and skill, and the hook that keeps agy from
/// using the tools that match `refused`, into the worker's folder. Returns what
/// it wrote.
pub(crate) fn configure_agy(
    binary: &Path,
    dir: &Path,
    refused: &str,
) -> Result<BTreeMap<String, Vec<u8>>, RunnerError> {
    let mut installed = BTreeMap::new();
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

    let binary = binary.to_string_lossy();
    for (name, hook) in [
        (
            "swarmyard",
            agy_hook("PostToolUse", "*", &hook_command(&binary, "agy")),
        ),
        (
            "swarmyard-no-agents",
            agy_hook("PreToolUse", refused, &hook_command(&binary, "deny")),
        ),
    ] {
        if hooks.contains_key(name) {
            return Err(RunnerError::Invalid(format!(
                "{name} hook already exists in {AGY_HOOKS}"
            )));
        }
        hooks.insert(name.into(), hook);
    }

    let files: Vec<(String, Value)> = vec![
        (AGY_HOOKS.into(), Value::Object(hooks)),
        (
            format!("{AGY_PLUGIN}/plugin.json"),
            json!({
                "name": "swarmyard",
                "version": "1.0.0",
                "description": "Swarmyard run mailbox",
            }),
        ),
        (
            format!("{AGY_PLUGIN}/mcp_config.json"),
            json!({
                "mcpServers": {
                    "swarmyard": {
                        "command": binary,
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
    Ok(installed)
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

/// Includes staged, committed, and new source files before removing the checkout.
/// Omits only unchanged runner-generated files, so edits under `.agents` survive.
pub(crate) fn worktree_diff(
    tree: &Git,
    base: &str,
    installed: &BTreeMap<String, Vec<u8>>,
    out: &mut dyn Write,
) -> Result<(), RunnerError> {
    let root = Dir::open_ambient_dir(tree.work_tree(), ambient_authority())?;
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

    // An index of its own, because the worker may have staged things.
    let all = tree.with_index(&tree.git_dir().join("swarmyard-diff-index"));
    let with_paths = |args: &[&'static str]| -> Vec<String> {
        let args = args.iter().map(|a| (*a).to_string());
        args.chain(paths.iter().cloned()).collect()
    };
    let run = |args: Vec<String>| all.run(&args.iter().map(String::as_str).collect::<Vec<_>>());
    all.run(&["read-tree", base])?;
    run(with_paths(&["add", "-A"]))?;
    let mut diff = with_paths(&["diff", "--cached", "--binary"]);
    diff.insert(3, base.to_string());
    out.write_all(&run(diff)?)?;
    Ok(())
}

//! Antigravity (`agy`) isolated git worktree setup, plugin wiring, and binary diff output.

use crate::git::Git;
use crate::hub::Agent;
use crate::runner::agystream::{agy_prompt, agy_result};
use crate::runner::args::last_value;
use crate::runner::codex::create_dir_all_0700;
use crate::runner::lockdown::{
    AGY_AGENT_TOOLS, agy_other_servers, agy_settings, exec_env_removals, home_dir,
};
use crate::runner::metered::Metered;
use crate::runner::tokens::Meter;
use crate::runner::user_mcp::AgyRules;
use crate::runner::worker::Cli;
use crate::runner::{CommandSpec, Runner, RunnerError, TempDir, hook_command};
use cap_std::ambient_authority;
use cap_std::fs::{Dir, DirBuilder, MetadataExt, OpenOptions};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::{self, Cursor, ErrorKind, Write};
use std::path::{Component, Path, PathBuf};
use uuid::Uuid;

pub(crate) const AGY_HOOKS: &str = ".agents/hooks.json";
pub(crate) const AGY_PLUGIN: &str = ".agents/plugins/swarmyard";
const MAILBOX_HOOK: &str = "swarmyard";
const NO_AGENTS_HOOK: &str = "swarmyard-no-agents";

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

pub(crate) fn resolve_add_dir(raw: &str) -> String {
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
        let mut resolved_args = args.to_vec();
        let mut i = 0;
        while i < resolved_args.len() {
            if resolved_args[i] == "--add-dir" && i + 1 < resolved_args.len() {
                resolved_args[i + 1] = resolve_add_dir(&resolved_args[i + 1]);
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
            let mut rules = AgyRules::of_user(&home)?;
            if !self.user_mcp {
                rules.allow.retain(|rule| !rule.starts_with("mcp("));
                let mut folders = vec![dir.as_path()];
                let added = resolved_args.windows(2).filter(|w| w[0] == "--add-dir");
                folders.extend(added.map(|w| Path::new(&w[1])));
                rules.deny.extend(agy_other_servers(&home, &folders)?);
            }
            rules.allow.extend(mailbox_rules(&self.hub_tools));
            let setup = configure_agy(&self.binary, &dir, AGY_AGENT_TOOLS, Some(&dir))
                .map_err(|e| RunnerError::Invalid(format!("configure agy worktree: {e}")))?;
            let base = tree.text(&["rev-parse", "HEAD"])?;

            let mut child_args = resolved_args;
            child_args.push("--settings".into());
            child_args.push(agy_settings(&rules).to_string());

            self.add_instructions(&dir)?;
            let child_err = self.agy_child(token, &dir, &child_args);
            // First our own files go, or the diff would show them as the worker's.
            let diff_err = setup
                .restore()
                .and_then(|()| worktree_diff(&tree, &base, &mut *self.stdout))
                .map_err(|e| RunnerError::Invalid(format!("collect the worker's changes: {e}")));
            keep = child_err.is_err() || diff_err.is_err();

            match (child_err, diff_err) {
                (Ok(()), Ok(())) => Ok(()),
                (Err(e), Ok(())) => Err(e),
                (Ok(()), Err(e)) => Err(RunnerError::Invalid(format!(
                    "the agy worker finished and its answer is complete, so don't run it again; \
                     its changes are only in the worktree: {e}"
                ))),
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
            on_start: self.on_start.clone(),
        };
        let model = last_value(args, &["--model"]).unwrap_or_default();
        let mut stream = Vec::new();
        let mut reader = Cursor::new(input);
        let mut out = Metered::new(&mut stream, Some(Meter::new(Cli::Agy, model)));
        let exec_res = (self.exec)(spec, &mut reader, &mut out, &mut *self.stderr);
        self.tokens = out.tokens();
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

/// What Swarmyard wrote into a worker's folder, to take it out again. Only in
/// memory: a worker could change a file that says this.
#[derive(Debug)]
pub(crate) struct AgySetup {
    dir: PathBuf,
    /// `dir` as it was opened before the worker started. By its name, a link the
    /// worker put in its place would lead us elsewhere.
    root: Dir,
    /// The project's own hooks, before ours were added.
    original_hooks: Option<Vec<u8>>,
    written: BTreeMap<String, Vec<u8>>,
    edits: Option<Checkout>,
    /// Only those that were not there before, the innermost first.
    created_dirs: Vec<String>,
}

/// A copy of our files can turn up anywhere, even above a subfolder worker.
/// Remember what was there so removing a copy never stages a deletion.
#[derive(Debug)]
struct Checkout {
    top: PathBuf,
    root: Dir,
    before: HashMap<PathBuf, Option<String>>,
    /// Files of the project that already had hooks like ours in them.
    had_hooks: HashSet<PathBuf>,
}

/// Ours are far smaller, also with the project's hooks around them.
const MAX_JSON: u64 = 256 * 1024;

impl Checkout {
    fn new(top: &Path, written: &BTreeMap<String, Vec<u8>>) -> Result<Self, RunnerError> {
        let root = Dir::open_ambient_dir(top, ambient_authority())?;
        let added = parse_hooks(Some(&written[AGY_HOOKS]))?;
        let mut before = HashMap::new();
        let mut had_hooks = HashSet::new();
        visit(&root, written, |path, source| {
            if small_json(&root, &path)?.is_some_and(|value| has_ours(&value, &added)) {
                had_hooks.insert(path.clone());
            }
            before.insert(path, source.map(str::to_owned));
            Ok(())
        })?;
        Ok(Self {
            top: top.into(),
            root,
            before,
            had_hooks,
        })
    }

    fn remove_copies(
        &self,
        written: &BTreeMap<String, Vec<u8>>,
        original_hooks: Option<&[u8]>,
    ) -> Result<(), RunnerError> {
        check_dir(&self.top, &self.root)?;
        let added = parse_hooks(Some(&written[AGY_HOOKS]))?;
        // The project may ship one of our files itself, such as the skill. A copy of
        // that one is the project's.
        let shipped: BTreeSet<&str> = self.before.values().flatten().map(|s| &**s).collect();
        visit(&self.root, written, |path, mut source| {
            let is_new = !self.before.contains_key(&path);
            let json = small_json(&self.root, &path)?;
            if !self.had_hooks.contains(&path)
                && (source == Some(AGY_HOOKS)
                    || json.as_ref().is_some_and(|value| has_ours(value, &added)))
            {
                return self.clean_hooks(&path, &written[AGY_HOOKS], original_hooks, is_new);
            }
            // A formatter may have gone over the copy.
            if let (true, None, Some(json)) = (is_new, source, json) {
                source = (written.iter())
                    .find(|(_, data)| serde_json::from_slice(data).is_ok_and(|v: Value| v == json))
                    .map(|(name, _)| name.as_str());
            }
            let Some(name) = source else { return Ok(()) };
            match self.before.get(&path) {
                // This project may itself ship the same skill.
                _ if shipped.contains(name) => {}
                None => self.root.remove_file(path)?,
                Some(_) => {
                    return Err(RunnerError::Invalid(format!(
                        "the worker replaced {} with a copy of {name}",
                        path.display()
                    )));
                }
            }
            Ok(())
        })
    }

    /// The project's hooks under another name, or another file of hooks, with ours
    /// in it.
    fn clean_hooks(
        &self,
        path: &Path,
        ours: &[u8],
        original: Option<&[u8]>,
        is_new: bool,
    ) -> Result<(), RunnerError> {
        let data = match without_ours(&self.root.read(path)?, ours, original)? {
            Hooks::Theirs => return Ok(()),
            Hooks::Nothing if is_new => return Ok(self.root.remove_file(path)?),
            // The file was there before, so it stays.
            Hooks::Nothing => b"{}\n".to_vec(),
            Hooks::Left(data) => data,
        };
        let name = path
            .to_str()
            .ok_or_else(|| RunnerError::Invalid(format!("cannot write {}", path.display())))?;
        Ok(replace_file(&self.root, name, &data)?)
    }
}

fn small_json(root: &Dir, path: &Path) -> Result<Option<Value>, RunnerError> {
    if !(path.extension()).is_some_and(|e| e.eq_ignore_ascii_case("json")) {
        return Ok(None);
    }
    let meta = root.symlink_metadata(path)?;
    if !meta.is_file() || meta.len() > MAX_JSON {
        return Ok(None);
    }
    Ok(serde_json::from_slice(&root.read(path)?).ok())
}

/// Our hooks, also after somebody changed something in them: they still start this
/// program.
fn has_ours(value: &Value, added: &Map<String, Value>) -> bool {
    [MAILBOX_HOOK, NO_AGENTS_HOOK].into_iter().any(|name| {
        let (Some(found), Some(ours)) = (value.get(name), added.get(name)) else {
            return false;
        };
        let (mut theirs, mut commands) = (Vec::new(), Vec::new());
        commands_in(found, &mut theirs);
        commands_in(ours, &mut commands);
        found == ours || theirs.iter().any(|c| commands.contains(c))
    })
}

fn commands_in<'v>(value: &'v Value, found: &mut Vec<&'v str>) {
    match value {
        Value::Object(map) => {
            for (key, value) in map {
                match value.as_str() {
                    Some(text) if key == "command" => found.push(text),
                    _ => commands_in(value, found),
                }
            }
        }
        Value::Array(list) => list.iter().for_each(|value| commands_in(value, found)),
        _ => {}
    }
}

/// What stays of a hooks file when ours are taken out.
enum Hooks {
    /// Ours are not in it.
    Theirs,
    Nothing,
    Left(Vec<u8>),
}

fn without_ours(
    current: &[u8],
    ours: &[u8],
    original: Option<&[u8]>,
) -> Result<Hooks, RunnerError> {
    let mut left = original.map(<[u8]>::to_vec);
    if current != ours {
        let mut hooks = parse_hooks(Some(current))?;
        let found = [MAILBOX_HOOK, NO_AGENTS_HOOK].map(|name| hooks.remove(name).is_some());
        if !found.contains(&true) {
            return Ok(Hooks::Theirs);
        }
        // The same hooks in another form are not a change of the worker.
        if hooks != parse_hooks(original)? {
            let mut data = pretty(AGY_HOOKS, &Value::Object(hooks))?;
            data.push(b'\n');
            left = Some(data);
        }
    }
    Ok(left.map_or(Hooks::Nothing, Hooks::Left))
}

/// Never follow links or open special files. Only read files of a matching size.
fn visit<'w>(
    root: &Dir,
    written: &'w BTreeMap<String, Vec<u8>>,
    mut found: impl FnMut(PathBuf, Option<&'w str>) -> Result<(), RunnerError>,
) -> Result<(), RunnerError> {
    let mut folders = vec![PathBuf::from(".")];
    while let Some(folder) = folders.pop() {
        for entry in root.read_dir(&folder)? {
            let entry = entry?;
            let name = entry.file_name();
            if name.eq_ignore_ascii_case(std::ffi::OsStr::new(".git")) {
                continue;
            }
            let path = folder.join(name);
            let meta = entry.metadata()?;
            if meta.is_dir() {
                folders.push(path.clone());
            }
            let source = if meta.is_file() && written.values().any(|b| b.len() as u64 == meta.len())
            {
                let bytes = root.read(&path)?;
                written
                    .iter()
                    .find(|(_, b)| **b == bytes)
                    .map(|(name, _)| name.as_str())
            } else {
                None
            };
            found(path, source)?;
        }
    }
    Ok(())
}

/// Writes the mailbox's server, hook and skill, and the hook that keeps agy from
/// using the tools that match `refused`, into the worker's folder. Nothing is
/// written when the project has something in the way.
pub(crate) fn configure_agy(
    binary: &Path,
    dir: &Path,
    refused: &str,
    edit_top: Option<&Path>,
) -> Result<AgySetup, RunnerError> {
    let root = Dir::open_ambient_dir(dir, ambient_authority())?;
    let mut created_dirs = Vec::new();
    for folder in agy_dirs() {
        if !is_there(&root, &folder, Kind::Folder)? {
            created_dirs.push(folder);
        }
    }
    if !created_dirs.iter().any(|folder| folder == AGY_PLUGIN) {
        let why = format!("the project has its own {AGY_PLUGIN}");
        return Err(io::Error::new(ErrorKind::AlreadyExists, why).into());
    }
    let original_hooks = match is_there(&root, AGY_HOOKS, Kind::File)? {
        true => Some(root.read(AGY_HOOKS)?),
        false => None,
    };
    let mut hooks = parse_hooks(original_hooks.as_deref())?;

    let binary = binary.to_string_lossy();
    for (name, hook) in [
        (
            MAILBOX_HOOK,
            agy_hook("PostToolUse", "*", &hook_command(&binary, "agy")),
        ),
        (
            NO_AGENTS_HOOK,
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

    let mut written = BTreeMap::new();
    for (name, value) in [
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
    ] {
        let data = pretty(&name, &value)?;
        written.insert(name, data);
    }
    written.insert(skill_path(), skill_content().as_bytes().to_vec());
    let edits = edit_top
        .map(|top| Checkout::new(top, &written))
        .transpose()?;

    let mut private = DirBuilder::new();
    #[cfg(unix)]
    {
        use cap_std::fs::DirBuilderExt;
        private.mode(0o700);
    }
    for folder in &created_dirs {
        root.create_dir_with(folder, &private)?;
    }
    for (name, data) in &written {
        replace_file(&root, name, data)?;
    }
    created_dirs.reverse();
    Ok(AgySetup {
        dir: dir.into(),
        root,
        original_hooks,
        written,
        edits,
        created_dirs,
    })
}

impl AgySetup {
    /// Takes out what Swarmyard wrote and nothing else. The worker must have
    /// ended. After an error, some of it may still be there.
    pub(crate) fn restore(self) -> Result<(), RunnerError> {
        check_dir(&self.dir, &self.root)?;
        for folder in agy_dirs() {
            is_there(&self.root, &folder, Kind::Folder)?;
        }
        for (name, ours) in &self.written {
            if !is_there(&self.root, name, Kind::File)? {
                continue;
            }
            if name == AGY_HOOKS {
                self.restore_hooks(&self.root.read(name)?, ours)?;
            } else {
                // The folder of the plugin was not there before. A formatter may have
                // touched the file, which is no reason to lose the work.
                self.root.remove_file(name)?;
            }
        }
        for folder in &self.created_dirs {
            match self.root.remove_dir(folder) {
                Err(e) if e.kind() == ErrorKind::DirectoryNotEmpty && folder == AGY_PLUGIN => {
                    let Some(edits) = &self.edits else { continue };
                    // This plugin did not exist before. Even a cache in it would
                    // prevent the next Antigravity worker from starting.
                    let parent = edits.top.parent().ok_or_else(|| {
                        RunnerError::Invalid("the checkout has no parent folder".into())
                    })?;
                    let scratch = TempDir::new_in(parent, "agy-")?;
                    let scratch_dir = Dir::open_ambient_dir(scratch.path(), ambient_authority())?;
                    self.root.rename(folder, &scratch_dir, "plugin")?;
                }
                Err(e)
                    if !matches!(e.kind(), ErrorKind::NotFound | ErrorKind::DirectoryNotEmpty) =>
                {
                    return Err(e.into());
                }
                _ => {}
            }
        }
        if let Some(edits) = self.edits {
            edits.remove_copies(&self.written, self.original_hooks.as_deref())?;
        }
        Ok(())
    }

    fn restore_hooks(&self, current: &[u8], ours: &[u8]) -> Result<(), RunnerError> {
        match without_ours(current, ours, self.original_hooks.as_deref())? {
            Hooks::Theirs => {}
            Hooks::Nothing => self.root.remove_file(AGY_HOOKS)?,
            Hooks::Left(data) => replace_file(&self.root, AGY_HOOKS, &data)?,
        }
        Ok(())
    }
}

/// A folder that was moved or deleted is still `root`. Another one in its
/// place may hold a copy of our files, which we would not find.
fn check_dir(dir: &Path, root: &Dir) -> Result<(), RunnerError> {
    let now = match Dir::open_ambient_dir(dir, ambient_authority()) {
        Ok(now) => now.dir_metadata()?,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    let before = root.dir_metadata()?;
    if (now.dev(), now.ino()) != (before.dev(), before.ino()) {
        return Err(RunnerError::Invalid(
            "the worker put another folder in place of its own".into(),
        ));
    }
    Ok(())
}

fn skill_path() -> String {
    format!("{AGY_PLUGIN}/{}", crate::skills::SKILL_PATH)
}

/// Every folder our files are in, the outermost first.
fn agy_dirs() -> Vec<String> {
    let skill = skill_path();
    (skill.match_indices('/'))
        .map(|(at, _)| skill[..at].to_string())
        .collect()
}

fn parse_hooks(raw: Option<&[u8]>) -> Result<Map<String, Value>, RunnerError> {
    let Some(raw) = raw else {
        return Ok(Map::new());
    };
    match serde_json::from_slice(raw) {
        Ok(Value::Object(hooks)) => Ok(hooks),
        Ok(_) => Err(RunnerError::Invalid(format!(
            "expected an object in {AGY_HOOKS}"
        ))),
        Err(e) => Err(RunnerError::Invalid(format!("parse {AGY_HOOKS}: {e}"))),
    }
}

fn pretty(name: &str, value: &Value) -> Result<Vec<u8>, RunnerError> {
    serde_json::to_vec_pretty(value)
        .map_err(|e| RunnerError::Invalid(format!("encode {name}: {e}")))
}

enum Kind {
    Folder,
    File,
}

/// Refuses a link, which leads to other files of the project, and everything
/// else that is not of the `kind`: reading a named pipe would never end.
fn is_there(root: &Dir, path: &str, kind: Kind) -> Result<bool, RunnerError> {
    let meta = match root.symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    let why = match kind {
        _ if meta.is_symlink() => "is a link",
        Kind::Folder if !meta.is_dir() => "is not a folder",
        Kind::File if !meta.is_file() => "is not a file",
        _ => return Ok(true),
    };
    Err(RunnerError::Invalid(format!("{path} {why}")))
}

/// Puts a new file in place of the old one and keeps its mode. Writing into the
/// old one could change a file elsewhere: a worker can make it a hard link.
fn replace_file(root: &Dir, path: &str, data: &[u8]) -> io::Result<()> {
    let permissions = match root.symlink_metadata(path) {
        Ok(meta) => Some(meta.permissions()),
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let new = format!("{path}.{}", Uuid::new_v4().simple());
    let mut file = root.open_with(&new, &opts)?;
    let replaced = (file.write_all(data))
        .and_then(|()| permissions.map_or(Ok(()), |p| file.set_permissions(p)))
        .and_then(|()| root.rename(&new, root, path));
    if replaced.is_err() {
        let _ = root.remove_file(&new);
    }
    replaced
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
/// Our own files must be gone by now.
fn worktree_diff(tree: &Git, base: &str, out: &mut dyn Write) -> Result<(), RunnerError> {
    // An index of its own, because the worker may have staged things.
    let all = tree.with_index(&tree.git_dir().join("swarmyard-diff-index"));
    all.run(&["read-tree", base])?;
    all.run(&["add", "-A", "--", "."])?;
    out.write_all(&all.run(&["diff", "--cached", "--binary", base, "--", "."])?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::lockdown::AGY_AGENT_TOOLS;
    use crate::runner::test_support::{ProcessGuard, SharedBuf, ok_status};
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt, symlink};
    use std::sync::Arc;

    /// Not how we would write it: other indentation, order and no line end.
    const HOOKS: &str = "{\n    \"z\": {\"Stop\": []},\n\t\"a\" : 1.0 }";

    fn project(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in files {
            put(dir.path(), name, text);
        }
        dir
    }

    fn put(dir: &Path, name: &str, text: &str) {
        let file = dir.join(name);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, text).unwrap();
    }

    fn configure(dir: &Path) -> Result<AgySetup, RunnerError> {
        configure_agy(Path::new("/opt/bin/swarmyard"), dir, AGY_AGENT_TOOLS, None)
    }

    /// Every file, folder and link in `dir`, with what is in it.
    fn all(dir: &Path) -> BTreeMap<String, String> {
        let mut found = BTreeMap::new();
        let mut todo = vec![dir.to_path_buf()];
        while let Some(folder) = todo.pop() {
            for path in fs::read_dir(folder).unwrap().map(|e| e.unwrap().path()) {
                let meta = fs::symlink_metadata(&path).unwrap();
                let what = if meta.is_symlink() {
                    format!("-> {}", fs::read_link(&path).unwrap().display())
                } else if meta.is_dir() {
                    todo.push(path.clone());
                    "folder".into()
                } else {
                    let text = String::from_utf8_lossy(&fs::read(&path).unwrap()).into_owned();
                    format!("{:o} {text}", meta.mode() & 0o777)
                };
                let name = path.strip_prefix(dir).unwrap();
                found.insert(name.to_string_lossy().into_owned(), what);
            }
        }
        found
    }

    fn hooks(dir: &Path) -> Value {
        serde_json::from_slice(&fs::read(dir.join(AGY_HOOKS)).unwrap()).unwrap()
    }

    /// Changes the hooks as a worker would, with ours still in there.
    fn edit_hooks(dir: &Path, edit: impl Fn(&mut Map<String, Value>)) {
        let mut now = hooks(dir);
        edit(now.as_object_mut().unwrap());
        fs::write(dir.join(AGY_HOOKS), now.to_string()).unwrap();
    }

    #[test]
    fn an_untouched_folder_is_as_before() {
        for files in [
            &[("README.md", "x")][..],
            &[(".agents/tracked.md", "mine")],
            &[(".agents/plugins/other/plugin.json", "{}")],
            &[(AGY_HOOKS, HOOKS)],
            &[(AGY_HOOKS, "{}\n")],
        ] {
            let dir = project(files);
            let file = dir.path().join(files[0].0);
            fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
            let before = all(dir.path());
            let setup = configure(dir.path()).unwrap();
            assert_eq!(setup.written.len(), 4);
            for name in setup.written.keys() {
                assert!(dir.path().join(name).is_file(), "{name}");
            }
            setup.restore().unwrap();
            assert_eq!(all(dir.path()), before);
        }
    }

    #[test]
    fn what_the_worker_did_in_the_agents_folder_stays() {
        // Files beside ours, also in our own folder.
        let dir = project(&[(".agents/tracked.md", "old")]);
        let setup = configure(dir.path()).unwrap();
        put(dir.path(), ".agents/tracked.md", "new");
        put(dir.path(), ".agents/plugins/swarmyard/notes.md", "notes");
        setup.restore().unwrap();
        let files: Vec<String> = all(dir.path())
            .into_iter()
            .filter(|(_, what)| what != "folder")
            .map(|(name, what)| format!("{name} {}", what.split_once(' ').unwrap().1))
            .collect();
        assert_eq!(
            files,
            [
                ".agents/plugins/swarmyard/notes.md notes",
                ".agents/tracked.md new"
            ]
        );

        // A deleted file stays deleted.
        let dir = project(&[(AGY_HOOKS, HOOKS), ("README.md", "x")]);
        let setup = configure(dir.path()).unwrap();
        fs::remove_dir_all(dir.path().join(".agents")).unwrap();
        setup.restore().unwrap();
        assert_eq!(all(dir.path()).len(), 1);
    }

    #[test]
    fn only_our_hooks_leave_a_file_the_worker_changed() {
        let dir = project(&[(AGY_HOOKS, HOOKS)]);
        let setup = configure(dir.path()).unwrap();
        edit_hooks(dir.path(), |h| {
            h.insert("new".into(), json!({"swarmyard": 1}));
        });
        setup.restore().unwrap();
        assert_eq!(
            hooks(dir.path()),
            json!({"z": {"Stop": []}, "a": 1.0, "new": {"swarmyard": 1}})
        );

        // It deleted the project's hooks: the file was there and stays.
        let dir = project(&[(AGY_HOOKS, HOOKS)]);
        let setup = configure(dir.path()).unwrap();
        edit_hooks(dir.path(), |h| {
            h.retain(|name, _| name.starts_with("swarm"))
        });
        setup.restore().unwrap();
        assert_eq!(hooks(dir.path()), json!({}));

        // It only wrote the same in another form, or changed ours.
        for (files, want) in [(&[(AGY_HOOKS, HOOKS)][..], Some(HOOKS)), (&[], None)] {
            let dir = project(files);
            let setup = configure(dir.path()).unwrap();
            edit_hooks(dir.path(), |h| {
                h.remove(NO_AGENTS_HOOK);
                h.insert(MAILBOX_HOOK.into(), json!("off"));
            });
            setup.restore().unwrap();
            let left = fs::read_to_string(dir.path().join(AGY_HOOKS)).ok();
            assert_eq!(left.as_deref(), want);
            assert_eq!(dir.path().join(".agents").exists(), want.is_some());
        }

        // Without ours in it, the whole file is the worker's.
        let dir = project(&[]);
        let setup = configure(dir.path()).unwrap();
        put(dir.path(), AGY_HOOKS, " {\"b\":1,\"a\":2}");
        setup.restore().unwrap();
        let left = fs::read_to_string(dir.path().join(AGY_HOOKS)).unwrap();
        assert_eq!(left, " {\"b\":1,\"a\":2}");
    }

    #[test]
    fn what_cannot_be_taken_out_is_an_error() {
        type Change = fn(&Path);
        let changes: [(Change, &str); 8] = [
            (|d| put(d, AGY_HOOKS, "{ \"swarmyard\": "), "parse"),
            (|d| put(d, AGY_HOOKS, "[]"), "expected an object"),
            (
                |d| {
                    fs::remove_file(d.join(AGY_HOOKS)).unwrap();
                    symlink("../README.md", d.join(AGY_HOOKS)).unwrap();
                },
                "hooks.json is a link",
            ),
            (
                |d| {
                    fs::rename(d.join(".agents"), d.join("moved")).unwrap();
                    symlink("moved", d.join(".agents")).unwrap();
                },
                ".agents is a link",
            ),
            (
                |d| {
                    let skills = d.join(AGY_PLUGIN).join("skills");
                    fs::rename(&skills, d.join("moved")).unwrap();
                    symlink(d.join("moved"), skills).unwrap();
                },
                "skills is a link",
            ),
            (
                |d| {
                    fs::remove_dir_all(d.join(".agents")).unwrap();
                    fs::write(d.join(".agents"), "").unwrap();
                },
                "is not a folder",
            ),
            (
                // Reading it would never end.
                |d| {
                    fs::remove_file(d.join(AGY_HOOKS)).unwrap();
                    let made = std::process::Command::new("/usr/bin/mkfifo")
                        .arg(d.join(AGY_HOOKS))
                        .status();
                    assert!(made.unwrap().success());
                },
                "is not a file",
            ),
            (
                |d| {
                    fs::rename(d, d.with_file_name("old")).unwrap();
                    symlink("other", d).unwrap();
                },
                "another folder in place",
            ),
        ];
        for (change, why) in changes {
            let top = project(&[("app/README.md", "x"), ("other/README.md", "y")]);
            put(top.path(), "other/.agents/hooks.json", "{\"swarmyard\":1}");
            let other = all(&top.path().join("other"));
            let dir = top.path().join("app");
            let setup = configure(&dir).unwrap();
            change(&dir);
            let err = setup.restore().unwrap_err().to_string();
            assert!(err.contains(why), "{why}: {err}");
            assert_eq!(all(&top.path().join("other")), other, "{why}");
        }
    }

    #[test]
    fn our_files_are_found_in_a_folder_that_was_moved() {
        let top = project(&[("app/README.md", "x")]);
        let setup = configure(&top.path().join("app")).unwrap();
        fs::rename(top.path().join("app"), top.path().join("web")).unwrap();
        setup.restore().unwrap();
        let left: Vec<String> = all(top.path()).into_keys().collect();
        assert_eq!(left, ["web", "web/README.md"]);
    }

    /// A worker that edits may move or copy the folder our files are in.
    #[test]
    fn a_moved_folder_keeps_what_is_the_projects_and_loses_what_is_ours() {
        let editing = |dir: &Path| {
            let binary = Path::new("/opt/bin/swarmyard");
            configure_agy(binary, dir, AGY_AGENT_TOOLS, Some(dir)).unwrap()
        };
        let moved = |dir: &Path| fs::rename(dir.join(".agents"), dir.join("agents")).unwrap();
        let read = |dir: &Path, name: &str| fs::read_to_string(dir.join(name)).ok();
        let files = |dir: &Path| -> Vec<String> {
            let found = all(dir).into_iter().filter(|(_, what)| what != "folder");
            found.map(|(name, _)| name).collect()
        };

        // Moved as it is: the project's own bytes come back under the new name.
        let dir = project(&[(AGY_HOOKS, HOOKS)]);
        let setup = editing(dir.path());
        moved(dir.path());
        setup.restore().unwrap();
        assert_eq!(files(dir.path()), ["agents/hooks.json"]);
        assert_eq!(
            read(dir.path(), "agents/hooks.json").as_deref(),
            Some(HOOKS)
        );

        // Moved to another file name, and moved and then edited or reformatted.
        for (to, extra) in [("agents/other.json", false), ("agents/hooks.json", true)] {
            let dir = project(&[(AGY_HOOKS, HOOKS)]);
            let setup = editing(dir.path());
            if extra {
                edit_hooks(dir.path(), |h| {
                    h.insert("new".into(), json!(1));
                });
            }
            moved(dir.path());
            fs::rename(dir.path().join("agents/hooks.json"), dir.path().join("x")).unwrap();
            fs::rename(dir.path().join("x"), dir.path().join(to)).unwrap();
            setup.restore().unwrap();
            assert_eq!(files(dir.path()), [to]);
            let left = read(dir.path(), to).unwrap();
            assert!(!left.contains("swarmyard"), "{left}");
            assert_eq!(left.contains("\"new\""), extra);
        }

        // Without hooks of the project nothing is left, also of a copy.
        let dir = project(&[("README.md", "x")]);
        let setup = editing(dir.path());
        moved(dir.path());
        put(dir.path(), "web/hooks.json", "[\"mine\"]");
        setup.restore().unwrap();
        assert_eq!(files(dir.path()), ["README.md", "web/hooks.json"]);

        // The project ships the same skill, and the worker moves it.
        let dir = project(&[("skills/SKILL.md", skill_content())]);
        let setup = editing(dir.path());
        fs::rename(dir.path().join("skills"), dir.path().join("kit")).unwrap();
        setup.restore().unwrap();
        assert_eq!(files(dir.path()), ["kit/SKILL.md"]);

        // Copied to other names and then changed: what starts this program goes, and
        // a file that was there before stays.
        let dir = project(&[
            (AGY_HOOKS, HOOKS),
            ("_agents/hooks.json", "{\"b\":1}"),
            ("c.json", "{}"),
        ]);
        let setup = editing(dir.path());
        edit_hooks(dir.path(), |h| h[MAILBOX_HOOK]["extra"] = json!(1));
        let merged = fs::read_to_string(dir.path().join(AGY_HOOKS)).unwrap();
        for name in ["_agents/hooks.json", "agents/Other.JSON", "c.json"] {
            put(dir.path(), name, &merged);
        }
        let plugin = read(dir.path(), &format!("{AGY_PLUGIN}/mcp_config.json")).unwrap();
        put(dir.path(), "copy/mcp.json", &format!("{plugin}\n\n"));
        setup.restore().unwrap();
        for name in ["_agents/hooks.json", "agents/Other.JSON", "c.json"] {
            assert_eq!(read(dir.path(), name).as_deref(), Some(HOOKS), "{name}");
        }
        assert!(!dir.path().join("copy/mcp.json").exists());

        // Without hooks of the project, a file that was there is only emptied.
        let dir = project(&[("c.json", "{\"b\":1}")]);
        let setup = editing(dir.path());
        fs::copy(dir.path().join(AGY_HOOKS), dir.path().join("c.json")).unwrap();
        setup.restore().unwrap();
        assert_eq!(read(dir.path(), "c.json").as_deref(), Some("{}\n"));

        // A file that comes to match one the project ships is the worker's work.
        let dir = project(&[("skills/SKILL.md", skill_content()), ("old.md", "old")]);
        let setup = editing(dir.path());
        put(dir.path(), "old.md", skill_content());
        setup.restore().unwrap();
        assert_eq!(read(dir.path(), "old.md").as_deref(), Some(skill_content()));

        // A formatter went over our files.
        let dir = project(&[("README.md", "x")]);
        let setup = editing(dir.path());
        put(dir.path(), &format!("{AGY_PLUGIN}/plugin.json"), "{}\n");
        setup.restore().unwrap();
        assert_eq!(files(dir.path()), ["README.md"]);
    }

    #[test]
    fn a_hard_link_does_not_lead_out_of_the_folder() {
        let outside = project(&[("hooks.json", "{\"swarmyard\":1,\"mine\":2}")]);
        let dir = project(&[(AGY_HOOKS, HOOKS)]);
        let setup = configure(dir.path()).unwrap();
        fs::remove_file(dir.path().join(AGY_HOOKS)).unwrap();
        let target = outside.path().join("hooks.json");
        fs::hard_link(&target, dir.path().join(AGY_HOOKS)).unwrap();
        setup.restore().unwrap();
        assert_eq!(hooks(dir.path()), json!({"mine": 2}));
        assert_eq!(
            fs::read_to_string(target).unwrap(),
            "{\"swarmyard\":1,\"mine\":2}"
        );
    }

    #[test]
    fn a_project_with_something_in_the_way_is_refused_unchanged() {
        type Prepare = fn(&Path);
        fn linked(dir: &Path, to: &str, at: &str) {
            let at = dir.join(at);
            fs::create_dir_all(at.parent().unwrap()).unwrap();
            symlink(to, at).unwrap();
        }
        let cases: [(Prepare, &str); 8] = [
            (|d| linked(d, "docs", ".agents"), ".agents is a link"),
            (|d| linked(d, "gone", ".agents"), ".agents is a link"),
            (|d| linked(d, "../README.md", AGY_HOOKS), "is a link"),
            (|d| linked(d, "../docs", ".agents/plugins"), "is a link"),
            (|d| linked(d, "../../docs", AGY_PLUGIN), "is a link"),
            (
                |d| put(d, ".agents/plugins/swarmyard/plugin.json", "{}"),
                "has its own",
            ),
            (|d| put(d, AGY_HOOKS, "// no"), "parse"),
            (
                |d| put(d, AGY_HOOKS, "{\"swarmyard-no-agents\":1}"),
                "already exists",
            ),
        ];
        for (prepare, why) in cases {
            let dir = project(&[("README.md", "{}"), ("docs/a.md", "x")]);
            prepare(dir.path());
            let before = all(dir.path());
            let err = configure(dir.path()).unwrap_err();
            assert!(err.to_string().contains(why), "{why}: {err}");
            assert_eq!(all(dir.path()), before, "{why}");
        }
    }

    /// `swarmyard exec` in a project with hooks of its own: what it prints is
    /// the worker's change and nothing of ours.
    #[test]
    fn exec_prints_no_change_of_ours() {
        let mut guard = ProcessGuard::acquire();
        guard.clear_git_env();
        guard.set_env("GIT_CONFIG_NOSYSTEM", "1");
        guard.set_env("GIT_CONFIG_GLOBAL", "/dev/null");
        let repo = project(&[(AGY_HOOKS, HOOKS), ("README.md", "old\n")]);
        let state = tempfile::tempdir().unwrap();
        guard.set_env("HOME", state.path().join("home"));
        guard.chdir(repo.path());
        for args in [
            &["init", "-q", "--template="][..],
            &["add", "-A"],
            &[
                "-c",
                "user.name=x",
                "-c",
                "user.email=x@localhost",
                "commit",
                "-qm",
                "x",
            ],
        ] {
            let git = std::process::Command::new("git").args(args).status();
            assert!(git.unwrap().success(), "{args:?}");
        }
        type Work = fn(&Path);
        let works: [(Work, &[&str], bool); 4] = [
            (|_| {}, &[], true),
            (|d| put(d, "README.md", "new\n"), &["+new"], true),
            (
                |d| {
                    edit_hooks(d, |h| {
                        h.insert("theirs".into(), json!(1));
                    });
                },
                &["\"theirs\": 1"],
                true,
            ),
            (|d| put(d, AGY_HOOKS, "broken"), &[], false),
        ];
        for (work, printed, works) in works {
            let (out, diag) = (SharedBuf::new(), SharedBuf::new());
            let mut runner = Runner {
                supervised: false,
                user_mcp: false,
                binary: "/opt/bin/swarmyard".into(),
                db_path: state.path().join("swarmyard.db"),
                config_path: state.path().join("routing.yaml"),
                hub_tools: vec!["join".into()],
                stdin: Box::new(Cursor::new(b"input".to_vec())),
                stdout: Box::new(out.clone()),
                stderr: Box::new(diag.clone()),
                exec: Arc::new(move |spec, _, stdout, _| {
                    work(spec.dir.as_deref().unwrap());
                    let done = r#"{"event":"result","result":{"status":"SUCCESS","response":"x"}}"#;
                    writeln!(stdout, "{done}")?;
                    Ok(ok_status())
                }),
                on_start: Default::default(),
                tokens: Default::default(),
            };
            let agent = Agent {
                id: 1,
                run_id: 1,
                step: "1".into(),
                role: "worker".into(),
                participant: crate::hub::Participant {
                    cli_model_id: "gemini-x".into(),
                    model: "x".into(),
                    origin: "google".into(),
                },
                workspace: String::new(),
                workspace_identity: String::new(),
            };
            let result = runner.agy("token", &agent, &[]);
            let out = out.to_string_lossy();
            let (_, patch) = out.split_once('\n').unwrap();
            for want in printed {
                assert!(patch.contains(want), "{patch}");
            }
            assert_eq!(patch.is_empty(), printed.is_empty(), "{patch}");
            assert!(!patch.contains("\n+  \"swarmyard"), "{patch}");
            assert!(!patch.contains(AGY_PLUGIN), "{patch}");
            assert_eq!(diag.to_string_lossy().contains("kept at"), !works);
            match result {
                Ok(()) => assert!(works),
                Err(e) => assert!(
                    !works && e.to_string().contains("only in the worktree"),
                    "{e}"
                ),
            }
        }
    }
}

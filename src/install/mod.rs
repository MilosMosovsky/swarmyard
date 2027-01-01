//! Installs Swarmyard skills, dispatch instructions, PreToolUse/PostToolUse hooks, and Codex trust.

pub mod agy;
pub mod codex;
pub mod diff;
mod dispatch;
pub use dispatch::{
    DispatchDecision, DispatchProposal, PreparedSync, apply_sync, prepare_sync, prepare_sync_if,
};
pub(crate) use dispatch::{sync_review, unsafe_char};
pub mod hooks;
pub mod json;
pub(crate) mod manifest;
pub mod originals;
pub(crate) mod remove;
pub mod sync;

pub use originals::{OriginalFile, OriginalState, originals_status};
pub use sync::{CliSync, SyncEnv, SyncState, check};

use crate::guard;
use crate::install::json::parse_object;
use crate::install::manifest::{Area, Manifest, SwitchValue};
use crate::runner::{self, Runner};
use crate::skills;
use crate::trigger::Host;
use cap_std::ambient_authority;
use cap_std::fs::{Dir, DirBuilder, OpenOptions, OpenOptionsExt, Permissions};
use jiff::Timestamp;
use jiff::tz::TimeZone;
use rand::RngExt;
use std::io::{ErrorKind, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use thiserror::Error;

#[cfg(unix)]
use cap_std::fs::{DirBuilderExt, PermissionsExt};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt as StdDirBuilderExt, PermissionsExt as StdPermissionsExt};

#[derive(Debug, Error)]
pub enum InstallError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Runner(#[from] crate::runner::RunnerError),
    #[error("{0}")]
    Message(String),
}

pub(crate) const CLAUDE_SETTINGS: &str = ".claude/settings.json";
pub(crate) const CLAUDE_INSTRUCTIONS: &str = ".claude/CLAUDE.md";
pub(crate) const DISPATCH: &str = ".agents/INSTRUCTIONS.md";
pub(crate) const HOME_AGENTS: &str = "AGENTS.md";
const DISPATCH_LINK_TARGET: &str = "../.agents/INSTRUCTIONS.md";
pub(crate) const DISPATCH_IMPORT_LINE: &str = "@~/.agents/INSTRUCTIONS.md";
pub(crate) const AGY_SERVER: &str = ".gemini/config/mcp_config.json";
pub(crate) const AGY_HOOKS: &str = ".gemini/config/hooks.json";
pub(crate) const AGY_SETTINGS: &str = ".gemini/antigravity-cli/settings.json";
pub(crate) const AGY_INSTRUCTIONS: &str = ".gemini/GEMINI.md";
pub(crate) const CODEX_CONFIG: &str = ".codex/config.toml";
pub(crate) const CODEX_INSTRUCTIONS: &str = ".codex/AGENTS.md";
pub(crate) const CODEX_OVERRIDE: &str = ".codex/AGENTS.override.md";
pub(crate) const CLAUDE_JSON: &str = ".claude.json";
pub(crate) const AGY_PROMPT_KEY: &str = "swarmyard-prompt";
pub(crate) const USER_CONFIG: &str = ".config/swarmyard/config.yaml";

const DISPATCH_HEADING: &str = "## Swarmyard run dispatch";
pub(crate) const DISPATCH_START: &str = "<!-- swarmyard dispatch -->";
pub(crate) const DISPATCH_END: &str = "<!-- /swarmyard dispatch -->";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedLink {
    pub link: PathBuf,
    pub target: PathBuf,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct InstallReport {
    pub links: Vec<CreatedLink>,
    pub notices: Vec<String>,
    /// What changed, in plain words (used by `swarmyard sync`).
    pub changes: Vec<String>,
}

impl std::fmt::Display for CreatedLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "link {} -> {}",
            self.link.display(),
            self.target.display()
        )
    }
}

impl InstallReport {
    pub fn write_notices(&self, out: &mut dyn Write) -> std::io::Result<()> {
        for notice in &self.notices {
            writeln!(out, "notice: {notice}")?;
        }
        Ok(())
    }

    pub fn write_to(&self, out: &mut dyn Write) -> std::io::Result<()> {
        for link in &self.links {
            writeln!(out, "{link}")?;
        }
        self.write_notices(out)
    }
}

/// On-disk state of an instruction path, used by originals capture and reset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum EntryState {
    Missing,
    File { data: Vec<u8>, mode: u32 },
    Symlink { target: String },
}

pub(crate) enum ChangeKind {
    File {
        before: Option<Vec<u8>>,
        after: Vec<u8>,
        mode: u32,
    },
    Symlink {
        target: String,
        display_target: String,
    },
    /// Uninstall: remove a file. `before` stays so that a failure can put it back.
    Delete { before: Vec<u8>, mode: u32 },
    /// Uninstall: remove a link Swarmyard created.
    Unlink { target: String },
    /// Reset: replace whatever is at `path` (file, link, or missing) with an original,
    /// keeping `before` for rollback and a plain-words summary (never file contents).
    Replace {
        before: EntryState,
        after: EntryState,
        summary: String,
    },
}

pub(crate) struct Change {
    pub(crate) root: Option<Arc<Dir>>,
    pub(crate) base: PathBuf,
    pub(crate) path: String,
    pub(crate) kind: ChangeKind,
}

#[derive(Clone, Copy)]
enum InstructionsStyle {
    Import,
    Manual,
}

pub(crate) struct InstructionsTarget {
    host: Host,
    cli_name: &'static str,
    dir: &'static str,
    path: &'static str,
    always: bool,
    style: InstructionsStyle,
}

pub(crate) const INSTRUCTIONS_TARGETS: &[InstructionsTarget] = &[
    InstructionsTarget {
        host: Host::Claude,
        cli_name: "Claude Code",
        dir: ".claude",
        path: CLAUDE_INSTRUCTIONS,
        always: true,
        style: InstructionsStyle::Import,
    },
    InstructionsTarget {
        host: Host::Agy,
        cli_name: "Gemini",
        dir: ".gemini",
        path: AGY_INSTRUCTIONS,
        always: false,
        style: InstructionsStyle::Import,
    },
    InstructionsTarget {
        host: Host::Codex,
        cli_name: "Codex",
        dir: ".codex",
        path: CODEX_INSTRUCTIONS,
        always: false,
        style: InstructionsStyle::Manual,
    },
];

pub(crate) type CodexTrustFn<'a> = &'a dyn Fn(&Path, &Path) -> Result<Vec<u8>, InstallError>;

/// What running `claude mcp add` came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum McpAdd {
    Added,
    NoClaude,
}

pub(crate) struct InstallAdapters<'a> {
    pub(crate) shell_command: &'a dyn Fn(&str, &str) -> String,
    pub(crate) hook_command: &'a dyn Fn(&str, &str) -> String,
    pub(crate) codex_hook_hash: &'a dyn Fn(&str, &str) -> Result<String, InstallError>,
    pub(crate) trust_path: &'a dyn Fn(&Path, &Path) -> PathBuf,
    pub(crate) codex_trust: CodexTrustFn<'a>,
    /// Runs `claude mcp add` with the given HOME and binary.
    pub(crate) claude_mcp_add: &'a dyn Fn(&Path, &Path) -> Result<McpAdd, InstallError>,
    /// The folders of PATH. Only CLIs found there are set up; `None` sets up all.
    pub(crate) path_dirs: Option<&'a [PathBuf]>,
}

/// Who owns the word "ultracode" in Claude Code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UltracodeChoice {
    /// Hand it to Swarmyard unless the user already chose either way.
    #[default]
    Auto,
    Swarmyard,
    Claude,
    /// Not for the command line: an earlier sync was told to keep Claude's own.
    Leave,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SyncOptions {
    pub ultracode: UltracodeChoice,
    /// Touch only this CLI (and the shared instructions it reads).
    pub only: Option<Host>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UninstallOptions {
    /// After normal removal, put global instruction files back to their saved originals.
    pub reset_instructions: bool,
}

impl InstallAdapters<'_> {
    /// Whether this run sets up `host`: it was not left out, and its CLI is here.
    fn sets_up(&self, opts: SyncOptions, host: Host) -> bool {
        opts.only.is_none_or(|only| only == host)
            && self
                .path_dirs
                .is_none_or(|dirs| sync::has_command(dirs, host))
    }
}

/// Which CLI a path below the home folder belongs to; `None` is shared.
pub(crate) fn owner(path: &str) -> Option<Host> {
    if path.starts_with(".claude/") || path == ".claude.json" {
        Some(Host::Claude)
    } else if path.starts_with(".codex/") {
        Some(Host::Codex)
    } else if path.starts_with(".gemini/") {
        Some(Host::Agy)
    } else {
        None
    }
}

/// Something the user has to do, which sync cannot do for them.
#[derive(Debug, Clone)]
pub(crate) struct Notice {
    pub(crate) host: Option<Host>,
    pub(crate) text: String,
}

/// A file that could not be read or merged. `install` stops at the first one;
/// `check` records it and judges that CLI "needs you".
#[derive(Debug, Clone)]
pub(crate) struct Problem {
    pub(crate) host: Option<Host>,
    pub(crate) text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum McpState {
    Present,
    Missing,
    Foreign(String),
}

#[derive(Default)]
pub(crate) struct Planned {
    pub(crate) changes: Vec<Change>,
    dispatch: dispatch::Inputs,
    /// What each changed path does, in plain words.
    pub(crate) says: Vec<(String, Vec<String>)>,
    pub(crate) notices: Vec<Notice>,
    pub(crate) problems: Vec<Problem>,
    pub(crate) switch: Option<(SwitchValue, SwitchValue)>,
    pub(crate) claude_mcp: Option<McpState>,
}

impl Planned {
    fn fail(&mut self, lenient: bool, path: &str, text: String) -> Result<(), InstallError> {
        if !lenient {
            return Err(InstallError::Message(text));
        }
        self.problems.push(Problem {
            host: owner(path),
            text,
        });
        Ok(())
    }
}

/// Installs or previews (`diff = Some(...)`) Swarmyard integration under `home`.
pub fn install(
    home: &Path,
    binary: &Path,
    db: &Path,
    now: Timestamp,
    diff: Option<&mut dyn Write>,
) -> Result<InstallReport, InstallError> {
    sync(home, binary, db, now, diff, SyncOptions::default())
}

/// The real adapters: pure command builders, Codex's own hash, and the `claude` CLI.
pub(crate) fn with_real_adapters<T>(
    path_dirs: &[PathBuf],
    state_dir: &Path,
    save_cache: bool,
    run: impl FnOnce(&InstallAdapters<'_>) -> T,
) -> T {
    let shell_command = |b: &str, a: &str| runner::shell_command(b, a);
    let hook_command = |b: &str, c: &str| runner::hook_command(b, c);
    let cache = sync::HashCache::load(state_dir, sync::codex_stamp(path_dirs));
    let codex_hook_hash = |ov: &str, key: &str| -> Result<String, InstallError> {
        if let Some(hit) = cache.lookup(ov, key) {
            return Ok(hit);
        }
        let hash = runner::codex_hook_hash(ov, key)?;
        cache.store(ov, key, &hash);
        Ok(hash)
    };
    let trust_path =
        |bin: &Path, db_path: &Path| -> PathBuf { real_runner(bin, db_path).trust_path() };
    let codex_trust = |bin: &Path, _db_path: &Path| -> Result<Vec<u8>, InstallError> {
        sync::trust_record(bin, &codex_hook_hash)
    };
    let claude_mcp_add = |home: &Path, binary: &Path| sync::claude_mcp_add(path_dirs, home, binary);
    let adapters = InstallAdapters {
        shell_command: &shell_command,
        hook_command: &hook_command,
        codex_hook_hash: &codex_hook_hash,
        trust_path: &trust_path,
        codex_trust: &codex_trust,
        claude_mcp_add: &claude_mcp_add,
        path_dirs: Some(path_dirs),
    };
    let out = run(&adapters);
    // The cache only remembers answers Codex gave; a failed save costs one recompute.
    if save_cache {
        let _ = cache.save();
    }
    out
}

fn real_runner(bin: &Path, db_path: &Path) -> Runner {
    Runner {
        supervised: false,
        user_mcp: false,
        binary: bin.to_path_buf(),
        db_path: db_path.to_path_buf(),
        config_path: PathBuf::new(),
        hub_tools: Vec::new(),
        stdin: Box::new(std::io::empty()),
        stdout: Box::new(std::io::sink()),
        stderr: Box::new(std::io::sink()),
        exec: Runner::default_exec(),
        on_start: Default::default(),
        tokens: Default::default(),
    }
}

/// Installs or syncs with the real commands.
pub fn sync(
    home: &Path,
    binary: &Path,
    db: &Path,
    now: Timestamp,
    diff: Option<&mut dyn Write>,
    opts: SyncOptions,
) -> Result<InstallReport, InstallError> {
    dispatch::sync_review(home, binary, db, now, diff, opts, |_| {
        DispatchDecision::Defer
    })
}

/// Takes Swarmyard out with the real commands.
pub fn uninstall(
    home: &Path,
    db: &Path,
    now: Timestamp,
    diff: Option<&mut dyn Write>,
    opts: UninstallOptions,
) -> Result<InstallReport, InstallError> {
    let path_dirs = crate::installed::path_dirs();
    let remove = |h: &Path| sync::claude_mcp_remove(&path_dirs, h);
    remove::uninstall_with(
        home,
        db,
        now,
        diff,
        &remove::RemoveAdapters {
            claude_mcp_remove: &remove,
        },
        opts,
    )
}

/// Returns the `swarmyard` CLI binary recorded by the last sync, when it still names `swarmyard`.
pub fn recorded_binary(state_dir: &Path) -> Option<PathBuf> {
    let manifest = read_manifest(state_dir)?;
    if manifest.binary.is_empty() || !agy::runs_swarmyard(&manifest.binary) {
        return None;
    }
    Some(PathBuf::from(manifest.binary))
}

/// Reads who currently owns `"ultracode"` in Claude Code (`"swarmyard"` or `"claude"`),
/// or `None` when `~/.claude/settings.json` exists and cannot be read.
pub fn current_ultracode(home: &Path) -> Option<&'static str> {
    let path = home.join(CLAUDE_SETTINGS);
    match std::fs::read(&path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Some("claude"),
        Err(_) => None,
        Ok(raw) => {
            let settings = parse_object(&raw).ok()?;
            match hooks::read_switch(&settings).ok()? {
                SwitchValue::Off => Some("swarmyard"),
                SwitchValue::On | SwitchValue::Absent => Some("claude"),
            }
        }
    }
}

/// Keeps the global instruction files as they are now, unless that was done before:
/// what is kept is what was there before Swarmyard changed anything.
pub(crate) fn keep_originals(home: &Path, db: &Path, now: Timestamp) -> Result<(), InstallError> {
    let home = abs_path(home)?;
    let root = install_root(&home, false)?
        .ok_or_else(|| InstallError::Message("missing home directory handle".to_string()))?;
    let db = abs_path(db)?;
    let state_dir = db
        .parent()
        .ok_or_else(|| InstallError::Message("database path has no parent".to_string()))?;
    originals::capture_if_missing(&home, &root, state_dir, now)
}

/// Sets who owns `"ultracode"` in Claude Code (`Swarmyard` or `Claude`) without running a full sync.
pub fn set_ultracode(
    home: &Path,
    db: &Path,
    now: Timestamp,
    choice: UltracodeChoice,
) -> Result<(), InstallError> {
    if !matches!(choice, UltracodeChoice::Swarmyard | UltracodeChoice::Claude) {
        return Err(InstallError::Message(
            "choice must be swarmyard or claude".to_string(),
        ));
    }
    let home = abs_path(home)?;
    let root = install_root(&home, false)?;
    let home_root = root
        .as_deref()
        .ok_or_else(|| InstallError::Message("missing home directory handle".to_string()))?;
    let state_dir = abs_path(db)?
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| InstallError::Message("database path has no parent".to_string()))?;
    let prior = read_manifest(&state_dir);
    let restore_to = prior
        .as_ref()
        .and_then(|m| m.ultracode.as_ref())
        .map_or(SwitchValue::Absent, |r| r.previous);

    let mut settings_change = Change {
        root: root.clone(),
        base: home.clone(),
        path: CLAUDE_SETTINGS.to_string(),
        kind: ChangeKind::File {
            before: None,
            after: Vec::new(),
            mode: 0o600,
        },
    };
    settings_change.read()?;
    let before_opt = match &settings_change.kind {
        ChangeKind::File { before, .. } => before.clone(),
        _ => None,
    };
    let mut settings = parse_object(before_opt.as_deref().unwrap_or_default())?;
    let current = hooks::read_switch(&settings)?;
    let target = match choice {
        UltracodeChoice::Swarmyard => SwitchValue::Off,
        UltracodeChoice::Claude if current == SwitchValue::Off => match restore_to {
            SwitchValue::Off => SwitchValue::On,
            other => other,
        },
        _ => current,
    };

    let keeps_claude = choice == UltracodeChoice::Claude;
    let choice_changed = keeps_claude != prior.as_ref().is_some_and(|m| m.claude_keeps_ultracode);
    if target == current && !choice_changed {
        return Ok(());
    }

    originals::capture_if_missing(&home, home_root, &state_dir, now)?;

    let mut manifest = prior.unwrap_or_else(|| Manifest {
        version: 1,
        ..Manifest::default()
    });
    let mut changes = Vec::new();
    if target != current {
        hooks::write_switch(&mut settings, target)?;
        let after_bytes = settings.render()?;
        let backup = if let Some(ref before) = before_opt {
            let stamp = format_utc_stamp(now);
            let name = format!("{CLAUDE_SETTINGS}.{stamp}.{}.bak", random_token());
            write_new(home_root, &name, before, 0o600)
                .map_err(|e| InstallError::Message(format!("back up {CLAUDE_SETTINGS}: {e}")))?;
            Some(backup_name(CLAUDE_SETTINGS, &name))
        } else {
            None
        };
        if let ChangeKind::File { after, .. } = &mut settings_change.kind {
            *after = after_bytes.clone();
        }
        manifest.record_file(
            Area::Home,
            CLAUDE_SETTINGS,
            before_opt.as_deref(),
            backup,
            &after_bytes,
        );
        for dir in missing_dirs(&settings_change) {
            let dir = dir.to_string_lossy().into_owned();
            if !manifest.dirs.contains(&dir) {
                manifest.dirs.push(dir);
            }
        }
        if choice == UltracodeChoice::Claude {
            manifest.ultracode = None;
        } else {
            manifest.record_switch(current, target);
        }
        changes.push(settings_change);
    }
    manifest.claude_keeps_ultracode = keeps_claude;

    let manifest_full = state_dir.join(manifest::MANIFEST_FILE);
    let mut manifest_change = state_change(&home, &root, &manifest_full, false)?;
    manifest_change.read()?;
    for dir in missing_dirs(&manifest_change) {
        let dir = dir.to_string_lossy().into_owned();
        if !manifest.dirs.contains(&dir) {
            manifest.dirs.push(dir);
        }
    }
    if let ChangeKind::File { after, .. } = &mut manifest_change.kind {
        *after = manifest.render();
    }
    changes.push(manifest_change);
    publish_all(&changes)
}

#[cfg(test)]
pub(crate) fn install_with(
    home: &Path,
    binary: &Path,
    db: &Path,
    now: Timestamp,
    diff: Option<&mut dyn Write>,
    adapters: &InstallAdapters<'_>,
) -> Result<InstallReport, InstallError> {
    apply_with(
        home,
        binary,
        db,
        now,
        diff,
        adapters,
        SyncOptions::default(),
    )
}

/// Turns the folder that holds Swarmyard's own state files into changes.
pub(crate) fn state_change(
    home: &Path,
    home_root: &Option<Arc<Dir>>,
    full: &Path,
    dry: bool,
) -> Result<Change, InstallError> {
    let kind = ChangeKind::File {
        before: None,
        after: Vec::new(),
        mode: 0o600,
    };
    match full.strip_prefix(home) {
        Ok(rel) if !rel.as_os_str().is_empty() => Ok(Change {
            root: home_root.clone(),
            base: home.to_path_buf(),
            path: rel.to_string_lossy().into_owned(),
            kind,
        }),
        _ => {
            let base = full
                .parent()
                .ok_or_else(|| InstallError::Message("state path has no parent".to_string()))?
                .to_path_buf();
            let file_name = full
                .file_name()
                .ok_or_else(|| InstallError::Message("state path has no file name".to_string()))?
                .to_string_lossy()
                .into_owned();
            let root = install_root(&base, dry)?;
            Ok(Change {
                root,
                base,
                path: file_name,
                kind,
            })
        }
    }
}

pub(crate) fn read_manifest(state_dir: &Path) -> Option<Manifest> {
    Manifest::parse(&std::fs::read(state_dir.join(manifest::MANIFEST_FILE)).ok()?)
}

fn area_of(c: &Change, home: &Path) -> Area {
    if c.base == home {
        Area::Home
    } else {
        Area::State
    }
}

/// Folders on the way to `c.path` that do not exist yet.
fn missing_dirs(c: &Change) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Some(root) = &c.root else {
        return out;
    };
    let mut prefix = PathBuf::new();
    if let Some(parent) = Path::new(&c.path).parent() {
        for comp in parent.components() {
            if let Component::Normal(seg) = comp {
                prefix.push(seg);
                if root.symlink_metadata(&prefix).is_err() {
                    out.push(c.base.join(&prefix));
                }
            }
        }
    }
    out
}

#[cfg(test)]
pub(crate) fn apply_with(
    home: &Path,
    binary: &Path,
    db: &Path,
    now: Timestamp,
    diff: Option<&mut dyn Write>,
    adapters: &InstallAdapters<'_>,
    opts: SyncOptions,
) -> Result<InstallReport, InstallError> {
    apply_reviewed(
        &SyncEnv {
            home: home.into(),
            binary: binary.into(),
            db: db.into(),
            opts,
            path_dirs: vec![],
        },
        now,
        diff,
        adapters,
        None,
    )
}

fn apply_reviewed(
    env: &SyncEnv,
    now: Timestamp,
    diff: Option<&mut dyn Write>,
    adapters: &InstallAdapters<'_>,
    review: Option<(dispatch::Review, DispatchDecision)>,
) -> Result<InstallReport, InstallError> {
    let SyncEnv {
        home,
        binary,
        db,
        opts,
        ..
    } = env;
    let opts = *opts;
    let home = abs_path(home)?;
    let dry = diff.is_some();
    let root = install_root(&home, dry)?;
    let binary_str = binary.to_string_lossy();
    let state_dir = abs_path(db)?
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| InstallError::Message("database path has no parent".to_string()))?;
    let prior = read_manifest(&state_dir);

    let mut planned = plan(
        root.as_deref(),
        &home,
        &binary_str,
        adapters,
        opts,
        prior.as_ref(),
        false,
    )?;
    let records = dispatch::resolve(&mut planned, review)?;
    let mut changes = std::mem::take(&mut planned.changes);
    for c in &mut changes {
        c.root = root.clone();
        c.base = home.clone();
    }

    if adapters.sets_up(opts, Host::Codex) {
        let trust_full = abs_path(&(adapters.trust_path)(binary, db))?;
        let mut trust = state_change(&home, &root, &trust_full, dry)?;
        trust.read()?;
        let trust_after = (adapters.codex_trust)(binary, db)?;
        let trust_changed = match &mut trust.kind {
            ChangeKind::File { before, after, .. } => {
                *after = trust_after;
                before.as_deref() != Some(after.as_slice())
            }
            _ => false,
        };
        if trust_changed {
            changes.push(trust);
        }
    }

    let mut notices: Vec<String> = planned.notices.iter().map(|n| n.text.clone()).collect();
    let mcp_missing = planned.claude_mcp == Some(McpState::Missing);
    if let Some(McpState::Foreign(text)) = &planned.claude_mcp {
        notices.push(text.clone());
    }
    let links = changes
        .iter()
        .filter_map(|c| match &c.kind {
            ChangeKind::Symlink { display_target, .. } => Some(CreatedLink {
                link: c.base.join(&c.path),
                target: c.base.join(display_target),
            }),
            _ => None,
        })
        .collect();
    let mut said: Vec<String> = Vec::new();
    for (_, lines) in &planned.says {
        said.extend(lines.iter().cloned());
    }
    if mcp_missing {
        said.push("Add Swarmyard's tools to Claude Code".to_string());
    }
    let mut report = InstallReport {
        links,
        notices,
        changes: said,
    };

    if let Some(out) = diff {
        for c in &changes {
            c.write_diff(&c.base, out)
                .map_err(|e| InstallError::Message(format!("show diff for {}: {e}", c.path)))?;
        }
        if mcp_missing {
            writeln!(
                out,
                "run: claude mcp add --scope user swarmyard -- {binary_str} serve"
            )
            .map_err(|e| InstallError::Message(format!("show command: {e}")))?;
        }
        report
            .write_notices(out)
            .map_err(|e| InstallError::Message(format!("show notice: {e}")))?;
        return Ok(report);
    }

    let keeps_claude = match opts.ultracode {
        UltracodeChoice::Claude => true,
        UltracodeChoice::Swarmyard => false,
        _ => prior.as_ref().is_some_and(|m| m.claude_keeps_ultracode),
    };
    let choice_changed = keeps_claude != prior.as_ref().is_some_and(|m| m.claude_keeps_ultracode);

    // Save untouched copies of every global instruction file before changing anything
    // for the first time. If the copy fails, nothing is backed up or installed.
    if !changes.is_empty() || mcp_missing || choice_changed {
        let home_root = root
            .as_deref()
            .ok_or_else(|| InstallError::Message("missing home directory handle".to_string()))?;
        originals::capture_if_missing(&home, home_root, &state_dir, now)?;
    }

    // Keep the originals before publishing any replacements.
    let stamp = format_utc_stamp(now);
    let mut backups: Vec<Option<String>> = Vec::with_capacity(changes.len());
    for c in &changes {
        let ChangeKind::File {
            before: Some(ref before),
            mode,
            ..
        } = c.kind
        else {
            backups.push(None);
            continue;
        };
        let Some(ref root_dir) = c.root else {
            return Err(InstallError::Message(format!(
                "missing root handle for {}",
                c.path
            )));
        };
        let backup = format!("{}.{}.{}.bak", c.path, stamp, random_token());
        write_new(root_dir, &backup, before, mode)
            .map_err(|e| InstallError::Message(format!("back up {}: {e}", c.path)))?;
        backups.push(Some(backup));
    }

    let mut manifest = prior.clone().unwrap_or_else(|| Manifest {
        version: 1,
        ..Manifest::default()
    });
    manifest.dispatch.extend(records);
    let dispatch_changed = prior.as_ref().map(|m| &m.dispatch) != Some(&manifest.dispatch);
    manifest.binary = binary_str.to_string();
    for (c, backup) in changes.iter().zip(&backups) {
        match &c.kind {
            ChangeKind::File { before, after, .. } => manifest.record_file(
                area_of(c, &home),
                &c.path,
                before.as_deref(),
                backup.as_ref().map(|b| backup_name(&c.path, b)),
                after,
            ),
            ChangeKind::Symlink { target, .. } => manifest.record_link(&c.path, target),
            _ => {}
        }
        for dir in missing_dirs(c) {
            let dir = dir.to_string_lossy().into_owned();
            if !manifest.dirs.contains(&dir) {
                manifest.dirs.push(dir);
            }
        }
    }
    if let Some((previous, set)) = planned.switch {
        if opts.ultracode == UltracodeChoice::Claude {
            manifest.ultracode = None;
        } else {
            manifest.record_switch(previous, set);
        }
    }
    manifest.claude_keeps_ultracode = keeps_claude;
    if !changes.is_empty() || choice_changed || dispatch_changed {
        let manifest_full = state_dir.join(manifest::MANIFEST_FILE);
        let mut change = state_change(&home, &root, &manifest_full, false)?;
        change.read()?;
        if let ChangeKind::File { after, .. } = &mut change.kind {
            *after = manifest.render();
        }
        for dir in missing_dirs(&change) {
            let dir = dir.to_string_lossy().into_owned();
            if !manifest.dirs.contains(&dir) {
                manifest.dirs.push(dir);
            }
        }
        if let ChangeKind::File { after, .. } = &mut change.kind {
            *after = manifest.render();
        }
        changes.push(change);
    }
    publish_all(&changes)?;

    if mcp_missing {
        match (adapters.claude_mcp_add)(&home, binary) {
            Ok(McpAdd::Added) => {
                manifest.claude_mcp = true;
                write_state_file(
                    &home,
                    &root,
                    &state_dir.join(manifest::MANIFEST_FILE),
                    &manifest.render(),
                )?;
            }
            Ok(McpAdd::NoClaude) => report.notices.push(
                "Claude Code's `claude` command was not found, so its tools entry was not added; run `claude mcp add --scope user swarmyard -- <swarmyard> serve` yourself"
                    .to_string(),
            ),
            Err(e) => {
                return Err(InstallError::Message(format!(
                    "the files are in place, but adding Swarmyard's tools to Claude Code failed: {e}"
                )));
            }
        }
    }
    Ok(report)
}

/// The file name of a backup relative to the folder of the file it protects.
fn backup_name(path: &str, backup: &str) -> String {
    let dir = Path::new(path).parent().unwrap_or_else(|| Path::new(""));
    Path::new(backup)
        .strip_prefix(dir)
        .unwrap_or_else(|_| Path::new(backup))
        .to_string_lossy()
        .into_owned()
}

/// Writes one of Swarmyard's own state files outside the plan (a plain replace).
fn write_state_file(
    home: &Path,
    home_root: &Option<Arc<Dir>>,
    full: &Path,
    data: &[u8],
) -> Result<(), InstallError> {
    let mut change = state_change(home, home_root, full, false)?;
    change.read()?;
    if let ChangeKind::File { after, .. } = &mut change.kind {
        *after = data.to_vec();
    }
    change.publish()
}

pub(crate) fn publish_all(changes: &[Change]) -> Result<(), InstallError> {
    for (i, c) in changes.iter().enumerate() {
        if let Err(e) = c.publish() {
            let mut msg = format!("write {}: {e}", c.path);
            // A hook without its trust entry, or approvals without their server,
            // must not outlive a failed installation.
            for done in changes[..i].iter().rev() {
                if let Err(re) = done.restore() {
                    msg.push_str(&format!("; restore {}: {re}", done.path));
                }
            }
            return Err(InstallError::Message(msg));
        }
    }
    Ok(())
}

pub(crate) fn install_root(dir: &Path, dry: bool) -> Result<Option<Arc<Dir>>, InstallError> {
    match Dir::open_ambient_dir(dir, ambient_authority()) {
        Ok(d) => Ok(Some(Arc::new(d))),
        Err(e) if e.kind() == ErrorKind::NotFound => {
            if dry {
                return Ok(None);
            }
            create_dir_all_0700(dir).map_err(|err| {
                InstallError::Message(format!("create installation directory: {err}"))
            })?;
            let d = Dir::open_ambient_dir(dir, ambient_authority()).map_err(|err| {
                InstallError::Message(format!("open installation directory: {err}"))
            })?;
            Ok(Some(Arc::new(d)))
        }
        Err(err) => Err(InstallError::Message(format!(
            "open installation directory: {err}"
        ))),
    }
}

fn create_dir_all_0700(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(dir)
}

fn skill_paths(dir: &str) -> Vec<String> {
    skills::all()
        .iter()
        .map(|(rel, _)| format!("{dir}/{rel}"))
        .collect()
}

/// The embedded text of the skill that lives at `path`.
fn skill_text(path: &str) -> Option<&'static str> {
    skills::all()
        .into_iter()
        .find(|(rel, _)| path.ends_with(&format!("/{rel}")))
        .map(|(_, text)| text)
}

fn skill_name(path: &str) -> &str {
    Path::new(path)
        .parent()
        .and_then(Path::file_name)
        .and_then(|n| n.to_str())
        .unwrap_or("swarmyard")
}

/// The text of the skill at `path` when `npx skills` put it there: the skill's
/// folder is then a link to the same skill in `~/.agents/skills`. Such a skill is
/// in place, and `npx skills` keeps it up to date, so sync neither writes through
/// the link nor replaces it. Any other link is still refused.
pub(crate) fn npx_skill(root: &Dir, home: &Path, path: &str) -> Option<Vec<u8>> {
    skill_text(path)?;
    let name = skill_name(path);
    let dir = Path::new(path).parent()?;
    check_parent_dirs(root, &dir.to_string_lossy()).ok()?;
    if !root.symlink_metadata(dir).ok()?.is_symlink() {
        return None;
    }
    // Only the two ways to write this very folder: a path through other names could
    // lead somewhere else on disk than it reads.
    let target = root.read_link_contents(dir).ok()?;
    let shared = Path::new(".agents/skills").join(name);
    if target != Path::new("../..").join(&shared) && target != home.join(&shared) {
        return None;
    }
    let file = shared.join("SKILL.md");
    check_parent_dirs(root, &file.to_string_lossy()).ok()?;
    if !root.symlink_metadata(&file).ok()?.is_file() {
        return None;
    }
    let text = root.read(&file).ok()?;
    text.starts_with(format!("---\nname: {name}\n").as_bytes())
        .then_some(text)
}

pub(crate) fn install_paths(root: Option<&Dir>) -> Result<Vec<String>, InstallError> {
    let mut paths = skill_paths(".claude");
    paths.push(CLAUDE_SETTINGS.to_string());

    let Some(root) = root else {
        return Ok(paths);
    };
    let hosts: &[(&str, &[&str])] = &[
        (".gemini", &[AGY_SERVER, AGY_HOOKS, AGY_SETTINGS]),
        (".codex", &[codex::CODEX_HOOKS, CODEX_CONFIG]),
    ];
    for &(dir, files) in hosts {
        match root.symlink_metadata(dir) {
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
            Ok(meta) => {
                if !meta.is_dir() {
                    return Err(InstallError::Message(format!(
                        "{dir}: expected a directory"
                    )));
                }
                paths.extend(skill_paths(dir));
                paths.extend(files.iter().map(|s| (*s).to_string()));
            }
        }
    }
    Ok(paths)
}

fn add_or_update(before: Option<&[u8]>, add: &str, update: &str) -> String {
    if before.is_none() { add } else { update }.to_string()
}

fn mcp_entry_state(root: Option<&Dir>) -> McpState {
    let Some(root) = root else {
        return McpState::Missing;
    };
    let data = match root.read(CLAUDE_JSON) {
        Ok(d) => d,
        Err(e) if e.kind() == ErrorKind::NotFound => return McpState::Missing,
        Err(e) => return McpState::Foreign(format!("could not read ~/{CLAUDE_JSON}: {e}")),
    };
    let servers = parse_object(&data).and_then(|o| o.child("mcpServers"));
    let servers = match servers {
        Ok(s) => s,
        Err(e) => {
            return McpState::Foreign(format!(
                "could not read Claude Code's tools list in ~/{CLAUDE_JSON}: {e}"
            ));
        }
    };
    let Some(raw) = servers.get("swarmyard") else {
        return McpState::Missing;
    };
    #[derive(serde::Deserialize)]
    struct Entry {
        #[serde(default)]
        command: String,
        #[serde(default)]
        args: Vec<String>,
    }
    match serde_json::from_str::<Entry>(raw.get()) {
        Ok(e) if agy::runs_swarmyard(&e.command) && e.args == ["serve"] => McpState::Present,
        _ => McpState::Foreign(format!(
            "Claude Code already has a tools entry named swarmyard in ~/{CLAUDE_JSON} that does not run `swarmyard serve`; rename or remove it, then sync again"
        )),
    }
}

pub(crate) fn plan(
    root: Option<&Dir>,
    home: &Path,
    binary: &str,
    adapters: &InstallAdapters<'_>,
    opts: SyncOptions,
    prior: Option<&Manifest>,
    lenient: bool,
) -> Result<Planned, InstallError> {
    let paths = install_paths(root)?;
    let codex_guard = hooks::guard_group(
        binary,
        guard::CODEX_MATCHER,
        "guard codex",
        adapters.shell_command,
    );
    let codex_prompt = hooks::prompt_group(binary, "codex", adapters.shell_command);
    let agy_guard = hooks::guard_group(
        binary,
        guard::AGY_MATCHER,
        "guard agy",
        adapters.shell_command,
    );
    let agy_prompt = hooks::prompt_handler(binary, "agy", adapters.shell_command);
    let restore_to = prior
        .and_then(|m| m.ultracode.as_ref())
        .map_or(SwitchValue::Absent, |r| r.previous);
    // A user who asked for Claude Code's own "ultracode" keeps it, sync after sync.
    let ultracode = match opts.ultracode {
        UltracodeChoice::Auto if prior.is_some_and(|m| m.claude_keeps_ultracode) => {
            UltracodeChoice::Leave
        }
        other => other,
    };
    let mut codex_indices: Option<(usize, usize)> = None;
    let mut planned = Planned::default();

    for path in paths {
        if owner(&path).is_some_and(|host| !adapters.sets_up(opts, host)) {
            continue;
        }
        if root.is_some_and(|r| npx_skill(r, home, &path).is_some()) {
            continue;
        }
        let mut c = Change {
            root: None,
            base: PathBuf::new(),
            path: path.clone(),
            kind: ChangeKind::File {
                before: None,
                after: Vec::new(),
                mode: 0o600,
            },
        };
        if let Some(r) = root
            && let Err(e) = c.read_from(r)
        {
            planned.fail(lenient, &path, format!("read {path}: {e}"))?;
            continue;
        }
        let before_opt = match &c.kind {
            ChangeKind::File { before, .. } => before.as_deref(),
            _ => None,
        };
        let before = before_opt.unwrap_or_default();
        let host_name = owner(&path).map_or("Swarmyard", Host::display);

        let merged: Result<(Vec<u8>, Vec<String>), InstallError> = (|| match path.as_str() {
            CLAUDE_SETTINGS => {
                let r = hooks::merge_claude_settings(
                    before,
                    binary,
                    adapters.shell_command,
                    adapters.hook_command,
                    ultracode,
                    restore_to,
                )?;
                planned.switch = r.switch;
                Ok((r.data, r.says))
            }
            AGY_SERVER => Ok((
                agy::merge_agy_server(before, binary)?,
                vec![add_or_update(
                    before_opt,
                    "Add Swarmyard's tools to Antigravity",
                    "Add Swarmyard's tools to Antigravity",
                )],
            )),
            AGY_HOOKS => {
                let mut says = Vec::new();
                let guard_state =
                    hooks::hook_state(before, "swarmyard-guard", "PreToolUse", &agy_guard)?;
                if !matches!(guard_state, hooks::HookState::Current(_)) {
                    says.push("Add Swarmyard's guard for subagents to Antigravity".to_string());
                }
                let data =
                    hooks::merge_hook(before, "swarmyard-guard", "PreToolUse", &agy_guard)?.0;
                let prompt_state =
                    hooks::flat_hook_state(&data, AGY_PROMPT_KEY, "PreInvocation", &agy_prompt)?;
                if !matches!(prompt_state, hooks::HookState::Current(_)) {
                    says.push("Add Swarmyard's prompt check to Antigravity".to_string());
                }
                let data =
                    hooks::merge_flat_hook(&data, AGY_PROMPT_KEY, "PreInvocation", &agy_prompt)?;
                Ok((data, says))
            }
            AGY_SETTINGS => {
                let data = agy::merge_agy_permissions(before)?;
                let changed = data != before;
                Ok((
                    data,
                    if changed {
                        vec!["Let Antigravity use Swarmyard's tools without asking".to_string()]
                    } else {
                        Vec::new()
                    },
                ))
            }
            p if p == codex::CODEX_HOOKS => {
                let mut says = Vec::new();
                let (data, guard_index) =
                    hooks::merge_hook(before, "hooks", "PreToolUse", &codex_guard)?;
                if data != before {
                    says.push("Add Swarmyard's guard for subagents to Codex".to_string());
                }
                let (data2, prompt_index) =
                    hooks::merge_hook(&data, "hooks", "UserPromptSubmit", &codex_prompt)?;
                if data2 != data {
                    says.push("Add Swarmyard's prompt check to Codex".to_string());
                }
                codex_indices = Some((guard_index, prompt_index));
                Ok((data2, says))
            }
            CODEX_CONFIG => {
                let Some((guard_index, prompt_index)) = codex_indices else {
                    return Err(InstallError::Message(String::new()));
                };
                let hook_list = [
                    codex::CodexHook {
                        event: "PreToolUse",
                        snake: "pre_tool_use",
                        group: &codex_guard,
                        index: guard_index,
                    },
                    codex::CodexHook {
                        event: "UserPromptSubmit",
                        snake: "user_prompt_submit",
                        group: &codex_prompt,
                        index: prompt_index,
                    },
                ];
                let r = codex::merge_codex_config(
                    before,
                    home,
                    binary,
                    &hook_list,
                    adapters.codex_hook_hash,
                )?;
                Ok((r.data, r.says))
            }
            other => {
                let text = skill_text(other).ok_or_else(|| {
                    InstallError::Message(format!("no embedded content for {other}"))
                })?;
                Ok((
                    text.as_bytes().to_vec(),
                    vec![add_or_update(
                        before_opt,
                        &format!("Add the {} skill to {host_name}", skill_name(other)),
                        &format!("Update the {} skill in {host_name}", skill_name(other)),
                    )],
                ))
            }
        })();
        let (merged, says) = match merged {
            Ok(m) => m,
            Err(e) if lenient && path == CODEX_CONFIG && e.to_string().is_empty() => {
                // hooks.json already has a problem recorded; its trust cannot be judged.
                continue;
            }
            Err(e) => {
                planned.fail(lenient, &path, format!("merge {path}: {e}"))?;
                continue;
            }
        };

        let changed = match &mut c.kind {
            ChangeKind::File { before, after, .. } => {
                *after = merged;
                before.as_deref() != Some(after.as_slice())
            }
            _ => false,
        };
        if changed {
            planned.says.push((path.clone(), says));
            planned.changes.push(c);
        }
    }

    if adapters.sets_up(opts, Host::Claude) {
        planned.claude_mcp = Some(mcp_entry_state(root));
    }
    plan_instructions(root, home, adapters, opts, lenient, &mut planned)?;
    planned.check_sections(prior);
    Ok(planned)
}

fn plan_instructions(
    root: Option<&Dir>,
    home: &Path,
    adapters: &InstallAdapters<'_>,
    opts: SyncOptions,
    lenient: bool,
    planned: &mut Planned,
) -> Result<(), InstallError> {
    let mut shared = Change {
        root: None,
        base: PathBuf::new(),
        path: DISPATCH.into(),
        kind: ChangeKind::File {
            before: None,
            after: Vec::new(),
            mode: 0o600,
        },
    };
    if let Some(r) = root
        && let Err(e) = shared.read_from(r)
    {
        planned.fail(lenient, DISPATCH, format!("read {DISPATCH}: {e}"))?;
    } else if let ChangeKind::File { before, mode, .. } = shared.kind {
        planned
            .dispatch
            .add(DISPATCH, before, mode, &mut planned.notices);
    }
    for target in INSTRUCTIONS_TARGETS {
        if !adapters.sets_up(opts, target.host) {
            // A shared update also changes what existing importers read.
            if matches!(target.style, InstructionsStyle::Import)
                && let Some(r) = root
                && check_parent_dirs(r, target.path).is_ok()
                && r.symlink_metadata(target.path).is_ok_and(|m| m.is_file())
            {
                let data = r.read(target.path)?;
                if imports_dispatch(&String::from_utf8_lossy(&data)) {
                    planned.dispatch.imports.insert(target.path, data);
                }
            }
            continue;
        }
        let mut notices: Vec<String> = Vec::new();
        let mut link_change: Option<Change> = None;
        let mut text_change: Option<(Change, String)> = None;
        if !target.always {
            let Some(r) = root else {
                continue;
            };
            match r.symlink_metadata(target.dir) {
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
                Ok(meta) if !meta.is_dir() => {
                    return Err(InstallError::Message(format!(
                        "{}: expected a directory",
                        target.dir
                    )));
                }
                Ok(_) => {}
            }
        }

        match root {
            None => {
                // Links are created on Unix only; elsewhere the user links it by hand.
                if cfg!(unix) {
                    link_change = Some(new_dispatch_link(target.path));
                } else {
                    notices.push(instructions_notice(home, target));
                }
            }
            Some(r) => {
                if let Err(e) = check_parent_dirs(r, target.path) {
                    planned.fail(lenient, target.path, format!("read {}: {e}", target.path))?;
                    continue;
                }
                match r.symlink_metadata(target.path) {
                    Err(e) if e.kind() == ErrorKind::NotFound => {
                        if cfg!(unix) {
                            link_change = Some(new_dispatch_link(target.path));
                        } else {
                            notices.push(instructions_notice(home, target));
                        }
                    }
                    Err(e) => {
                        return Err(InstallError::Message(format!(
                            "inspect {}: {e}",
                            target.path
                        )));
                    }
                    Ok(meta) if meta.file_type().is_symlink() => {
                        if !symlink_resolves_to_dispatch(home, target.path) {
                            notices.push(instructions_notice(home, target));
                        }
                    }
                    Ok(meta) if meta.is_file() => {
                        let data = r.read(target.path).map_err(|e| {
                            InstallError::Message(format!("read {}: {e}", target.path))
                        })?;
                        if std::str::from_utf8(&data).is_err() {
                            // Writing it back as text would change its bytes.
                            if !file_already_loads_dispatch(&data, target.style) {
                                notices.push(instructions_notice(home, target));
                            }
                        } else {
                            #[cfg(unix)]
                            let mode = {
                                use cap_std::fs::PermissionsExt;
                                meta.permissions().mode() & 0o777
                            };
                            #[cfg(not(unix))]
                            let mode = 0o600;
                            if originals::has_dispatch_block(&data)
                                || (matches!(target.style, InstructionsStyle::Manual)
                                    && !file_already_loads_dispatch(&data, target.style))
                            {
                                planned.dispatch.add(
                                    target.path,
                                    Some(data),
                                    mode,
                                    &mut planned.notices,
                                );
                            } else if matches!(target.style, InstructionsStyle::Import)
                                && !String::from_utf8_lossy(&data).contains(DISPATCH_START)
                            {
                                planned.dispatch.imports.insert(target.path, data.clone());
                                if let Some((after, says)) = with_import(&data, target) {
                                    planned.dispatch.review_import |=
                                        crate::instructions_check::may_matter(
                                            &String::from_utf8_lossy(&data),
                                        );
                                    text_change = Some((
                                        Change {
                                            root: None,
                                            base: PathBuf::new(),
                                            path: target.path.into(),
                                            kind: ChangeKind::File {
                                                before: Some(data),
                                                after,
                                                mode,
                                            },
                                        },
                                        says,
                                    ));
                                }
                            }
                        }
                    }
                    Ok(_) => notices.push(instructions_notice(home, target)),
                }
            }
        }
        for text in notices {
            planned.notices.push(Notice {
                host: Some(target.host),
                text,
            });
        }
        if let Some(change) = link_change {
            planned.says.push((
                target.path.to_string(),
                vec![format!(
                    "Link ~/{} to the shared Swarmyard instructions",
                    target.path
                )],
            ));
            planned.changes.push(change);
        }
        if let Some((change, says)) = text_change {
            planned.says.push((target.path.to_string(), vec![says]));
            planned.changes.push(change);
        }
        if target.host == Host::Codex
            && let Some(r) = root
        {
            codex_override_notice(r, home, planned);
        }
    }
    Ok(())
}

/// Codex reads `AGENTS.override.md` instead of `AGENTS.md` when it exists, so a
/// link in `AGENTS.md` does nothing unless the override points at the shared file.
fn codex_override_notice(root: &Dir, home: &Path, planned: &mut Planned) {
    let Ok(data) = root.read(CODEX_OVERRIDE) else {
        return;
    };
    let text = String::from_utf8_lossy(&data);
    if text.contains(".agents/INSTRUCTIONS.md") || text.contains(DISPATCH_START) {
        return;
    }
    planned.notices.push(Notice {
        host: Some(Host::Codex),
        text: format!(
            "{} exists, and Codex reads it instead of AGENTS.md; add a line telling Codex to read {} so it gets Swarmyard's instructions",
            home.join(CODEX_OVERRIDE).display(),
            home.join(DISPATCH).display()
        ),
    });
}

fn new_dispatch_link(path: &str) -> Change {
    Change {
        root: None,
        base: PathBuf::new(),
        path: path.to_string(),
        kind: ChangeKind::Symlink {
            target: DISPATCH_LINK_TARGET.to_string(),
            display_target: DISPATCH.to_string(),
        },
    }
}

fn file_already_loads_dispatch(data: &[u8], style: InstructionsStyle) -> bool {
    let text = String::from_utf8_lossy(data);
    // Also a section that was pasted without its marks, and an import spelled in
    // another way or within a sentence.
    if text.contains(DISPATCH_START) || text.lines().any(|l| l.trim() == DISPATCH_HEADING) {
        return true;
    }
    matches!(style, InstructionsStyle::Import) && imports_dispatch(&text)
}

fn imports_dispatch(text: &str) -> bool {
    text.split_whitespace()
        .any(|word| word.starts_with('@') && word.contains(DISPATCH))
}

/// The user's own instructions file with what makes its CLI read Swarmyard's
/// instructions, and the words for it. None when it has that already.
fn with_import(data: &[u8], target: &InstructionsTarget) -> Option<(Vec<u8>, String)> {
    let (path, name) = (target.path, target.host.display());
    if file_already_loads_dispatch(data, target.style) {
        return None;
    }
    let mut after = data.to_vec();
    if !data.is_empty() {
        after.extend(if data.ends_with(b"\n") { "\n" } else { "\n\n" }.bytes());
    }
    after.extend(format!("{DISPATCH_IMPORT_LINE}\n").bytes());
    let says = format!(
        "Add one line to ~/{path}, so {name} reads ~/{DISPATCH} too. The rest stays as it is"
    );
    Some((after, says))
}

/// Takes out what setup added to the file at `path`: the marked section,
/// or else the import line, and that only where sync writes one. Another such line
/// is the user's own.
pub(crate) fn without_dispatch(path: &str, text: &str) -> String {
    match remove::remove_dispatch_block(text, false) {
        remove::Outcome::Write(data) => return String::from_utf8_lossy(&data).into_owned(),
        remove::Outcome::Delete => return String::new(),
        _ => {}
    }
    let imports = (INSTRUCTIONS_TARGETS.iter())
        .any(|t| t.path == path && matches!(t.style, InstructionsStyle::Import));
    let at = text.lines().position(|l| l.trim() == DISPATCH_IMPORT_LINE);
    let Some(at) = at.filter(|_| imports) else {
        return text.to_string();
    };
    let mut lines: Vec<&str> = text.split_inclusive('\n').collect();
    lines.remove(at);
    if at > 0 && at == lines.len() && lines[at - 1].trim().is_empty() {
        lines.pop();
    }
    lines.concat()
}

fn instructions_notice(home: &Path, target: &InstructionsTarget) -> String {
    let path = home.join(target.path);
    let shared = home.join(DISPATCH);
    match target.style {
        InstructionsStyle::Import => format!(
            "{} already exists; add `{DISPATCH_IMPORT_LINE}` to it on its own line so {} reads the shared Swarmyard dispatch instructions",
            path.display(),
            target.cli_name,
        ),
        InstructionsStyle::Manual => format!(
            "{} already exists; {} does not support file imports — replace it with a symlink to {} or copy its `{DISPATCH_START}` section in",
            path.display(),
            target.cli_name,
            shared.display(),
        ),
    }
}

/// Whether the link at `link_path` (under `home`) points at the shared file.
/// The OS resolves it, exactly as an agent CLI opening it would; this reads
/// link targets only and changes nothing. When the shared file does not exist
/// yet (it is created later in this install), the link's own target is
/// resolved against its real parent directory instead.
fn symlink_resolves_to_dispatch(home: &Path, link_path: &str) -> bool {
    let link = home.join(link_path);
    let Ok(canon_home) = std::fs::canonicalize(home) else {
        return false;
    };
    let shared = canon_home.join(DISPATCH);
    let Ok(target) = std::fs::read_link(&link) else {
        return false;
    };
    // macOS resolves `file/` to the file, but opening it fails with ENOTDIR.
    let raw = target.as_os_str().as_encoded_bytes();
    if raw.ends_with(b"/") || raw.ends_with(b"/.") {
        return false;
    }
    match std::fs::canonicalize(&link) {
        Ok(resolved) => return resolved == shared,
        Err(e) if e.kind() != ErrorKind::NotFound => return false,
        Err(_) => {}
    }
    // The link dangles. Only a link written exactly as install writes it, or
    // as the shared file's absolute path, counts: anything else gets a notice.
    let Some(parent) = link.parent().and_then(|p| std::fs::canonicalize(p).ok()) else {
        return false;
    };
    if target.is_absolute() {
        return target == home.join(DISPATCH) || target == shared;
    }
    // `parent` is fully resolved, so leading `..` steps are exact. A `..`
    // after a name could cross a link, so it is not trusted.
    let mut resolved = parent;
    let mut named = false;
    for comp in target.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir if !named => {
                resolved.pop();
            }
            Component::Normal(seg) => {
                named = true;
                resolved.push(seg);
            }
            _ => return false,
        }
    }
    resolved == shared
}

pub(crate) fn check_parent_dirs(root: &Dir, path: &str) -> Result<(), InstallError> {
    let mut prefix = PathBuf::new();
    let path_obj = Path::new(path);
    if let Some(parent) = path_obj.parent() {
        for comp in parent.components() {
            if let Component::Normal(seg) = comp {
                prefix.push(seg);
                // A linked directory would redirect the write to someone else's file.
                if let Ok(meta) = root.symlink_metadata(&prefix)
                    && !meta.is_dir()
                {
                    return Err(InstallError::Message(format!(
                        "{} is not a plain directory",
                        prefix.display()
                    )));
                }
            }
        }
    }
    Ok(())
}

impl Change {
    fn read(&mut self) -> Result<(), InstallError> {
        let Some(root) = self.root.clone() else {
            return Ok(());
        };
        self.read_from(&root)
    }

    fn read_from(&mut self, root: &Dir) -> Result<(), InstallError> {
        let ChangeKind::File {
            ref mut before,
            ref mut mode,
            ..
        } = self.kind
        else {
            return Ok(());
        };
        check_parent_dirs(root, &self.path)?;
        match root.symlink_metadata(&self.path) {
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
            Ok(meta) => {
                if !meta.is_file() {
                    return Err(InstallError::Message("expected a regular file".to_string()));
                }
                #[cfg(unix)]
                {
                    *mode = meta.permissions().mode() & 0o777;
                }
                *before = Some(root.read(&self.path)?);
                Ok(())
            }
        }
    }

    /// What the plan found at `path`, and what it puts there.
    fn states(&self) -> (EntryState, EntryState) {
        let file = |data: &[u8], mode: u32| EntryState::File {
            data: data.to_vec(),
            mode,
        };
        let link = |target: &str| EntryState::Symlink {
            target: target.into(),
        };
        match &self.kind {
            ChangeKind::File {
                before,
                after,
                mode,
            } => (
                (before.as_ref()).map_or(EntryState::Missing, |data| file(data, *mode)),
                file(after, *mode),
            ),
            ChangeKind::Symlink { target, .. } => (EntryState::Missing, link(target)),
            ChangeKind::Delete { before, mode } => (file(before, *mode), EntryState::Missing),
            ChangeKind::Unlink { target } => (link(target), EntryState::Missing),
            ChangeKind::Replace { before, after, .. } => (before.clone(), after.clone()),
        }
    }

    fn root(&self) -> Result<&Dir, InstallError> {
        (self.root.as_deref())
            .ok_or_else(|| InstallError::Message("missing root handle".to_string()))
    }

    pub(crate) fn publish(&self) -> Result<(), InstallError> {
        let (before, after) = self.states();
        swap(self.root()?, &self.path, &before, &after)
    }

    fn restore(&self) -> Result<(), InstallError> {
        let (before, after) = self.states();
        if is_at(self.root()?, &self.path, &before)? {
            return Ok(());
        }
        swap(self.root()?, &self.path, &after, &before)
    }
}

/// Whether `state` is what is at `path`. Another mode is no other file.
fn is_at(root: &Dir, path: &str, state: &EntryState) -> Result<bool, InstallError> {
    let meta = match root.symlink_metadata(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return Ok(matches!(state, EntryState::Missing));
        }
        meta => meta?,
    };
    Ok(match state {
        EntryState::Missing => false,
        EntryState::File { data, .. } => meta.is_file() && root.read(path)? == *data,
        EntryState::Symlink { target } => {
            meta.is_symlink() && root.read_link_contents(path)? == Path::new(target)
        }
    })
}

/// Puts `path` from one state into another, in one step. Between the plan and
/// this, the user or another tool may have saved the file, so it is looked at
/// again at the last moment. Every write to a file of the user goes through here.
fn swap(root: &Dir, path: &str, from: &EntryState, to: &EntryState) -> Result<(), InstallError> {
    check_parent_dirs(root, path)?;
    let dir = Path::new(path).parent().unwrap_or_else(|| Path::new(""));
    let temp = dir.join(format!(".swarmyard-{}.tmp", random_token()));
    let temp = temp.to_string_lossy();
    if !matches!(to, EntryState::Missing) && !dir.as_os_str().is_empty() {
        let mut db = DirBuilder::new();
        db.recursive(true);
        #[cfg(unix)]
        db.mode(0o700);
        root.create_dir_with(dir, &db)?;
    }
    match to {
        EntryState::Missing => {}
        EntryState::File { data, mode } => write_new(root, &temp, data, *mode)?,
        // `symlink_contents` also takes targets outside the home folder. The
        // link itself stays inside `root`.
        EntryState::Symlink { target } => root.symlink_contents(target, &*temp)?,
    }
    let done = match is_at(root, path, from) {
        Ok(true) if matches!(to, EntryState::Missing) => match from {
            EntryState::Missing => Ok(()),
            _ => root.remove_file(path).map_err(Into::into),
        },
        Ok(true) => root.rename(&*temp, root, path).map_err(Into::into),
        Ok(false) => Err(InstallError::Message(
            "it was changed meanwhile, so it was left as it is; run the command again".into(),
        )),
        Err(e) => Err(e),
    };
    if done.is_err() && !matches!(to, EntryState::Missing) {
        let _ = root.remove_file(&*temp);
    }
    done
}

pub(crate) fn write_new(
    root: &Dir,
    name: &str,
    data: &[u8],
    mode: u32,
) -> Result<(), InstallError> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let mut file = root.open_with(name, &opts)?;
    let res = (|| -> std::io::Result<()> {
        file.write_all(data)?;
        #[cfg(unix)]
        if mode != 0o600 {
            let perm = Permissions::from_std(std::fs::Permissions::from_mode(mode));
            file.set_permissions(perm)?;
        }
        Ok(())
    })();
    drop(file);
    if let Err(e) = res {
        let _ = root.remove_file(name);
        return Err(e.into());
    }
    Ok(())
}

pub(crate) fn abs_path(path: &Path) -> Result<PathBuf, std::io::Error> {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    Ok(clean_path(&joined))
}

fn clean_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(s) => out.push(s),
        }
    }
    out
}

pub(crate) fn format_utc_stamp(now: Timestamp) -> String {
    let dt = now.to_zoned(TimeZone::UTC);
    format!(
        "{:04}{:02}{:02}T{:02}{:02}{:02}Z",
        dt.year(),
        dt.month(),
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second()
    )
}

pub(crate) fn random_token() -> String {
    let mut bytes = [0u8; 8];
    rand::rng().fill(&mut bytes);
    let mut s = String::with_capacity(16);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(s, "{b:02x}");
    }
    s
}

#[cfg(test)]
mod roundtrip_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::install::hooks::merge_hook;

    #[test]
    fn failed_publish_restores_earlier_files() {
        let home = tempfile::tempdir().expect("tempdir");
        let root = Arc::new(Dir::open_ambient_dir(home.path(), ambient_authority()).unwrap());
        std::fs::write(home.path().join("old"), b"before").unwrap();
        // A directory in the way makes the last rename fail.
        std::fs::create_dir_all(home.path().join("blocked/x")).unwrap();

        let changes = vec![
            Change {
                root: Some(root.clone()),
                base: home.path().to_path_buf(),
                path: "old".to_string(),
                kind: ChangeKind::File {
                    before: Some(b"before".to_vec()),
                    after: b"after".to_vec(),
                    mode: 0o600,
                },
            },
            Change {
                root: Some(root.clone()),
                base: home.path().to_path_buf(),
                path: "new".to_string(),
                kind: ChangeKind::File {
                    before: None,
                    after: b"after".to_vec(),
                    mode: 0o600,
                },
            },
            Change {
                root: Some(root),
                base: home.path().to_path_buf(),
                path: "blocked".to_string(),
                kind: ChangeKind::File {
                    before: None,
                    after: b"after".to_vec(),
                    mode: 0o600,
                },
            },
        ];

        assert!(
            publish_all(&changes).is_err(),
            "expected the last file to fail"
        );
        assert_eq!(std::fs::read(home.path().join("old")).unwrap(), b"before");
        assert!(!home.path().join("new").exists(), "new file kept");
    }

    #[cfg(unix)]
    #[test]
    fn link_resolution_follows_the_os_not_the_text() {
        use std::os::unix::fs::symlink;
        let home = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let h = home.path();
        std::fs::create_dir_all(h.join(".agents")).unwrap();
        std::fs::write(h.join(DISPATCH), "x").unwrap();
        std::fs::create_dir_all(h.join(".claude")).unwrap();
        std::fs::create_dir_all(elsewhere.path().join("sub")).unwrap();
        symlink(elsewhere.path().join("sub"), h.join("linked")).unwrap();
        let link = h.join(CLAUDE_INSTRUCTIONS);

        // `linked/..` is `elsewhere`, not the home: the text would say otherwise.
        symlink(h.join("linked/../.agents/INSTRUCTIONS.md"), &link).unwrap();
        assert!(!symlink_resolves_to_dispatch(h, CLAUDE_INSTRUCTIONS));

        // A trailing slash makes the shared file unopenable.
        std::fs::remove_file(&link).unwrap();
        symlink(format!("{}/", h.join(DISPATCH).display()), &link).unwrap();
        assert!(!symlink_resolves_to_dispatch(h, CLAUDE_INSTRUCTIONS));

        std::fs::remove_file(&link).unwrap();
        symlink("../.agents/INSTRUCTIONS.md", &link).unwrap();
        assert!(symlink_resolves_to_dispatch(h, CLAUDE_INSTRUCTIONS));

        // Before the shared file exists, a relative link install would write counts.
        std::fs::remove_file(h.join(DISPATCH)).unwrap();
        assert!(symlink_resolves_to_dispatch(h, CLAUDE_INSTRUCTIONS));
        std::fs::remove_file(&link).unwrap();
        symlink("../linked/../.agents/INSTRUCTIONS.md", &link).unwrap();
        assert!(!symlink_resolves_to_dispatch(h, CLAUDE_INSTRUCTIONS));
    }

    #[cfg(unix)]
    #[test]
    fn rollback_leaves_a_link_replaced_during_install() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".claude")).unwrap();
        let root = Arc::new(Dir::open_ambient_dir(home.path(), ambient_authority()).unwrap());
        let mut change = new_dispatch_link(CLAUDE_INSTRUCTIONS);
        change.root = Some(root);
        change.publish().unwrap();
        let link = home.path().join(CLAUDE_INSTRUCTIONS);
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink("/somewhere/else", &link).unwrap();
        assert!(change.restore().is_err());
        assert_eq!(
            std::fs::read_link(&link).unwrap(),
            Path::new("/somewhere/else")
        );
    }

    #[cfg(unix)]
    #[test]
    fn failed_publish_removes_earlier_symlinks() {
        let home = tempfile::tempdir().expect("tempdir");
        let root = Arc::new(Dir::open_ambient_dir(home.path(), ambient_authority()).unwrap());
        std::fs::create_dir_all(home.path().join(".codex")).unwrap();
        // A directory in the way makes the last rename fail.
        std::fs::create_dir_all(home.path().join("blocked/x")).unwrap();

        let changes = vec![
            Change {
                root: Some(root.clone()),
                base: home.path().to_path_buf(),
                path: DISPATCH.to_string(),
                kind: ChangeKind::File {
                    before: None,
                    after: b"dispatch".to_vec(),
                    mode: 0o600,
                },
            },
            Change {
                root: Some(root.clone()),
                base: home.path().to_path_buf(),
                path: CLAUDE_INSTRUCTIONS.to_string(),
                kind: ChangeKind::Symlink {
                    target: DISPATCH_LINK_TARGET.to_string(),
                    display_target: DISPATCH.to_string(),
                },
            },
            Change {
                root: Some(root.clone()),
                base: home.path().to_path_buf(),
                path: CODEX_INSTRUCTIONS.to_string(),
                kind: ChangeKind::Symlink {
                    target: DISPATCH_LINK_TARGET.to_string(),
                    display_target: DISPATCH.to_string(),
                },
            },
            Change {
                root: Some(root),
                base: home.path().to_path_buf(),
                path: "blocked".to_string(),
                kind: ChangeKind::File {
                    before: None,
                    after: b"after".to_vec(),
                    mode: 0o600,
                },
            },
        ];

        // The error must come from the last change, so both links were
        // created before the rollback ran.
        let err = publish_all(&changes).expect_err("expected the last file to fail");
        assert!(err.to_string().contains("blocked"), "failed early: {err}");
        assert!(
            !home.path().join(DISPATCH).exists(),
            "shared dispatch file was not rolled back"
        );
        for link in [CLAUDE_INSTRUCTIONS, CODEX_INSTRUCTIONS] {
            let err = std::fs::symlink_metadata(home.path().join(link)).unwrap_err();
            assert_eq!(
                err.kind(),
                ErrorKind::NotFound,
                "symlink {link} was not removed on rollback"
            );
        }
    }

    #[test]
    fn async_guard_is_not_accepted() {
        let before = br#"{"hooks":{"PreToolUse":[{"matcher":"Agent|Task|Workflow","hooks":[{"type":"command","command":"/bin/swarmyard guard","timeout":5,"async":true}]}]}}"#;
        let shell_cmd = |b: &str, a: &str| format!("{b} {a}");
        let want = hooks::guard_group("/bin/swarmyard", "Agent|Task|Workflow", "guard", &shell_cmd);
        let (_, index) = merge_hook(before, "hooks", "PreToolUse", &want).expect("merge_hook");
        assert_eq!(index, 1);
    }

    #[cfg(unix)]
    #[test]
    fn failed_replace_publish_restores_files_symlinks_and_missing_paths() {
        use std::os::unix::fs::symlink;

        let home = tempfile::tempdir().unwrap();
        let root = Arc::new(Dir::open_ambient_dir(home.path(), ambient_authority()).unwrap());
        std::fs::write(home.path().join("was-file"), b"file-before").unwrap();
        symlink("old-target", home.path().join("was-link")).unwrap();
        std::fs::write(home.path().join("to-delete"), b"keep-me").unwrap();
        // A directory in the way makes the final Replace fail.
        std::fs::create_dir_all(home.path().join("blocked/sub")).unwrap();

        let changes = vec![
            Change {
                root: Some(root.clone()),
                base: home.path().to_path_buf(),
                path: "was-file".to_string(),
                kind: ChangeKind::Replace {
                    before: EntryState::File {
                        data: b"file-before".to_vec(),
                        mode: 0o600,
                    },
                    after: EntryState::Symlink {
                        target: "new-target".to_string(),
                    },
                    summary: "replace file with link".to_string(),
                },
            },
            Change {
                root: Some(root.clone()),
                base: home.path().to_path_buf(),
                path: "was-link".to_string(),
                kind: ChangeKind::Replace {
                    before: EntryState::Symlink {
                        target: "old-target".to_string(),
                    },
                    after: EntryState::File {
                        data: b"now-file".to_vec(),
                        mode: 0o600,
                    },
                    summary: "replace link with file".to_string(),
                },
            },
            Change {
                root: Some(root.clone()),
                base: home.path().to_path_buf(),
                path: "to-delete".to_string(),
                kind: ChangeKind::Replace {
                    before: EntryState::File {
                        data: b"keep-me".to_vec(),
                        mode: 0o600,
                    },
                    after: EntryState::Missing,
                    summary: "delete file".to_string(),
                },
            },
            Change {
                root: Some(root.clone()),
                base: home.path().to_path_buf(),
                path: "was-missing".to_string(),
                kind: ChangeKind::Replace {
                    before: EntryState::Missing,
                    after: EntryState::File {
                        data: b"created".to_vec(),
                        mode: 0o600,
                    },
                    summary: "create file".to_string(),
                },
            },
            Change {
                root: Some(root),
                base: home.path().to_path_buf(),
                path: "blocked".to_string(),
                kind: ChangeKind::Replace {
                    before: EntryState::Missing,
                    after: EntryState::File {
                        data: b"boom".to_vec(),
                        mode: 0o600,
                    },
                    summary: "blocked".to_string(),
                },
            },
        ];

        assert!(publish_all(&changes).is_err());
        assert!(
            std::fs::symlink_metadata(home.path().join("was-file"))
                .unwrap()
                .is_file()
        );
        assert_eq!(
            std::fs::read(home.path().join("was-file")).unwrap(),
            b"file-before"
        );
        assert!(
            std::fs::symlink_metadata(home.path().join("was-link"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            std::fs::read_link(home.path().join("was-link")).unwrap(),
            Path::new("old-target")
        );
        assert_eq!(
            std::fs::read(home.path().join("to-delete")).unwrap(),
            b"keep-me"
        );
        assert!(!home.path().join("was-missing").exists());
    }

    #[test]
    fn set_ultracode_flips_choice_fast_and_restores_on_uninstall() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let state = dir.path().join("state");
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        let db = state.join("swarmyard.db");
        let now: Timestamp = "2026-12-18T12:00:00Z".parse().unwrap();

        assert_eq!(current_ultracode(&home), Some("claude"));

        set_ultracode(&home, &db, now, UltracodeChoice::Swarmyard).unwrap();
        assert_eq!(current_ultracode(&home), Some("swarmyard"));

        set_ultracode(&home, &db, now, UltracodeChoice::Claude).unwrap();
        assert_eq!(current_ultracode(&home), Some("claude"));

        // Flip back to Swarmyard, then verify uninstall restores the original absent switch.
        set_ultracode(&home, &db, now, UltracodeChoice::Swarmyard).unwrap();
        assert_eq!(current_ultracode(&home), Some("swarmyard"));
        remove::uninstall_with(
            &home,
            &db,
            now,
            None,
            &remove::RemoveAdapters {
                claude_mcp_remove: &|_| Ok(()),
            },
            UninstallOptions::default(),
        )
        .unwrap();
        assert_eq!(current_ultracode(&home), Some("claude"));

        // Broken JSON yields None rather than panicking or guessing.
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        std::fs::write(home.join(CLAUDE_SETTINGS), b"{broken").unwrap();
        assert_eq!(current_ultracode(&home), None);
    }

    #[test]
    fn check_reports_plain_english_without_jargon_words() {
        let assert_plain = |text: &str| {
            let scrubbed = text
                .replace("hooks.json", "")
                .replace("mcp_config.json", "")
                .to_lowercase();
            for banned in ["hook", "mcp", "permit", "manifest"] {
                assert!(
                    !scrubbed.contains(banned),
                    "jargon word {banned:?} appeared in user-facing text: {text:?}"
                );
            }
        };

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let state = dir.path().join("state");
        let bins = dir.path().join("bins");
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        std::fs::create_dir_all(home.join(".gemini/config")).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&bins).unwrap();
        for cli in ["claude", "codex", "agy", "swarmyard"] {
            let p = bins.join(cli);
            std::fs::write(&p, "#!/bin/sh\nexit 0\n").unwrap();
            crate::runner::test_support::make_runnable(&p);
        }

        // 1. Out-of-date fresh setup across all three CLIs.
        let env = SyncEnv {
            home: home.clone(),
            binary: bins.join("swarmyard"),
            db: state.join("swarmyard.db"),
            path_dirs: vec![bins.clone()],
            opts: SyncOptions::default(),
        };
        for item in check(&env) {
            assert_plain(&item.reason);
            for line in &item.changes {
                assert_plain(line);
            }
            for note in &item.notes {
                assert_plain(note);
            }
        }

        // 2. Foreign entries and override notes (`needs_you`).
        std::fs::write(
            home.join(CLAUDE_JSON),
            r#"{"mcpServers":{"swarmyard":{"command":"/other/tool","args":[]}}}"#,
        )
        .unwrap();
        std::fs::write(
            home.join(AGY_SERVER),
            r#"{"mcpServers":{"swarmyard":{"command":"/other/tool","args":[]}}}"#,
        )
        .unwrap();
        std::fs::write(home.join(CODEX_OVERRIDE), "custom rules\n").unwrap();
        std::fs::write(
            home.join(CODEX_CONFIG),
            "mcp_servers = { swarmyard = { command = '/other/tool' } }\n",
        )
        .unwrap();
        for item in check(&env) {
            assert_plain(&item.reason);
            for line in &item.changes {
                assert_plain(line);
            }
            for note in &item.notes {
                assert_plain(note);
            }
        }
    }
}

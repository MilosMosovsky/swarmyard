//! Installs Paceyard skills, dispatch instructions, PreToolUse/PostToolUse hooks, and Codex trust.

pub mod agy;
pub mod codex;
pub mod diff;
pub mod hooks;
pub mod json;

use crate::guard;
use crate::runner::{self, Runner};
use crate::skills;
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

const CLAUDE_SETTINGS: &str = ".claude/settings.json";
const CLAUDE_INSTRUCTIONS: &str = ".claude/CLAUDE.md";
const DISPATCH: &str = ".agents/INSTRUCTIONS.md";
const DISPATCH_LINK_TARGET: &str = "../.agents/INSTRUCTIONS.md";
const DISPATCH_IMPORT_LINE: &str = "@~/.agents/INSTRUCTIONS.md";
const AGY_SERVER: &str = ".gemini/config/mcp_config.json";
const AGY_HOOKS: &str = ".gemini/config/hooks.json";
const AGY_SETTINGS: &str = ".gemini/antigravity-cli/settings.json";
const AGY_INSTRUCTIONS: &str = ".gemini/GEMINI.md";
const CODEX_CONFIG: &str = ".codex/config.toml";
const CODEX_INSTRUCTIONS: &str = ".codex/AGENTS.md";

const DISPATCH_START: &str = "<!-- paceyard dispatch -->";
const DISPATCH_END: &str = "<!-- /paceyard dispatch -->";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedLink {
    pub link: PathBuf,
    pub target: PathBuf,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct InstallReport {
    pub links: Vec<CreatedLink>,
    pub notices: Vec<String>,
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

struct InstructionsTarget {
    cli_name: &'static str,
    dir: &'static str,
    path: &'static str,
    always: bool,
    style: InstructionsStyle,
}

const INSTRUCTIONS_TARGETS: &[InstructionsTarget] = &[
    InstructionsTarget {
        cli_name: "Claude Code",
        dir: ".claude",
        path: CLAUDE_INSTRUCTIONS,
        always: true,
        style: InstructionsStyle::Import,
    },
    InstructionsTarget {
        cli_name: "Gemini",
        dir: ".gemini",
        path: AGY_INSTRUCTIONS,
        always: false,
        style: InstructionsStyle::Import,
    },
    InstructionsTarget {
        cli_name: "Codex",
        dir: ".codex",
        path: CODEX_INSTRUCTIONS,
        always: false,
        style: InstructionsStyle::Manual,
    },
];

pub(crate) type CodexTrustFn<'a> = &'a dyn Fn(&Path, &Path) -> Result<Vec<u8>, InstallError>;

pub(crate) struct InstallAdapters<'a> {
    pub(crate) shell_command: &'a dyn Fn(&str, &str) -> String,
    pub(crate) hook_command: &'a dyn Fn(&str, &str) -> String,
    pub(crate) codex_hook_hash: &'a dyn Fn(&str, &str) -> Result<String, InstallError>,
    pub(crate) trust_path: &'a dyn Fn(&Path, &Path) -> PathBuf,
    pub(crate) codex_trust: CodexTrustFn<'a>,
}

/// Installs or previews (`diff = Some(...)`) Paceyard integration under `home`.
pub fn install(
    home: &Path,
    binary: &Path,
    db: &Path,
    now: Timestamp,
    diff: Option<&mut dyn Write>,
) -> Result<InstallReport, InstallError> {
    let shell_command = |b: &str, a: &str| runner::shell_command(b, a);
    let hook_command = |b: &str, c: &str| runner::hook_command(b, c);
    let codex_hook_hash = |ov: &str, key: &str| -> Result<String, InstallError> {
        Ok(runner::codex_hook_hash(ov, key)?)
    };
    let trust_path = |bin: &Path, db_path: &Path| -> PathBuf {
        Runner {
            supervised: false,
            binary: bin.to_path_buf(),
            db_path: db_path.to_path_buf(),
            config_path: PathBuf::new(),
            hub_tools: Vec::new(),
            stdin: Box::new(std::io::empty()),
            stdout: Box::new(std::io::sink()),
            stderr: Box::new(std::io::sink()),
            exec: Runner::default_exec(),
        }
        .trust_path()
    };
    let codex_trust = |bin: &Path, db_path: &Path| -> Result<Vec<u8>, InstallError> {
        let r = Runner {
            supervised: false,
            binary: bin.to_path_buf(),
            db_path: db_path.to_path_buf(),
            config_path: PathBuf::new(),
            hub_tools: Vec::new(),
            stdin: Box::new(std::io::empty()),
            stdout: Box::new(std::io::sink()),
            stderr: Box::new(std::io::sink()),
            exec: Runner::default_exec(),
        };
        Ok(r.codex_trust()?)
    };

    let adapters = InstallAdapters {
        shell_command: &shell_command,
        hook_command: &hook_command,
        codex_hook_hash: &codex_hook_hash,
        trust_path: &trust_path,
        codex_trust: &codex_trust,
    };
    install_with(home, binary, db, now, diff, &adapters)
}

pub(crate) fn install_with(
    home: &Path,
    binary: &Path,
    db: &Path,
    now: Timestamp,
    diff: Option<&mut dyn Write>,
    adapters: &InstallAdapters<'_>,
) -> Result<InstallReport, InstallError> {
    let home = abs_path(home)?;
    let dry = diff.is_some();
    let root = install_root(&home, dry)?;
    let binary_str = binary.to_string_lossy();

    let (mut changes, notices) = plan(root.as_deref(), &home, &binary_str, adapters)?;
    for c in &mut changes {
        c.root = root.clone();
        c.base = home.clone();
    }

    let trust_full = abs_path(&(adapters.trust_path)(binary, db))?;
    let mut trust = match trust_full.strip_prefix(&home) {
        Ok(rel) if !rel.as_os_str().is_empty() => Change {
            root: root.clone(),
            base: home.clone(),
            path: rel.to_string_lossy().into_owned(),
            kind: ChangeKind::File {
                before: None,
                after: Vec::new(),
                mode: 0o600,
            },
        },
        _ => {
            let base = trust_full
                .parent()
                .ok_or_else(|| InstallError::Message("trust path has no parent".to_string()))?
                .to_path_buf();
            let file_name = trust_full
                .file_name()
                .ok_or_else(|| InstallError::Message("trust path has no file name".to_string()))?
                .to_string_lossy()
                .into_owned();
            let trust_root = install_root(&base, dry)?;
            Change {
                root: trust_root,
                base,
                path: file_name,
                kind: ChangeKind::File {
                    before: None,
                    after: Vec::new(),
                    mode: 0o600,
                },
            }
        }
    };

    trust.read()?;
    let trust_after = (adapters.codex_trust)(binary, db)?;
    let trust_changed = match &mut trust.kind {
        ChangeKind::File { before, after, .. } => {
            *after = trust_after;
            before.as_deref() != Some(after.as_slice())
        }
        ChangeKind::Symlink { .. } => false,
    };
    if trust_changed {
        changes.push(trust);
    }

    let links = changes
        .iter()
        .filter_map(|c| match &c.kind {
            ChangeKind::Symlink { display_target, .. } => Some(CreatedLink {
                link: c.base.join(&c.path),
                target: c.base.join(display_target),
            }),
            ChangeKind::File { .. } => None,
        })
        .collect();
    let report = InstallReport { links, notices };

    if let Some(out) = diff {
        for c in &changes {
            c.write_diff(&c.base, out)
                .map_err(|e| InstallError::Message(format!("show diff for {}: {e}", c.path)))?;
        }
        report
            .write_notices(out)
            .map_err(|e| InstallError::Message(format!("show notice: {e}")))?;
        return Ok(report);
    }

    // Keep the originals before publishing any replacements.
    let stamp = format_utc_stamp(now);
    for c in &changes {
        let ChangeKind::File {
            before: Some(ref before),
            mode,
            ..
        } = c.kind
        else {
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
    }
    publish_all(&changes)?;
    Ok(report)
}

pub(crate) fn publish_all(changes: &[Change]) -> Result<(), InstallError> {
    for (i, c) in changes.iter().enumerate() {
        if let Err(e) = c.publish() {
            let mut msg = format!("install {}: {e}", c.path);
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

fn install_root(dir: &Path, dry: bool) -> Result<Option<Arc<Dir>>, InstallError> {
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

fn install_paths(root: Option<&Dir>) -> Result<Vec<String>, InstallError> {
    let mut paths = vec![
        format!(".claude/{}", skills::SKILL_PATH),
        CLAUDE_SETTINGS.to_string(),
        DISPATCH.to_string(),
    ];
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
                paths.push(format!("{dir}/{}", skills::SKILL_PATH));
                paths.extend(files.iter().map(|s| (*s).to_string()));
            }
        }
    }
    Ok(paths)
}

fn plan(
    root: Option<&Dir>,
    home: &Path,
    binary: &str,
    adapters: &InstallAdapters<'_>,
) -> Result<(Vec<Change>, Vec<String>), InstallError> {
    let paths = install_paths(root)?;
    let skill = skills::paceyard_skill().as_bytes().to_vec();
    let codex_guard = hooks::guard_group(
        binary,
        guard::CODEX_MATCHER,
        "guard codex",
        adapters.shell_command,
    );
    let mut index = 0usize;
    let mut changes = Vec::new();

    for path in paths {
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
        if let Some(r) = root {
            c.read_from(r)
                .map_err(|e| InstallError::Message(format!("read {path}: {e}")))?;
        }
        let before_opt = match &c.kind {
            ChangeKind::File { before, .. } => before.as_deref(),
            ChangeKind::Symlink { .. } => None,
        };
        let before = before_opt.unwrap_or_default();
        let merged = match path.as_str() {
            DISPATCH => Ok(merge_dispatch(before_opt)),
            CLAUDE_SETTINGS => hooks::merge_claude_hook(
                before,
                binary,
                adapters.shell_command,
                adapters.hook_command,
            ),
            AGY_SERVER => agy::merge_agy_server(before, binary),
            AGY_HOOKS => {
                let agy_guard = hooks::guard_group(
                    binary,
                    guard::AGY_MATCHER,
                    "guard agy",
                    adapters.shell_command,
                );
                hooks::merge_hook(before, "paceyard-guard", "PreToolUse", &agy_guard)
                    .map(|(data, _)| data)
            }
            AGY_SETTINGS => agy::merge_agy_permissions(before),
            p if p == codex::CODEX_HOOKS => {
                hooks::merge_hook(before, "hooks", "PreToolUse", &codex_guard).map(|(data, idx)| {
                    index = idx;
                    data
                })
            }
            CODEX_CONFIG => codex::merge_codex_config(
                before,
                home,
                binary,
                &codex_guard,
                index,
                adapters.codex_hook_hash,
            ),
            _ => Ok(skill.clone()),
        }
        .map_err(|e| InstallError::Message(format!("merge {path}: {e}")))?;

        let changed = match &mut c.kind {
            ChangeKind::File { before, after, .. } => {
                *after = merged;
                before.as_deref() != Some(after.as_slice())
            }
            ChangeKind::Symlink { .. } => false,
        };
        if changed {
            changes.push(c);
        }
    }

    let (link_changes, notices) = plan_instructions_links(root, home)?;
    changes.extend(link_changes);
    Ok((changes, notices))
}

fn plan_instructions_links(
    root: Option<&Dir>,
    home: &Path,
) -> Result<(Vec<Change>, Vec<String>), InstallError> {
    let mut changes = Vec::new();
    let mut notices = Vec::new();

    for target in INSTRUCTIONS_TARGETS {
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

        let Some(r) = root else {
            // Links are created on Unix only; elsewhere the user links it by hand.
            if cfg!(unix) {
                changes.push(new_dispatch_link(target.path));
            } else {
                notices.push(instructions_notice(home, target));
            }
            continue;
        };

        check_parent_dirs(r, target.path)
            .map_err(|e| InstallError::Message(format!("read {}: {e}", target.path)))?;

        match r.symlink_metadata(target.path) {
            Err(e) if e.kind() == ErrorKind::NotFound => {
                // Links are created on Unix only; elsewhere the user links it by hand.
                if cfg!(unix) {
                    changes.push(new_dispatch_link(target.path));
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
                let data = r
                    .read(target.path)
                    .map_err(|e| InstallError::Message(format!("read {}: {e}", target.path)))?;
                if !file_already_loads_dispatch(&data, target.style) {
                    notices.push(instructions_notice(home, target));
                }
            }
            Ok(_) => {
                notices.push(instructions_notice(home, target));
            }
        }
    }

    Ok((changes, notices))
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
    if text.contains(DISPATCH_START) {
        return true;
    }
    matches!(style, InstructionsStyle::Import)
        && text.lines().any(|line| line.trim() == DISPATCH_IMPORT_LINE)
}

fn instructions_notice(home: &Path, target: &InstructionsTarget) -> String {
    let path = home.join(target.path);
    let shared = home.join(DISPATCH);
    match target.style {
        InstructionsStyle::Import => format!(
            "{} already exists; add `{DISPATCH_IMPORT_LINE}` to it on its own line so {} reads the shared Paceyard dispatch instructions",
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

fn check_parent_dirs(root: &Dir, path: &str) -> Result<(), InstallError> {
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

    pub(crate) fn publish(&self) -> Result<(), InstallError> {
        let root = self
            .root
            .as_ref()
            .ok_or_else(|| InstallError::Message("missing root handle".to_string()))?;
        check_parent_dirs(root, &self.path)?;
        let path_obj = Path::new(&self.path);
        let dir = path_obj.parent().unwrap_or_else(|| Path::new(""));
        if !dir.as_os_str().is_empty() {
            let mut db = DirBuilder::new();
            db.recursive(true);
            #[cfg(unix)]
            db.mode(0o700);
            root.create_dir_with(dir, &db)?;
        }
        match &self.kind {
            ChangeKind::File { after, mode, .. } => {
                let temp_name = format!(".paceyard-{}.tmp", random_token());
                let temp_path = if dir.as_os_str().is_empty() {
                    PathBuf::from(&temp_name)
                } else {
                    dir.join(&temp_name)
                };
                let temp_str = temp_path.to_string_lossy().into_owned();
                write_new(root, &temp_str, after, *mode)?;
                let res = root.rename(&temp_str, root, &self.path);
                if res.is_err() {
                    let _ = root.remove_file(&temp_str);
                }
                Ok(res?)
            }
            ChangeKind::Symlink { target, .. } => Ok(root.symlink(target, &self.path)?),
        }
    }

    fn restore(&self) -> Result<(), InstallError> {
        let root = self
            .root
            .as_ref()
            .ok_or_else(|| InstallError::Message("missing root handle".to_string()))?;
        match &self.kind {
            ChangeKind::File { before: None, .. } => Ok(root.remove_file(&self.path)?),
            ChangeKind::File {
                before: Some(before),
                mode,
                ..
            } => {
                let copy = Change {
                    root: self.root.clone(),
                    base: self.base.clone(),
                    path: self.path.clone(),
                    kind: ChangeKind::File {
                        before: None,
                        after: before.clone(),
                        mode: *mode,
                    },
                };
                copy.publish()
            }
            ChangeKind::Symlink { target, .. } => match root.symlink_metadata(&self.path) {
                // Remove only the link this install created, never one that
                // replaced it meanwhile, and never through a swapped parent.
                Ok(meta) if meta.file_type().is_symlink() => {
                    check_parent_dirs(root, &self.path)?;
                    if root.read_link_contents(&self.path)? != Path::new(target) {
                        return Err(InstallError::Message(format!(
                            "{}: changed during install, left in place",
                            self.path
                        )));
                    }
                    Ok(root.remove_file(&self.path)?)
                }
                Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
                Ok(_) => Err(InstallError::Message(format!(
                    "{}: expected symlink during rollback",
                    self.path
                ))),
                Err(e) => Err(e.into()),
            },
        }
    }
}

fn write_new(root: &Dir, name: &str, data: &[u8], mode: u32) -> Result<(), InstallError> {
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

fn merge_dispatch(before: Option<&[u8]>) -> Vec<u8> {
    // A delimited section lets upgrades preserve the surrounding routing rules.
    let section = format!(
        "{DISPATCH_START}\n## Paceyard run dispatch\n\n{}\n{DISPATCH_END}",
        skills::dispatch_section()
    );
    let mut text = before
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .unwrap_or_default();
    if let Some((start, tail)) = text.split_once(DISPATCH_START)
        && let Some((_, end)) = tail.split_once(DISPATCH_END)
    {
        return format!("{start}{section}{end}").into_bytes();
    }
    if !text.is_empty() && !text.ends_with("\n\n") {
        text.push('\n');
        if !text.ends_with("\n\n") {
            text.push('\n');
        }
    }
    format!("{text}{section}\n").into_bytes()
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

fn format_utc_stamp(now: Timestamp) -> String {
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

fn random_token() -> String {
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
        let before = br#"{"hooks":{"PreToolUse":[{"matcher":"Agent|Task|Workflow","hooks":[{"type":"command","command":"/bin/paceyard guard","timeout":5,"async":true}]}]}}"#;
        let shell_cmd = |b: &str, a: &str| format!("{b} {a}");
        let want = hooks::guard_group("/bin/paceyard", "Agent|Task|Workflow", "guard", &shell_cmd);
        let (_, index) = merge_hook(before, "hooks", "PreToolUse", &want).expect("merge_hook");
        assert_eq!(index, 1);
    }
}

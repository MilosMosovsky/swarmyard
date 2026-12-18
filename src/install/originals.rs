//! One-time backup of global CLI instruction files, and reset back to them.
//!
//! Before Swarmyard changes anything for the first time, it snapshots the six
//! global instruction paths of Claude Code, Codex CLI, and Antigravity (plus
//! any file a symlink leads to) into `<state>/originals/`. Later syncs never
//! overwrite it, and uninstall never deletes it. Settings files are never
//! stored here because they may hold secrets.

use crate::install::manifest::{Area, Manifest, sha256_hex};
use crate::install::remove::{Outcome, remove_dispatch_block};
use crate::install::sync::SyncEnv;
use crate::install::{
    AGY_INSTRUCTIONS, CLAUDE_INSTRUCTIONS, CODEX_INSTRUCTIONS, CODEX_OVERRIDE, Change, ChangeKind,
    DISPATCH, DISPATCH_END, DISPATCH_START, EntryState, HOME_AGENTS, InstallError, abs_path,
    check_parent_dirs, format_utc_stamp, install_root, random_token, read_manifest, write_new,
};
use cap_std::ambient_authority;
use cap_std::fs::{Dir, DirBuilder};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

#[cfg(unix)]
use cap_std::fs::{DirBuilderExt, PermissionsExt};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as StdPermissionsExt;

pub(crate) const ORIGINALS_DIR: &str = "originals";
pub(crate) const INDEX_FILE: &str = "index.json";
pub(crate) const BEFORE_RESET_PREFIX: &str = "before-reset-";

/// The six global instruction paths across Claude Code, Codex, and Antigravity.
pub(crate) const GLOBAL_INSTRUCTIONS: &[&str] = &[
    CLAUDE_INSTRUCTIONS,
    CODEX_INSTRUCTIONS,
    CODEX_OVERRIDE,
    AGY_INSTRUCTIONS,
    HOME_AGENTS,
    DISPATCH,
];

/// How one instruction file compares to the original saved before Swarmyard's first install.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OriginalState {
    Same,
    Changed,
    Removed,
    Added,
}

impl OriginalState {
    pub fn as_str(self) -> &'static str {
        match self {
            OriginalState::Same => "same",
            OriginalState::Changed => "changed",
            OriginalState::Removed => "removed",
            OriginalState::Added => "added",
        }
    }
}

/// Summary of one tracked global instruction file relative to its saved original.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OriginalFile {
    pub path: String,
    pub state: OriginalState,
    pub lines_added: usize,
    pub lines_removed: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct OriginalsIndex {
    pub(crate) version: u32,
    pub(crate) created_at: Timestamp,
    pub(crate) entries: Vec<OriginalEntry>,
    #[serde(default)]
    pub(crate) targets: Vec<TargetRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct OriginalEntry {
    pub(crate) path: String,
    #[serde(flatten)]
    pub(crate) kind: EntryKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum EntryKind {
    Missing,
    File {
        mode: u32,
        sha256: String,
        stored: String,
        #[serde(default)]
        had_swarmyard_block: bool,
    },
    Symlink {
        target: String,
        /// Either a tracked relative path (in `entries`) or a canonical absolute path (in `targets`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        leads_to: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct TargetRecord {
    pub(crate) path: String,
    pub(crate) mode: u32,
    pub(crate) sha256: String,
    pub(crate) stored: String,
    #[serde(default)]
    pub(crate) had_swarmyard_block: bool,
}

/// One resolved instruction item loaded from `<state>/originals/`, ready for comparison or reset.
#[derive(Debug, Clone)]
pub(crate) struct LoadedItem {
    /// Display path (`~/...` for home paths, or absolute path for external symlink targets).
    pub(crate) display_path: String,
    /// Where the file lives on disk (home-relative or external absolute).
    pub(crate) location: ItemLocation,
    /// Stable filename inside `before-reset-<time>/` if this item is backed up before reset.
    pub(crate) backup_name: String,
    /// What restoring the original produces (with any older Swarmyard block stripped).
    pub(crate) desired: EntryState,
}

#[derive(Debug, Clone)]
pub(crate) enum ItemLocation {
    Home(String),
    External(PathBuf),
}

pub(crate) struct LoadedOriginals {
    pub(crate) dir: PathBuf,
    pub(crate) items: Vec<LoadedItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BeforeResetIndex {
    version: u32,
    created_at: Timestamp,
    entries: Vec<BeforeResetEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BeforeResetEntry {
    path: String,
    kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stored: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target: Option<String>,
}

pub(crate) struct BeforeResetItem {
    pub(crate) display_path: String,
    pub(crate) backup_name: String,
    pub(crate) state: EntryState,
}

pub(crate) struct ResetAction {
    pub(crate) change: Change,
    pub(crate) summary: String,
    /// Home-relative path if this reset supersedes a normal-removal change.
    pub(crate) supersedes_home_path: Option<String>,
}

pub(crate) struct ResetPlan {
    pub(crate) actions: Vec<ResetAction>,
    pub(crate) backups: Vec<BeforeResetItem>,
}

/// Whether `data` contains a complete Swarmyard dispatch marker block.
pub(crate) fn has_dispatch_block(data: &[u8]) -> bool {
    let text = String::from_utf8_lossy(data);
    text.split_once(DISPATCH_START)
        .is_some_and(|(_, tail)| tail.contains(DISPATCH_END))
}

/// Strips every Swarmyard dispatch marker block from `data`.
/// Returns `None` when the file held only our block and nothing else.
pub(crate) fn strip_dispatch_blocks(data: &[u8], created_by_us: bool) -> Option<Vec<u8>> {
    let mut cur = data.to_vec();
    loop {
        let text = String::from_utf8_lossy(&cur).into_owned();
        match remove_dispatch_block(&text, created_by_us) {
            Outcome::Keep => return Some(cur),
            Outcome::Delete => return None,
            Outcome::Write(next) => {
                if next == cur {
                    return Some(cur);
                }
                cur = next;
            }
        }
    }
}

fn stored_name_for_rel(rel: &str) -> String {
    rel.trim_start_matches('.').replace('/', "-")
}

fn stored_name_for_external(index: usize, path: &Path) -> String {
    let base = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("instructions.md");
    let clean: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let clean = clean.trim_start_matches('.');
    let clean = if clean.is_empty() {
        "instructions.md"
    } else {
        clean
    };
    format!("target-{index}-{clean}")
}

fn display_external(home: &Path, path: &Path) -> String {
    let canon_home = std::fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
    if let Ok(rel) = path.strip_prefix(&canon_home)
        && !rel.as_os_str().is_empty()
    {
        return format!("~/{}", rel.display());
    }
    if let Ok(rel) = path.strip_prefix(home)
        && !rel.as_os_str().is_empty()
    {
        return format!("~/{}", rel.display());
    }
    path.display().to_string()
}

/// Saves untouched copies of all six global instruction files (and any symlink
/// targets they lead to) into `<state>/originals/`, once only.
///
/// If `<state>/originals/index.json` already exists, nothing is touched.
/// If any read or write fails, partially written backup files are removed and
/// an error is returned so that nothing gets installed.
pub(crate) fn capture_if_missing(
    home: &Path,
    home_root: &Dir,
    state_dir: &Path,
    now: Timestamp,
) -> Result<(), InstallError> {
    // Check read-only first so a read failure below never leaves an empty state folder behind.
    let mut orig_dir_existed = false;
    if let Some(existing_state) = install_root(state_dir, true)? {
        match existing_state.symlink_metadata(ORIGINALS_DIR) {
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => {
                return Err(InstallError::Message(format!(
                    "inspect {ORIGINALS_DIR}: {e}"
                )));
            }
            Ok(meta) => {
                if !meta.is_dir() {
                    return Err(InstallError::Message(format!(
                        "{} is not a plain directory",
                        state_dir.join(ORIGINALS_DIR).display()
                    )));
                }
                orig_dir_existed = true;
                let dir = existing_state.open_dir(ORIGINALS_DIR).map_err(|e| {
                    InstallError::Message(format!(
                        "open {}: {e}",
                        state_dir.join(ORIGINALS_DIR).display()
                    ))
                })?;
                match dir.symlink_metadata(INDEX_FILE) {
                    Ok(m) if m.is_file() => return Ok(()),
                    Ok(_) => {
                        return Err(InstallError::Message(format!(
                            "{} is not a regular file",
                            state_dir.join(ORIGINALS_DIR).join(INDEX_FILE).display()
                        )));
                    }
                    Err(e) if e.kind() == ErrorKind::NotFound => {}
                    Err(e) => {
                        return Err(InstallError::Message(format!(
                            "inspect {}: {e}",
                            state_dir.join(ORIGINALS_DIR).join(INDEX_FILE).display()
                        )));
                    }
                }
            }
        }
    }

    // Read everything in memory before creating or writing anything under `originals/`.
    let mut tracked_canon: HashMap<PathBuf, &'static str> = HashMap::new();
    let mut blobs: Vec<(String, Vec<u8>)> = Vec::new();
    let mut pending_links: Vec<(&'static str, String)> = Vec::new();
    let mut entries_by_path: BTreeMap<&'static str, OriginalEntry> = BTreeMap::new();

    for &rel in GLOBAL_INSTRUCTIONS {
        check_parent_dirs(home_root, rel)?;
        match home_root.symlink_metadata(rel) {
            Err(e) if e.kind() == ErrorKind::NotFound => {
                entries_by_path.insert(
                    rel,
                    OriginalEntry {
                        path: rel.to_string(),
                        kind: EntryKind::Missing,
                    },
                );
            }
            Err(e) => {
                return Err(InstallError::Message(format!(
                    "inspect ~/{rel} for originals backup: {e}"
                )));
            }
            Ok(meta) if meta.file_type().is_symlink() => {
                let raw_target = home_root.read_link_contents(rel).map_err(|e| {
                    InstallError::Message(format!("read symlink ~/{rel} for originals backup: {e}"))
                })?;
                let target_str = raw_target
                    .to_str()
                    .ok_or_else(|| {
                        InstallError::Message(format!("symlink ~/{rel} target is not valid UTF-8"))
                    })?
                    .to_string();
                pending_links.push((rel, target_str));
            }
            Ok(meta) if meta.is_file() => {
                let data = home_root.read(rel).map_err(|e| {
                    InstallError::Message(format!("read ~/{rel} for originals backup: {e}"))
                })?;
                let mode = file_mode(&meta);
                let stored = stored_name_for_rel(rel);
                let sha256 = sha256_hex(&data);
                let had_swarmyard_block = has_dispatch_block(&data);
                if let Ok(canon) = std::fs::canonicalize(home.join(rel)) {
                    tracked_canon.insert(canon, rel);
                }
                blobs.push((stored.clone(), data));
                entries_by_path.insert(
                    rel,
                    OriginalEntry {
                        path: rel.to_string(),
                        kind: EntryKind::File {
                            mode,
                            sha256,
                            stored,
                            had_swarmyard_block,
                        },
                    },
                );
            }
            Ok(_) => {
                return Err(InstallError::Message(format!(
                    "back up ~/{rel}: expected a regular file or symlink"
                )));
            }
        }
    }

    let mut targets: Vec<TargetRecord> = Vec::new();
    let mut external_seen: HashMap<PathBuf, String> = HashMap::new();

    for (rel, target_str) in pending_links {
        let leads_to = match resolve_symlink_file(&home.join(rel), &target_str)? {
            None => None,
            Some(canon) => {
                if let Some(&tracked_rel) = tracked_canon.get(&canon) {
                    Some(tracked_rel.to_string())
                } else if let Some(existing_key) = external_seen.get(&canon) {
                    Some(existing_key.clone())
                } else {
                    let canon_str = canon
                        .to_str()
                        .ok_or_else(|| {
                            InstallError::Message(format!(
                                "symlink ~/{rel} resolves to a non-UTF-8 path"
                            ))
                        })?
                        .to_string();
                    let (data, mode) = read_regular_external(&canon)?;
                    let stored = stored_name_for_external(targets.len(), &canon);
                    let sha256 = sha256_hex(&data);
                    let had_swarmyard_block = has_dispatch_block(&data);
                    blobs.push((stored.clone(), data));
                    targets.push(TargetRecord {
                        path: canon_str.clone(),
                        mode,
                        sha256,
                        stored,
                        had_swarmyard_block,
                    });
                    external_seen.insert(canon, canon_str.clone());
                    Some(canon_str)
                }
            }
        };
        entries_by_path.insert(
            rel,
            OriginalEntry {
                path: rel.to_string(),
                kind: EntryKind::Symlink {
                    target: target_str,
                    leads_to,
                },
            },
        );
    }

    // Preserve the canonical GLOBAL_INSTRUCTIONS order in the index.
    let entries: Vec<OriginalEntry> = GLOBAL_INSTRUCTIONS
        .iter()
        .filter_map(|rel| entries_by_path.remove(rel))
        .collect();
    let index = OriginalsIndex {
        version: 1,
        created_at: now,
        entries,
        targets,
    };
    let mut index_bytes = serde_json::to_vec_pretty(&index)
        .map_err(|e| InstallError::Message(format!("encode originals index: {e}")))?;
    index_bytes.push(b'\n');

    let state_root = install_root(state_dir, false)?
        .ok_or_else(|| InstallError::Message("open state directory".to_string()))?;

    if !orig_dir_existed {
        let mut db = DirBuilder::new();
        #[cfg(unix)]
        db.mode(0o700);
        state_root
            .create_dir_with(ORIGINALS_DIR, &db)
            .map_err(|e| {
                InstallError::Message(format!(
                    "create {}: {e}",
                    state_dir.join(ORIGINALS_DIR).display()
                ))
            })?;
    }
    let orig_dir = match state_root.open_dir(ORIGINALS_DIR) {
        Ok(d) => d,
        Err(e) => {
            if !orig_dir_existed {
                let _ = state_root.remove_dir(ORIGINALS_DIR);
            }
            return Err(InstallError::Message(format!(
                "open {}: {e}",
                state_dir.join(ORIGINALS_DIR).display()
            )));
        }
    };

    let mut written: Vec<String> = Vec::new();
    let write_res: Result<(), InstallError> = (|| {
        for (name, data) in &blobs {
            write_new(&orig_dir, name, data, 0o600)
                .map_err(|e| InstallError::Message(format!("write originals copy {name}: {e}")))?;
            written.push(name.clone());
        }
        let tmp = format!(".index-{}.tmp", random_token());
        write_new(&orig_dir, &tmp, &index_bytes, 0o600)
            .map_err(|e| InstallError::Message(format!("write originals index: {e}")))?;
        if let Err(e) = orig_dir.rename(&tmp, &orig_dir, INDEX_FILE) {
            let _ = orig_dir.remove_file(&tmp);
            return Err(InstallError::Message(format!(
                "publish originals index: {e}"
            )));
        }
        Ok(())
    })();

    if let Err(e) = write_res {
        for name in written {
            let _ = orig_dir.remove_file(&name);
        }
        drop(orig_dir);
        if !orig_dir_existed {
            let _ = state_root.remove_dir(ORIGINALS_DIR);
        }
        return Err(e);
    }
    Ok(())
}

/// Resolves a symlink to its canonical regular-file target, or `None` if it
/// dangles or points to a non-file (such as a directory).
fn resolve_symlink_file(
    link_path: &Path,
    raw_target: &str,
) -> Result<Option<PathBuf>, InstallError> {
    // macOS resolves `file/` to `file`, even though opening it fails with ENOTDIR.
    if raw_target.ends_with('/') || raw_target.ends_with("/.") {
        return Ok(None);
    }
    match std::fs::canonicalize(link_path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(InstallError::Message(format!(
            "resolve symlink {} for originals backup: {e}",
            link_path.display()
        ))),
        Ok(canon) => match std::fs::symlink_metadata(&canon) {
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(InstallError::Message(format!(
                "inspect symlink target {}: {e}",
                canon.display()
            ))),
            Ok(meta) if meta.is_file() => Ok(Some(canon)),
            Ok(_) => Ok(None),
        },
    }
}

fn read_regular_external(canon: &Path) -> Result<(Vec<u8>, u32), InstallError> {
    let parent = canon.parent().ok_or_else(|| {
        InstallError::Message(format!("path {} has no parent directory", canon.display()))
    })?;
    let name = canon.file_name().ok_or_else(|| {
        InstallError::Message(format!("path {} has no file name", canon.display()))
    })?;
    let dir = Dir::open_ambient_dir(parent, ambient_authority()).map_err(|e| {
        InstallError::Message(format!(
            "open parent of {} for originals backup: {e}",
            canon.display()
        ))
    })?;
    let meta = dir.symlink_metadata(name).map_err(|e| {
        InstallError::Message(format!(
            "inspect {} for originals backup: {e}",
            canon.display()
        ))
    })?;
    if !meta.is_file() {
        return Err(InstallError::Message(format!(
            "back up {}: expected a regular file",
            canon.display()
        )));
    }
    let data = dir.read(name).map_err(|e| {
        InstallError::Message(format!(
            "read {} for originals backup: {e}",
            canon.display()
        ))
    })?;
    Ok((data, file_mode(&meta)))
}

fn file_mode(meta: &cap_std::fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        meta.permissions().mode() & 0o777
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        0o600
    }
}

fn std_file_mode(meta: &std::fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        meta.permissions().mode() & 0o777
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        0o600
    }
}

/// Validates that a stored filename from `index.json` stays inside `originals/`.
fn check_plain_name(name: &str) -> Result<(), InstallError> {
    let mut comps = Path::new(name).components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(_)), None) => Ok(()),
        _ => Err(InstallError::Message(format!(
            "invalid stored filename in originals index: {name}"
        ))),
    }
}

fn read_verified_blob(
    orig_dir: &Dir,
    stored: &str,
    expected_sha: &str,
) -> Result<Vec<u8>, InstallError> {
    check_plain_name(stored)?;
    let meta = orig_dir
        .symlink_metadata(stored)
        .map_err(|e| InstallError::Message(format!("inspect originals copy {stored}: {e}")))?;
    if !meta.is_file() {
        return Err(InstallError::Message(format!(
            "originals copy {stored} is not a regular file"
        )));
    }
    let data = orig_dir
        .read(stored)
        .map_err(|e| InstallError::Message(format!("read originals copy {stored}: {e}")))?;
    if sha256_hex(&data) != expected_sha {
        return Err(InstallError::Message(format!(
            "originals copy {stored} does not match its recorded checksum"
        )));
    }
    Ok(data)
}

/// Loads `<state>/originals/` if present. Returns `Ok(None)` when the folder or
/// index does not exist (an installation from before originals existed).
pub(crate) fn load_originals(
    home: &Path,
    state_dir: &Path,
) -> Result<Option<LoadedOriginals>, InstallError> {
    let dir_path = state_dir.join(ORIGINALS_DIR);
    let meta = match std::fs::symlink_metadata(&dir_path) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(InstallError::Message(format!(
                "inspect {}: {e}",
                dir_path.display()
            )));
        }
        Ok(m) => m,
    };
    if !meta.is_dir() {
        return Err(InstallError::Message(format!(
            "{} is not a plain directory",
            dir_path.display()
        )));
    }
    let orig_dir = Dir::open_ambient_dir(&dir_path, ambient_authority())
        .map_err(|e| InstallError::Message(format!("open {}: {e}", dir_path.display())))?;
    match orig_dir.symlink_metadata(INDEX_FILE) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(InstallError::Message(format!(
                "inspect {}: {e}",
                dir_path.join(INDEX_FILE).display()
            )));
        }
        Ok(m) if !m.is_file() => {
            return Err(InstallError::Message(format!(
                "{} is not a regular file",
                dir_path.join(INDEX_FILE).display()
            )));
        }
        Ok(_) => {}
    }
    let raw = orig_dir.read(INDEX_FILE).map_err(|e| {
        InstallError::Message(format!("read {}: {e}", dir_path.join(INDEX_FILE).display()))
    })?;
    let index: OriginalsIndex = serde_json::from_slice(&raw).map_err(|e| {
        InstallError::Message(format!(
            "parse {}: {e}",
            dir_path.join(INDEX_FILE).display()
        ))
    })?;
    if index.version != 1 {
        return Err(InstallError::Message(format!(
            "unsupported originals index version {}",
            index.version
        )));
    }

    let mut items = Vec::with_capacity(index.entries.len() + index.targets.len());
    for entry in &index.entries {
        let desired = match &entry.kind {
            EntryKind::Missing => EntryState::Missing,
            EntryKind::Symlink { target, .. } => EntryState::Symlink {
                target: target.clone(),
            },
            EntryKind::File {
                mode,
                sha256,
                stored,
                had_swarmyard_block,
            } => {
                let raw = read_verified_blob(&orig_dir, stored, sha256)?;
                if *had_swarmyard_block {
                    match strip_dispatch_blocks(&raw, false) {
                        Some(cleaned) => EntryState::File {
                            data: cleaned,
                            mode: *mode,
                        },
                        None => EntryState::Missing,
                    }
                } else {
                    EntryState::File {
                        data: raw,
                        mode: *mode,
                    }
                }
            }
        };
        items.push(LoadedItem {
            display_path: format!("~/{}", entry.path),
            location: ItemLocation::Home(entry.path.clone()),
            backup_name: stored_name_for_rel(&entry.path),
            desired,
        });
    }

    for (idx, target) in index.targets.iter().enumerate() {
        let raw = read_verified_blob(&orig_dir, &target.stored, &target.sha256)?;
        let desired = if target.had_swarmyard_block {
            match strip_dispatch_blocks(&raw, false) {
                Some(cleaned) => EntryState::File {
                    data: cleaned,
                    mode: target.mode,
                },
                None => EntryState::Missing,
            }
        } else {
            EntryState::File {
                data: raw,
                mode: target.mode,
            }
        };
        let path = PathBuf::from(&target.path);
        items.push(LoadedItem {
            display_path: display_external(home, &path),
            location: ItemLocation::External(path.clone()),
            backup_name: stored_name_for_external(idx, &path),
            desired,
        });
    }

    Ok(Some(LoadedOriginals {
        dir: dir_path,
        items,
    }))
}

/// Reads the current on-disk state of one tracked item without following a leaf symlink.
pub(crate) fn read_current_entry(
    home_root: Option<&Dir>,
    location: &ItemLocation,
) -> Result<EntryState, InstallError> {
    match location {
        ItemLocation::Home(rel) => {
            let Some(root) = home_root else {
                return Ok(EntryState::Missing);
            };
            check_parent_dirs(root, rel)?;
            match root.symlink_metadata(rel) {
                Err(e) if e.kind() == ErrorKind::NotFound => Ok(EntryState::Missing),
                Err(e) => Err(InstallError::Message(format!("inspect ~/{rel}: {e}"))),
                Ok(meta) if meta.file_type().is_symlink() => {
                    let target = root
                        .read_link_contents(rel)
                        .map_err(|e| InstallError::Message(format!("read link ~/{rel}: {e}")))?
                        .to_string_lossy()
                        .into_owned();
                    Ok(EntryState::Symlink { target })
                }
                Ok(meta) if meta.is_file() => {
                    let data = root
                        .read(rel)
                        .map_err(|e| InstallError::Message(format!("read ~/{rel}: {e}")))?;
                    Ok(EntryState::File {
                        data,
                        mode: file_mode(&meta),
                    })
                }
                Ok(_) => Err(InstallError::Message(format!(
                    "~/{rel} is neither a regular file nor a symlink"
                ))),
            }
        }
        ItemLocation::External(path) => match std::fs::symlink_metadata(path) {
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(EntryState::Missing),
            Err(e) => Err(InstallError::Message(format!(
                "inspect {}: {e}",
                path.display()
            ))),
            Ok(meta) if meta.file_type().is_symlink() => {
                let target = std::fs::read_link(path)
                    .map_err(|e| {
                        InstallError::Message(format!("read link {}: {e}", path.display()))
                    })?
                    .to_string_lossy()
                    .into_owned();
                Ok(EntryState::Symlink { target })
            }
            Ok(meta) if meta.is_file() => {
                let data = std::fs::read(path)
                    .map_err(|e| InstallError::Message(format!("read {}: {e}", path.display())))?;
                Ok(EntryState::File {
                    data,
                    mode: std_file_mode(&meta),
                })
            }
            Ok(_) => Err(InstallError::Message(format!(
                "{} is neither a regular file nor a symlink",
                path.display()
            ))),
        },
    }
}

/// Projects what one tracked item looks like once Swarmyard's own active install
/// (its dispatch block in `DISPATCH` and links in `manifest.links`) is removed.
fn effective_without_swarmyard(
    location: &ItemLocation,
    cur: EntryState,
    home_root: Option<&Dir>,
    manifest: Option<&Manifest>,
) -> EntryState {
    let (ItemLocation::Home(rel), Some(manifest)) = (location, manifest) else {
        return cur;
    };
    if rel == DISPATCH
        && let EntryState::File { ref data, mode } = cur
    {
        if let Some(rec) = manifest.file(Area::Home, DISPATCH)
            && sha256_hex(data) == rec.after_sha
        {
            if !rec.existed {
                return EntryState::Missing;
            }
            if let (Some(root), Some(backup_name)) = (home_root, rec.backup.as_deref()) {
                let dir = Path::new(DISPATCH)
                    .parent()
                    .unwrap_or_else(|| Path::new(""));
                if let Ok(backup) = root.read(dir.join(backup_name))
                    && Some(sha256_hex(&backup)) == rec.before_sha
                {
                    return match strip_dispatch_blocks(&backup, false) {
                        Some(cleaned) => EntryState::File {
                            data: cleaned,
                            mode,
                        },
                        None => EntryState::Missing,
                    };
                }
            }
        }
        let created_by_us = manifest
            .file(Area::Home, DISPATCH)
            .is_some_and(|r| !r.existed);
        return match strip_dispatch_blocks(data, created_by_us) {
            Some(cleaned) => EntryState::File {
                data: cleaned,
                mode,
            },
            None => EntryState::Missing,
        };
    }
    if let EntryState::Symlink { ref target } = cur
        && manifest
            .links
            .iter()
            .any(|l| l.path == *rel && l.target == *target)
    {
        return EntryState::Missing;
    }
    // What sync added to the user's own file.
    if let EntryState::File { ref data, mode } = cur
        && manifest.file(Area::Home, rel).is_some()
    {
        let text = String::from_utf8_lossy(data);
        return EntryState::File {
            data: crate::install::without_dispatch(rel, &text).into_bytes(),
            mode,
        };
    }
    cur
}

/// Whether two entry states represent the same file or link (ignoring file mode
/// differences when bytes already match).
pub(crate) fn states_equal(a: &EntryState, b: &EntryState) -> bool {
    match (a, b) {
        (EntryState::Missing, EntryState::Missing) => true,
        (EntryState::File { data: d1, .. }, EntryState::File { data: d2, .. }) => d1 == d2,
        (EntryState::Symlink { target: t1 }, EntryState::Symlink { target: t2 }) => t1 == t2,
        _ => false,
    }
}

fn count_lines(data: &[u8]) -> usize {
    if data.is_empty() {
        return 0;
    }
    String::from_utf8_lossy(data).lines().count()
}

/// Counts `(lines_added, lines_removed)` from `old` to `new` using LCS over lines
/// (falling back to a multiset count only on huge inputs).
pub(crate) fn line_diff(old: &[u8], new: &[u8]) -> (usize, usize) {
    if old == new {
        return (0, 0);
    }
    let old_text = String::from_utf8_lossy(old);
    let new_text = String::from_utf8_lossy(new);
    let old_lines: Vec<&str> = old_text.lines().collect();
    let new_lines: Vec<&str> = new_text.lines().collect();

    let mut prefix = 0usize;
    let min_len = old_lines.len().min(new_lines.len());
    while prefix < min_len && old_lines[prefix] == new_lines[prefix] {
        prefix += 1;
    }
    let mut old_end = old_lines.len();
    let mut new_end = new_lines.len();
    while old_end > prefix && new_end > prefix && old_lines[old_end - 1] == new_lines[new_end - 1] {
        old_end -= 1;
        new_end -= 1;
    }

    let a = &old_lines[prefix..old_end];
    let b = &new_lines[prefix..new_end];
    if a.is_empty() || b.is_empty() {
        return (b.len(), a.len());
    }

    const MAX_DP_CELLS: usize = 2_000_000;
    if a.len().saturating_mul(b.len()) <= MAX_DP_CELLS {
        // Two-row LCS DP uses O(b.len()) memory.
        let mut prev = vec![0usize; b.len() + 1];
        let mut curr = vec![0usize; b.len() + 1];
        for &la in a {
            curr[0] = 0;
            for (j, &lb) in b.iter().enumerate() {
                curr[j + 1] = if la == lb {
                    prev[j] + 1
                } else {
                    prev[j + 1].max(curr[j])
                };
            }
            std::mem::swap(&mut prev, &mut curr);
        }
        let common = prev[b.len()];
        (b.len() - common, a.len() - common)
    } else {
        let mut counts: HashMap<&str, isize> = HashMap::new();
        for &l in a {
            *counts.entry(l).or_insert(0) += 1;
        }
        let mut common = 0usize;
        for &l in b {
            if let Some(c) = counts.get_mut(l)
                && *c > 0
            {
                *c -= 1;
                common += 1;
            }
        }
        (b.len() - common, a.len() - common)
    }
}

pub(crate) fn compare_entry(
    desired: &EntryState,
    current: &EntryState,
) -> (OriginalState, usize, usize) {
    if states_equal(desired, current) {
        return (OriginalState::Same, 0, 0);
    }
    match (desired, current) {
        (EntryState::Missing, EntryState::File { data, .. }) => {
            (OriginalState::Added, count_lines(data), 0)
        }
        (EntryState::Missing, EntryState::Symlink { .. }) => (OriginalState::Added, 0, 0),
        (EntryState::File { data, .. }, EntryState::Missing) => {
            (OriginalState::Removed, 0, count_lines(data))
        }
        (EntryState::Symlink { .. }, EntryState::Missing) => (OriginalState::Removed, 0, 0),
        (EntryState::File { data: orig, .. }, EntryState::File { data: cur, .. }) => {
            let (added, removed) = line_diff(orig, cur);
            (OriginalState::Changed, added, removed)
        }
        (EntryState::File { data: orig, .. }, EntryState::Symlink { .. }) => {
            (OriginalState::Changed, 0, count_lines(orig))
        }
        (EntryState::Symlink { .. }, EntryState::File { data: cur, .. }) => {
            (OriginalState::Changed, count_lines(cur), 0)
        }
        (EntryState::Symlink { .. }, EntryState::Symlink { .. }) => (OriginalState::Changed, 0, 0),
        (EntryState::Missing, EntryState::Missing) => (OriginalState::Same, 0, 0),
    }
}

/// Cheap, read-only status of every tracked global instruction file against the
/// original saved before Swarmyard's first install.
///
/// Returns an empty list when no originals backup exists (or cannot be read).
pub fn originals_status(env: &SyncEnv) -> Vec<OriginalFile> {
    let Ok(home) = abs_path(&env.home) else {
        return Vec::new();
    };
    let Ok(db_abs) = abs_path(&env.db) else {
        return Vec::new();
    };
    let Some(state_dir) = db_abs.parent() else {
        return Vec::new();
    };
    let Ok(Some(loaded)) = load_originals(&home, state_dir) else {
        return Vec::new();
    };
    let home_root = install_root(&home, true).ok().flatten();
    let manifest = read_manifest(state_dir);

    loaded
        .items
        .iter()
        .map(|item| {
            let current = match read_current_entry(home_root.as_deref(), &item.location) {
                Ok(entry) => effective_without_swarmyard(
                    &item.location,
                    entry,
                    home_root.as_deref(),
                    manifest.as_ref(),
                ),
                Err(_) => {
                    // An unreadable or unexpected entry differs from the saved original.
                    return OriginalFile {
                        path: item.display_path.clone(),
                        state: OriginalState::Changed,
                        lines_added: 0,
                        lines_removed: 0,
                    };
                }
            };
            let (state, lines_added, lines_removed) = compare_entry(&item.desired, &current);
            OriginalFile {
                path: item.display_path.clone(),
                state,
                lines_added,
                lines_removed,
            }
        })
        .collect()
}

/// Computes the post-normal-removal state of one tracked item without writing to disk.
fn post_normal_state(
    location: &ItemLocation,
    disk_before: &EntryState,
    normal_changes: &[Change],
) -> EntryState {
    if let ItemLocation::Home(rel) = location
        && let Some(c) = normal_changes.iter().find(|c| c.path == *rel)
    {
        return match &c.kind {
            ChangeKind::File { after, mode, .. } => EntryState::File {
                data: after.clone(),
                mode: *mode,
            },
            ChangeKind::Delete { .. } | ChangeKind::Unlink { .. } => EntryState::Missing,
            ChangeKind::Symlink { target, .. } => EntryState::Symlink {
                target: target.clone(),
            },
            ChangeKind::Replace { after, .. } => after.clone(),
        };
    }
    disk_before.clone()
}

/// Names of instruction files that still differ from their saved originals after
/// normal removal (used for the one-sentence hint at the end of normal uninstall).
pub(crate) fn differing_after_normal(
    loaded: &LoadedOriginals,
    home_root: &Dir,
    normal_changes: &[Change],
) -> Vec<String> {
    let mut out = Vec::new();
    for item in &loaded.items {
        let Ok(disk_before) = read_current_entry(Some(home_root), &item.location) else {
            out.push(item.display_path.clone());
            continue;
        };
        let post_normal = post_normal_state(&item.location, &disk_before, normal_changes);
        if !states_equal(&item.desired, &post_normal) {
            out.push(item.display_path.clone());
        }
    }
    out
}

/// Formats the one-sentence notice ending normal uninstall when instruction files
/// still differ from their saved originals.
pub(crate) fn format_differs_notice(paths: &[String]) -> String {
    let list = match paths {
        [] => return String::new(),
        [one] => one.clone(),
        [a, b] => format!("{a} and {b}"),
        many => {
            let (last, rest) = many.split_last().expect("non-empty");
            format!("{} and {last}", rest.join(", "))
        }
    };
    if paths.len() == 1 {
        format!(
            "{list} still differs from its original; run `swarmyard uninstall --reset-instructions` to put the original back."
        )
    } else {
        format!(
            "{list} still differ from their originals; run `swarmyard uninstall --reset-instructions` to put the originals back."
        )
    }
}

fn lines_added_phrase(added: usize, removed: usize) -> String {
    let added_part = if added == 1 {
        "1 line added since".to_string()
    } else {
        format!("{added} lines added since")
    };
    if removed > 0 {
        format!("{added_part}, {removed} removed")
    } else {
        added_part
    }
}

fn describe_reset(
    display_path: &str,
    desired: &EntryState,
    post_normal: &EntryState,
    lines_added: usize,
    lines_removed: usize,
) -> String {
    let counts = lines_added_phrase(lines_added, lines_removed);
    match (desired, post_normal) {
        (EntryState::File { .. }, EntryState::File { .. }) => {
            format!("Restore {display_path} to its original ({counts})")
        }
        (EntryState::File { .. }, EntryState::Missing) => {
            format!("Restore missing {display_path} from its original ({counts})")
        }
        (EntryState::File { .. }, EntryState::Symlink { .. }) => {
            format!("Replace link {display_path} with its original file ({counts})")
        }
        (EntryState::Missing, EntryState::File { .. }) => {
            format!("Remove {display_path}, which did not exist before Swarmyard ({counts})")
        }
        (EntryState::Missing, EntryState::Symlink { .. }) => {
            format!("Remove link {display_path}, which did not exist before Swarmyard ({counts})")
        }
        (EntryState::Symlink { target }, EntryState::File { .. }) => {
            format!("Replace {display_path} with its original link to {target} ({counts})")
        }
        (EntryState::Symlink { target }, EntryState::Missing) => {
            format!("Restore missing link {display_path} -> {target} ({counts})")
        }
        (EntryState::Symlink { target }, EntryState::Symlink { .. }) => {
            format!("Point link {display_path} back to {target} ({counts})")
        }
        (EntryState::Missing, EntryState::Missing) => String::new(),
    }
}

/// Plans all instruction resets needed after normal removal. Identical files are
/// left alone. Each reset `Change` records the true pre-uninstall disk state so
/// a mid-reset failure rolls back cleanly.
pub(crate) fn plan_reset(
    loaded: &LoadedOriginals,
    home: &Path,
    home_root: &Arc<Dir>,
    normal_changes: &[Change],
    dry: bool,
) -> Result<ResetPlan, InstallError> {
    let mut actions = Vec::new();
    let mut backups = Vec::new();

    for item in &loaded.items {
        let disk_before = read_current_entry(Some(home_root.as_ref()), &item.location)?;
        let post_normal = post_normal_state(&item.location, &disk_before, normal_changes);
        if states_equal(&item.desired, &post_normal) {
            continue;
        }
        let (_, lines_added, lines_removed) = compare_entry(&item.desired, &post_normal);
        let summary = describe_reset(
            &item.display_path,
            &item.desired,
            &post_normal,
            lines_added,
            lines_removed,
        );

        // Save anything present right before reset so user edits are never lost.
        if !matches!(post_normal, EntryState::Missing) {
            backups.push(BeforeResetItem {
                display_path: item.display_path.clone(),
                backup_name: item.backup_name.clone(),
                state: post_normal,
            });
        }

        let (root, base, path, supersedes_home_path) = match &item.location {
            ItemLocation::Home(rel) => {
                let supersedes = normal_changes
                    .iter()
                    .any(|c| c.base == home && c.path == *rel)
                    .then(|| rel.clone());
                (
                    Some(home_root.clone()),
                    home.to_path_buf(),
                    rel.clone(),
                    supersedes,
                )
            }
            ItemLocation::External(full) => {
                let parent = full
                    .parent()
                    .ok_or_else(|| {
                        InstallError::Message(format!(
                            "external path {} has no parent",
                            full.display()
                        ))
                    })?
                    .to_path_buf();
                let name = full
                    .file_name()
                    .ok_or_else(|| {
                        InstallError::Message(format!(
                            "external path {} has no file name",
                            full.display()
                        ))
                    })?
                    .to_string_lossy()
                    .into_owned();
                let ext_root = install_root(&parent, dry)?;
                (ext_root, parent, name, None)
            }
        };

        let change = Change {
            root,
            base,
            path,
            kind: ChangeKind::Replace {
                before: disk_before,
                after: item.desired.clone(),
                summary: summary.clone(),
            },
        };
        actions.push(ResetAction {
            change,
            summary,
            supersedes_home_path,
        });
    }

    Ok(ResetPlan { actions, backups })
}

/// Computes the dated folder path `<state>/before-reset-<UTC-stamp>/`.
pub(crate) fn before_reset_preview_path(state_dir: &Path, now: Timestamp) -> PathBuf {
    state_dir.join(format!("{BEFORE_RESET_PREFIX}{}", format_utc_stamp(now)))
}

/// Saves the present versions of instruction files about to be replaced or
/// deleted by `--reset-instructions` into `<state>/before-reset-<time>/`.
pub(crate) fn write_before_reset(
    state_dir: &Path,
    now: Timestamp,
    items: &[BeforeResetItem],
) -> Result<Option<PathBuf>, InstallError> {
    if items.is_empty() {
        return Ok(None);
    }
    let state_root = install_root(state_dir, false)?
        .ok_or_else(|| InstallError::Message("open state directory".to_string()))?;

    let base_name = format!("{BEFORE_RESET_PREFIX}{}", format_utc_stamp(now));
    let mut db = DirBuilder::new();
    #[cfg(unix)]
    db.mode(0o700);
    let folder_name = match state_root.create_dir_with(&base_name, &db) {
        Ok(()) => base_name,
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {
            let alt = format!("{base_name}-{}", random_token());
            state_root.create_dir_with(&alt, &db).map_err(|err| {
                InstallError::Message(format!("create {}: {err}", state_dir.join(&alt).display()))
            })?;
            alt
        }
        Err(e) => {
            return Err(InstallError::Message(format!(
                "create {}: {e}",
                state_dir.join(&base_name).display()
            )));
        }
    };

    let dir_path = state_dir.join(&folder_name);
    let backup_dir = match state_root.open_dir(&folder_name) {
        Ok(d) => d,
        Err(e) => {
            let _ = state_root.remove_dir(&folder_name);
            return Err(InstallError::Message(format!(
                "open {}: {e}",
                dir_path.display()
            )));
        }
    };

    let mut written = Vec::new();
    let mut entries = Vec::with_capacity(items.len());
    let res: Result<(), InstallError> = (|| {
        for item in items {
            match &item.state {
                EntryState::File { data, .. } => {
                    write_new(&backup_dir, &item.backup_name, data, 0o600).map_err(|e| {
                        InstallError::Message(format!(
                            "save {} before reset: {e}",
                            item.display_path
                        ))
                    })?;
                    written.push(item.backup_name.clone());
                    entries.push(BeforeResetEntry {
                        path: item.display_path.clone(),
                        kind: "file".to_string(),
                        stored: Some(item.backup_name.clone()),
                        target: None,
                    });
                }
                EntryState::Symlink { target } => {
                    entries.push(BeforeResetEntry {
                        path: item.display_path.clone(),
                        kind: "symlink".to_string(),
                        stored: None,
                        target: Some(target.clone()),
                    });
                }
                EntryState::Missing => {}
            }
        }
        let index = BeforeResetIndex {
            version: 1,
            created_at: now,
            entries,
        };
        let mut index_bytes = serde_json::to_vec_pretty(&index)
            .map_err(|e| InstallError::Message(format!("encode before-reset index: {e}")))?;
        index_bytes.push(b'\n');
        write_new(&backup_dir, INDEX_FILE, &index_bytes, 0o600)
            .map_err(|e| InstallError::Message(format!("write before-reset index: {e}")))?;
        written.push(INDEX_FILE.to_string());
        Ok(())
    })();

    if let Err(e) = res {
        for name in written {
            let _ = backup_dir.remove_file(&name);
        }
        drop(backup_dir);
        let _ = state_root.remove_dir(&folder_name);
        return Err(e);
    }

    Ok(Some(dir_path))
}

/// Removes a `before-reset-<time>/` folder created during a reset that rolled back.
pub(crate) fn remove_before_reset(dir: &Path) {
    let _ = std::fs::remove_dir_all(dir);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_diff_counts_insertions_and_deletions_accurately() {
        assert_eq!(line_diff(b"a\nb\n", b"a\nb\n"), (0, 0));
        assert_eq!(line_diff(b"a\nb\n", b"a\nb\nc\n"), (1, 0));
        assert_eq!(line_diff(b"a\nb\nc\n", b"a\nc\n"), (0, 1));
        assert_eq!(line_diff(b"a\nb\n", b"x\na\nb\ny\n"), (2, 0));
        assert_eq!(line_diff(b"a", b"a\nb\n"), (1, 0));
        assert_eq!(line_diff(b"", b"one\ntwo\n"), (2, 0));
        assert_eq!(line_diff(b"one\ntwo\n", b""), (0, 2));
    }
}

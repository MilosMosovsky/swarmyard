//! `swarmyard sync`: says whether each CLI's Swarmyard setup is in place, cheaply
//! enough to run on a timer. It reads files and a small cache; it never starts a
//! CLI, so a Codex trust hash it has not seen before is reported, not computed.

use crate::install::{
    CODEX_INSTRUCTIONS, DISPATCH, DISPATCH_END, DISPATCH_START, InstallAdapters, InstallError,
    McpAdd, McpState, Planned, SyncOptions, install_root, owner, plan, read_manifest,
};
use crate::installed::find_command;
use crate::runner;
use crate::trigger::Host;
use cap_std::fs::Dir;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

pub(crate) const CACHE_FILE: &str = "codex-trust-cache.json";
/// What a hash lookup returns on a cache miss while only checking.
const UNVERIFIED_HASH: &str = "sha256:not-verified";
const CACHE_LIMIT: usize = 64;
const MCP_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncState {
    NotInstalled,
    Ready,
    OutOfDate,
    NeedsYou,
}

impl SyncState {
    /// Not set up, or not any more.
    pub fn needs_attention(self) -> bool {
        matches!(self, SyncState::OutOfDate | SyncState::NeedsYou)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            SyncState::NotInstalled => "not_installed",
            SyncState::Ready => "ready",
            SyncState::OutOfDate => "out_of_date",
            SyncState::NeedsYou => "needs_you",
        }
    }
}

/// One CLI's answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CliSync {
    pub cli: Host,
    pub state: SyncState,
    pub reason: String,
    /// What a sync would change, in plain words.
    pub changes: Vec<String>,
    /// Things worth knowing that do not block anything.
    pub notes: Vec<String>,
}

/// Everything `check` needs, handed in so that tests never touch the real machine.
pub struct SyncEnv {
    pub home: PathBuf,
    pub binary: PathBuf,
    pub db: PathBuf,
    /// The directories of PATH, in order.
    pub path_dirs: Vec<PathBuf>,
    pub opts: SyncOptions,
}

/// Whether the command of this CLI can be started from these folders.
pub(crate) fn has_command(dirs: &[PathBuf], host: Host) -> bool {
    find_command(dirs, host.as_str()).is_some()
}

/// Identifies the installed Codex without running it: where it is, how big, when written.
pub(crate) fn codex_stamp(dirs: &[PathBuf]) -> String {
    let Some(path) = find_command(dirs, "codex") else {
        return "no-codex".to_string();
    };
    let canon = std::fs::canonicalize(&path).unwrap_or(path);
    let Ok(meta) = std::fs::metadata(&canon) else {
        return format!("{}:unknown", canon.display());
    };
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs());
    format!("{}:{}:{mtime}", canon.display(), meta.len())
}

#[derive(Default, Serialize, Deserialize)]
struct CacheFile {
    entries: BTreeMap<String, String>,
}

/// Codex trust hashes already computed. Computing one starts `codex app-server`,
/// so `check` only reads this and `sync` fills it.
pub(crate) struct HashCache {
    path: PathBuf,
    stamp: String,
    entries: RefCell<BTreeMap<String, String>>,
    dirty: Cell<bool>,
    missed: Cell<bool>,
}

impl HashCache {
    pub(crate) fn load(state_dir: &Path, stamp: String) -> Self {
        let path = state_dir.join(CACHE_FILE);
        let entries = std::fs::read(&path)
            .ok()
            .and_then(|d| serde_json::from_slice::<CacheFile>(&d).ok())
            .map(|f| f.entries)
            .unwrap_or_default();
        HashCache {
            path,
            stamp,
            entries: RefCell::new(entries),
            dirty: Cell::new(false),
            missed: Cell::new(false),
        }
    }

    fn key(&self, override_cfg: &str, session_key: &str) -> String {
        let mut h = Sha256::new();
        for part in [self.stamp.as_str(), override_cfg, session_key] {
            h.update(part.as_bytes());
            h.update([0]);
        }
        h.finalize().iter().map(|b| format!("{b:02x}")).collect()
    }

    pub(crate) fn lookup(&self, override_cfg: &str, session_key: &str) -> Option<String> {
        self.entries
            .borrow()
            .get(&self.key(override_cfg, session_key))
            .cloned()
    }

    pub(crate) fn store(&self, override_cfg: &str, session_key: &str, hash: &str) {
        self.entries
            .borrow_mut()
            .insert(self.key(override_cfg, session_key), hash.to_string());
        self.dirty.set(true);
    }

    /// Answers from the cache; a miss is remembered and answered with a placeholder.
    pub(crate) fn lookup_or_flag(&self, override_cfg: &str, session_key: &str) -> String {
        self.lookup(override_cfg, session_key).unwrap_or_else(|| {
            self.missed.set(true);
            UNVERIFIED_HASH.to_string()
        })
    }

    pub(crate) fn save(&self) -> std::io::Result<()> {
        if !self.dirty.get() {
            return Ok(());
        }
        let mut entries = self.entries.borrow().clone();
        while entries.len() > CACHE_LIMIT {
            let first = entries.keys().next().cloned().unwrap_or_default();
            entries.remove(&first);
        }
        let data = serde_json::to_vec(&CacheFile { entries }).map_err(std::io::Error::other)?;
        let dir = self.path.parent().unwrap_or_else(|| Path::new("."));
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(dir)?;
        let tmp = dir.join(format!(".codex-cache-{}.tmp", std::process::id()));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        opts.open(&tmp)?.write_all(&data)?;
        std::fs::rename(&tmp, &self.path).inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })
    }
}

/// The file Swarmyard keeps so that its own Codex runs trust its push hook.
pub(crate) fn trust_record(
    binary: &Path,
    hash_of: &dyn Fn(&str, &str) -> Result<String, InstallError>,
) -> Result<Vec<u8>, InstallError> {
    let hash = hash_of(
        &crate::runner::codex::codex_hook_override(binary),
        crate::runner::codex::TRUST_KEY,
    )?;
    let mut map = BTreeMap::new();
    map.insert(crate::runner::codex::TRUST_KEY, hash);
    let mut data = serde_json::to_vec(&map).map_err(|e| InstallError::Message(e.to_string()))?;
    data.push(b'\n');
    Ok(data)
}

fn run_claude(
    path_dirs: &[PathBuf],
    home: &Path,
    args: &[&str],
) -> Result<Option<(bool, String)>, InstallError> {
    let Some(claude) = find_command(path_dirs, "claude") else {
        return Ok(None);
    };
    let child = std::process::Command::new(claude)
        .args(args)
        .env("HOME", home)
        .env_remove("CLAUDE_CONFIG_DIR")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()?;
    let pid = child.id();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    match rx.recv_timeout(MCP_TIMEOUT) {
        Ok(Ok(out)) => {
            let mut text = String::from_utf8_lossy(&out.stderr).trim().to_string();
            if text.is_empty() {
                text = String::from_utf8_lossy(&out.stdout).trim().to_string();
            }
            text.truncate(300);
            Ok(Some((out.status.success(), text)))
        }
        Ok(Err(e)) => Err(e.into()),
        Err(_) => {
            #[cfg(unix)]
            // SAFETY: signalling a child process this function started.
            unsafe {
                libc::kill(pid as i32, libc::SIGKILL);
            }
            Err(InstallError::Message(
                "the `claude` command did not finish in 30 seconds".to_string(),
            ))
        }
    }
}

/// Adds Swarmyard's tools to Claude Code with its own command, never by editing its file.
pub(crate) fn claude_mcp_add(
    path_dirs: &[PathBuf],
    home: &Path,
    binary: &Path,
) -> Result<McpAdd, InstallError> {
    let binary = binary.to_string_lossy();
    let args = [
        "mcp",
        "add",
        "--scope",
        "user",
        "swarmyard",
        "--",
        binary.as_ref(),
        "serve",
    ];
    match run_claude(path_dirs, home, &args)? {
        None => Ok(McpAdd::NoClaude),
        Some((true, _)) => Ok(McpAdd::Added),
        Some((false, text)) => Err(InstallError::Message(text)),
    }
}

pub(crate) fn claude_mcp_remove(path_dirs: &[PathBuf], home: &Path) -> Result<(), InstallError> {
    match run_claude(
        path_dirs,
        home,
        &["mcp", "remove", "--scope", "user", "swarmyard"],
    )? {
        None => Err(InstallError::Message(
            "the `claude` command was not found".to_string(),
        )),
        Some((true, _)) => Ok(()),
        Some((false, text)) => Err(InstallError::Message(text)),
    }
}

/// Lines outside Swarmyard's block that mention the word, which now starts a swarm.
fn ultracode_mentions(text: &str) -> usize {
    let mut outside = String::new();
    let mut rest = text;
    while let Some((head, tail)) = rest.split_once(DISPATCH_START) {
        outside.push_str(head);
        rest = tail.split_once(DISPATCH_END).map_or("", |(_, t)| t);
    }
    outside.push_str(rest);
    outside
        .lines()
        .filter(|l| l.to_lowercase().contains("ultracode"))
        .count()
}

fn instruction_notes(root: Option<&Dir>) -> Vec<String> {
    let Some(root) = root else {
        return Vec::new();
    };
    let mut notes = Vec::new();
    for path in [
        DISPATCH,
        ".claude/CLAUDE.md",
        ".gemini/GEMINI.md",
        CODEX_INSTRUCTIONS,
    ] {
        // A link is read through the shared file, which is checked on its own.
        if root
            .symlink_metadata(path)
            .is_ok_and(|m| m.file_type().is_symlink())
        {
            continue;
        }
        let Ok(data) = root.read(path) else {
            continue;
        };
        let n = ultracode_mentions(&String::from_utf8_lossy(&data));
        if n > 0 {
            notes.push(format!(
                "~/{path} mentions \"ultracode\" on {n} line{} outside Swarmyard's block; that word now starts a Swarmyard swarm, so check those lines say what you want",
                if n == 1 { "" } else { "s" }
            ));
        }
    }
    notes
}

/// Skills that `npx skills` installed for this CLI and that are not those of this version.
fn npx_notes(root: &Dir, home: &Path, host: Host) -> Vec<String> {
    let dir = match host {
        Host::Claude => ".claude",
        Host::Codex => ".codex",
        Host::Agy => ".gemini",
    };
    crate::skills::all()
        .into_iter()
        .filter_map(|(rel, text)| {
            let path = format!("{dir}/{rel}");
            let found = crate::install::npx_skill(root, home, &path)?;
            (found != text.as_bytes()).then(|| {
                format!(
                    "The {} skill came from `npx skills` and is not the one of this version. `npx skills update -g` gets the newest",
                    crate::install::skill_name(&path)
                )
            })
        })
        .collect()
}

/// Judges every CLI with the real command builders and the cached Codex hashes.
pub fn check(env: &SyncEnv) -> Vec<CliSync> {
    let state_dir = env
        .db
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let cache = HashCache::load(&state_dir, codex_stamp(&env.path_dirs));
    let shell_command = |b: &str, a: &str| runner::shell_command(b, a);
    let hook_command = |b: &str, c: &str| runner::hook_command(b, c);
    let hash =
        |ov: &str, key: &str| -> Result<String, InstallError> { Ok(cache.lookup_or_flag(ov, key)) };
    let trust_path = |_: &Path, db: &Path| -> PathBuf {
        db.parent()
            .map_or_else(PathBuf::new, Path::to_path_buf)
            .join(crate::runner::codex::TRUST_FILE)
    };
    let trust = |bin: &Path, _: &Path| trust_record(bin, &hash);
    let never_add = |_: &Path, _: &Path| -> Result<McpAdd, InstallError> {
        Err(InstallError::Message(
            "check never changes anything".to_string(),
        ))
    };
    let adapters = InstallAdapters {
        shell_command: &shell_command,
        hook_command: &hook_command,
        codex_hook_hash: &hash,
        trust_path: &trust_path,
        codex_trust: &trust,
        claude_mcp_add: &never_add,
        path_dirs: Some(&env.path_dirs),
    };
    check_with(env, &adapters, &cache)
}

pub(crate) fn check_with(
    env: &SyncEnv,
    adapters: &InstallAdapters<'_>,
    cache: &HashCache,
) -> Vec<CliSync> {
    let hosts: Vec<Host> = match env.opts.only {
        Some(h) => vec![h],
        None => Host::ALL.to_vec(),
    };
    let home = match crate::install::abs_path(&env.home) {
        Ok(h) => h,
        Err(e) => {
            return hosts
                .iter()
                .map(|h| {
                    whole(
                        *h,
                        SyncState::NeedsYou,
                        format!("cannot resolve the home folder: {e}"),
                    )
                })
                .collect();
        }
    };
    let root = match install_root(&home, true) {
        Ok(r) => r,
        Err(e) => {
            return hosts
                .iter()
                .map(|h| whole(*h, SyncState::NeedsYou, e.to_string()))
                .collect();
        }
    };
    let prior = std::path::Path::new(&env.db)
        .parent()
        .and_then(read_manifest);
    let binary = env.binary.to_string_lossy().into_owned();
    let mut planned = match plan(
        root.as_deref(),
        &home,
        &binary,
        adapters,
        env.opts,
        prior.as_ref(),
        true,
    ) {
        Ok(p) => p,
        Err(e) => {
            return hosts
                .iter()
                .map(|h| whole(*h, SyncState::NeedsYou, e.to_string()))
                .collect();
        }
    };
    // Swarmyard's own Codex trust record is part of Codex being ready.
    let trust_stale = codex_trust_stale(&home, root.as_deref(), env, adapters);
    let notes = instruction_notes(root.as_deref());
    let missed = cache.missed.get();

    hosts
        .into_iter()
        .map(|host| {
            let mut found = judge(host, &mut planned, &home, env, trust_stale, missed, &notes);
            if let Some(root) = root.as_deref()
                && found.state != SyncState::NotInstalled
            {
                found.notes.extend(npx_notes(root, &home, host));
            }
            found
        })
        .collect()
}

fn whole(cli: Host, state: SyncState, reason: String) -> CliSync {
    CliSync {
        cli,
        state,
        reason,
        changes: Vec::new(),
        notes: Vec::new(),
    }
}

/// Whether the trust record Swarmyard keeps for its own Codex runs is missing or old.
fn codex_trust_stale(
    home: &Path,
    root: Option<&Dir>,
    env: &SyncEnv,
    adapters: &InstallAdapters<'_>,
) -> bool {
    let Ok(want) = (adapters.codex_trust)(&env.binary, &env.db) else {
        return false;
    };
    let full = (adapters.trust_path)(&env.binary, &env.db);
    let _ = (home, root);
    std::fs::read(full).ok().as_deref() != Some(want.as_slice())
}

fn judge(
    host: Host,
    planned: &mut Planned,
    home: &Path,
    env: &SyncEnv,
    trust_stale: bool,
    hash_missed: bool,
    notes: &[String],
) -> CliSync {
    if !has_command(&env.path_dirs, host) {
        return whole(
            host,
            SyncState::NotInstalled,
            format!("{} is not installed on this Mac", host.display()),
        );
    }
    let folder = match host {
        Host::Claude => None,
        Host::Codex => Some(".codex"),
        Host::Agy => Some(".gemini"),
    };
    if folder.is_some_and(|dir| !home.join(dir).is_dir()) {
        let name = host.display();
        return whole(
            host,
            SyncState::NeedsYou,
            format!("Open {name} once and sign in, then set it up here"),
        );
    }
    let mine = |path: &str| owner(path).is_none_or(|h| h == host);
    let mut changes: Vec<String> = planned
        .says
        .iter()
        .filter(|(path, _)| mine(path))
        .flat_map(|(_, lines)| lines.iter().cloned())
        .collect();
    let mut blockers: Vec<String> = planned
        .problems
        .iter()
        .filter(|p| p.host.is_none_or(|h| h == host))
        .map(|p| p.text.clone())
        .collect();
    blockers.extend(
        planned
            .notices
            .iter()
            .filter(|n| n.host.is_none_or(|h| h == host))
            .map(|n| n.text.clone()),
    );

    if host == Host::Claude {
        match &planned.claude_mcp {
            Some(McpState::Missing) => {
                changes.push("Add Swarmyard's tools to Claude Code".to_string());
            }
            Some(McpState::Foreign(text)) => blockers.push(text.clone()),
            _ => {}
        }
    }
    if host == Host::Codex {
        if hash_missed {
            // The hashes in the plan are placeholders: say so instead of listing them.
            changes.retain(|c| !c.contains("trust"));
            changes.push(
                "Codex has changed or its trust has not been confirmed yet; sync will confirm it"
                    .to_string(),
            );
        } else if trust_stale {
            changes.push(
                "Refresh the trust record Swarmyard keeps for its own Codex runs".to_string(),
            );
        }
        if hash_missed && !changes.is_empty() {
            changes.dedup();
        }
    }

    let (state, reason) = if !blockers.is_empty() {
        (SyncState::NeedsYou, blockers.join("; "))
    } else if !changes.is_empty() {
        let n = changes.len();
        (
            SyncState::OutOfDate,
            format!("{n} change{} to make", if n == 1 { "" } else { "s" }),
        )
    } else {
        (SyncState::Ready, "everything is in place".to_string())
    };
    CliSync {
        cli: host,
        state,
        reason,
        changes,
        notes: if host == Host::Claude {
            notes.to_vec()
        } else {
            Vec::new()
        },
    }
}

/// How many CLIs need attention; the exit status of `sync --check`.
pub fn attention_needed(results: &[CliSync]) -> bool {
    results.iter().any(|r| r.state.needs_attention())
}

/// Plain text for `swarmyard sync --check`.
pub fn write_report(results: &[CliSync], out: &mut dyn Write) -> std::io::Result<()> {
    for r in results {
        writeln!(
            out,
            "{}: {} ({})",
            r.cli.display(),
            r.state.as_str(),
            r.reason
        )?;
        for c in &r.changes {
            writeln!(out, "  - {c}")?;
        }
        for n in &r.notes {
            writeln!(out, "  note: {n}")?;
        }
    }
    Ok(())
}

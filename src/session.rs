//! Which session of a CLI the user spoke in last.
//!
//! The tools server is told which CLI calls it but not which session, and a
//! finished swarm is reported to the session that started it. So the prompt hook
//! notes where the user spoke, and `swarm_start` looks it up. It decides nothing
//! about whether a swarm may start.

use crate::trigger::Host;
use rand::RngExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

const DIR: &str = "sessions";
/// Where earlier versions kept the go-ahead a swarm needed.
const OLD_DIR: &str = "permits";
/// A note is a few hundred bytes; anything bigger is not ours.
const MAX_FILE: u64 = 8 * 1024;
const KEEP: Duration = Duration::from_secs(12 * 60 * 60);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub host: Host,
    pub id: String,
}

#[derive(Serialize, Deserialize)]
struct Stored {
    host: String,
    session: String,
    folder: PathBuf,
    spoke_ms: i64,
}

/// Where Swarmyard keeps its state: next to the database, else under the home folder.
/// Takes the environment as a function so no caller reads it behind a test's back.
pub fn state_dir(get_env: &dyn Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    if let Some(db) = get_env(crate::DB_ENV).filter(|v| !v.is_empty()) {
        return Path::new(&db)
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf);
    }
    let home = get_env("HOME").filter(|v| !v.is_empty())?;
    Some(
        PathBuf::from(home)
            .join(".local/state")
            .join(crate::APP_NAME),
    )
}

/// Notes that the user just spoke in this session, in this folder.
pub fn spoke(
    state_dir: &Path,
    session: &Session,
    folder: &Path,
    now_ms: i64,
) -> std::io::Result<()> {
    if session.id.is_empty() {
        return Ok(());
    }
    let _ = std::fs::remove_dir_all(state_dir.join(OLD_DIR));
    let dir = state_dir.join(DIR);
    create_private_dir(&dir)?;
    for (path, old) in all(&dir) {
        if old.is_none_or(|s| now_ms - s.spoke_ms > KEEP.as_millis() as i64) {
            let _ = std::fs::remove_file(path);
        }
    }
    let stored = Stored {
        host: session.host.as_str().to_string(),
        session: session.id.clone(),
        folder: real(folder),
        spoke_ms: now_ms,
    };
    let name = hex(&Sha256::digest(format!("{}\n{}", stored.host, stored.session))[..16]);
    let mut random = [0u8; 8];
    rand::rng().fill(&mut random);
    let temp = dir.join(format!("{}.tmp", hex(&random)));
    let written = create_private_file(&temp)
        .and_then(|mut f| f.write_all(&serde_json::to_vec(&stored)?))
        .and_then(|()| std::fs::rename(&temp, dir.join(format!("{name}.json"))));
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    written
}

/// The session of `host` that most likely asks: the last one the user spoke in
/// around this project, else the last one at all.
pub fn latest(state_dir: &Path, host: Host, project: &Path) -> Option<Session> {
    let project = real(project);
    let near = |s: &Stored| project.starts_with(&s.folder) || s.folder.starts_with(&project);
    all(&state_dir.join(DIR))
        .filter_map(|(_, stored)| stored)
        .filter(|s| s.host == host.as_str())
        .max_by_key(|s| (near(s), s.spoke_ms))
        .map(|s| Session {
            host,
            id: s.session,
        })
}

fn all(dir: &Path) -> impl Iterator<Item = (PathBuf, Option<Stored>)> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|e| e == "json"))
        .map(|path| {
            let stored = read(&path);
            (path, stored)
        })
}

fn read(path: &Path) -> Option<Stored> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_FILE {
        return None;
    }
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

fn real(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

fn create_private_file(path: &Path) -> std::io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_session_around_the_project_is_found() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let project = dir.path().join("code/shop");
        let other = dir.path().join("other");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        std::fs::create_dir_all(state.join(OLD_DIR)).unwrap();
        let say = |host, id: &str, folder: &Path, at| {
            let session = Session {
                host,
                id: id.into(),
            };
            spoke(&state, &session, folder, at).unwrap();
        };
        let found = |host| latest(&state, host, &project).map(|s| s.id);

        say(Host::Claude, "far", &other, 10);
        assert_eq!(
            found(Host::Claude).as_deref(),
            Some("far"),
            "better than none"
        );
        assert!(!state.join(OLD_DIR).exists());
        say(Host::Claude, "above", &dir.path().join("code"), 20);
        say(Host::Claude, "far", &other, 30);
        assert_eq!(found(Host::Claude).as_deref(), Some("above"));
        say(Host::Claude, "inside", &project, 40);
        assert_eq!(found(Host::Claude).as_deref(), Some("inside"));
        assert_eq!(found(Host::Codex), None);

        // One file for each session, and old ones go.
        assert_eq!(all(&state.join(DIR)).count(), 3);
        say(Host::Codex, "cx", &project, KEEP.as_millis() as i64 + 35);
        assert_eq!(all(&state.join(DIR)).count(), 2);
        assert_eq!(found(Host::Codex).as_deref(), Some("cx"));
    }
}

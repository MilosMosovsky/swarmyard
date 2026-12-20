//! Which session of a CLI the user spoke in last.
//!
//! The tools server is told which CLI calls it but not which session, and a
//! finished swarm is reported to the session that started it. So the prompt hook
//! notes where the user spoke, and `swarm_start` looks it up. It decides nothing
//! about whether a swarm may start.
//!
//! The note also holds which models the user named there, never what they wrote.
//! An agent may only ask for a model by name when the user did.

use crate::config::Config;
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
    #[serde(default)]
    named: Vec<String>,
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

/// Notes that the user just spoke in this session, in this folder, and the models
/// they named. Those add up over the session.
pub fn spoke(
    state_dir: &Path,
    session: &Session,
    folder: &Path,
    now_ms: i64,
    mut named: Vec<String>,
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
    let host = session.host.as_str();
    let name = hex(&Sha256::digest(format!("{host}\n{}", session.id))[..16]);
    if let Some(before) = read(&dir.join(format!("{name}.json"))) {
        named.extend(before.named);
        named.sort();
        named.dedup();
    }
    let stored = Stored {
        host: host.to_string(),
        session: session.id.clone(),
        folder: real(folder),
        spoke_ms: now_ms,
        named,
    };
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

/// Refuses a model that the user did not name in a session of `host`: one around this
/// project, or the one they spoke in last, which may work on a project elsewhere.
/// `asked` are the models as the caller wrote them.
pub fn ensure_named<'a>(
    state_dir: Option<&Path>,
    cfg: &Config,
    host: Option<Host>,
    project: Option<&Path>,
    asked: impl Iterator<Item = &'a str>,
) -> Result<(), String> {
    let project = project.map(real);
    let near = |s: &Stored| {
        (project.as_ref()).is_none_or(|p| p.starts_with(&s.folder) || s.folder.starts_with(p))
    };
    let mut said: Option<Vec<Stored>> = None;
    // An unknown model gets its own error later, with the names that exist.
    for (id, _) in asked.filter_map(|model| cfg.model_called(model)) {
        let said = said.get_or_insert_with(|| {
            let (Some(dir), Some(host)) = (state_dir, host) else {
                return Vec::new();
            };
            let mut of_host: Vec<Stored> = all(&dir.join(DIR))
                .filter_map(|(_, stored)| stored)
                .filter(|s| s.host == host.as_str())
                .collect();
            let last = of_host.iter().map(|s| s.spoke_ms).max();
            of_host.retain(|s| near(s) || Some(s.spoke_ms) == last);
            of_host
        });
        if said.is_empty() {
            return Err(format!(
                "{id} was not used: Swarmyard cannot see here whether the user named it, because its prompt hook did not run in this session. Leave `model` out, and tell the user that `swarmyard install` sets the hook up"
            ));
        }
        if !said.iter().any(|s| s.named.contains(id)) {
            return Err(format!(
                "{id} was not used: the user did not name it in a message of this session. Leave `model` out so that Swarmyard chooses, or ask the user which model they want"
            ));
        }
    }
    Ok(())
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
            spoke(&state, &session, folder, at, Vec::new()).unwrap();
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

    #[test]
    fn only_a_model_the_user_named_may_be_asked_for() {
        let dir = tempfile::tempdir().unwrap();
        let (state, project) = (dir.path().join("state"), dir.path().join("shop"));
        let other = dir.path().join("other");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let cfg = Config::from_yaml(crate::config::DEFAULT_YAML, "default").unwrap();
        let ask = |host, folder: &Path, model: &str| {
            let asked = [model].into_iter();
            ensure_named(Some(&state), &cfg, Some(host), Some(folder), asked)
        };
        let say = |id: &str, folder: &Path, at, message: &str| {
            let session = Session {
                host: Host::Claude,
                id: id.into(),
            };
            spoke(&state, &session, folder, at, cfg.models_named_in(message)).unwrap();
        };

        let err = ask(Host::Claude, &project, "opus").unwrap_err();
        assert!(err.contains("prompt hook"), "{err}");
        say("a", &project, 1, "fix the login");
        let err = ask(Host::Claude, &project, "opus").unwrap_err();
        assert!(err.contains("did not name it"), "{err}");
        say("a", &project, 2, "use opus for it");
        say("a", &project, 3, "go on");
        ask(Host::Claude, &project, "claude-opus-5-5").unwrap();
        assert!(ask(Host::Claude, &project, "fable").is_err());
        assert!(ask(Host::Codex, &project, "opus").is_err());
        ask(Host::Claude, &other, "opus").unwrap();
        say("b", &other, 4, "look around");
        assert!(ask(Host::Claude, &other, "opus").is_err());
        ask(Host::Claude, &project, "opus").unwrap();
        // No model, or one that does not exist, is not refused here.
        ensure_named(None, &cfg, None, None, std::iter::empty()).unwrap();
        ask(Host::Claude, &other, "nonsense").unwrap();
        // What they wrote is not kept.
        let kept = all(&state.join(DIR)).next().unwrap().0;
        assert!(!std::fs::read_to_string(kept).unwrap().contains("login"));
    }
}

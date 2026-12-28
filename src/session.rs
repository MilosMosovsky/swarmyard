//! Which session of a CLI the user spoke in last.
//!
//! The tools server is told which CLI calls it but not which session, and a
//! finished swarm is reported to the session that started it. So the prompt hook
//! notes where the user spoke, and `swarm_start` looks it up. It decides nothing
//! about whether a swarm may start.
//!
//! The note also holds which models the user named there, never what they wrote.
//! An agent may only ask for a model by name when the user did, except where a tool
//! lets it choose one itself (`check_choice`).

use crate::config::{Config, ModelChoice, ModelUse};
use crate::trigger::Host;
use rand::RngExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::ffi::OsString;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

const DIR: &str = "sessions";
/// Where earlier versions kept the go-ahead a swarm needed.
const OLD_DIR: &str = "permits";
/// A note is a few hundred bytes; anything bigger is not ours.
const MAX_FILE: u64 = 8 * 1024;
/// How much of the end of a session file is read. One answer can be long.
const TRANSCRIPT_END: u64 = 1024 * 1024;
const KEEP: Duration = Duration::from_secs(12 * 60 * 60);
/// A model the user named still counts when they go on after a night or a weekend.
const KEEP_NAMED: Duration = Duration::from_secs(3 * 24 * 60 * 60);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub host: Host,
    pub id: String,
}

/// Where the work is and where the session that asks was opened. An agent often
/// gives the work a folder of its own, such as a temporary one, and then only the
/// second tells which session it is.
struct Place {
    project: Option<PathBuf>,
    here: Option<PathBuf>,
}

impl Place {
    fn new(project: Option<&Path>) -> Self {
        Self {
            project: project.map(real),
            here: here().map(|dir| real(&dir)),
        }
    }

    /// 2 for a session around the work, 1 for one where the caller was opened.
    fn fits(&self, s: &Stored) -> u8 {
        if self.project.as_ref().is_some_and(|p| near(p, &s.folder)) {
            return 2;
        }
        let same = self.here.as_ref().is_some_and(|here| {
            // The home folder holds every project.
            let wide = here.parent().is_none()
                || std::env::var_os("HOME").is_some_and(|home| real(Path::new(&home)) == *here);
            s.folder == *here || !wide && near(here, &s.folder)
        });
        u8::from(same)
    }
}

fn near(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

/// A CLI starts the tools server in the folder of its session.
#[cfg(not(test))]
fn here() -> Option<PathBuf> {
    std::env::current_dir().ok()
}

#[cfg(test)]
thread_local! {
    static HERE: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn here() -> Option<PathBuf> {
    HERE.with_borrow(Clone::clone)
}

#[derive(Serialize, Deserialize)]
struct Stored {
    host: String,
    session: String,
    folder: PathBuf,
    spoke_ms: i64,
    #[serde(default)]
    named: Vec<String>,
    /// Those of them named since the last plan.
    #[serde(default)]
    open: Vec<String>,
    /// Where Claude Code keeps this session. Its end tells which model runs it.
    #[serde(default)]
    transcript: Option<PathBuf>,
}

/// What the prompt hook takes from a message of the user.
#[derive(Debug, Default)]
pub struct Said {
    pub named: Vec<String>,
    pub transcript: Option<PathBuf>,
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
    said: Said,
) -> std::io::Result<()> {
    if session.id.is_empty() {
        return Ok(());
    }
    let _ = std::fs::remove_dir_all(state_dir.join(OLD_DIR));
    let dir = state_dir.join(DIR);
    create_private_dir(&dir)?;
    for (path, old) in all(&dir) {
        let over = |s: Stored| {
            let keep = if s.named.is_empty() { KEEP } else { KEEP_NAMED };
            now_ms - s.spoke_ms > keep.as_millis() as i64
        };
        if old.is_none_or(over) {
            let _ = std::fs::remove_file(path);
        }
    }
    let host = session.host.as_str();
    let name = hex(&Sha256::digest(format!("{host}\n{}", session.id))[..16]);
    let path = dir.join(format!("{name}.json"));
    let (mut named, mut open) = (said.named.clone(), said.named);
    if let Some(before) = read(&path) {
        named.extend(before.named);
        open.extend(before.open);
    }
    for list in [&mut named, &mut open] {
        list.sort();
        list.dedup();
    }
    let stored = Stored {
        host: host.to_string(),
        session: session.id.clone(),
        folder: real(folder),
        spoke_ms: now_ms,
        named,
        open,
        transcript: said.transcript,
    };
    write(&dir, &path, &stored)
}

fn write(dir: &Path, path: &Path, stored: &Stored) -> std::io::Result<()> {
    let mut random = [0u8; 8];
    rand::rng().fill(&mut random);
    let temp = dir.join(format!("{}.tmp", hex(&random)));
    let written = create_private_file(&temp)
        .and_then(|mut f| f.write_all(&serde_json::to_vec(stored)?))
        .and_then(|()| std::fs::rename(&temp, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    written
}

/// The session of `host` that most likely asks: the last one the user spoke in
/// around this project, else where the caller was opened, else the last one at all.
pub fn latest(state_dir: &Path, host: Host, project: &Path) -> Option<Session> {
    let place = Place::new(Some(project));
    all(&state_dir.join(DIR))
        .filter_map(|(_, stored)| stored)
        .filter(|s| s.host == host.as_str())
        .max_by_key(|s| (place.fits(s), s.spoke_ms))
        .map(|s| Session {
            host,
            id: s.session,
        })
}

/// The model a session of `host` around this project answers with now.
pub fn model_of(state_dir: &Path, host: Host, project: &Path) -> Option<String> {
    let (_, session) = latest_near(state_dir, host, Some(project))?;
    let mut file = std::fs::File::open(session.transcript?).ok()?;
    let len = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(TRANSCRIPT_END)))
        .ok()?;
    let mut end = Vec::new();
    file.take(TRANSCRIPT_END).read_to_end(&mut end).ok()?;
    (end.rsplit(|b| *b == b'\n'))
        .filter_map(|line| serde_json::from_slice::<serde_json::Value>(line).ok())
        .filter(|v| v["type"] == "assistant" && v["isSidechain"] != true)
        .find_map(|v| v["message"]["model"].as_str().map(str::to_string))
        .filter(|model| model.starts_with("claude-"))
}

fn latest_near(state_dir: &Path, host: Host, project: Option<&Path>) -> Option<(PathBuf, Stored)> {
    let place = Place::new(project);
    all(&state_dir.join(DIR))
        .filter_map(|(path, stored)| Some((path, stored?)))
        .filter(|(_, s)| s.host == host.as_str())
        .filter(|(_, s)| project.is_none() || place.fits(s) > 0)
        .max_by_key(|(_, s)| (place.fits(s), s.spoke_ms))
}

/// `ensure_named`, and the other way round: refuses once when the user named a model
/// since the last plan and no step asks for it. Words do not tell whether they want it
/// for this work, so the same call goes through the second time.
pub fn check_named(
    state_dir: Option<&Path>,
    cfg: &Config,
    host: Option<Host>,
    project: Option<&Path>,
    asked: &[&str],
) -> Result<(), String> {
    ensure_named(state_dir, cfg, host, project, asked.iter().copied())?;
    let note = project.and_then(|p| latest_near(state_dir?, host?, Some(p)));
    match left_out(cfg, note, asked) {
        None => Ok(()),
        Some(named) => Err(format!(
            "Nothing was started: the user named {named}, and no step asks for it. If they want it for this work, call again with it as `model` on every step it is for, which is all of them when they named it for the whole job. If they only mentioned it, repeat the same call: it goes through this time"
        )),
    }
}

/// `check_named` for one agent whose model the caller may choose itself. Only a model
/// that is kept for the user's own word needs that word.
pub fn check_choice(
    state_dir: Option<&Path>,
    cfg: &Config,
    host: Option<Host>,
    project: Option<&Path>,
    choice: &ModelChoice,
) -> Result<(), String> {
    let note = state_dir.and_then(|dir| latest_near(dir, host?, project));
    if let Some((id, model)) = choice.named().and_then(|name| cfg.model_called(name))
        && model.model_use == ModelUse::OnRequest
    {
        if project.is_some() {
            ensure_named(state_dir, cfg, host, project, std::iter::once(id.as_str()))?;
        } else {
            // Without a project only the latest session can speak for this pick.
            require_mention(cfg, id, note.iter().map(|(_, s)| s))?;
        }
    }
    let asked = match choice {
        ModelChoice::Provider(name) if !crate::providers::is_main(name) => Some(name.as_str()),
        _ => choice.named(),
    };
    match left_out(cfg, note, asked.as_slice()) {
        None => Ok(()),
        Some(named) => Err(format!(
            "Nothing was started: the user named {named}, and this call does not ask for it. If they want it for this work, call again with it as `model`. If they only mentioned it, repeat the same call: it goes through this time"
        )),
    }
}

// A backup and its only task model are interchangeable. A provider
// mention must never authorize an on-request model or a different version.
fn request_id<'a>(cfg: &'a Config, asked: &str) -> Option<&'a str> {
    if let Some(provider) = cfg.backup_called(asked) {
        let (provider, _) = cfg.providers.get_key_value(&provider)?;
        let mut tasks = cfg
            .models
            .iter()
            .filter(|(_, m)| &m.provider == provider && m.model_use == ModelUse::Tasks);
        return Some(match (tasks.next(), tasks.next()) {
            (Some((id, _)), None) => id,
            _ => provider,
        });
    }
    cfg.model_called(asked).map(|(id, _)| id.as_str())
}

fn mentioned(cfg: &Config, names: &[String], id: &str) -> bool {
    names.iter().any(|name| {
        name == id || cfg.providers.contains_key(name) && request_id(cfg, name) == Some(id)
    })
}

/// The models the user named since the last plan, when none of them is asked for. Says
/// so only once.
fn left_out(cfg: &Config, note: Option<(PathBuf, Stored)>, asked: &[&str]) -> Option<String> {
    let (path, mut session) = note?;
    let open = std::mem::take(&mut session.open);
    // If this cannot be saved, the same call would be refused for ever.
    if open.is_empty() || write(path.parent()?, &path, &session).is_err() {
        return None;
    }
    let used = (asked.iter())
        .filter_map(|model| request_id(cfg, model))
        .any(|id| mentioned(cfg, &open, id));
    let known: Vec<String> = (open.iter())
        .filter_map(|id| Some(format!("{} (`{id}`)", cfg.request_label(id)?)))
        .collect();
    (!used && !known.is_empty()).then(|| known.join(", "))
}

/// Refuses a model that the user did not name in a session of `host`: one around this
/// project or where the caller was opened, or the one they spoke in last.
/// `asked` are the models as the caller wrote them.
pub fn ensure_named<'a>(
    state_dir: Option<&Path>,
    cfg: &Config,
    host: Option<Host>,
    project: Option<&Path>,
    asked: impl Iterator<Item = &'a str>,
) -> Result<(), String> {
    let place = Place::new(project);
    let mut said: Option<Vec<Stored>> = None;
    // An unknown model gets its own error later, with the names that exist.
    for id in asked.filter_map(|model| request_id(cfg, model.trim())) {
        if project.is_none() && cfg.local_model(id) {
            let note = state_dir.and_then(|dir| latest_near(dir, host?, None));
            require_mention(cfg, id, note.iter().map(|(_, s)| s))?;
            continue;
        }
        let said = said.get_or_insert_with(|| {
            let (Some(dir), Some(host)) = (state_dir, host) else {
                return Vec::new();
            };
            let mut of_host: Vec<Stored> = all(&dir.join(DIR))
                .filter_map(|(_, stored)| stored)
                .filter(|s| s.host == host.as_str())
                .collect();
            let last = of_host.iter().map(|s| s.spoke_ms).max();
            of_host.retain(|s| project.is_none() || place.fits(s) > 0 || Some(s.spoke_ms) == last);
            of_host
        });
        require_mention(cfg, id, said.iter())?;
    }
    Ok(())
}

fn require_mention<'a>(
    cfg: &Config,
    id: &str,
    mut sessions: impl ExactSizeIterator<Item = &'a Stored>,
) -> Result<(), String> {
    if sessions.len() == 0 {
        return Err(format!(
            "{id} was not used: Swarmyard cannot see here whether the user named it, because its prompt hook did not run in this session. Leave `model` out, and tell the user that their choice was not used and that `swarmyard install` sets the hook up"
        ));
    }
    if !sessions.any(|s| mentioned(cfg, &s.named, id)) {
        return Err(format!(
            "{id} was not used: the user did not name it in a message of this session. Leave `model` out so that Swarmyard chooses, or ask the user which model they want"
        ));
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
            spoke(&state, &session, folder, at, Said::default()).unwrap();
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
    fn a_plan_without_the_model_the_user_named_is_refused_once() {
        let dir = tempfile::tempdir().unwrap();
        let (state, project) = (dir.path().join("state"), dir.path().join("shop"));
        std::fs::create_dir_all(&project).unwrap();
        let cfg = Config::from_yaml(crate::config::DEFAULT_YAML, "default").unwrap();
        let say = |at, message: &str| {
            let session = Session {
                host: Host::Claude,
                id: "a".into(),
            };
            let said = Said {
                named: cfg.models_named_in(message),
                transcript: None,
            };
            spoke(&state, &session, &project, at, said).unwrap();
        };
        let plan = |asked: &[&str]| {
            check_named(
                Some(&state),
                &cfg,
                Some(Host::Claude),
                Some(&project),
                asked,
            )
        };

        plan(&[]).unwrap();
        say(1, "run this in a swarm with opus");
        // An answer in between does not make it forgotten.
        say(2, "yes, go");
        let err = plan(&[]).unwrap_err();
        assert!(err.contains("Opus 5.6 (`opus`)"), "{err}");
        plan(&[]).unwrap();
        // It may still be asked for, and a used one is settled.
        plan(&["opus"]).unwrap();
        say(3, "now sonnet");
        plan(&["Sonnet 5.6"]).unwrap();
        plan(&[]).unwrap();
        // One of the two is enough: the other may be the one they do not want.
        say(4, "opus, not sonnet");
        plan(&["opus"]).unwrap();
        plan(&[]).unwrap();
        // Another one than they named is not theirs to choose.
        assert!(plan(&["fable"]).unwrap_err().contains("did not name it"));
    }

    #[test]
    fn the_model_of_a_session_is_the_one_of_its_last_answer() {
        let dir = tempfile::tempdir().unwrap();
        let (state, project) = (dir.path().join("state"), dir.path().join("shop"));
        let transcript = dir.path().join("s.jsonl");
        std::fs::create_dir_all(&project).unwrap();
        let session = Session {
            host: Host::Claude,
            id: "a".into(),
        };
        let said = Said {
            named: Vec::new(),
            transcript: Some(transcript.clone()),
        };
        spoke(&state, &session, &project, 1, said).unwrap();
        let model = || model_of(&state, Host::Claude, &project);
        assert_eq!(model(), None);
        let answer = |model: &str, side: bool| {
            format!(
                r#"{{"type":"assistant","isSidechain":{side},"message":{{"model":"{model}"}}}}"#
            )
        };
        let lines = [
            answer("claude-opus-5-5", false),
            "x".repeat(TRANSCRIPT_END as usize / 2),
            answer("claude-opus-5-6", false),
            answer("claude-sonnet-5-6", true),
            r#"{"type":"user","message":{"content":"claude-opus-5-5"}}"#.into(),
            r#"{"type":"assist"#.into(),
        ];
        std::fs::write(&transcript, lines.join("\n")).unwrap();
        assert_eq!(model().as_deref(), Some("claude-opus-5-6"));
        assert_eq!(model_of(&state, Host::Codex, &project), None);
    }

    #[test]
    fn a_backup_and_its_only_task_model_satisfy_the_same_request() {
        let mut cfg = crate::providers::test_support::added(crate::config::DEFAULT_YAML, "grok");
        for (message, asked) in [
            ("Use Grok", "grok-4-7"),
            ("Use Grok 4.7", "grok"),
            ("Use xAI", "Grok"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = Some(dir.path());
            let host = Host::Claude;
            let session = Session {
                host,
                id: "a".into(),
            };
            let say = || {
                spoke(
                    dir.path(),
                    &session,
                    dir.path(),
                    1,
                    Said {
                        named: cfg.requests_named_in(message),
                        transcript: None,
                    },
                )
                .unwrap()
            };
            say();
            let check = |models: &[&str]| check_named(path, &cfg, Some(host), path, models);
            assert!(check(&[]).unwrap_err().contains("Grok"));
            check(&[]).unwrap();
            say();
            check(&[asked]).unwrap();
            say();
            check_choice(path, &cfg, Some(host), path, &cfg.model_choice(asked)).unwrap();
        }
        cfg.models.get_mut("grok-4-7").unwrap().model_use = ModelUse::OnRequest;
        assert!(!mentioned(&cfg, &["grok".into()], "grok-4-7"));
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
            let said = Said {
                named: cfg.models_named_in(message),
                transcript: None,
            };
            spoke(&state, &session, folder, at, said).unwrap();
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

    #[test]
    fn a_named_model_counts_for_work_in_a_folder_of_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let folder = |name: &str| {
            let path = dir.path().join(name);
            std::fs::create_dir_all(&path).unwrap();
            path
        };
        let (shop, blog, panel) = (folder("shop"), folder("blog"), folder("tmp/panel"));
        let cfg = Config::from_yaml(crate::config::DEFAULT_YAML, "default").unwrap();
        let say = |id: &str, folder: &Path, at, message: &str| {
            let session = Session {
                host: Host::Codex,
                id: id.into(),
            };
            let said = Said {
                named: cfg.models_named_in(message),
                transcript: None,
            };
            spoke(&state, &session, folder, at, said).unwrap();
        };
        let ask = |models: &[&str]| {
            check_named(Some(&state), &cfg, Some(Host::Codex), Some(&panel), models)
        };
        say("a", &shop, 1, "opus should judge the texts");
        say("b", &blog, 2, "fix the login");

        // The server of the session in the shop asks for a panel elsewhere.
        HERE.set(Some(shop.clone()));
        assert!(ask(&[]).unwrap_err().contains("`opus`"));
        ask(&["opus"]).unwrap();
        assert!(ask(&["fable"]).unwrap_err().contains("did not name it"));
        let told = latest(&state, Host::Codex, &panel).unwrap();
        assert_eq!(told.id, "a");

        // It says nothing for another session, nor for one opened above all projects.
        HERE.set(Some(blog.clone()));
        assert!(ask(&["opus"]).is_err());
        HERE.set(Some("/".into()));
        assert!(ask(&["opus"]).is_err());

        // The next morning it still counts, a week later it does not.
        HERE.set(Some(shop));
        let hour = 60 * 60 * 1000;
        say("b", &blog, 20 * hour, "good morning");
        ask(&["opus"]).unwrap();
        say("b", &blog, 7 * 24 * hour, "hello");
        assert!(ask(&["opus"]).is_err());
        HERE.set(None);
    }
}

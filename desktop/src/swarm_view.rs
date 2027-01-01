//! Swarm tab state and commands for the desktop popup.
//!
//! All disk and process work runs off the main thread; `Tray` caches the
//! latest `CliCheck` and `SwarmView` list and mutates them on the main thread.

use crate::setup::{self, Picker, Review};
use jiff::Timestamp;
use serde::Serialize;
use std::io;
use std::path::{Path, PathBuf};
use swarmyard::APP_NAME;
use swarmyard::cli::CliEnv;
use swarmyard::cli::swarm::deps_for_binary;
use swarmyard::install::{self, CliSync, SyncEnv, SyncOptions, UltracodeChoice, UninstallOptions};
use swarmyard::installed::{self, runnable};
use swarmyard::store::{Store, default_db_path};
use swarmyard::swarm::{self, Action, SwarmState, SwarmView};
use swarmyard::trigger::{Host, KeywordsView};

const SWARM_LIST_LIMIT: usize = 20;

/// Data contract for `snapshot.swarm` (`BRIEF6.md`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SwarmSnapshot {
    pub clis: Vec<CliSync>,
    pub picker: Option<Picker>,
    pub review: Option<Review>,
    pub ultracode: Option<String>,
    pub limits: Option<swarmyard::config::SwarmLimitConfig>,
    pub capacity: Option<usize>,
    pub pressure: Option<crate::pressure::Report>,
    pub weekly_share: Option<f64>,
    pub keywords: KeywordsView,
    pub swarms: Vec<SwarmView>,
    pub error: Option<String>,
    pub syncing: bool,
}

/// Cached CLI setup check (`install::check` + Claude `"ultracode"` owner).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CliCheck {
    pub clis: Vec<CliSync>,
    pub picker: Option<Picker>,
    pub review: Option<Review>,
    pub ultracode: Option<String>,
}

fn home_dir() -> Result<PathBuf, String> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| "Your home folder could not be found.".to_string())
}

fn state_dir_for(db_path: &Path) -> Result<PathBuf, String> {
    let abs = if db_path.is_absolute() {
        db_path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| format!("Could not read the current folder: {e}"))?
            .join(db_path)
    };
    abs.parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| "The Swarmyard data folder could not be found.".to_string())
}

/// Finds the `swarmyard` CLI binary (never `swarmyard-desktop`), preferring the
/// path recorded by the last sync so existing trust hashes stay valid.
pub fn resolve_swarmyard_binary(state_dir: &Path, dirs: &[PathBuf]) -> Option<PathBuf> {
    if let Some(recorded) = install::recorded_binary(state_dir)
        && runnable(&recorded)
    {
        return Some(recorded);
    }
    for dir in dirs {
        let candidate = dir.join(APP_NAME);
        if runnable(&candidate) {
            return Some(candidate);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        let sibling = exe.with_file_name(APP_NAME);
        if sibling != exe && runnable(&sibling) {
            return Some(sibling);
        }
    }
    None
}

/// Lets the command look for its own update, if there is a command.
pub fn update_command() -> Result<(), String> {
    let state_dir = state_dir_for(&default_db_path())?;
    let Some(binary) = resolve_swarmyard_binary(&state_dir, &installed::path_dirs()) else {
        return Ok(());
    };
    update_command_at(&binary)
}

pub fn update_command_at(binary: &Path) -> Result<(), String> {
    let out = std::process::Command::new(binary)
        .arg("update")
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(plain_error)?;
    if out.status.success() {
        return Ok(());
    }
    Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
}

/// Checks Claude Code, Codex and Antigravity setup without starting any CLI.
pub fn check_clis() -> CliCheck {
    let Ok(home) = home_dir() else {
        return CliCheck::default();
    };
    let db_path = default_db_path();
    let dirs = installed::path_dirs();
    let mut check = check_clis_in(&home, &db_path, &dirs);
    check.picker = setup::current_picker();
    check.review = setup::APPS.review();
    check
}

pub fn check_clis_in(home: &Path, db_path: &Path, dirs: &[PathBuf]) -> CliCheck {
    let binary = state_dir_for(db_path)
        .ok()
        .and_then(|state_dir| resolve_swarmyard_binary(&state_dir, dirs))
        .unwrap_or_else(|| PathBuf::from(APP_NAME));
    let env = SyncEnv {
        home: home.to_path_buf(),
        binary,
        db: db_path.to_path_buf(),
        path_dirs: dirs.to_vec(),
        opts: SyncOptions::default(),
    };
    CliCheck {
        clis: install::check(&env),
        ultracode: install::current_ultracode(home).map(String::from),
        ..CliCheck::default()
    }
}

/// Reads recent swarms from a read-only database handle. Never blocks on writes.
pub fn load_swarms() -> Result<Vec<SwarmView>, String> {
    load_swarms_at(&default_db_path())
}

pub fn load_swarms_at(db_path: &Path) -> Result<Vec<SwarmView>, String> {
    if !db_path.exists() {
        return Ok(Vec::new());
    }
    let store = Store::open_read_only_or_empty(db_path).map_err(plain_error)?;
    swarm::desktop_views(&store, SWARM_LIST_LIMIT).map_err(plain_error)
}

/// Wakes any paused or orphaned running swarm on the 60-second tick, then reads the list.
pub fn revive_and_load_swarms() -> Result<Vec<SwarmView>, String> {
    let db_path = default_db_path();
    let config_path = swarmyard::config::default_path();
    let dirs = installed::path_dirs();
    revive_and_load_swarms_at(&db_path, &config_path, &dirs)
}

pub fn revive_and_load_swarms_at(
    db_path: &Path,
    config_path: &Path,
    dirs: &[PathBuf],
) -> Result<Vec<SwarmView>, String> {
    let views = load_swarms_at(db_path)?;
    if views
        .iter()
        .any(|s| matches!(s.state, SwarmState::Running | SwarmState::Paused))
        && let Ok(state_dir) = state_dir_for(db_path)
        && let Some(bin) = resolve_swarmyard_binary(&state_dir, dirs)
        && let Ok(store) = Store::open(db_path)
    {
        let env = silent_cli_env(db_path, config_path);
        if let Ok(deps) = deps_for_binary(&env, store, Some(bin)) {
            swarm::revive(&deps);
            return load_swarms_at(db_path);
        }
    }
    Ok(views)
}

/// The same command that sync records, even before a first setup has run.
pub fn command_for_setup() -> Result<PathBuf, String> {
    ensure_command(
        &home_dir()?,
        &default_db_path(),
        &mut installed::path_dirs(),
    )
}

fn ensure_command(home: &Path, db: &Path, dirs: &mut Vec<PathBuf>) -> Result<PathBuf, String> {
    if let Some(binary) = resolve_swarmyard_binary(&state_dir_for(db)?, dirs) {
        return Ok(binary);
    }
    let dir = fetch_command(home)?;
    let binary = dir.join(APP_NAME);
    dirs.push(dir);
    Ok(binary)
}

/// Somebody who only installed the app has no `swarmyard` command yet, and the
/// coding agents run that one. Gets the signed command of the app's own version
/// and returns its folder, the one the install script uses too.
fn fetch_command(home: &Path) -> Result<PathBuf, String> {
    let version = swarmyard::VERSION
        .parse()
        .map_err(|e| format!("The version of this app could not be read: {e}"))?;
    let dir = home.join(".local/bin");
    let target = dir.join(APP_NAME);
    let got = std::fs::create_dir_all(&dir)
        .map_err(|e| e.to_string())
        // On its own thread: the download blocks, and this one belongs to Tauri.
        .and_then(|()| {
            std::thread::spawn(move || swarmyard::update::install(&version, &target))
                .join()
                .unwrap_or_else(|_| Err("the download stopped".to_string()))
        });
    got.map(|()| dir)
        .map_err(|e| format!("The swarmyard command could not be downloaded: {e}."))
}

/// What the card says when a coding agent is not set up, or not any more.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SetupCard {
    /// This very problem; closing the card puts it aside for good.
    pub key: String,
    /// Nothing was ever set up here.
    pub fresh: bool,
    pub clis: Vec<CliSync>,
    pub picker: Option<Picker>,
    pub review: Option<Review>,
}

/// The card for `check`, unless all is well or the user closed the same one.
pub fn setup_card(check: &CliCheck) -> Option<SetupCard> {
    let db = default_db_path();
    let fresh = install::recorded_binary(&state_dir_for(&db).ok()?).is_none();
    setup_card_in(&Store::open(db).ok()?, check, fresh)
}

fn setup_card_in(store: &Store, check: &CliCheck, fresh: bool) -> Option<SetupCard> {
    let clis: Vec<CliSync> = (check.clis.iter())
        .filter(|c| c.state.needs_attention())
        .cloned()
        .collect();
    if clis.is_empty() && check.review.is_none() {
        return None;
    }
    let told: Vec<_> = (clis.iter())
        .map(|c| (c.cli, c.state, &c.reason, &c.changes))
        .collect();
    let key = format!(
        "setup:{}:{}",
        swarmyard::VERSION,
        serde_json::to_string(&told).ok()?
    );
    match store.is_claimed(&key) {
        Ok(claimed) if !claimed || check.review.is_some() => Some(SetupCard {
            key,
            fresh,
            clis,
            picker: check.picker.clone(),
            review: check.review.clone(),
        }),
        _ => None,
    }
}

/// The user closed the card with this key.
pub fn close_setup(key: &str) {
    if let Ok(store) = Store::open(default_db_path()) {
        let _ = store.claim_notification(key, Timestamp::now());
    }
}

pub fn prepare_clis(
    cli: Option<&str>,
    picker: Option<&Picker>,
) -> Result<install::PreparedSync, String> {
    let home = home_dir()?;
    let db_path = default_db_path();
    let only = match cli {
        None => None,
        Some(name) => {
            Some(Host::parse(name).ok_or_else(|| format!("Unknown coding agent: {name}."))?)
        }
    };
    let binary = ensure_command(&home, &db_path, &mut installed::path_dirs())?;
    install::prepare_sync_if(
        &home,
        &binary,
        &db_path,
        SyncOptions {
            ultracode: UltracodeChoice::Auto,
            only,
        },
        |who, label| Picker::disclosed(picker, who, label),
    )
    .map_err(plain_error)
}

pub fn remove_from_clis() -> Result<(), String> {
    let home = home_dir()?;
    let db_path = default_db_path();
    remove_from_clis_in(&home, &db_path)
}

pub fn remove_from_clis_in(home: &Path, db_path: &Path) -> Result<(), String> {
    install::uninstall(
        home,
        db_path,
        Timestamp::now(),
        None,
        UninstallOptions::default(),
    )
    .map(|_| ())
    .map_err(plain_error)
}

pub fn set_ultracode(choice: &str) -> Result<(), String> {
    let home = home_dir()?;
    let db_path = default_db_path();
    set_ultracode_in(&home, &db_path, choice)
}

pub fn set_ultracode_in(home: &Path, db_path: &Path, choice: &str) -> Result<(), String> {
    let parsed = match choice {
        "swarmyard" => UltracodeChoice::Swarmyard,
        "claude" => UltracodeChoice::Claude,
        _ => return Err("Choose either Swarmyard or Claude's own workflow.".to_string()),
    };
    install::set_ultracode(home, db_path, Timestamp::now(), parsed).map_err(plain_error)
}

/// Stops or resumes a swarm from the app.
pub fn control_swarm(id: i64, action: &str) -> Result<(), String> {
    let db_path = default_db_path();
    let config_path = swarmyard::config::default_path();
    let dirs = installed::path_dirs();
    control_swarm_in(&db_path, &config_path, &dirs, id, action)
}

pub fn control_swarm_in(
    db_path: &Path,
    config_path: &Path,
    dirs: &[PathBuf],
    id: i64,
    action: &str,
) -> Result<(), String> {
    if id <= 0 {
        return Err("Choose a valid swarm.".to_string());
    }
    let parsed = match action {
        "stop" => Action::Stop,
        "pause" => Action::Pause,
        "resume" => Action::Resume,
        _ => return Err("Action must be stop, pause or resume.".to_string()),
    };
    if !db_path.exists() {
        return Err(format!("There is no swarm {id}."));
    }
    let state_dir = state_dir_for(db_path)?;
    let binary = resolve_swarmyard_binary(&state_dir, dirs);
    if parsed == Action::Resume && binary.is_none() {
        return Err(
            "The swarmyard command-line program could not be found, so the swarm could not be resumed."
                .to_string(),
        );
    }
    let store = Store::open(db_path).map_err(plain_error)?;
    let env = silent_cli_env(db_path, config_path);
    let deps = deps_for_binary(&env, store, binary).map_err(plain_error)?;
    swarm::control(&deps, id, parsed)
        .map(|_| ())
        .map_err(plain_error)
}

/// Return the stored Markdown and acknowledge the result once it is available.
pub fn read_result(id: i64) -> Result<String, String> {
    read_result_in(&default_db_path(), &swarmyard::config::default_path(), id)
}

// Fetch only the requested report. Never resolve a path supplied by a webview.
fn read_result_in(db_path: &Path, config_path: &Path, id: i64) -> Result<String, String> {
    if id <= 0 {
        return Err("Choose a valid swarm.".to_string());
    }
    let store = Store::open_existing(db_path).map_err(plain_error)?;
    let env = silent_cli_env(db_path, config_path);
    let deps = deps_for_binary(&env, store, None).map_err(plain_error)?;
    let markdown = swarm::result_text(&deps, id)
        .map_err(plain_error)?
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| format!("No result yet for swarm {id}."))?;
    let _ = swarm::mark_opened(&deps, id);
    Ok(markdown)
}

pub fn open_result(id: i64) -> Result<(), String> {
    let db_path = default_db_path();
    let config_path = swarmyard::config::default_path();
    open_result_in(&db_path, &config_path, id, open_in_text_editor).map(|_| ())
}

pub fn open_result_in(
    db_path: &Path,
    config_path: &Path,
    id: i64,
    opener: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<PathBuf, String> {
    if id <= 0 {
        return Err("Choose a valid swarm.".to_string());
    }
    if !db_path.exists() {
        return Err(format!("There is no swarm {id}."));
    }
    let state_dir = state_dir_for(db_path)?;
    let store = Store::open(db_path).map_err(plain_error)?;
    let view = swarm::view(&store, id).map_err(plain_error)?;
    if view.result_path.is_empty() {
        return Err(format!("Swarm {id} does not have a result file yet."));
    }
    let expected = swarm::result_file(&state_dir, id);
    if Path::new(&view.result_path) != expected {
        return Err(format!(
            "Swarm {id}'s result file is not in Swarmyard's swarms folder."
        ));
    }
    let meta = std::fs::symlink_metadata(&expected)
        .map_err(|_| format!("Swarm {id}'s result file is no longer on disk."))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(format!(
            "Swarm {id}'s result file could not be opened safely."
        ));
    }
    opener(&expected)?;
    let env = silent_cli_env(db_path, config_path);
    let deps = deps_for_binary(&env, store, None).map_err(plain_error)?;
    let _ = swarm::mark_opened(&deps, id);
    Ok(expected)
}

fn open_in_text_editor(path: &Path) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut cmd = std::process::Command::new("/usr/bin/open");
        cmd.arg("-t");
        cmd
    };
    #[cfg(not(target_os = "macos"))]
    let mut cmd = std::process::Command::new("xdg-open");
    match cmd.arg(path).status() {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(format!("Opening the result file failed ({status}).")),
        Err(err) => Err(format!("Opening the result file failed: {err}.")),
    }
}

fn silent_cli_env(db_path: &Path, config_path: &Path) -> CliEnv {
    let mut env = CliEnv::with_io(
        Box::new(io::empty()),
        Box::new(io::sink()),
        Box::new(io::sink()),
    );
    env.db_path = db_path.to_path_buf();
    env.config_path = config_path.to_path_buf();
    env
}

/// An error as a sentence for the popup. The wording belongs to whoever raised it:
/// swapping words here would also change file names and the system's own messages.
pub fn plain_error(err: impl std::fmt::Display) -> String {
    let text = err.to_string();
    let mut chars = text.trim().chars();
    let Some(first) = chars.next() else {
        return "Something went wrong.".to_string();
    };
    let mut out = first.to_uppercase().collect::<String>() + chars.as_str();
    if !out.ends_with(['.', '!', '?']) {
        out.push('.');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use swarmyard::advice::{AdviceError, Notifier};
    use swarmyard::config::{Config, DEFAULT_YAML};
    use swarmyard::install::sync::SyncState;
    use swarmyard::runner::worker::{RunningWorker, WorkerSpec, Workers};
    use swarmyard::swarm::{PlanStepSpec, StartRequest, Starter, SwarmDeps};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "swarmyard-desktop-swarm-test-{}-{n}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct DummyNotifier;
    impl Notifier for DummyNotifier {
        fn notify(&self, _: &str, _: &str) -> Result<(), AdviceError> {
            Ok(())
        }
    }

    struct IdleWorkers;
    impl Workers for IdleWorkers {
        fn start(&self, _: WorkerSpec) -> Result<Box<dyn RunningWorker>, String> {
            Err("fake worker".into())
        }
    }

    fn seed_swarm(state_dir: &Path, db_path: &Path) -> (Store, SwarmDeps, i64) {
        let repo = state_dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let store = Store::open(db_path).unwrap();
        let cfg = Arc::new(Config::from_yaml(DEFAULT_YAML, "default").unwrap());
        let now: Timestamp = "2026-12-18T12:00:00Z".parse().unwrap();
        let deps = SwarmDeps {
            store: store.clone(),
            state_dir: state_dir.to_path_buf(),
            config: Arc::new(move || Ok(Arc::clone(&cfg))),
            readers: HashMap::new(),
            notifier: Arc::new(DummyNotifier),
            now: Arc::new(move || now),
            awake_ms: Arc::new(|| 0),
            chooser: None,
            workers: Arc::new(IdleWorkers),
            end_leftover: Arc::new(|_| {}),
            launch_engine: Arc::new(|_| Ok(())),
            keep_awake: false,
        };
        let req = StartRequest {
            workspace: repo,
            name: "Review login".to_string(),
            goal: "Review login flow".to_string(),
            steps: vec![PlanStepSpec {
                id: "find".to_string(),
                kind: "review".to_string(),
                difficulty: "low".to_string(),
                model: String::new(),
                choice: None,
                effort: String::new(),
                prompt: "Check login.".to_string(),
                returns: Default::default(),
                after: Vec::new(),
                for_each: None,
                variants: None,
                repeat: None,
                edits: false,
            }],
            ..Default::default()
        };
        let id = swarm::start(&deps, req, Starter::default())
            .unwrap()
            .swarm_id
            .unwrap();
        (store, deps, id)
    }

    #[test]
    fn snapshot_serializes_to_brief6_contract_and_keeps_provider_keys() {
        let dir = TempDir::new();
        let home = dir.path().join("home");
        let state = dir.path().join("state");
        let bins = dir.path().join("bins");
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&bins).unwrap();
        let fake_bin = bins.join("swarmyard");
        std::fs::write(&fake_bin, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let db = state.join("swarmyard.db");
        let (_store, deps, id) = seed_swarm(&state, &db);
        swarm::control(&deps, id, Action::Stop).unwrap();

        let cli_check = check_clis_in(&home, &db, std::slice::from_ref(&bins));
        let swarms = load_swarms_at(&db).unwrap();
        let snap = SwarmSnapshot {
            clis: cli_check.clis,
            picker: None,
            review: None,
            ultracode: cli_check.ultracode,
            limits: Some(Default::default()),
            capacity: Some(4),
            pressure: None,
            weekly_share: Some(10.0),
            keywords: KeywordsView::default(),
            swarms,
            error: None,
            syncing: false,
        };
        let val = serde_json::to_value(&snap).unwrap();
        assert_eq!(val["clis"].as_array().unwrap().len(), 3);
        assert_eq!(val["ultracode"], "claude");
        assert_eq!(val["weekly_share"], 10.0);
        assert!(val["keywords"]["built_in"].is_array());
        assert_eq!(val["keywords"]["added"], serde_json::json!([]));
        assert_eq!(val["syncing"], false);
        assert!(val["error"].is_null());
        assert_eq!(val["swarms"][0]["id"], id);
        assert_eq!(val["swarms"][0]["state"], "stopped");
        assert_eq!(val["swarms"][0]["opened"], false);
    }

    #[test]
    fn read_report_uses_stored_markdown_even_if_the_file_changes() {
        let dir = TempDir::new();
        let db = dir.path().join("swarmyard.db");
        let cfg = dir.path().join("config.yaml");
        let (store, deps, id) = seed_swarm(dir.path(), &db);
        assert_eq!(swarm::desktop_views(&store, 0).unwrap().len(), 1);
        assert!(read_result_in(&db, &cfg, id).is_err());
        assert!(read_result_in(&db, &cfg, -1).is_err());
        swarm::control(&deps, id, Action::Stop).unwrap();
        assert!(swarm::desktop_views(&store, 0).unwrap().is_empty());
        let expected = swarm::result_text(&deps, id).unwrap().unwrap();
        std::fs::write(swarm::result_file(dir.path(), id), "changed").unwrap();
        assert_eq!(read_result_in(&db, &cfg, id).unwrap(), expected);
        assert!(swarm::view(&store, id).unwrap().opened);
    }

    #[test]
    fn open_result_reads_only_db_result_file_rejects_tampering_and_marks_opened() {
        let dir = TempDir::new();
        let state = dir.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        let db = state.join("swarmyard.db");
        let cfg = dir.path().join("config.yaml");
        let (store, deps, id) = seed_swarm(&state, &db);
        swarm::control(&deps, id, Action::Stop).unwrap();

        let mut opened_path = None;
        let got = open_result_in(&db, &cfg, id, |p| {
            opened_path = Some(p.to_path_buf());
            Ok(())
        })
        .unwrap();
        assert_eq!(got, swarm::result_file(&state, id));
        assert_eq!(opened_path, Some(got.clone()));
        assert!(swarm::view(&store, id).unwrap().opened);

        // Replacing result.md with a symlink is refused.
        #[cfg(unix)]
        {
            let outside = dir.path().join("outside.txt");
            std::fs::write(&outside, "secret").unwrap();
            std::fs::remove_file(&got).unwrap();
            std::os::unix::fs::symlink(&outside, &got).unwrap();
            let err = open_result_in(&db, &cfg, id, |_| Ok(())).unwrap_err();
            assert!(err.contains("safely"), "{err}");
        }
    }

    #[test]
    fn app_controls_stop_and_resume_and_reports_refusal_as_plain_text() {
        let dir = TempDir::new();
        let state = dir.path().join("state");
        let bins = dir.path().join("bins");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&bins).unwrap();
        // Fake `swarmyard` binary that accepts `swarm-run` and exits cleanly.
        let fake_bin = bins.join("swarmyard");
        std::fs::write(&fake_bin, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let db = state.join("swarmyard.db");
        let cfg = dir.path().join("config.yaml");
        let (store, _deps, id) = seed_swarm(&state, &db);

        control_swarm_in(&db, &cfg, std::slice::from_ref(&bins), id, "stop").unwrap();
        assert_eq!(swarm::view(&store, id).unwrap().state, SwarmState::Stopped);

        control_swarm_in(&db, &cfg, std::slice::from_ref(&bins), id, "resume").unwrap();
        assert_eq!(swarm::view(&store, id).unwrap().state, SwarmState::Running);

        // Missing swarm returns a plain-English refusal sentence.
        let refusal =
            control_swarm_in(&db, &cfg, std::slice::from_ref(&bins), 999, "resume").unwrap_err();
        assert_eq!(refusal, "There is no swarm 999.");
    }

    #[test]
    fn the_setup_card_tells_each_problem_until_it_is_closed() {
        let store = Store::open_memory().unwrap();
        let check = |states: &[SyncState]| CliCheck {
            clis: [Host::Claude, Host::Codex, Host::Agy]
                .into_iter()
                .zip(states)
                .map(|(cli, &state)| CliSync {
                    cli,
                    state,
                    reason: String::new(),
                    changes: Vec::new(),
                    notes: Vec::new(),
                })
                .collect(),
            ..CliCheck::default()
        };
        use SyncState::{NeedsYou, NotInstalled, OutOfDate, Ready};
        let card = |states: &[SyncState]| setup_card_in(&store, &check(states), true);
        assert_eq!(card(&[NotInstalled; 3]), None);
        assert_eq!(card(&[Ready, NotInstalled, Ready]), None);
        let new = card(&[OutOfDate, Ready, NotInstalled]).unwrap();
        assert_eq!(new.clis.len(), 1);
        assert_eq!(card(&[OutOfDate, Ready, NotInstalled]), Some(new.clone()));
        (store.claim_notification(&new.key, Timestamp::now())).unwrap();
        assert_eq!(card(&[OutOfDate, Ready, NotInstalled]), None);
        assert!(card(&[OutOfDate, NeedsYou, NotInstalled]).is_some());
    }

    #[test]
    fn an_error_becomes_a_sentence_and_keeps_its_words() {
        assert_eq!(
            plain_error("write ~/.codex/hooks.json: Operation not permitted"),
            "Write ~/.codex/hooks.json: Operation not permitted."
        );
        assert_eq!(plain_error("  "), "Something went wrong.");
    }
}

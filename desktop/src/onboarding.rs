//! The "Welcome to Swarmyard" window.
//!
//! It opens by itself at the start of the app until it was finished or closed
//! once on this computer (the store remembers that under `KEY`), and any time
//! from the settings. The page decides what is seen; this side gives it the
//! data, does what Finish asks, and brings the window to the front.
//!
//! The state that tells whether the window is open or due lives in `Tray`
//! (`OnboardingState`), as the popup's and the card's do. Functions that touch
//! a window run on the main thread; the commands run off it. `tray::lock` is
//! taken only to read or change that state, never while calling a window, the
//! disk or another function that takes it. The work of one Finish has a lock of
//! its own (`WORK`), never held while anything slow runs.

use crate::swarm_view::{self, CliCheck};
use crate::{live, model_offer, popup, provider_offer, refresh, tray};
use jiff::Timestamp;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use swarmyard::config::{CardPreferences, Config, PROVIDER_ORDER, TIERS};
use swarmyard::config_edit::{self, ConfigEdit};
use swarmyard::install::CliSync;
use swarmyard::installed;
use swarmyard::instructions_check::{self, Check, Edit};
use swarmyard::profiles::{self, Limits, Profile};
use swarmyard::provider::{Reading, plan_size};
use swarmyard::store::{Store, default_db_path};
use tauri::{
    AppHandle, Emitter, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder, WindowEvent,
};

pub const LABEL: &str = "onboarding";
/// The event that tells the page it was opened again.
const EVENT: &str = "onboarding";
/// What the store remembers: this version of the onboarding was shown or done.
const KEY: &str = "onboarding:1";
const WIDTH: f64 = 576.0;
const HEIGHT: f64 = 740.0;
const MIN_WIDTH: f64 = 520.0;
const MIN_HEIGHT: f64 = 440.0;

// --- State

/// Whether the window is open or still to come. While it is either, the setup
/// card stays away: the window does the same job.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct OnboardingState {
    due: bool,
    open: bool,
}

impl OnboardingState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn holds_card(&self) -> bool {
        self.due || self.open
    }

    fn started(&mut self, due: bool) {
        self.due = due;
    }

    fn opened(&mut self) {
        self.open = true;
    }

    /// Finished, or put aside: it does not come by itself again.
    fn remembered(&mut self) {
        self.due = false;
    }

    fn closed(&mut self) {
        self.open = false;
        self.due = false;
    }
}

/// What one run of Finish keeps between tries, so that a try again does not
/// change a file twice. `busy` keeps two runs apart.
struct Work {
    /// The changes of the last check, as the page was told them.
    found: Vec<Edit>,
    /// Indexes into `found` that are in the files already.
    applied: BTreeSet<usize>,
    /// The settings that were saved already, as text.
    saved: Option<String>,
    busy: bool,
}

static WORK: Mutex<Work> = Mutex::new(Work {
    found: Vec::new(),
    applied: BTreeSet::new(),
    saved: None,
    busy: false,
});

fn work() -> std::sync::MutexGuard<'static, Work> {
    WORK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Frees `busy` however Finish ends.
struct Busy;

impl Busy {
    fn take() -> Result<Self, String> {
        let mut work = work();
        if work.busy {
            return Err("Setup is already running. Please wait a moment.".to_string());
        }
        work.busy = true;
        Ok(Busy)
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        work().busy = false;
    }
}

// --- What the store remembers

/// Whether the window has not been shown to the end on this computer. A store
/// that cannot be read is not a reason to ask the user.
pub fn due_at_start() -> bool {
    Store::open(default_db_path()).is_ok_and(|store| is_due(&store))
}

fn is_due(store: &Store) -> bool {
    matches!(store.is_claimed(KEY), Ok(false))
}

fn remember_in(store: &Store) -> Result<(), String> {
    let first = store
        .claim_notification(KEY, Timestamp::now())
        .map_err(|e| e.to_string())?;
    if first {
        model_offer::skip_news(store).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn remember() {
    let res = Store::open(default_db_path())
        .map_err(|e| e.to_string())
        .and_then(|store| remember_in(&store));
    if let Err(err) = res {
        eprintln!("swarmyard-desktop: remember the onboarding: {err}");
    }
}

// --- The window (main thread)

/// The app has started: opens the window when it is due. Call it before the
/// setup card is told, so that the card knows to stay away.
pub fn begin(app: &AppHandle, due: bool) {
    tray::lock(app).onboarding.started(due);
    if due {
        open(app);
    }
}

/// Shows the window, in front of everything, and tells a page that was there.
pub fn open(app: &AppHandle) {
    popup::hide(app);
    tray::lock(app).onboarding.opened();
    live::withdraw(app);
    let (window, again) = match window(app) {
        Some(window) => (window, true),
        None => match create(app) {
            Ok(window) => (window, false),
            Err(err) => {
                eprintln!("swarmyard-desktop: open the onboarding: {err}");
                tray::lock(app).onboarding.closed();
                return;
            }
        },
    };
    if again && let Err(err) = app.emit_to(LABEL, EVENT, ()) {
        eprintln!("swarmyard-desktop: tell the onboarding: {err}");
    }
    let shown = window
        .unminimize()
        .and_then(|()| window.show())
        .and_then(|()| if again { window.center() } else { Ok(()) })
        .and_then(|()| window.set_focus());
    if let Err(err) = shown {
        eprintln!("swarmyard-desktop: show the onboarding: {err}");
    }
    // The app has no Dock icon, so showing a window does not bring it forward.
    bring_forward();
}

fn create(app: &AppHandle) -> tauri::Result<WebviewWindow> {
    let builder = WebviewWindowBuilder::new(app, LABEL, WebviewUrl::App("onboarding.html".into()))
        .title("Welcome to Swarmyard")
        .inner_size(WIDTH, HEIGHT)
        .min_inner_size(MIN_WIDTH, MIN_HEIGHT)
        .center()
        .resizable(true)
        .minimizable(true)
        .closable(true)
        .always_on_top(false)
        .skip_taskbar(false)
        .visible_on_all_workspaces(false)
        .visible(true)
        .focused(true)
        .accept_first_mouse(true);
    // The system's buttons sit over the page's top left; the page has room for them.
    #[cfg(target_os = "macos")]
    let builder = builder
        .title_bar_style(tauri::TitleBarStyle::Overlay)
        .hidden_title(true);
    let window = builder.build()?;
    let handle = app.clone();
    window.on_window_event(move |event| {
        if let WindowEvent::CloseRequested { api, .. } = event {
            api.prevent_close();
            dismiss(&handle);
        }
    });
    Ok(window)
}

fn window(app: &AppHandle) -> Option<WebviewWindow> {
    app.get_webview_window(LABEL)
}

/// Hides the window and remembers that it was shown.
pub fn dismiss(app: &AppHandle) {
    tray::lock(app).onboarding.closed();
    if let Some(window) = window(app) {
        let _ = window.hide();
    }
    // The store waits for the disk: not on the main thread.
    let handle = app.clone();
    std::thread::spawn(move || {
        remember();
        model_offer::look(&handle);
    });
}

/// Makes this app the active one: the system gives a window of an app without
/// a Dock icon no turn by itself.
#[cfg(target_os = "macos")]
fn bring_forward() {
    use objc2::MainThreadMarker;
    use objc2_app_kit::NSApplication;
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    #[allow(deprecated)] // The newer call yields to the app in front.
    NSApplication::sharedApplication(mtm).activateIgnoringOtherApps(true);
}

#[cfg(not(target_os = "macos"))]
fn bring_forward() {}

// --- What the page is told

#[derive(Debug, Serialize)]
pub struct ProviderView {
    pub name: String,
    pub installed: bool,
    /// The plan as a person says it, such as `Max 20x`.
    pub plan: String,
    pub size: u8,
}

#[derive(Debug, Serialize)]
pub struct Current {
    pub limits: Limits,
    pub kinds: BTreeMap<String, String>,
}

#[derive(Debug, Serialize)]
pub struct Picker {
    pub provider: String,
    pub cli_model_id: String,
    pub label: String,
}

#[derive(Debug, Serialize)]
pub struct Snapshot {
    pub version: &'static str,
    /// Never closed or finished before on this computer.
    pub first: bool,
    pub theme: swarmyard::config::AppTheme,
    pub card: CardPreferences,
    pub providers: Vec<ProviderView>,
    pub tools: Vec<provider_offer::Found>,
    pub suggested: &'static str,
    pub profiles: &'static [Profile],
    pub current: Current,
    pub levels: BTreeMap<&'static str, Vec<OwnModel>>,
    /// The jobs with models of their own once Finish is done, first choice first.
    /// Empty: no installed app can do the job.
    pub own: BTreeMap<String, Vec<OwnModel>>,
    pub picker: Option<Picker>,
    pub clis: Vec<CliSync>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct OwnModel {
    name: String,
    provider: String,
}

fn own_models(cfg: &Config) -> BTreeMap<String, Vec<OwnModel>> {
    let cfg = profiles::with_own_models(cfg);
    let names = |kind: &String| {
        let mut entries = match cfg.cell(kind, "medium") {
            Ok(cell) if cell.stand_in => return None, // its level decides after all
            Ok(cell) => cell.entries,
            Err(_) => Vec::new(),
        };
        entries.sort_by_key(|e| std::cmp::Reverse(e.weight));
        let models = (entries.iter())
            .filter_map(|e| cfg.models.get(&e.model))
            .map(|m| OwnModel {
                name: m.name.clone(),
                provider: m.provider.clone(),
            })
            .collect();
        Some((kind.clone(), models))
    };
    (cfg.cells.iter())
        .filter(|(_, by)| by.contains_key("medium") || by.contains_key("default"))
        .filter_map(|(kind, _)| names(kind))
        .collect()
}

/// A plan as the provider stores it (`default_claude_max_20x`, `pro`) in words.
fn plan_name(provider: &str, plan: &str) -> String {
    let lower = plan.trim().to_lowercase();
    let rest = lower.strip_prefix("default_").unwrap_or(&lower);
    let rest = rest
        .strip_prefix(provider)
        .and_then(|r| r.strip_prefix('_'))
        .unwrap_or(rest);
    let words = rest
        .split(|c: char| c == '_' || c == '-' || c.is_whitespace())
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let mut chars = words.chars();
    chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

/// One entry per known provider. A provider that is installed but switched off
/// counts as installed, but its plan is no reason to suggest anything.
fn providers_of(cfg: &Config, readings: &BTreeMap<String, Reading>) -> Vec<ProviderView> {
    PROVIDER_ORDER
        .iter()
        .map(|name| {
            let plan = readings.get(*name).map_or("", |r| r.plan.as_str());
            ProviderView {
                name: (*name).to_string(),
                installed: cfg.installed(name),
                plan: plan_name(name, plan),
                size: if cfg.enabled(name) {
                    plan_size(name, plan)
                } else {
                    0
                },
            }
        })
        .collect()
}

/// The names the user gave the models of each level, in the order of the level.
fn levels_of(cfg: &Config) -> BTreeMap<&'static str, Vec<OwnModel>> {
    TIERS
        .iter()
        .map(|tier| {
            let mut names = Vec::new();
            for entry in cfg.levels.get(*tier).into_iter().flatten() {
                let Some(model) = cfg.models.get(&entry.model) else {
                    continue;
                };
                let entry = OwnModel {
                    name: model.name.clone(),
                    provider: model.provider.clone(),
                };
                if !names.contains(&entry) {
                    names.push(entry);
                }
            }
            (*tier, names)
        })
        .collect()
}

fn snapshot_of(
    cfg: &Config,
    readings: &BTreeMap<String, Reading>,
    tools: Vec<provider_offer::Found>,
    clis: Vec<CliSync>,
    first: bool,
) -> Snapshot {
    let current = profiles::of_config(cfg);
    // Let the page preview a tick or untick without changing the file.
    let mut levels = levels_of(cfg);
    for (tier, models) in levels_of(swarmyard::config::more_providers()) {
        levels
            .entry(tier)
            .or_default()
            .extend(models.into_iter().filter(|model| {
                !swarmyard::providers::is_local(&model.provider)
                    && !cfg.providers.contains_key(&model.provider)
                    && tools.iter().any(|t| t.offers(&model.provider))
            }));
    }
    Snapshot {
        version: swarmyard::VERSION,
        first,
        theme: cfg.app.theme,
        card: cfg.app.card(),
        providers: providers_of(cfg, readings),
        tools,
        suggested: profiles::suggest(cfg, readings),
        profiles: profiles::all(),
        current: Current {
            limits: current.limits,
            kinds: current.kinds,
        },
        levels,
        own: own_models(cfg),
        picker: instructions_check::picker(cfg, readings).map(|(who, label)| Picker {
            provider: who.provider,
            cli_model_id: who.cli_model_id,
            label,
        }),
        clis,
    }
}

fn home() -> Result<PathBuf, String> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| "Your home folder could not be found.".to_string())
}

/// The settings as they are now, and the last readings of the providers.
fn load() -> Result<(Config, BTreeMap<String, Reading>), String> {
    let path = swarmyard::config::default_path();
    let cfg = Config::load_or_builtin(&path)
        .map(|cfg| cfg.with_missing(installed::missing()))
        .map_err(|e| format!("Your settings could not be read: {e}"))?;
    // No database yet is no readings, not an error.
    let readings = Store::open_read_only_or_empty(default_db_path())
        .and_then(|store| store.view(|tx| tx.latest_readings()))
        .unwrap_or_default();
    Ok((cfg, readings))
}

/// When the plans were last asked for, so that nobody asks twice in a row.
static ASKED: Mutex<Option<Instant>> = Mutex::new(None);
const ASK_AGAIN: Duration = Duration::from_secs(60);

/// Only Claude and Codex consistently report a plan name.
fn plans_missing(cfg: &Config, readings: &BTreeMap<String, Reading>) -> bool {
    (PROVIDER_ORDER.iter())
        .filter(|p| cfg.enabled(p) && !swarmyard::providers::is_local(p))
        .any(|p| match readings.get(*p) {
            None => true,
            Some(r) => matches!(*p, "claude" | "codex") && r.plan.is_empty(),
        })
}

/// `load`, after asking the providers when their plans are not known yet: on a new
/// computer nothing was read so far. Others who need the same wait for it.
fn load_with_plans() -> Result<(Config, BTreeMap<String, Reading>), String> {
    let mut asked = ASKED.lock().unwrap_or_else(|e| e.into_inner());
    let (cfg, readings) = load()?;
    let again = asked.is_none_or(|at| at.elapsed() >= ASK_AGAIN);
    if !again || !plans_missing(&cfg, &readings) {
        return Ok((cfg, readings));
    }
    if let Err(err) = refresh::collect_once(refresh::Trigger::Setup) {
        eprintln!("swarmyard-desktop: ask the providers for their plans: {err}");
    }
    *asked = Some(Instant::now());
    load()
}

/// Everything the page shows. Reads the disk, and may ask the providers: not on
/// the main thread.
pub fn snapshot() -> Result<Snapshot, String> {
    let (cfg, readings) = load_with_plans()?;
    let store = Store::open_read_only_or_empty(default_db_path()).map_err(|e| e.to_string())?;
    Ok(snapshot_of(
        &cfg,
        &readings,
        provider_offer::setup(&cfg, &readings, &store),
        swarm_view::check_clis().clis,
        is_due(&store),
    ))
}

/// Looks at the instructions. Up to a minute: not on the main thread.
pub fn check() -> Result<Check, String> {
    let (cfg, readings) = load_with_plans()?;
    let found = instructions_check::find(&home()?, &cfg, &readings);
    let mut work = work();
    work.found.clone_from(&found.edits);
    work.applied.clear();
    Ok(found)
}

// --- Finish

/// The changes to make now: the accepted ones that are not in the files yet.
fn pending(
    found: &[Edit],
    applied: &BTreeSet<usize>,
    wanted: &[usize],
) -> Result<Vec<(usize, Edit)>, String> {
    let mut out: Vec<(usize, Edit)> = Vec::new();
    for &index in wanted {
        let edit = found.get(index).ok_or_else(|| {
            "A change you chose is not on the list any more. Check your instructions again."
                .to_string()
        })?;
        if !applied.contains(&index) && out.iter().all(|(i, _)| *i != index) {
            out.push((index, edit.clone()));
        }
    }
    Ok(out)
}

/// `what` and the reason, as one sentence.
fn sentence(what: &str, why: &str) -> String {
    let why = why.trim().trim_end_matches('.');
    if why.is_empty() {
        format!("{what}.")
    } else {
        format!("{what}: {why}.")
    }
}

/// What the user is told when parts failed; `None` when none did.
fn problems_text(problems: &[String]) -> Option<String> {
    (!problems.is_empty()).then(|| problems.join(" "))
}

fn apply_instructions(wanted: &[usize]) -> Result<(), String> {
    let todo = {
        let work = work();
        pending(&work.found, &work.applied, wanted)?
    };
    if todo.is_empty() {
        return Ok(());
    }
    let edits: Vec<Edit> = todo.iter().map(|(_, e)| e.clone()).collect();
    instructions_check::apply(&home()?, &default_db_path(), &edits)?;
    work().applied.extend(todo.iter().map(|(i, _)| *i));
    Ok(())
}

/// Saves the profile with what the user adjusted, once for the same request.
fn apply_settings(
    app: &AppHandle,
    profile: &str,
    limits: Option<Limits>,
    kinds: Option<BTreeMap<String, String>>,
    card: Option<CardPreferences>,
) -> Result<(), String> {
    let key =
        serde_json::to_string(&(profile, &limits, &kinds, card)).map_err(|e| e.to_string())?;
    if work().saved.as_deref() == Some(&key) {
        return Ok(());
    }
    let edit = ConfigEdit::ApplyProfile {
        profile: profile.to_string(),
        limits,
        kinds,
        card,
    };
    config_edit::apply(&swarmyard::config::default_path(), &edit)?;
    work().saved = Some(key);
    tray::reread(app);
    Ok(())
}

/// Whether setting up the coding agents would change anything.
fn needs_setup(check: &CliCheck) -> bool {
    check.clis.iter().any(|c| c.state.needs_attention())
}

/// Sets up the installed coding agents that are not set up, as the popup does.
fn setup_agents(app: &AppHandle) -> Result<(), String> {
    if !needs_setup(&swarm_view::check_clis()) {
        return Ok(());
    }
    tray::begin_sync(app)?;
    let res = swarm_view::sync_clis(None);
    tray::finish_sync(app, swarm_view::check_clis());
    res
}

/// Provider compatibility must be settled before any file changes. After
/// that, do what Finish asks, part by part. A part that fails does not stop the
/// others, and a part that is done is not done again on the next try. The
/// answer is a sentence when any part failed; then it is not remembered as done.
pub fn finish(
    app: &AppHandle,
    profile: &str,
    limits: Option<Limits>,
    kinds: Option<BTreeMap<String, String>>,
    card: Option<CardPreferences>,
    edits: &[usize],
    providers: &provider_offer::Choices,
) -> Result<(), String> {
    let _busy = Busy::take()?;
    provider_offer::apply(providers)?;
    let mut problems = Vec::new();
    if let Err(err) = apply_instructions(edits) {
        problems.push(sentence("Your instructions were left as they are", &err));
    }
    if let Err(err) = apply_settings(app, profile, limits, kinds, card) {
        problems.push(sentence("Your settings could not be saved", &err));
    }
    if let Err(err) = setup_agents(app) {
        problems.push(sentence("The coding agents could not be set up", &err));
    }
    if let Some(text) = problems_text(&problems) {
        return Err(text);
    }
    remember();
    {
        // Done: the next run starts from nothing.
        let mut work = work();
        work.found.clear();
        work.applied.clear();
        work.saved = None;
    }
    // The window stays open until the user closes it; it is no longer due.
    tray::on_main(app, |app| tray::lock(app).onboarding.remembered());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use swarmyard::config::DEFAULT_YAML;
    use swarmyard::provider::ReadingStatus;

    fn edit(file: &str) -> Edit {
        Edit {
            file: file.to_string(),
            old: "a".to_string(),
            new: "b".to_string(),
            why: "w".to_string(),
        }
    }

    fn reading(provider: &str, plan: &str) -> Reading {
        Reading {
            provider: provider.to_string(),
            taken_at: Timestamp::UNIX_EPOCH,
            status: ReadingStatus::Ok,
            err: String::new(),
            windows: Vec::new(),
            credits: Vec::new(),
            available_credits: 0,
            plan: plan.to_string(),
            newer_err: String::new(),
            login: String::new(),
        }
    }

    fn config() -> Config {
        Config::from_yaml(DEFAULT_YAML, "test").unwrap()
    }

    #[test]
    fn plans_are_told_in_words() {
        assert_eq!(plan_name("claude", "default_claude_max_20x"), "Max 20x");
        assert_eq!(plan_name("claude", "default_claude_pro"), "Pro");
        assert_eq!(plan_name("claude", "max"), "Max");
        assert_eq!(plan_name("codex", "Pro"), "Pro");
        assert_eq!(plan_name("codex", "plus"), "Plus");
        assert_eq!(plan_name("codex", "  "), "");
        assert_eq!(plan_name("antigravity", ""), "");
        // Only the provider's own name is dropped.
        assert_eq!(plan_name("codex", "claude_max"), "Claude max");
    }

    #[test]
    fn plans_are_asked_for_until_they_are_known() {
        let mut cfg = config();
        let mut readings = BTreeMap::new();
        assert!(plans_missing(&cfg, &readings));
        for (name, plan) in [("claude", "max"), ("codex", "pro"), ("antigravity", "")] {
            readings.insert(name.to_string(), reading(name, plan));
        }
        assert!(!plans_missing(&cfg, &readings));
        cfg.providers.insert(
            "grok".into(),
            swarmyard::config::more_providers().providers["grok"].clone(),
        );
        assert!(plans_missing(&cfg, &readings));
        readings.insert("grok".into(), reading("grok", ""));
        assert!(!plans_missing(&cfg, &readings));
        // Read by a version that did not ask for the plan.
        readings.insert("codex".to_string(), reading("codex", ""));
        assert!(plans_missing(&cfg, &readings));
    }

    #[test]
    fn the_card_stays_away_while_the_window_is_due_or_open() {
        let mut state = OnboardingState::new();
        assert!(!state.holds_card());
        state.started(true);
        assert!(state.holds_card());
        state.opened();
        state.remembered();
        assert!(state.holds_card(), "still open");
        state.closed();
        assert!(!state.holds_card());
        state.started(false);
        assert!(!state.holds_card());
        state.opened();
        assert!(state.holds_card(), "opened from the settings");
    }

    #[test]
    fn it_is_due_until_it_was_finished_or_closed() {
        let dir = std::env::temp_dir().join(format!("swarmyard-onb-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(dir.join("onboarding.db")).unwrap();
        assert!(is_due(&store));
        remember_in(&store).unwrap();
        assert!(!is_due(&store));
        // Finishing after closing, or twice, is no error.
        remember_in(&store).unwrap();
        assert!(!is_due(&store));
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn only_accepted_changes_that_are_not_made_yet_are_pending() {
        let found = [edit("~/a"), edit("~/b"), edit("~/c")];
        let none = BTreeSet::new();
        let all = pending(&found, &none, &[0, 2]).unwrap();
        assert_eq!(all.iter().map(|(i, _)| *i).collect::<Vec<_>>(), [0, 2]);
        // A second try after the first one made change 0.
        let done = BTreeSet::from([0]);
        let rest = pending(&found, &done, &[0, 2]).unwrap();
        assert_eq!(rest.iter().map(|(i, _)| *i).collect::<Vec<_>>(), [2]);
        // The same index twice is one change.
        assert_eq!(pending(&found, &none, &[1, 1]).unwrap().len(), 1);
        assert!(pending(&found, &none, &[]).unwrap().is_empty());
    }

    #[test]
    fn a_change_that_is_not_on_the_list_is_refused() {
        let found = [edit("~/a")];
        let err = pending(&found, &BTreeSet::new(), &[1]).unwrap_err();
        assert!(err.contains("not on the list"), "{err}");
    }

    #[test]
    fn failures_are_told_as_sentences() {
        assert_eq!(
            sentence("Your settings could not be saved", "disk full."),
            "Your settings could not be saved: disk full."
        );
        assert_eq!(sentence("It failed", " "), "It failed.");
        assert_eq!(problems_text(&[]), None);
        let two = problems_text(&["One.".to_string(), "Two.".to_string()]);
        assert_eq!(two.as_deref(), Some("One. Two."));
    }

    #[test]
    fn a_busy_run_is_not_started_twice() {
        let first = Busy::take().unwrap();
        assert!(Busy::take().is_err());
        drop(first);
        drop(Busy::take().unwrap());
    }

    #[test]
    fn plans_come_from_the_stored_readings() {
        let cfg = config();
        let readings = BTreeMap::from([
            (
                "claude".to_string(),
                reading("claude", "default_claude_max_20x"),
            ),
            ("codex".to_string(), reading("codex", "plus")),
        ]);
        let list = providers_of(&cfg, &readings);
        let names: Vec<_> = list.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, PROVIDER_ORDER);
        assert_eq!(list[0].plan, "Max 20x");
        assert_eq!(list[1].plan, "Plus");
        assert_eq!(list[2].plan, "");
        assert_eq!(list[0].size, plan_size("claude", "default_claude_max_20x"));
    }

    #[test]
    fn a_missing_command_is_not_installed() {
        let cfg = config().with_missing(BTreeSet::from(["codex".to_string()]));
        let list = providers_of(&cfg, &BTreeMap::new());
        assert!(list[0].installed);
        assert!(!list[1].installed);
        assert_eq!(list[1].size, 0);
    }

    #[test]
    fn levels_name_the_models_of_the_users_config() {
        let cfg = config();
        let levels = levels_of(&cfg);
        let mut keys: Vec<_> = levels.keys().copied().collect();
        keys.sort_by_key(|k| TIERS.iter().position(|t| t == k));
        assert_eq!(keys, TIERS);
        for names in levels.values() {
            let unique: BTreeSet<_> = names.iter().collect();
            assert_eq!(unique.len(), names.len(), "no name twice");
        }
        assert!(levels.values().any(|names| !names.is_empty()));
    }

    #[test]
    fn the_snapshot_has_what_the_page_reads() {
        let cfg = config();
        let snap = snapshot_of(&cfg, &BTreeMap::new(), Vec::new(), Vec::new(), true);
        let json = serde_json::to_value(&snap).unwrap();
        for key in [
            "version",
            "first",
            "providers",
            "tools",
            "suggested",
            "profiles",
            "current",
            "levels",
            "picker",
            "clis",
        ] {
            assert!(json.get(key).is_some(), "{key}");
        }
        let ids: Vec<_> = snap.profiles.iter().map(|p| p.id.as_str()).collect();
        assert!(ids.contains(&snap.suggested));
        assert_eq!(json["first"], true);
        for part in ["limits", "kinds"] {
            assert!(json["current"].get(part).is_some(), "{part}");
        }
        for key in ["at_once", "agents", "hours", "weekly_share"] {
            assert!(json["profiles"][0]["limits"].get(key).is_some(), "{key}");
        }
    }

    #[test]
    fn the_page_may_send_its_limits() {
        let sent = r#"{"at_once":4,"agents":14,"hours":2,"weekly_share":10}"#;
        let limits: Limits = serde_json::from_str(sent).unwrap();
        assert_eq!((limits.at_once, limits.agents), (4, 14));
        let half = r#"{"at_once":2,"agents":6,"hours":0.5,"weekly_share":5}"#;
        assert!(serde_json::from_str::<Limits>(half).is_ok());
    }

    /// The names in `call('name'` or `invoke('name'` of a page.
    fn calls_of(page: &str) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        for opener in ["call('", "invoke('"] {
            for part in page.split(opener).skip(1) {
                if let Some(name) = part.split('\'').next() {
                    out.insert(name.to_string());
                }
            }
        }
        out
    }

    fn permission_of(command: &str) -> String {
        format!("allow-{}", command.replace('_', "-"))
    }

    #[test]
    fn every_call_of_the_page_is_a_command_the_window_may_make() {
        let build = include_str!("../build.rs");
        let capability = include_str!("../capabilities/onboarding.json");
        let calls = calls_of(include_str!("../dist/onboarding.js"));
        assert!(calls.len() >= 4, "{calls:?}");
        for command in &calls {
            assert!(
                build.contains(&format!("\"{command}\"")),
                "{command} in build.rs"
            );
            let permission = format!("\"{}\"", permission_of(command));
            assert!(capability.contains(&permission), "{command} is allowed");
        }
        // And nothing more than the page needs.
        let allowed = capability.matches("\"allow-onboarding-").count();
        assert_eq!(allowed, calls.len(), "{calls:?}");
        assert!(capability.contains("core:window:allow-start-dragging"));
        assert!(include_str!("../dist/onboarding.html").contains("data-tauri-drag-region"));
    }

    #[test]
    fn the_settings_of_the_popup_can_open_the_window() {
        let popup = include_str!("../dist/popup.js");
        assert!(popup.contains("action('onboarding_open')"));
        assert!(popup.contains("Run setup again"));
        let capability = include_str!("../capabilities/popup.json");
        assert!(capability.contains(&format!("\"{}\"", permission_of("onboarding_open"))));
        // The popup may not run the window's own work.
        assert!(!capability.contains("allow-onboarding-finish"));
    }

    #[test]
    fn nothing_to_set_up_means_nothing_is_run() {
        assert!(!needs_setup(&CliCheck::default()));
    }
}

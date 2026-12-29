//! The tray icon and the state it and the popup show.
//!
//! `Tray` is the only owner of that state. It changes on the main thread only.
//!
//! The item shows one icon per provider, coloured like its primary usage bar
//! (`summary` decides, `menubar` draws), or the Swarmyard mark when
//! there is nothing to show.
//!
//! The icon has no menu. macOS opens an attached menu by itself, on any button,
//! when the item sits among the hidden menu bar items, and the app never hears
//! of the click. Everything a menu would offer is in the popup.

use crate::adaptive::Notice;
use crate::config_view::{self, ConfigView};
use crate::live::{self, LiveState};
#[cfg(target_os = "macos")]
use crate::menubar;
use crate::mode_control::{self, Card, CardView, ModesView};
use crate::model_offer;
use crate::onboarding::{self, OnboardingState};
use crate::popup::{self, PopupState};
use crate::refresh;
use crate::summary::{self, View};
use crate::swarm_view::{self, CliCheck, SwarmSnapshot};
use crate::usage_view;
use serde::Serialize;
use std::path::Path;
use std::sync::{Mutex, MutexGuard, mpsc};
use std::time::{Duration, Instant, SystemTime};
use swarmyard::cli::status;
use swarmyard::forecast::Forecast;
use swarmyard::modes::Active;
use swarmyard::outlook::{Together, all_of};
use swarmyard::server::StatusResult;
use swarmyard::swarm::{SwarmState, SwarmView};
use swarmyard::trigger::KeywordsView;
use swarmyard::usage::Summary;
use tauri::image::Image;
use tauri::tray::{MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_autostart::ManagerExt;

const POLL_INTERVAL: Duration = Duration::from_secs(60);
/// How soon a config change made elsewhere, in a chat or an editor, shows.
const CONFIG_INTERVAL: Duration = Duration::from_secs(1);
/// How closely the snapshot follows a running or paused swarm.
const SWARM_INTERVAL: Duration = Duration::from_secs(2);
/// The Swarmyard mark, for when there is nothing to show.
const MARK_PNG: &[u8] = include_bytes!("../icons/tray.png");
/// The event the popup listens to.
const SNAPSHOT_EVENT: &str = "snapshot";

/// Everything the popup shows, as one value: sent whole, never in parts.
#[derive(Debug, Clone, Serialize)]
pub struct Snapshot {
    pub status: Option<StatusResult>,
    /// Why the status could not be read.
    pub error: Option<String>,
    pub refreshing: bool,
    /// Why the last refresh failed, until one succeeds.
    pub refresh_error: Option<String>,
    pub autostart: bool,
    pub version: &'static str,
    /// When each quota is likely to run out; a quota may have no entry.
    pub forecasts: Vec<Forecast>,
    /// How each quota stands: the colours and words of the popup.
    pub verdicts: Vec<summary::Verdict>,
    /// Whether the plans last, also a single one; `None` when that cannot be told.
    pub together: Option<Together>,
    pub config: ConfigView,
    pub tools: Vec<crate::provider_offer::Found>,
    pub has_offer: bool,
    pub swarm: SwarmSnapshot,
    /// Counts of the tool calls of the last week.
    pub usage: Summary,
    /// Which mode is on; `None` while the settings cannot be read.
    pub modes: Option<ModesView>,
}

/// Tells one state of the config file from another without reading it. A save
/// replaces the file, so the inode changes even when time and size do not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    modified: Option<SystemTime>,
    len: u64,
    inode: u64,
}

impl FileStamp {
    /// `None` when there is no file. Follows links, as reading the config does.
    fn of(path: &Path) -> Option<Self> {
        let meta = std::fs::metadata(path).ok()?;
        #[cfg(unix)]
        let inode = std::os::unix::fs::MetadataExt::ino(&meta);
        #[cfg(not(unix))]
        let inode = 0;
        Some(Self {
            modified: meta.modified().ok(),
            len: meta.len(),
            inode,
        })
    }
}

/// What one look at the disk gives: the database and the config.
struct Reading {
    /// The config file this reading shows.
    config_file: Option<FileStamp>,
    status: Result<StatusResult, String>,
    forecasts: Vec<Forecast>,
    output_windows: crate::output::Windows,
    config: ConfigView,
    capacity: Option<usize>,
    pressure: Option<crate::pressure::Report>,
    swarm_limits: Option<swarmyard::config::SwarmLimitConfig>,
    swarm_weekly_share: Option<f64>,
    swarm_keywords: KeywordsView,
    usage: Summary,
    modes: Option<ModesView>,
}

impl Reading {
    fn take() -> Self {
        let path = swarmyard::config::default_path();
        // Before the content: a save in between is then noticed as a change.
        let config_file = FileStamp::of(&path);
        let (status, forecasts, output_windows) = match status::load_status_and_history() {
            Ok((status, history)) => {
                let forecasts = swarmyard::forecast::forecasts(&status, &history);
                let windows = crate::output::windows(&status, &history);
                (Ok(status), forecasts, windows)
            }
            Err(err) => (Err(err.to_string()), Vec::new(), Default::default()),
        };
        let loaded = config_view::load_all(&path);
        let pressure = crate::pressure::report(&loaded, status.as_ref().ok(), &forecasts);
        Self {
            config_file,
            status,
            forecasts,
            output_windows,
            config: loaded.view,
            capacity: loaded.capacity,
            pressure,
            swarm_limits: loaded.swarm_limits,
            swarm_weekly_share: loaded.swarm_weekly_share,
            swarm_keywords: loaded.swarm_keywords,
            usage: usage_view::load(&loaded.usage),
            modes: loaded.modes,
        }
    }

    /// A new look that also tells about the pace, and may switch the mode.
    fn take_and_tell(app: &AppHandle) -> Self {
        let reading = Self::take();
        let switched = (reading.status.as_ref())
            .is_ok_and(|status| mode_control::look(app, status, &reading.forecasts));
        if switched { Self::take() } else { reading }
    }
}

#[derive(Default)]
struct ReadOrder(u64);

impl ReadOrder {
    fn begin(&mut self) -> u64 {
        self.0 += 1;
        self.0
    }

    fn finish<T>(&self, epoch: u64, current: &mut T, reading: T) {
        if self.0 == epoch {
            *current = reading;
        }
    }
}

pub struct Tray {
    icon: TrayIcon,
    /// What the item shows now; `None` before the first time.
    shown: Option<View>,
    reading: Reading,
    cli_check: CliCheck,
    cli_checked_at: Option<Instant>,
    swarms: Result<Vec<SwarmView>, String>,
    syncing: bool,
    refreshing: bool,
    refresh_error: Option<String>,
    autostart: bool,
    reads: ReadOrder,
    pub popup: PopupState,
    pub live: LiveState,
    pub tools: Vec<crate::provider_offer::Found>,
    /// What waits to be told on the card, the oldest first.
    pub notices: Vec<Card>,
    /// The last number given to a notice.
    last_notice: u64,
    card_shown: CardView,
    pub onboarding: OnboardingState,
}

impl Tray {
    pub fn swarm_capacity(&self) -> Option<usize> {
        self.reading.capacity
    }

    pub fn can_review_offer(&self) -> bool {
        self.live.offer.is_some() && self.live.setup.is_none() && self.notices.is_empty()
    }

    pub fn output_windows(&self) -> crate::output::Windows {
        self.reading.output_windows.clone()
    }

    pub fn snapshot(&self) -> Snapshot {
        let (status, error) = match &self.reading.status {
            Ok(res) => {
                let mut res = res.clone();
                summary::best_first(&mut res, &self.reading.forecasts);
                (Some(res), None)
            }
            Err(err) => (None, Some(err.clone())),
        };
        let (swarms, swarm_error) = match &self.swarms {
            Ok(list) => (list.clone(), None),
            Err(err) => (Vec::new(), Some(err.clone())),
        };
        let together = together_of(status.as_ref(), &self.reading.forecasts);
        let verdicts = (status.as_ref())
            .map(|s| summary::verdicts(s, &self.reading.forecasts, self.reading.config.theme))
            .unwrap_or_default();
        Snapshot {
            status,
            verdicts,
            together,
            error,
            refreshing: self.refreshing,
            refresh_error: self.refresh_error.clone(),
            autostart: self.autostart,
            version: swarmyard::VERSION,
            forecasts: self.reading.forecasts.clone(),
            config: self.reading.config.clone(),
            tools: self.tools.clone(),
            has_offer: self.can_review_offer(),
            swarm: SwarmSnapshot {
                clis: self.cli_check.clis.clone(),
                ultracode: self.cli_check.ultracode.clone(),
                limits: self.reading.swarm_limits,
                capacity: self.swarm_capacity(),
                pressure: self.reading.pressure,
                weekly_share: self.reading.swarm_weekly_share,
                keywords: self.reading.swarm_keywords.clone(),
                swarms,
                error: swarm_error,
                syncing: self.syncing,
            },
            usage: self.reading.usage.clone(),
            modes: self.reading.modes.clone(),
        }
    }

    pub fn modes(&self) -> Option<&ModesView> {
        self.reading.modes.as_ref()
    }

    /// Puts a notice on the card. The next `show` brings it there.
    pub fn tell(&mut self, notice: Notice, before: Option<Active>) {
        self.last_notice += 1;
        let card = Card::new(self.last_notice, notice, before);
        self.notices.push(card);
    }

    /// What the card shows about modes.
    pub fn card(&self) -> CardView {
        // One thing at a time: they come when the welcome window is closed.
        let notices = match self.onboarding.holds_card() {
            true => Vec::new(),
            false => self.notices.clone(),
        };
        CardView {
            modes: self.reading.modes.clone(),
            notices,
        }
    }

    /// Brings the card in line with the mode and the notices.
    pub fn send_card(&mut self, app: &AppHandle) {
        let card = self.card();
        let same = |a: &CardView, b: &CardView| {
            let on = |c: &CardView| c.modes.as_ref().map(|m| (m.home.clone(), m.active.clone()));
            a.notices == b.notices && on(a) == on(b)
        };
        if !same(&card, &self.card_shown) {
            let news = card.asks() && !self.card_shown.asks();
            self.card_shown = card.clone();
            live::modes(&mut self.live, app, card, news);
        }
    }

    fn has_open_swarm(&self) -> bool {
        self.swarms.as_ref().is_ok_and(|list| {
            list.iter()
                .any(|s| matches!(s.state, SwarmState::Running | SwarmState::Paused))
        })
    }

    fn set_cli_check(&mut self, check: CliCheck) {
        self.cli_check = check;
        self.cli_checked_at = Some(Instant::now());
    }

    /// Brings the icon and the popup in line with the state.
    fn show(&mut self, app: &AppHandle) -> tauri::Result<()> {
        self.autostart = app.autolaunch().is_enabled().unwrap_or(false);
        let view = summary::view(
            &self.reading.status,
            &self.reading.forecasts,
            &jiff::tz::TimeZone::system(),
            self.reading.config.theme,
        );
        // A palette change does not change the live groups or reopen the dock.
        if self.live.theme != self.reading.config.theme {
            self.live.theme = self.reading.config.theme;
            app.emit("theme-changed", self.live.theme)?;
        }
        if self.shown.as_ref() != Some(&view) {
            paint(&self.icon, &view)?;
            self.shown = Some(view);
        }
        send(app, self.snapshot());
        self.send_card(app);
        Ok(())
    }
}

/// A single plan counts too: Burn offers to last until its reset.
fn together_of(status: Option<&StatusResult>, forecasts: &[Forecast]) -> Option<Together> {
    all_of(status?, forecasts)
}

/// Puts the icons and the words of `view` on the tray item.
#[cfg(target_os = "macos")]
fn paint(icon: &TrayIcon, view: &View) -> tauri::Result<()> {
    let words = view.words.clone();
    if view.marks.is_empty() {
        // The template mark takes the menu bar's colour by itself.
        icon.set_icon_with_as_template(Some(Image::from_bytes(MARK_PNG)?), true)?;
        icon.with_inner_tray_icon(move |inner| menubar::label(inner.ns_status_item(), &words))?;
    } else {
        let marks = view.marks.clone();
        icon.with_inner_tray_icon(move |inner| {
            menubar::paint(inner.ns_status_item(), &marks, &words);
        })?;
    }
    // After the image, so that the click area grows or shrinks with the item.
    icon.set_tooltip(Some(&view.words))
}

/// Without the drawing there is the mark and the words.
#[cfg(not(target_os = "macos"))]
fn paint(icon: &TrayIcon, view: &View) -> tauri::Result<()> {
    icon.set_tooltip(Some(&view.words))
}

pub fn lock(app: &AppHandle) -> MutexGuard<'_, Tray> {
    app.state::<Mutex<Tray>>()
        .inner()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// What the popup shows now, for the `snapshot` command.
pub fn current(app: &AppHandle) -> Snapshot {
    lock(app).snapshot()
}

/// Sends the popup a snapshot. The only place that emits one.
fn send(app: &AppHandle, snapshot: Snapshot) {
    if let Err(err) = app.emit_to(popup::LABEL, SNAPSHOT_EVENT, snapshot) {
        eprintln!("swarmyard-desktop: send the snapshot: {err}");
    }
}

/// Sends the popup the current snapshot, as it is shown.
pub fn emit_snapshot(app: &AppHandle) {
    send(app, current(app));
}

/// Runs `work` on the main thread. Tray and window calls wait for that thread,
/// so the `Tray` lock may be held only there.
pub fn on_main(app: &AppHandle, work: impl FnOnce(&AppHandle) + Send + 'static) {
    let handle = app.clone();
    if let Err(err) = app.run_on_main_thread(move || work(&handle)) {
        eprintln!("swarmyard-desktop: reach the main thread: {err}");
    }
}

/// Changes the tray on the main thread and shows the result.
fn update(app: &AppHandle, change: impl FnOnce(&mut Tray) + Send + 'static) {
    on_main(app, move |app| {
        let mut tray = lock(app);
        change(&mut tray);
        if let Err(err) = tray.show(app) {
            eprintln!("swarmyard-desktop: update the tray: {err}");
        }
    });
}

/// Starts one collection unless one is running; progress arrives as snapshots.
pub fn start_refresh(app: &AppHandle) {
    start_collection(app, refresh::Trigger::Refresh);
}

fn start_collection(app: &AppHandle, trigger: refresh::Trigger) {
    on_main(app, move |app| {
        {
            let mut tray = lock(app);
            if tray.refreshing {
                return;
            }
            tray.refreshing = true;
            if let Err(err) = tray.show(app) {
                eprintln!("swarmyard-desktop: update the tray: {err}");
            }
        }
        let app = app.clone();
        std::thread::spawn(move || {
            let outcome = refresh::collect_once(trigger);
            model_offer::look(&app);
            let epoch = lock(&app).reads.begin();
            let reading = Reading::take_and_tell(&app);
            update(&app, move |tray| {
                tray.refreshing = false;
                tray.refresh_error = outcome.err();
                tray.reads.finish(epoch, &mut tray.reading, reading);
            });
        });
    });
}

/// Shows what is on disk now. Call it off the main thread.
pub fn reread(app: &AppHandle) {
    let epoch = lock(app).reads.begin();
    let reading = Reading::take();
    let swarms = swarm_view::load_swarms();
    update(app, move |tray| {
        tray.reads.finish(epoch, &mut tray.reading, reading);
        tray.swarms = swarms;
    });
}

/// Marks a CLI sync/remove in progress on the main thread. Call off the main thread.
pub fn begin_sync(app: &AppHandle) -> Result<(), String> {
    let (tx, rx) = mpsc::sync_channel(1);
    on_main(app, move |app| {
        let mut tray = lock(app);
        if tray.syncing {
            let _ = tx.send(Err("A setup change is already running.".to_string()));
            return;
        }
        tray.syncing = true;
        let _ = tray.show(app);
        let _ = tx.send(Ok(()));
    });
    rx.recv()
        .map_err(|_| "Could not reach the main thread.".to_string())?
}

/// Brings a setup card that is there up to date.
fn tell_setup(app: &AppHandle, check: &CliCheck) {
    let card = swarm_view::setup_card(check);
    on_main(app, move |app| live::setup(app, card, false));
}

/// Clears `syncing` and updates the cached CLI setup check on the main thread.
pub fn finish_sync(app: &AppHandle, check: CliCheck) {
    tell_setup(app, &check);
    update(app, move |tray| {
        tray.syncing = false;
        tray.set_cli_check(check);
    });
}

/// Updates the cached CLI setup check on the main thread (used by `set_ultracode`).
pub fn apply_cli_check(app: &AppHandle, check: CliCheck) {
    update(app, move |tray| {
        tray.set_cli_check(check);
    });
}

/// Reloads the swarm list off the main thread and updates `Tray` on the main thread.
pub fn refresh_swarms(app: &AppHandle) {
    let swarms = swarm_view::load_swarms();
    update(app, move |tray| {
        tray.swarms = swarms;
    });
}

/// Spawns a non-blocking swarm list refresh so opening the popup never blocks the main thread.
pub fn refresh_swarms_async(app: &AppHandle) {
    let handle = app.clone();
    std::thread::spawn(move || {
        let swarms = swarm_view::load_swarms();
        on_main(&handle, move |app| {
            let mut tray = lock(app);
            if tray.swarms != swarms {
                tray.swarms = swarms;
                let _ = tray.show(app);
            }
        });
    });
}

/// Turns Open at login on or off, then shows what the system says it is.
pub fn set_autostart(app: &AppHandle, enabled: bool) {
    let auto = app.autolaunch();
    let res = if enabled {
        auto.enable()
    } else {
        auto.disable()
    };
    if let Err(err) = res {
        eprintln!("swarmyard-desktop: change Open at login: {err}");
    }
    update(app, |_| {});
}

/// Rereads the database every minute, follows a running or paused swarm every
/// two seconds, and rereads when the config file changes. It collects when the
/// shared reading is due.
fn poll(app: AppHandle) {
    std::thread::spawn(move || {
        // Initial CLI check and swarm load happen off the main thread right away.
        let initial_clis = swarm_view::check_clis();
        let initial_swarms = swarm_view::revive_and_load_swarms();
        let setup = swarm_view::setup_card(&initial_clis);
        // Not on the main thread: the store waits for the disk.
        let due = onboarding::due_at_start();
        update(&app, move |tray| {
            tray.set_cli_check(initial_clis);
            tray.swarms = initial_swarms;
        });
        // The window first: while it is due or open, the setup card stays away.
        on_main(&app, move |app| {
            onboarding::begin(app, due);
            live::setup(app, setup, true);
        });

        model_offer::look(&app);
        let mut last_poll = Instant::now();
        let mut last_swarm = Instant::now();
        let mut live_seen = None;
        let mut sampler = swarmyard::swarm::pressure::Sampler::default();
        loop {
            std::thread::sleep(CONFIG_INTERVAL);
            let now = jiff::Timestamp::now();
            if sampler.due(now) && lock(&app).reading.usage.enabled {
                // A temporary mode can expire or change independently of config.yaml.
                // Read the same effective settings as the engines, off the UI thread.
                let path = swarmyard::store::default_db_path();
                if path.exists()
                    && let Ok(cfg) = swarmyard::cli::CliEnv::new_default().load_config()
                    && cfg.usage.enabled
                    && let Ok(store) = swarmyard::store::Store::open(path)
                {
                    sampler.observe(&store, now, &cfg.usage, cfg.swarm.limits.at_once);
                }
            }
            follow_live(&app, &mut live_seen);
            on_main(&app, live::settle);
            let mode_over = (lock(&app).modes())
                .and_then(|m| m.active.as_ref())
                .is_some_and(|a| a.is_over(jiff::Timestamp::now()));
            if mode_over {
                mode_control::expire(&app);
            }
            let (shown, open_swarm, cli_due) = {
                let tray = lock(&app);
                let cli_due = tray
                    .cli_checked_at
                    .is_none_or(|at| at.elapsed() >= POLL_INTERVAL);
                (tray.reading.config_file, tray.has_open_swarm(), cli_due)
            };
            if FileStamp::of(&swarmyard::config::default_path()) != shown {
                reread(&app);
                last_poll = Instant::now();
                last_swarm = Instant::now();
            } else if last_poll.elapsed() >= POLL_INTERVAL {
                let epoch = lock(&app).reads.begin();
                let reading = Reading::take_and_tell(&app);
                let swarms = swarm_view::revive_and_load_swarms();
                let clis = cli_due.then(swarm_view::check_clis);
                if let Some(check) = &clis {
                    tell_setup(&app, check);
                }
                model_offer::look(&app);
                update(&app, move |tray| {
                    tray.reads.finish(epoch, &mut tray.reading, reading);
                    tray.swarms = swarms;
                    if let Some(check) = clis {
                        tray.set_cli_check(check);
                    }
                });
                last_poll = Instant::now();
                last_swarm = Instant::now();
                if refresh::is_due() {
                    start_collection(&app, refresh::Trigger::Timer);
                }
            } else if open_swarm && last_swarm.elapsed() >= SWARM_INTERVAL {
                let swarms = swarm_view::load_swarms();
                on_main(&app, move |app| {
                    let mut tray = lock(app);
                    if tray.swarms != swarms {
                        tray.swarms = swarms;
                        if let Err(err) = tray.show(app) {
                            eprintln!("swarmyard-desktop: update the tray: {err}");
                        }
                    }
                });
                last_swarm = Instant::now();
            }
        }
    });
}

/// What the live card was last read from: the database files and activity preferences.
type LiveSource = (
    [Option<FileStamp>; 2],
    Option<swarmyard::config::CardPreferences>,
);

/// Rereads who is at work when the database changed, and while the card has
/// something to show, because a run also ends by the clock.
fn follow_live(app: &AppHandle, seen: &mut Option<LiveSource>) {
    let (config, busy) = {
        let mut tray = lock(app);
        let enabled = tray.reading.config.card.is_some_and(|card| card.live_card);
        live::sign(&mut tray.live, enabled);
        (
            tray.reading.config.clone(),
            !tray.live.now.groups.is_empty(),
        )
    };
    // Before reading: a write in between is then noticed as a change.
    let source = (
        live::database_files().map(|f| FileStamp::of(&f)),
        config.card,
    );
    if seen.as_ref() == Some(&source) && !busy {
        return;
    }
    *seen = Some(source);
    let now = live::load(&config);
    on_main(app, move |app| live::update(app, now, config.card));
}

/// Opens the popup under the tray item without a click on it.
pub fn open_popup(app: &AppHandle) {
    let rect = lock(app).icon.rect().ok().flatten().unwrap_or_default();
    popup::show(app, popup::click_from(app, rect));
}

/// A click with any button toggles the popup.
fn on_icon_event(tray: &TrayIcon, event: TrayIconEvent) {
    let TrayIconEvent::Click {
        button_state, rect, ..
    } = event
    else {
        return;
    };
    let app = tray.app_handle();
    match button_state {
        MouseButtonState::Down => popup::pressed(app),
        MouseButtonState::Up => popup::released(app, popup::click_from(app, rect)),
    }
}

pub fn start(app: &AppHandle) -> tauri::Result<()> {
    let icon = TrayIconBuilder::with_id("swarmyard-tray")
        .icon(Image::from_bytes(MARK_PNG)?)
        .icon_as_template(cfg!(target_os = "macos"))
        .on_tray_icon_event(on_icon_event)
        .build(app)?;

    let mut tray = Tray {
        icon,
        shown: None,
        reading: Reading::take(),
        cli_check: CliCheck::default(),
        cli_checked_at: None,
        swarms: Ok(Vec::new()),
        syncing: false,
        refreshing: false,
        refresh_error: None,
        autostart: false,
        reads: ReadOrder::default(),
        popup: PopupState::new(),
        live: LiveState::new(),
        tools: Vec::new(),
        notices: Vec::new(),
        last_notice: 0,
        card_shown: CardView::default(),
        onboarding: OnboardingState::new(),
    };
    tray.show(app)?;
    app.manage(Mutex::new(tray));
    popup::create(app)?;
    live::create(app)?;
    poll(app.clone());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{FileStamp, ReadOrder, together_of};
    use swarmyard::forecast::{Basis, Forecast};
    use swarmyard::provider::QUOTA_WEEKLY;
    use swarmyard::server::{AccountStatus, ProviderStatus, QuotaStatus, StatusResult};

    #[test]
    fn a_single_plan_has_its_next_reset() {
        let now: jiff::Timestamp = "2026-12-19T10:00:00Z".parse().unwrap();
        let resets_at = now + jiff::SignedDuration::from_hours(30);
        let status = StatusResult {
            now,
            prioritized: None,
            priority_state: None,
            providers: vec![ProviderStatus {
                monitor_only: false,
                provider: "claude".into(),
                state: "fresh".into(),
                reason: String::new(),
                usage_limited: false,
                reading_taken_at: Some(now),
                quotas: vec![QuotaStatus {
                    monthly: false,
                    quota: QUOTA_WEEKLY.into(),
                    target_pct: 100.0,
                    ahead: Some(0.0),
                    speed: None,
                    pending_pct: 0.0,
                    depleted: false,
                    free_at: None,
                    stopped_until: None,
                    accounts: vec![AccountStatus {
                        account: String::new(),
                        used_pct: 40.0,
                        line_pct: 50.0,
                        ahead: -10.0,
                        resets_at,
                        stale: false,
                        inactive: false,
                    }],
                }],
                credits: vec![],
                available_credits: 0,
            }],
            reset_advice: vec![],
        };
        let forecast = Forecast {
            provider: "claude".into(),
            quota: QUOTA_WEEKLY.into(),
            account: String::new(),
            basis: Basis::Last24h,
            pct_per_day: 8.0,
            hits_limit_at: None,
            projected_pct_at_reset: 50.0,
            recent: vec![],
        };
        let together = together_of(Some(&status), &[forecast]).unwrap();
        assert_eq!(together.next_reset, resets_at);
        assert_eq!(together.providers.len(), 1);
        assert_eq!(together_of(None, &[]), None);
    }

    #[test]
    fn late_refresh_and_star_reads_cannot_replace_the_latest_choice() {
        let mut reads = ReadOrder::default();
        let refresh = reads.begin();
        let first = reads.begin();
        let second = reads.begin();
        let mut shown = None;
        reads.finish(second, &mut shown, Some("claude"));
        reads.finish(first, &mut shown, Some("codex"));
        reads.finish(refresh, &mut shown, None);
        assert_eq!(shown, Some("claude"));
    }

    #[test]
    fn a_config_saved_by_anyone_gets_another_stamp() {
        let dir = std::env::temp_dir().join(format!("swarmyard-stamp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (path, new) = (dir.join("config.yaml"), dir.join("new.yaml"));
        assert_eq!(FileStamp::of(&path), None);

        std::fs::write(&path, "a: 1").unwrap();
        let first = FileStamp::of(&path);
        assert!(first.is_some());
        assert_eq!(FileStamp::of(&path), first);

        // Replaced by a file of the same size and time, as a careful editor may do.
        let time = std::fs::metadata(&path).unwrap().modified().unwrap();
        std::fs::write(&new, "a: 2").unwrap();
        let file = std::fs::File::options().write(true).open(&new).unwrap();
        file.set_modified(time).unwrap();
        std::fs::rename(&new, &path).unwrap();
        #[cfg(unix)]
        assert_ne!(FileStamp::of(&path), first);

        std::fs::write(&path, "a: 10").unwrap();
        assert_ne!(FileStamp::of(&path), first);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

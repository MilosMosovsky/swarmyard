//! The live card: a small window of its own that shows who is at work.
//!
//! The page decides what is seen and how long; this side gives it the data,
//! a position on the chosen screen, and shows the window when a group starts.
//! It takes focus only when asked from the popup.

use crate::config_view::ConfigView;
use crate::mode_control::CardView;
use crate::model_offer::Card as Offer;
use crate::placement::Area;
use crate::swarm_view::SetupCard;
use crate::{placement, popup, tray};
use jiff::Timestamp;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use swarmyard::config::{CardPreferences, CardStyle};
use swarmyard::live::{Group, GroupKind, Live};
use swarmyard::store::{Store, default_db_path};
use swarmyard::swarm::SwarmState;
use tauri::{AppHandle, Emitter, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

pub const LABEL: &str = "live";
/// The event the card listens to.
const EVENT: &str = "live";
/// The event that brings the setup card or takes it away.
const SETUP_EVENT: &str = "setup";
/// The current offer, or none when it has been answered.
const OFFER_EVENT: &str = "offer";
/// The event with the mode and the notices about the pace.
const MODES_EVENT: &str = "modes";
/// The event that takes the popup to the setup.
const OPEN_SETUP_EVENT: &str = "open-setup";
/// The event that takes the popup to one swarm.
const OPEN_EVENT: &str = "open-swarm";

/// A button that seems to stay down does not hold the card for longer.
const LONGEST_DRAG: Duration = Duration::from_secs(60);

type Size = (f64, f64);

#[derive(Clone, serde::Serialize)]
pub struct Snapshot {
    #[serde(flatten)]
    live: Live,
    theme: swarmyard::config::AppTheme,
    card: CardPreferences,
}

pub struct LiveState {
    pub theme: swarmyard::config::AppTheme,
    card: CardPreferences,
    /// Screen point at the centre of the dock. Never overwrites the free bubble position.
    dock: Option<(f64, f64)>,
    pub now: Live,
    /// A coding agent that is not set up. Told even when the live card is off.
    pub setup: Option<SetupCard>,
    /// A new model or provider to say yes or no to. Told even when the live card is off.
    pub offer: Option<Offer>,
    /// Burn is on or there is a notice. Told even when the live card is off.
    modes: bool,
    /// What the page asked for; until then there is nothing to see.
    size: Size,
    /// Its top right corner when the user moved it.
    corner: Option<(f64, f64)>,
    shown: bool,
    /// Kept while the card is on: swarms then send no system notification.
    on: Option<std::fs::File>,
}

impl LiveState {
    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            live: self.now.clone(),
            theme: self.theme,
            card: self.card,
        }
    }

    pub fn new() -> Self {
        Self {
            theme: Default::default(),
            card: swarmyard::config::AppConfig::default().card(),
            dock: read_corner(&dock_file()),
            now: nothing(),
            setup: None,
            offer: None,
            modes: false,
            size: (1.0, 1.0),
            corner: read_corner(&corner_file()),
            shown: false,
            on: None,
        }
    }

    /// Whether something waits for an answer on the card.
    fn asks(&self) -> bool {
        self.setup.is_some() || self.offer.is_some() || self.modes
    }
}

/// Whether the card is there only for questions that come again after a start.
pub fn only_asks(app: &AppHandle) -> bool {
    let live = &tray::lock(app).live;
    live.asks() && live.setup.is_none() && live.now.groups.is_empty()
}

/// Switches the sign for running swarms on or off.
pub fn sign(state: &mut LiveState, enabled: bool) {
    if !enabled {
        state.on = None;
    } else if state.on.is_none() {
        state.on = default_db_path()
            .parent()
            .and_then(swarmyard::live::card_on);
    }
}

fn nothing() -> Live {
    Live {
        now: Timestamp::now(),
        groups: Vec::new(),
    }
}

pub fn create(app: &AppHandle) -> tauri::Result<()> {
    WebviewWindowBuilder::new(app, LABEL, WebviewUrl::App("live.html".into()))
        .title("Swarmyard")
        .inner_size(1.0, 1.0)
        .visible(false)
        .focused(false)
        .focusable(false)
        .decorations(false)
        .transparent(true)
        // The page draws its own: the system's would not follow the motion.
        .shadow(false)
        .resizable(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .visible_on_all_workspaces(true)
        .accept_first_mouse(true)
        .build()?;
    Ok(())
}

/// Files that change when anything is written to the database.
pub fn database_files() -> [PathBuf; 2] {
    let db = default_db_path();
    let mut wal = db.clone().into_os_string();
    wal.push("-wal");
    [db, wal.into()]
}

/// Reads who is at work, with the names and levels the user gave the models. A
/// database that cannot be read shows nobody: the popup is where errors are told.
pub fn load(config: &ConfigView) -> Live {
    load_at(&default_db_path(), config).unwrap_or_else(nothing)
}

fn load_at(db: &Path, config: &ConfigView) -> Option<Live> {
    let store = Store::open_read_only_or_empty(db).ok()?;
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut live = swarmyard::live::load(&store, home.as_deref(), Timestamp::now()).ok()?;
    for agent in live.groups.iter_mut().flat_map(|g| &mut g.agents) {
        agent.level = config
            .level_of(&agent.model, agent.effort.as_deref())
            .map(str::to_string);
        if let Some(model) = config.models.iter().find(|m| m.id == agent.model) {
            agent.model.clone_from(&model.name);
        }
    }
    Some(live)
}

fn is_open(group: &Group) -> bool {
    matches!(group.state, SwarmState::Running | SwarmState::Paused)
}

/// Whether something is at work in `after` that was not in `before`.
fn starts(before: &[Group], after: &[Group]) -> bool {
    after.iter().filter(|g| is_open(g)).any(|g| {
        !before
            .iter()
            .any(|b| (b.kind, b.id) == (g.kind, g.id) && is_open(b))
    })
}

/// Takes a new reading to the page, and shows the window when a group starts.
pub fn update(app: &AppHandle, live: Live, prefs: Option<CardPreferences>) {
    let (show, hide, changed, snapshot) = {
        let mut tray = tray::lock(app);
        let state = &mut tray.live;
        let card = prefs.unwrap_or(CardPreferences {
            live_card: false,
            ..state.card
        });
        let changed = state.card != card;
        state.card = card;
        let live = if card.live_card { live } else { nothing() };
        if !changed && state.now.groups == live.groups {
            return;
        }
        let show = starts(&state.now.groups, &live.groups);
        let hide = !card.live_card && std::mem::take(&mut state.shown) && !state.asks();
        state.now = live;
        state.shown |= show;
        (show, hide, changed, state.snapshot())
    };
    let Some(window) = window(app) else { return };
    if hide {
        let _ = window.hide();
        let _ = window.set_focusable(false);
    }
    // Send empty groups too, so a later setup question cannot revive an old run.
    if let Err(err) = app.emit_to(LABEL, EVENT, snapshot) {
        eprintln!("swarmyard-desktop: send the live card: {err}");
    }
    if show || changed {
        place(app, &window);
    }
    if show && let Err(err) = window.show() {
        eprintln!("swarmyard-desktop: show the live card: {err}");
    }
}

/// Takes a new look at the setup to the page. Only a start of the app brings the
/// card up; later looks change or close the one that is there.
pub fn setup(app: &AppHandle, card: Option<SetupCard>, start: bool) {
    let show = {
        let mut tray = tray::lock(app);
        // The welcome window does this job while it is open or still to come.
        if card.is_some() && tray.onboarding.holds_card() {
            return;
        }
        let state = &mut tray.live;
        if state.setup == card || (state.setup.is_none() && !start) {
            return;
        }
        state.setup.clone_from(&card);
        card.is_some()
    };
    let Some(window) = window(app) else { return };
    if let Err(err) = app.emit_to(LABEL, SETUP_EVENT, card) {
        eprintln!("swarmyard-desktop: send the setup card: {err}");
    }
    if show {
        place(app, &window);
        if let Err(err) = window.show() {
            eprintln!("swarmyard-desktop: show the setup card: {err}");
        }
    }
}

/// Brings the question about a new model or provider, or takes it away when it is settled.
/// The page shows it after the setup card.
pub fn offer(app: &AppHandle, offer: Option<Offer>) {
    let show = {
        let mut tray = tray::lock(app);
        // One thing at a time: it comes when the welcome window is closed.
        if offer.is_some() && tray.onboarding.holds_card() {
            return;
        }
        let state = &mut tray.live;
        if state.offer == offer {
            return;
        }
        let new = state.offer.is_none();
        state.offer.clone_from(&offer);
        new && offer.is_some()
    };
    let Some(window) = window(app) else { return };
    if offer.is_none() {
        let _ = window.set_focusable(false);
    }
    if let Err(err) = app.emit_to(LABEL, OFFER_EVENT, offer) {
        eprintln!("swarmyard-desktop: send the offer: {err}");
    }
    if show {
        place(app, &window);
        if let Err(err) = window.show() {
            eprintln!("swarmyard-desktop: show the offer: {err}");
        }
    }
}

/// Takes the mode and the notices to the page. `news` brings the card up.
pub fn modes(state: &mut LiveState, app: &AppHandle, card: CardView, news: bool) {
    state.modes = card.asks();
    if let Err(err) = app.emit_to(LABEL, MODES_EVENT, card) {
        eprintln!("swarmyard-desktop: send the mode: {err}");
    }
    if !news {
        return;
    }
    // Placing the window takes the tray, which the caller holds: from the main
    // thread `on_main` would run at once and wait for itself.
    let app = app.clone();
    std::thread::spawn(move || {
        tray::on_main(&app, |app| {
            let Some(window) = window(app) else { return };
            place(app, &window);
            if let Err(err) = window.show() {
                eprintln!("swarmyard-desktop: show the mode: {err}");
            }
        });
    });
}

/// Takes the cards that ask away when the welcome window opens.
pub fn withdraw(app: &AppHandle) {
    let hide = {
        let state = &mut tray::lock(app).live;
        if !state.asks() {
            return;
        }
        (state.setup, state.offer) = (None, None);
        // The card stays when a swarm or a mode still has it.
        !state.shown && !state.modes
    };
    let Some(window) = window(app) else { return };
    if let Err(err) = app.emit_to(LABEL, SETUP_EVENT, None::<SetupCard>) {
        eprintln!("swarmyard-desktop: take the setup card away: {err}");
    }
    if let Err(err) = app.emit_to(LABEL, OFFER_EVENT, None::<Offer>) {
        eprintln!("swarmyard-desktop: take the offer away: {err}");
    }
    let _ = window.set_focusable(false);
    if hide {
        let _ = window.hide();
    }
}

/// Opens the popup at the setup.
pub fn open_setup(app: &AppHandle) {
    tray::open_popup(app);
    if let Err(err) = app.emit_to(popup::LABEL, OPEN_SETUP_EVENT, ()) {
        eprintln!("swarmyard-desktop: open the setup: {err}");
    }
}

fn window(app: &AppHandle) -> Option<WebviewWindow> {
    app.get_webview_window(LABEL)
}

/// The page asks for a size, its shadow included.
pub fn resize(app: &AppHandle, width: f64, height: f64) {
    let Some(size) = placement::sanitize_card(width, height) else {
        return;
    };
    tray::lock(app).live.size = size;
    if let Some(window) = window(app) {
        place(app, &window);
    }
}

/// Gives the open card its size when it could not have it before: while the
/// displays sleep there is no screen to put it on, and the page asks only once.
pub fn settle(app: &AppHandle) {
    let Some(window) = window(app) else { return };
    if !window.is_visible().unwrap_or(false) {
        return;
    }
    let (Some(card), Ok(size), Ok(scale)) =
        (area_for(app), window.inner_size(), window.scale_factor())
    else {
        return;
    };
    let size = size.to_logical::<f64>(scale);
    if !placement::same_size((size.width, size.height), (card.w, card.h)) {
        place(app, &window);
    }
}

/// The dock uses its own screen and height. The bubble remembers a free corner.
fn area_for(app: &AppHandle) -> Option<Area> {
    let (screens, primary) = popup::screens(app);
    let live = &tray::lock(app).live;
    match live.card.card_style {
        CardStyle::Bubble => placement::card(&screens, primary, live.corner, live.size),
        side => placement::dock(
            &screens,
            primary,
            live.dock,
            live.size,
            side == CardStyle::DockLeft,
        ),
    }
}

/// Does nothing while there is no screen; `settle` makes up for it.
fn place(app: &AppHandle, window: &WebviewWindow) {
    let Some(card) = area_for(app) else { return };
    let size = tauri::LogicalSize::new(card.w, card.h);
    let at = tauri::LogicalPosition::new(card.x, card.y);
    if let Err(err) = window.set_size(size).and_then(|()| window.set_position(at)) {
        eprintln!("swarmyard-desktop: place the live card: {err}");
    }
}

/// The pointer in points: the system counts it in the scale of the main screen.
fn pointer(app: &AppHandle) -> Option<tauri::LogicalPosition<f64>> {
    let main = app.primary_monitor().ok()??.scale_factor();
    Some(app.cursor_position().ok()?.to_logical(main))
}

fn area(window: &WebviewWindow) -> Option<Area> {
    let scale = window.scale_factor().ok()?;
    let at = window.outer_position().ok()?.to_logical::<f64>(scale);
    let size = window.outer_size().ok()?.to_logical::<f64>(scale);
    Some(Area {
        x: at.x,
        y: at.y,
        w: size.width,
        h: size.height,
    })
}

#[cfg(target_os = "macos")]
fn button_is_down() -> bool {
    objc2_app_kit::NSEvent::pressedMouseButtons() & 1 == 1
}

#[cfg(not(target_os = "macos"))]
fn button_is_down() -> bool {
    false
}

/// Moves the card with the pointer until the button is let go, then remembers the
/// place. The system's own way needs a window that can have the focus. Not on the
/// main thread.
pub fn drag(app: &AppHandle) {
    let Some(window) = window(app) else { return };
    let (Some(from), Some(start)) = (area(&window), pointer(app)) else {
        return;
    };
    let until = Instant::now() + LONGEST_DRAG;
    let mut last = start;
    while button_is_down() && Instant::now() < until {
        if let Some(at) = pointer(app)
            && at != last
        {
            last = at;
            let to = tauri::LogicalPosition::new(from.x + at.x - start.x, from.y + at.y - start.y);
            let _ = window.set_position(to);
        }
        std::thread::sleep(Duration::from_millis(8));
    }
    let (x, y) = (from.x + last.x - start.x, from.y + last.y - start.y);
    let (screens, primary) = popup::screens(app);
    if tray::lock(app).live.card.card_style == CardStyle::Bubble {
        let corner = placement::dropped(&screens, primary, Area { x, y, ..from });
        tray::lock(app).live.corner = corner;
        save_corner(&corner_file(), corner);
    } else {
        let centre = Some((x + from.w / 2.0, y + from.h / 2.0));
        tray::lock(app).live.dock = centre;
        save_corner(&dock_file(), centre);
    }
    tray::on_main(app, move |app| place(app, &window));
}

fn corner_file() -> PathBuf {
    default_db_path().with_file_name("card-place.json")
}

fn dock_file() -> PathBuf {
    default_db_path().with_file_name("dock-place.json")
}

/// A remembered bubble corner or dock centre.
fn read_corner(file: &Path) -> Option<(f64, f64)> {
    serde_json::from_slice(&std::fs::read(file).ok()?).ok()
}

fn save_corner(file: &Path, corner: Option<(f64, f64)>) {
    let res = match corner {
        Some(corner) => std::fs::write(file, serde_json::json!(corner).to_string()),
        None => match std::fs::remove_file(file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        },
    };
    if let Err(err) = res {
        eprintln!("swarmyard-desktop: remember the place of the live card: {err}");
    }
}

/// Whether the pointer is over the card. Not knowing counts as no, so the card
/// never stays open because of it.
pub fn pointed(app: &AppHandle) -> bool {
    let over = || {
        let (card, at) = (area(&window(app)?)?, pointer(app)?);
        Some(card.contains(at.x, at.y))
    };
    over().unwrap_or(false)
}

pub fn release_offer_focus(app: &AppHandle) {
    if let Some(window) = window(app) {
        let _ = window.set_focusable(false);
    }
}

/// Only an explicit keyboard request can take focus from the user's work.
pub fn focus_offer(app: &AppHandle) {
    if !tray::lock(app).can_review_offer() {
        return;
    }
    let Some(window) = window(app) else { return };
    popup::hide(app);
    if let Err(err) = window
        .set_focusable(true)
        .and_then(|()| window.set_focus())
        .and_then(|()| window.emit("focus-offer", ()))
    {
        let _ = window.set_focusable(false);
        eprintln!("swarmyard-desktop: focus the live card: {err}");
    }
}

pub fn hide(app: &AppHandle) {
    {
        let state = &mut tray::lock(app).live;
        // Asked by a page that has not heard of the setup card yet.
        if state.asks() {
            return;
        }
        state.shown = false;
    }
    if let Some(window) = window(app) {
        let _ = window.hide();
        let _ = window.set_focusable(false);
    }
}

/// Opens the popup, at the swarm when it is one.
pub fn open(app: &AppHandle, id: i64, kind: GroupKind) {
    tray::open_popup(app);
    if kind == GroupKind::Swarm
        && let Err(err) = app.emit_to(popup::LABEL, OPEN_EVENT, id)
    {
        eprintln!("swarmyard-desktop: open the swarm: {err}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn group(id: i64, state: SwarmState) -> Group {
        Group {
            id,
            kind: GroupKind::Run,
            project: String::new(),
            project_name: String::new(),
            name: String::new(),
            state,
            started_at: Timestamp::UNIX_EPOCH,
            finished_at: None,
            planned: 1,
            checking: None,
            agents: Vec::new(),
        }
    }

    #[test]
    fn only_a_start_brings_the_card_up() {
        use SwarmState::{Done, Paused, Running};
        let one = [group(1, Running)];
        assert!(starts(&[], &one));
        assert!(!starts(&one, &one));
        assert!(
            !starts(&one, &[group(1, Done)]),
            "an end is told, not shown"
        );
        assert!(!starts(&one, &[group(1, Paused)]));
        assert!(!starts(&[], &[group(1, Done)]));
        assert!(starts(&[group(1, Done)], &one), "it goes on again");
        assert!(starts(&one, &[group(2, Running), group(1, Running)]));
    }

    #[test]
    fn a_missing_database_is_nobody_at_work() {
        let dir = std::env::temp_dir().join(format!("swarmyard-live-{}", std::process::id()));
        let live = load_at(&dir.join("none.db"), &ConfigView::default()).unwrap();
        assert!(live.groups.is_empty());
    }

    #[test]
    fn the_place_of_the_card_is_kept() {
        let file = std::env::temp_dir().join(format!("swarmyard-place-{}", std::process::id()));
        for corner in [Some((900.5, 300.0)), Some((-20.0, 4.0)), None, None] {
            save_corner(&file, corner);
            assert_eq!(read_corner(&file), corner);
        }
        std::fs::write(&file, "what").unwrap();
        assert_eq!(read_corner(&file), None);
        std::fs::remove_file(file).unwrap();
    }
}

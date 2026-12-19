//! The live card: a small window of its own that shows who is at work.
//!
//! The page decides what is seen and how long; this side gives it the data,
//! the place under the menu bar, and shows the window when a group starts. It
//! never takes the focus from what the user is doing.

use crate::swarm_view::SetupCard;
use crate::{placement, popup, tray};
use jiff::Timestamp;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use swarmyard::live::{Group, GroupKind, Live};
use swarmyard::store::{Store, default_db_path};
use swarmyard::swarm::SwarmState;
use tauri::{AppHandle, Emitter, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

pub const LABEL: &str = "live";
/// The event the card listens to.
const EVENT: &str = "live";
/// The event that brings the setup card or takes it away.
const SETUP_EVENT: &str = "setup";
/// The event that takes the popup to the setup.
const OPEN_SETUP_EVENT: &str = "open-setup";
/// The event that takes the popup to one swarm.
const OPEN_EVENT: &str = "open-swarm";

type Size = (f64, f64);

pub struct LiveState {
    pub now: Live,
    /// A coding agent that is not set up. Told even when the live card is off.
    pub setup: Option<SetupCard>,
    /// What the page asked for; until then there is nothing to see.
    size: Size,
    shown: bool,
    /// Kept while the card is on: swarms then send no system notification.
    on: Option<std::fs::File>,
}

impl LiveState {
    pub fn new() -> Self {
        Self {
            now: nothing(),
            setup: None,
            size: (1.0, 1.0),
            shown: false,
            on: None,
        }
    }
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

/// Reads who is at work, with the names the user gave the models. A database
/// that cannot be read shows nobody: the popup is where errors are told.
pub fn load(names: &BTreeMap<String, String>) -> Live {
    load_at(&default_db_path(), names).unwrap_or_else(nothing)
}

fn load_at(db: &Path, names: &BTreeMap<String, String>) -> Option<Live> {
    let store = Store::open_read_only_or_empty(db).ok()?;
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut live = swarmyard::live::load(&store, home.as_deref(), Timestamp::now()).ok()?;
    for agent in live.groups.iter_mut().flat_map(|g| &mut g.agents) {
        if let Some(name) = names.get(&agent.model) {
            agent.model.clone_from(name);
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
pub fn update(app: &AppHandle, live: Live, enabled: bool) {
    let (show, hide) = {
        let mut tray = tray::lock(app);
        let state = &mut tray.live;
        if !enabled {
            // Forget what was known: switched on again, the card shows at once.
            state.now = nothing();
            (
                false,
                std::mem::take(&mut state.shown) && state.setup.is_none(),
            )
        } else {
            let show = starts(&state.now.groups, &live.groups);
            if !show && state.now.groups == live.groups {
                return;
            }
            state.now = live.clone();
            state.shown |= show;
            (show, false)
        }
    };
    let Some(window) = window(app) else { return };
    if hide {
        let _ = window.hide();
    }
    if !enabled {
        return;
    }
    if let Err(err) = app.emit_to(LABEL, EVENT, live) {
        eprintln!("swarmyard-desktop: send the live card: {err}");
    }
    if show {
        place(app, &window);
        if let Err(err) = window.show() {
            eprintln!("swarmyard-desktop: show the live card: {err}");
        }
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

/// Takes the setup card away when the welcome window opens: it does the same job.
pub fn withdraw_setup(app: &AppHandle) {
    let hide = {
        let state = &mut tray::lock(app).live;
        if state.setup.take().is_none() {
            return;
        }
        // The card stays when a swarm still has it.
        !state.shown
    };
    let Some(window) = window(app) else { return };
    if let Err(err) = app.emit_to(LABEL, SETUP_EVENT, None::<SetupCard>) {
        eprintln!("swarmyard-desktop: take the setup card away: {err}");
    }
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

/// Top right, under the menu bar of the main screen.
fn place(app: &AppHandle, window: &WebviewWindow) {
    let (screens, primary) = popup::screens(app);
    let Some(screen) = screens.get(primary) else {
        return;
    };
    let wanted = tray::lock(app).live.size;
    let card = placement::top_right(screen, wanted);
    let size = tauri::LogicalSize::new(card.w, card.h);
    let at = tauri::LogicalPosition::new(card.x, card.y);
    if let Err(err) = window.set_size(size).and_then(|()| window.set_position(at)) {
        eprintln!("swarmyard-desktop: place the live card: {err}");
    }
}

/// Whether the pointer is over the card. Not knowing counts as no, so the card
/// never stays open because of it.
pub fn pointed(app: &AppHandle) -> bool {
    let over = || {
        let window = window(app)?;
        // The system counts the pointer in the scale of the main screen.
        let main = app.primary_monitor().ok()??.scale_factor();
        let at = app.cursor_position().ok()?.to_logical::<f64>(main);
        let scale = window.scale_factor().ok()?;
        let from = window.outer_position().ok()?.to_logical::<f64>(scale);
        let size = window.outer_size().ok()?.to_logical::<f64>(scale);
        let inside = |at: f64, from: f64, len: f64| (from..from + len).contains(&at);
        Some(inside(at.x, from.x, size.width) && inside(at.y, from.y, size.height))
    };
    over().unwrap_or(false)
}

pub fn hide(app: &AppHandle) {
    {
        let state = &mut tray::lock(app).live;
        // Asked by a page that has not heard of the setup card yet.
        if state.setup.is_some() {
            return;
        }
        state.shown = false;
    }
    if let Some(window) = window(app) {
        let _ = window.hide();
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
        let live = load_at(&dir.join("none.db"), &BTreeMap::new()).unwrap();
        assert!(live.groups.is_empty());
    }
}

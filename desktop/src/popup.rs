//! The popup window: created hidden, shown under the tray item on a left click.
//!
//! The state lives in `Tray` (`PopupState`). Every function here runs on the
//! main thread, takes the `Tray` lock only to read or change that state, and
//! never holds it while it calls the window: a window call can raise window
//! events at once, and those take the lock again.

use crate::placement::{self, Click, Placement, Screen, WIDTH};
use crate::tray;
use std::time::{Duration, Instant};
use tauri::{
    AppHandle, Emitter, Manager, Monitor, PhysicalPosition, WebviewUrl, WebviewWindow,
    WebviewWindowBuilder, WindowEvent,
};

pub const LABEL: &str = "popup";
/// Until the page asks for its real height.
const FIRST_HEIGHT: f64 = 320.0;
/// The window loses focus when the mouse goes down on the tray item, before the
/// click arrives. A blur this recent belongs to that click.
const BLUR_BELONGS_TO_CLICK: Duration = Duration::from_millis(250);

/// What a finished click on the tray item does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Toggle {
    Open,
    Close,
}

/// Decides between opening and closing for one click on the tray item.
///
/// A click has two halves. By the time the first arrives, the popup has
/// usually just lost focus and hidden itself, so asking "is it open" at the
/// end would always say no and reopen it. The question is put when the mouse
/// goes down, and that answer is kept until it comes up.
#[derive(Debug, Default)]
pub struct ClickGate {
    blurred_at: Option<Instant>,
    closing: Option<bool>,
}

impl ClickGate {
    /// The popup hid itself because it lost focus.
    pub fn blurred(&mut self, now: Instant) {
        self.blurred_at = Some(now);
    }

    pub fn pressed(&mut self, now: Instant, open: bool) {
        self.closing = Some(self.was_open(now, open));
    }

    pub fn released(&mut self, now: Instant, open: bool) -> Toggle {
        let closing = self
            .closing
            .take()
            .unwrap_or_else(|| self.was_open(now, open));
        if closing { Toggle::Close } else { Toggle::Open }
    }

    fn was_open(&self, now: Instant, open: bool) -> bool {
        open || self
            .blurred_at
            .is_some_and(|at| now.saturating_duration_since(at) < BLUR_BELONGS_TO_CLICK)
    }
}

pub struct PopupState {
    gate: ClickGate,
    /// The height the page asked for, within what a page may ask.
    wanted_height: f64,
    open: bool,
    /// Where it was last shown, for resizing while it is open.
    placed: Option<(Placement, placement::Area)>,
}

impl PopupState {
    pub fn new() -> Self {
        Self {
            gate: ClickGate::default(),
            wanted_height: FIRST_HEIGHT,
            open: false,
            placed: None,
        }
    }
}

pub fn create(app: &AppHandle) -> tauri::Result<()> {
    let window = WebviewWindowBuilder::new(app, LABEL, WebviewUrl::App("index.html".into()))
        .title("Swarmyard")
        .inner_size(WIDTH, FIRST_HEIGHT)
        .visible(false)
        .focused(false)
        .decorations(false)
        .transparent(true)
        .shadow(true)
        .resizable(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .visible_on_all_workspaces(true)
        .accept_first_mouse(true)
        .build()?;
    let handle = app.clone();
    window.on_window_event(move |event| match event {
        WindowEvent::Focused(false) => blurred(&handle),
        WindowEvent::CloseRequested { api, .. } => {
            api.prevent_close();
            hide(&handle);
        }
        _ => {}
    });
    Ok(())
}

fn window(app: &AppHandle) -> Option<WebviewWindow> {
    app.get_webview_window(LABEL)
}

/// The mouse went down on the tray item.
pub fn pressed(app: &AppHandle) {
    let mut tray = tray::lock(app);
    let open = tray.popup.open;
    tray.popup.gate.pressed(Instant::now(), open);
}

/// The mouse came up on the tray item: open the popup under it, or close it.
pub fn released(app: &AppHandle, click: Click) {
    let toggle = {
        let mut tray = tray::lock(app);
        let open = tray.popup.open;
        tray.popup.gate.released(Instant::now(), open)
    };
    match toggle {
        Toggle::Close => hide(app),
        Toggle::Open => show(app, click),
    }
}

pub fn show(app: &AppHandle, click: Click) {
    let Some(window) = window(app) else { return };
    let (screens, primary) = screens(app);
    let Some(anchor) = placement::locate(&screens, primary, click) else {
        eprintln!("swarmyard-desktop: no monitor to show the popup on");
        return;
    };
    let wanted = tray::lock(app).popup.wanted_height;
    let placed = placement::place(anchor, wanted);
    {
        let mut tray = tray::lock(app);
        tray.popup.open = true;
        tray.popup.placed = Some((placed, anchor.work));
    }
    apply(&window, placed);
    tray::emit_snapshot(app);
    tray::refresh_swarms_async(app);
    if let Err(err) = window.show().and_then(|()| window.set_focus()) {
        eprintln!("swarmyard-desktop: show the popup: {err}");
    } else {
        let _ = window.emit("popup-shown", ());
    }
}

/// Size first: the window grows from its bottom edge, so the position is set
/// again afterwards.
fn apply(window: &WebviewWindow, placed: Placement) {
    let size = tauri::LogicalSize::new(WIDTH, placed.height);
    let at = tauri::LogicalPosition::new(placed.x, placed.y);
    if let Err(err) = window.set_size(size).and_then(|()| window.set_position(at)) {
        eprintln!("swarmyard-desktop: place the popup: {err}");
    }
}

// This webview survives between openings, including when a tray click
// hides it before the page receives its blur event.
fn dismiss(window: &WebviewWindow) {
    let _ = window.emit("popup-hidden", ());
    let _ = window.hide();
}

pub fn hide(app: &AppHandle) {
    tray::lock(app).popup.open = false;
    if let Some(window) = window(app) {
        dismiss(&window);
    }
}

fn blurred(app: &AppHandle) {
    let was_open = {
        let mut tray = tray::lock(app);
        let was_open = tray.popup.open;
        if was_open {
            tray.popup.open = false;
            tray.popup.gate.blurred(Instant::now());
        }
        was_open
    };
    if was_open && let Some(window) = window(app) {
        dismiss(&window);
    }
}

/// The page asks for a height. Ignored when it is not a number.
pub fn resize(app: &AppHandle, height: f64) {
    let Some(wanted) = placement::sanitize_height(height) else {
        return;
    };
    let shown = {
        let mut tray = tray::lock(app);
        tray.popup.wanted_height = wanted;
        match tray.popup.placed {
            Some(placed) if tray.popup.open => Some(placed),
            _ => None,
        }
    };
    let Some((placed, work)) = shown else { return };
    let placed = Placement {
        height: placement::fit_height(wanted, placed.y, work),
        ..placed
    };
    tray::lock(app).popup.placed = Some((placed, work));
    if let Some(window) = window(app) {
        apply(&window, placed);
    }
}

pub fn screens(app: &AppHandle) -> (Vec<Screen>, usize) {
    let monitors = app.available_monitors().unwrap_or_default();
    let primary = app.primary_monitor().ok().flatten();
    let index = primary
        .as_ref()
        .and_then(|p| {
            monitors
                .iter()
                .position(|m| m.position() == p.position() && m.size() == p.size())
        })
        .unwrap_or(0);
    (monitors.iter().map(screen).collect(), index)
}

fn screen(monitor: &Monitor) -> Screen {
    let work = monitor.work_area();
    Screen {
        position: (
            f64::from(monitor.position().x),
            f64::from(monitor.position().y),
        ),
        size: (
            f64::from(monitor.size().width),
            f64::from(monitor.size().height),
        ),
        work_position: (f64::from(work.position.x), f64::from(work.position.y)),
        work_size: (f64::from(work.size.width), f64::from(work.size.height)),
        scale: monitor.scale_factor(),
    }
}

/// The tray click as `placement` wants it. The cursor comes from the runtime,
/// not from the event: the event scales it by the item's screen, which is the
/// very thing `placement::locate` has to find out.
pub fn click_from(app: &AppHandle, rect: tauri::Rect) -> Click {
    let position = rect.position.to_physical::<f64>(1.0);
    let size = rect.size.to_physical::<f64>(1.0);
    let cursor = app
        .cursor_position()
        .ok()
        .map(|PhysicalPosition { x, y }| (x, y));
    Click {
        rect_position: (position.x, position.y),
        rect_size: (size.width, size.height),
        cursor,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::placement::MIN_HEIGHT;

    fn at(ms: u64, base: Instant) -> Instant {
        base + Duration::from_millis(ms)
    }

    #[test]
    fn a_click_on_a_closed_popup_opens_it() {
        let t0 = Instant::now();
        let mut gate = ClickGate::default();
        gate.pressed(t0, false);
        assert_eq!(gate.released(at(80, t0), false), Toggle::Open);
    }

    #[test]
    fn a_click_on_an_open_popup_closes_it() {
        let t0 = Instant::now();
        let mut gate = ClickGate::default();
        gate.pressed(t0, true);
        assert_eq!(gate.released(at(80, t0), false), Toggle::Close);
    }

    #[test]
    fn the_blur_that_comes_before_the_click_does_not_reopen_it() {
        let t0 = Instant::now();
        let mut gate = ClickGate::default();
        // Focus is lost, the popup hides, then the mouse goes down on the item.
        gate.blurred(t0);
        gate.pressed(at(15, t0), false);
        // A long press: the answer was taken at the start.
        assert_eq!(gate.released(at(900, t0), false), Toggle::Close);
    }

    #[test]
    fn a_blur_after_the_press_does_not_reopen_it_either() {
        let t0 = Instant::now();
        let mut gate = ClickGate::default();
        gate.pressed(t0, true);
        gate.blurred(at(5, t0));
        assert_eq!(gate.released(at(120, t0), false), Toggle::Close);
    }

    #[test]
    fn an_old_blur_does_not_count() {
        let t0 = Instant::now();
        let mut gate = ClickGate::default();
        gate.blurred(t0);
        gate.pressed(at(3000, t0), false);
        assert_eq!(gate.released(at(3050, t0), false), Toggle::Open);
        // Each click is decided once: the next one starts fresh.
        gate.pressed(at(4000, t0), false);
        assert_eq!(gate.released(at(4050, t0), false), Toggle::Open);
    }

    #[test]
    fn a_release_without_a_press_still_decides() {
        let t0 = Instant::now();
        let mut gate = ClickGate::default();
        assert_eq!(gate.released(t0, true), Toggle::Close);
        assert_eq!(gate.released(t0, false), Toggle::Open);
        gate.blurred(t0);
        assert_eq!(gate.released(at(10, t0), false), Toggle::Close);
    }

    #[test]
    fn the_first_height_is_a_legal_one() {
        let first = PopupState::new().wanted_height;
        assert_eq!(placement::sanitize_height(first), Some(first));
        assert!(first >= MIN_HEIGHT);
    }
}

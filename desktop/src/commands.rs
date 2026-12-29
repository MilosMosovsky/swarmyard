//! What the pages may ask of the app. Each command is also listed in `build.rs`
//! and allowed in `capabilities/`, for the popup or for the live card.

use crate::live;
use crate::mode_control::{self, CardView, Choice};
use crate::model_offer;
use crate::onboarding;
use crate::popup;
use crate::provider_offer;
use crate::stats_view;
use crate::swarm_view::{self, SetupCard};
use crate::tray::{self, Snapshot};
use crate::update;
use crate::usage_view;
use std::collections::BTreeMap;
use swarmyard::config_edit::{self, ConfigEdit};
use swarmyard::instructions_check::Check;
use swarmyard::live::GroupKind;
use swarmyard::profiles::Limits;
use swarmyard::stats::report::{Cursor, Page, Report};
use tauri::AppHandle;

#[tauri::command]
pub fn snapshot(app: AppHandle) -> Snapshot {
    tray::current(&app)
}

#[tauri::command(async)]
pub fn live_output(app: AppHandle) -> Result<crate::output::Output, String> {
    let windows = tray::lock(&app).output_windows();
    crate::output::read(&windows)
}

/// Starts one collection. Progress arrives as snapshots.
#[tauri::command]
pub fn refresh(app: AppHandle) {
    tray::start_refresh(&app);
}

#[tauri::command]
pub fn set_autostart(app: AppHandle, enabled: bool) {
    tray::set_autostart(&app, enabled);
}

/// The height the page needs, in CSS px. The popup keeps it on the screen.
#[tauri::command]
pub fn resize(app: AppHandle, height: f64, wide: Option<bool>) {
    tray::on_main(&app, move |app| {
        popup::resize(app, height, wide.unwrap_or_default())
    });
}

#[tauri::command]
pub fn hide(app: AppHandle) {
    tray::on_main(&app, popup::hide);
}

/// Opens the config file in the user's text editor.
#[tauri::command(async)]
pub fn open_config() -> Result<(), String> {
    let path = swarmyard::config::default_path();
    if !path.exists() {
        return Err("There is no config file yet: the built-in settings are in use.".to_string());
    }
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut cmd = std::process::Command::new("/usr/bin/open");
        cmd.arg("-t");
        cmd
    };
    #[cfg(not(target_os = "macos"))]
    let mut cmd = std::process::Command::new("xdg-open");
    match cmd.arg(&path).status() {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(format!("Opening the config file failed: {status}")),
        Err(err) => Err(format!("Opening the config file failed: {err}")),
    }
}

/// Saves one change to the config. The error is a sentence for the user.
#[tauri::command(async)]
pub fn edit_config(app: AppHandle, edit: ConfigEdit) -> Result<(), String> {
    if let ConfigEdit::AddProvider {
        provider,
        server,
        model,
    } = edit
    {
        let choice = match (server, model) {
            (Some(server), Some(model)) => {
                provider_offer::Choice::Local(provider_offer::Selection { server, model })
            }
            (None, None) => provider_offer::Choice::Switch(true),
            _ => return Err("Choose a local server and model.".into()),
        };
        provider_offer::apply(&[(provider, choice)].into())?;
    } else {
        config_edit::apply(&swarmyard::config::default_path(), &edit)?;
    }
    tray::reread(&app);
    Ok(())
}

/// Takes back the last change made with `edit_config`.
#[tauri::command(async)]
pub fn undo_config(app: AppHandle) -> Result<(), String> {
    config_edit::undo(&swarmyard::config::default_path())?;
    tray::reread(&app);
    Ok(())
}

/// Sets up Swarmyard in one CLI or all installed CLIs, then refreshes the cached CLI check.
#[tauri::command(async)]
pub fn sync_clis(app: AppHandle, cli: Option<String>) -> Result<(), String> {
    tray::begin_sync(&app)?;
    let res = swarm_view::sync_clis(cli.as_deref());
    let check = swarm_view::check_clis();
    tray::finish_sync(&app, check);
    res
}

/// Removes Swarmyard from all CLIs, then refreshes the cached CLI check.
#[tauri::command(async)]
pub fn remove_from_clis(app: AppHandle) -> Result<(), String> {
    tray::begin_sync(&app)?;
    let res = swarm_view::remove_from_clis();
    let check = swarm_view::check_clis();
    tray::finish_sync(&app, check);
    res
}

/// Sets whether `"ultracode"` in Claude Code starts Swarmyard or Claude's own workflow.
#[tauri::command(async)]
pub fn set_ultracode(app: AppHandle, choice: String) -> Result<(), String> {
    swarm_view::set_ultracode(&choice)?;
    tray::apply_cli_check(&app, swarm_view::check_clis());
    Ok(())
}

/// Stops or resumes a swarm from the app.
#[tauri::command(async)]
pub fn control_swarm(app: AppHandle, id: i64, action: String) -> Result<(), String> {
    let res = swarm_view::control_swarm(id, &action);
    tray::refresh_swarms(&app);
    res
}

#[tauri::command(async)]
pub fn read_result(app: AppHandle, id: i64) -> Result<String, String> {
    let report = swarm_view::read_result(id)?;
    tray::refresh_swarms(&app);
    Ok(report)
}

/// Opens only that swarm's result file recorded in the database, then marks it opened.
#[tauri::command(async)]
pub fn open_result(app: AppHandle, id: i64) -> Result<(), String> {
    swarm_view::open_result(id)?;
    tray::refresh_swarms(&app);
    Ok(())
}

/// Writes the local log to a new file on the Desktop and shows it in the Finder.
#[tauri::command(async)]
pub fn export_usage() -> Result<String, String> {
    usage_view::export_to_desktop().map(|path| path.display().to_string())
}

/// Deletes the usage records, then shows the empty counts.
#[tauri::command(async)]
pub fn clear_usage(app: AppHandle) -> Result<(), String> {
    usage_view::clear()?;
    tray::reread(&app);
    Ok(())
}

/// What Stats shows for one period. `provider` limits only the list of runs.
#[tauri::command(async)]
pub fn stats_report(period: String, provider: Option<String>) -> Result<Report, String> {
    stats_view::load(&period, provider.as_deref())
}

/// The next page of that list.
#[tauri::command(async)]
pub fn stats_earlier(
    period: String,
    provider: Option<String>,
    before: Cursor,
) -> Result<Page, String> {
    stats_view::earlier(&period, provider.as_deref(), before)
}

#[tauri::command(async)]
pub fn stats_compare_with(model: String) -> Result<(), String> {
    stats_view::compare_with(&model)
}

#[tauri::command]
pub fn live_snapshot(app: AppHandle) -> live::Snapshot {
    tray::lock(&app).live.snapshot()
}

#[tauri::command]
pub fn setup_snapshot(app: AppHandle) -> Option<SetupCard> {
    tray::lock(&app).live.setup.clone()
}

/// Closes the setup card. With a key its problem is put aside and not told again
/// by this version.
#[tauri::command(async)]
pub fn setup_close(app: AppHandle, key: Option<String>) {
    // First, so that the page may hide the window when this has answered.
    tray::lock(&app).live.setup = None;
    if let Some(key) = key {
        swarm_view::close_setup(&key);
    }
}

#[tauri::command]
pub fn setup_open(app: AppHandle) {
    tray::on_main(&app, live::open_setup);
}

#[tauri::command]
pub fn offer_snapshot(app: AppHandle) -> Option<model_offer::Card> {
    tray::lock(&app).live.offer.clone()
}

/// Focus the existing card from the popup's menu.
#[tauri::command]
pub fn focus_offer(app: AppHandle) {
    tray::on_main(&app, live::focus_offer);
}

/// Puts the new provider or model in the config, in the places the card showed.
#[tauri::command(async)]
pub fn offer_accept(
    app: AppHandle,
    id: String,
    selected: Option<provider_offer::Selection>,
) -> Result<(), String> {
    model_offer::accept(&app, &id, selected)
}

/// Closes the offer. `for_good` is a no; else it comes back
/// when the app starts again.
#[tauri::command(async)]
pub fn offer_close(app: AppHandle, id: String, for_good: bool) -> Result<(), String> {
    model_offer::close(&app, &id, for_good)
}

/// Switches the mode for now. Burn needs a time.
#[tauri::command(async)]
pub fn set_mode(app: AppHandle, mode: String, minutes: Option<u32>) -> Result<(), String> {
    mode_control::set(&app, &mode, minutes)
}

#[tauri::command(async)]
pub fn set_priority(app: AppHandle, provider: Option<String>) -> Result<(), String> {
    mode_control::set_priority(&app, provider)
}

#[tauri::command(async)]
pub fn extend_burn(app: AppHandle) -> Result<(), String> {
    mode_control::extend(&app)
}

/// Back to the user's own settings.
#[tauri::command(async)]
pub fn end_mode(app: AppHandle) -> Result<(), String> {
    mode_control::end(&app)
}

#[tauri::command(async)]
pub fn set_mode_choice(app: AppHandle, choice: Choice, on: bool) -> Result<(), String> {
    mode_control::choose(&app, choice, on)
}

/// What the live card shows about modes.
#[tauri::command]
pub fn modes_snapshot(app: AppHandle) -> CardView {
    tray::lock(&app).card()
}

#[tauri::command(async)]
pub fn notice_answer(app: AppHandle, id: u64, yes: bool) -> Result<(), String> {
    mode_control::answer(&app, id, yes)
}

/// What the welcome window shows.
#[tauri::command(async)]
pub fn onboarding_snapshot() -> Result<onboarding::Snapshot, String> {
    onboarding::snapshot()
}

/// Reads the user's global instructions for what gets in Swarmyard's way. Slow.
#[tauri::command(async)]
pub fn onboarding_check() -> Result<Check, String> {
    onboarding::check()
}

/// Makes the accepted changes, saves the profile, sets up the coding agents.
/// The error is a sentence for the user; running it again is safe.
#[tauri::command(async)]
pub fn onboarding_finish(
    app: AppHandle,
    profile: String,
    limits: Option<Limits>,
    kinds: Option<BTreeMap<String, String>>,
    card: Option<swarmyard::config::CardPreferences>,
    edits: Vec<usize>,
    providers: provider_offer::Choices,
) -> Result<(), String> {
    onboarding::finish(&app, &profile, limits, kinds, card, &edits, &providers)
}

/// Hides the welcome window and remembers that it was shown.
#[tauri::command]
pub fn onboarding_close(app: AppHandle) {
    tray::on_main(&app, onboarding::dismiss);
}

/// Opens the welcome window from the popup's settings.
#[tauri::command]
pub fn onboarding_open(app: AppHandle) {
    tray::on_main(&app, onboarding::open);
}

/// The size the live card needs, in CSS px, its shadow included.
#[tauri::command]
pub fn live_resize(app: AppHandle, width: f64, height: f64) {
    tray::on_main(&app, move |app| live::resize(app, width, height));
}

/// Where the pointer is over the live card, if it is.
#[tauri::command]
pub fn live_pointed(app: AppHandle) -> Option<[f64; 4]> {
    live::pointed(&app)
}

#[tauri::command]
pub fn live_hide(app: AppHandle) {
    tray::on_main(&app, live::hide);
}

#[tauri::command]
pub fn live_open(app: AppHandle, id: Option<i64>, kind: GroupKind) {
    tray::on_main(&app, move |app| live::open(app, id, kind));
}

/// Moves the live card with the pointer. Answers when the button is let go.
#[tauri::command(async)]
pub fn live_drag(app: AppHandle) {
    live::drag(&app);
}

/// Switches the live card off in the settings.
#[tauri::command(async)]
pub fn live_off(app: AppHandle) -> Result<(), String> {
    edit_config(app, ConfigEdit::SetLiveCard { enabled: false })
}

/// The version of a newer app, if there is one. Also brings the command up to date.
#[tauri::command]
pub async fn check_updates(app: AppHandle) -> Result<Option<String>, String> {
    update::check_now(&app).await
}

/// Installs the newer app and starts it, so it answers only when that failed.
#[tauri::command]
pub async fn install_update(app: AppHandle) -> Result<(), String> {
    update::install_now(&app).await
}

#[tauri::command]
pub fn quit(app: AppHandle) {
    app.exit(0);
}

#[cfg(test)]
pub mod tests {
    use std::collections::BTreeSet;

    /// The names in `call('name'`, `invoke('name'` or `action('name'` of a page.
    pub fn calls_of(page: &str) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        for opener in ["call('", "invoke('", "action('"] {
            for part in page.split(opener).skip(1) {
                if let Some(name) = part.split('\'').next() {
                    out.insert(name.to_string());
                }
            }
        }
        out
    }

    pub fn permission_of(command: &str) -> String {
        format!("allow-{}", command.replace('_', "-"))
    }

    #[test]
    fn the_popup_may_make_every_call_of_its_pages() {
        let build = include_str!("../build.rs");
        let capability = include_str!("../capabilities/popup.json");
        let pages = [
            include_str!("../dist/popup.js"),
            include_str!("../dist/report.js"),
            include_str!("../dist/stats.js"),
        ];
        let calls: BTreeSet<_> = pages.into_iter().flat_map(calls_of).collect();
        for command in ["stats_report", "stats_earlier", "stats_compare_with"] {
            assert!(calls.contains(command), "{command} is called");
        }
        for command in calls {
            assert!(build.contains(&format!("\"{command}\"")), "{command}");
            let permission = format!("\"{}\"", permission_of(&command));
            assert!(capability.contains(&permission), "{command} is allowed");
        }
    }
}

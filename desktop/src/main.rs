#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod adaptive;
mod commands;
mod config_view;
#[cfg(target_os = "macos")]
mod glyph;
mod live;
#[cfg(target_os = "macos")]
mod menubar;
mod mode_control;
mod model_offer;
mod onboarding;
mod output;
mod placement;
mod popup;
mod pressure;
mod provider_offer;
mod refresh;
mod single;
mod stats_view;
mod summary;
mod swarm_view;
mod tray;
mod update;
mod usage_view;

use tauri_plugin_autostart::MacosLauncher;

fn main() {
    // SAFETY: nothing else runs yet, so no other thread reads the environment.
    unsafe { swarmyard::installed::complete_path() };
    if let Some(code) = refresh::run_if_child() {
        std::process::exit(code);
    }
    let Some(_only) = single::claim() else {
        return;
    };
    tauri::Builder::default()
        .append_invoke_initialization_script(config_view::provider_script())
        .plugin(tauri_plugin_autostart::init(
            MacosLauncher::LaunchAgent,
            None,
        ))
        .plugin(tauri_plugin_updater::Builder::new().build())
        .invoke_handler(tauri::generate_handler![
            commands::snapshot,
            commands::live_output,
            commands::refresh,
            commands::set_autostart,
            commands::resize,
            commands::hide,
            commands::open_config,
            commands::edit_config,
            commands::undo_config,
            commands::sync_clis,
            commands::remove_from_clis,
            commands::set_ultracode,
            commands::control_swarm,
            commands::read_result,
            commands::open_result,
            commands::clear_usage,
            commands::export_usage,
            commands::stats_report,
            commands::stats_earlier,
            commands::stats_compare_with,
            commands::live_snapshot,
            commands::live_resize,
            commands::live_hide,
            commands::live_pointed,
            commands::live_open,
            commands::live_drag,
            commands::live_off,
            commands::setup_snapshot,
            commands::setup_close,
            commands::setup_open,
            commands::offer_snapshot,
            commands::focus_offer,
            commands::offer_accept,
            commands::offer_close,
            commands::set_mode,
            commands::set_priority,
            commands::extend_burn,
            commands::end_mode,
            commands::set_mode_choice,
            commands::modes_snapshot,
            commands::notice_answer,
            commands::onboarding_snapshot,
            commands::onboarding_check,
            commands::onboarding_finish,
            commands::onboarding_close,
            commands::onboarding_open,
            commands::check_updates,
            commands::install_update,
            commands::quit,
        ])
        .setup(|app| {
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);
            tray::start(app.handle())?;
            update::start(app.handle());
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while starting Swarmyard")
        .run(|app, event| {
            // Opening the app again, from Finder or Spotlight: the way in when
            // macOS hides the tray item for lack of room.
            #[cfg(target_os = "macos")]
            if let tauri::RunEvent::Reopen { .. } = event {
                tray::open_popup(app);
            }
            #[cfg(not(target_os = "macos"))]
            let _ = (app, event);
        });
}

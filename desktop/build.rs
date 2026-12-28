/// Every command a page may call. Listing them makes each one need a permission,
/// which `capabilities/popup.json` gives to the popup, `live.json` to the card and
/// `onboarding.json` to the welcome window.
const COMMANDS: &[&str] = &[
    "snapshot",
    "live_output",
    "refresh",
    "set_autostart",
    "resize",
    "hide",
    "open_config",
    "edit_config",
    "undo_config",
    "sync_clis",
    "remove_from_clis",
    "set_ultracode",
    "control_swarm",
    "read_result",
    "open_result",
    "clear_usage",
    "export_usage",
    "live_snapshot",
    "live_resize",
    "live_hide",
    "live_pointed",
    "live_open",
    "live_drag",
    "live_off",
    "setup_snapshot",
    "setup_close",
    "setup_open",
    "offer_snapshot",
    "focus_offer",
    "offer_accept",
    "offer_close",
    "set_mode",
    "set_priority",
    "extend_burn",
    "end_mode",
    "set_mode_choice",
    "modes_snapshot",
    "notice_answer",
    "onboarding_snapshot",
    "onboarding_check",
    "onboarding_finish",
    "onboarding_close",
    "onboarding_open",
    "check_updates",
    "install_update",
    "quit",
];

fn main() {
    tauri_build::try_build(
        tauri_build::Attributes::new()
            .app_manifest(tauri_build::AppManifest::new().commands(COMMANDS)),
    )
    .expect("run the Tauri build step");
}

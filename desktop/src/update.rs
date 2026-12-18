//! Keeps the app current. The command updates itself with the same key and the
//! same list of releases (`swarmyard::update`).

use crate::{config_view, live, popup};
use std::time::Duration;
use tauri::{AppHandle, Manager};
use tauri_plugin_updater::UpdaterExt;

/// Not at once: the Mac may just have started and have no network yet.
const FIRST: Duration = Duration::from_secs(60);
const EVERY: Duration = Duration::from_secs(6 * 60 * 60);
const QUIET: Duration = Duration::from_secs(30);

/// Looks for a release now and then, installs it, and starts it when nobody is
/// looking at the app.
pub fn start(app: &AppHandle) {
    // A build from source is somebody's work in progress.
    if cfg!(debug_assertions) {
        return;
    }
    let app = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(FIRST);
        loop {
            if allowed() {
                match tauri::async_runtime::block_on(install(&app)) {
                    Ok(true) => {
                        while in_use(&app) {
                            std::thread::sleep(QUIET);
                        }
                        app.restart();
                    }
                    Ok(false) => {}
                    Err(err) => eprintln!("swarmyard-desktop: update: {err}"),
                }
            }
            std::thread::sleep(EVERY);
        }
    });
}

fn allowed() -> bool {
    let view = config_view::load_all(&swarmyard::config::default_path()).view;
    view.auto_update.unwrap_or(false)
}

/// Whether a newer release was installed. Its signature was checked before.
async fn install(app: &AppHandle) -> tauri_plugin_updater::Result<bool> {
    let latest = swarmyard::update::LATEST.parse().expect("a valid address");
    let updater = app
        .updater_builder()
        .pubkey(swarmyard::update::PUBLIC_KEY)
        .endpoints(vec![latest])?
        .build()?;
    let Some(update) = updater.check().await? else {
        return Ok(false);
    };
    update.download_and_install(|_, _| {}, || {}).await?;
    Ok(true)
}

fn in_use(app: &AppHandle) -> bool {
    let shown = |label| {
        app.get_webview_window(label)
            .is_some_and(|w| w.is_visible().unwrap_or(false))
    };
    shown(popup::LABEL) || shown(live::LABEL)
}

#[cfg(test)]
mod tests {
    /// The bundler signs only when its own file has the key too.
    #[test]
    fn the_bundler_signs_for_the_key_we_trust() {
        let conf: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        let updater = &conf["plugins"]["updater"];
        assert_eq!(updater["pubkey"], swarmyard::update::PUBLIC_KEY);
        assert_eq!(env!("CARGO_PKG_VERSION"), swarmyard::VERSION);
    }
}

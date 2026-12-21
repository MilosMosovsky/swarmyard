//! Keeps the app current. The command updates itself with the same key and the
//! same list of releases (`swarmyard::update`).

use crate::{config_view, live, onboarding, popup, swarm_view};
use std::time::Duration;
use tauri::async_runtime::Mutex;
use tauri::{AppHandle, Manager};
use tauri_plugin_updater::{Update, UpdaterExt};

/// Not at once: the Mac may just have started and have no network yet.
const FIRST: Duration = Duration::from_secs(60);
const EVERY: Duration = Duration::from_secs(6 * 60 * 60);
const QUIET: Duration = Duration::from_secs(30);

/// One download at a time, whoever asked for it.
static INSTALLING: Mutex<()> = Mutex::const_new(());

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
                        restart(&app);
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

async fn newer(app: &AppHandle) -> tauri_plugin_updater::Result<Option<Update>> {
    let latest = swarmyard::update::LATEST.parse().expect("a valid address");
    app.updater_builder()
        .pubkey(swarmyard::update::PUBLIC_KEY)
        .endpoints(vec![latest])?
        .build()?
        .check()
        .await
}

/// Whether a newer release was installed. Its signature was checked before.
async fn install(app: &AppHandle) -> tauri_plugin_updater::Result<bool> {
    let _one = INSTALLING.lock().await;
    let Some(update) = newer(app).await? else {
        return Ok(false);
    };
    update.download_and_install(|_, _| {}, || {}).await?;
    Ok(true)
}

/// Somebody asked: the version of a newer app, if there is one.
pub async fn check_now(app: &AppHandle) -> Result<Option<String>, String> {
    let found = newer(app)
        .await
        .map_err(|err| format!("Could not check for updates: {err}"))?;
    // The command is a program of its own. It may belong to Homebrew or to a
    // source folder and then says no, which is not a problem of the app.
    let command = tauri::async_runtime::spawn_blocking(swarm_view::update_command).await;
    if let Ok(Err(err)) = command {
        eprintln!("swarmyard-desktop: update the command: {err}");
    }
    Ok(found.map(|update| update.version))
}

/// Somebody asked, so it starts the new app at once.
pub async fn install_now(app: &AppHandle) -> Result<(), String> {
    match install(app).await {
        Ok(true) => {
            restart(app);
            Ok(())
        }
        Ok(false) => Ok(()),
        Err(err) => Err(format!("The update could not be installed: {err}")),
    }
}

/// Starts the new app and ends this one. In a process group of its own: when
/// "Open at login" started this app, launchd kills what is left in its group.
fn restart(app: &AppHandle) {
    let started = tauri::process::current_binary(&app.env()).and_then(|program| {
        let mut command = std::process::Command::new(program);
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        command.spawn()
    });
    match started {
        Ok(_) => app.exit(0),
        Err(err) => eprintln!("swarmyard-desktop: start the new version: {err}"),
    }
}

fn in_use(app: &AppHandle) -> bool {
    let shown = |label| {
        app.get_webview_window(label)
            .is_some_and(|w| w.is_visible().unwrap_or(false))
    };
    // A question that waits for an answer comes back after the start.
    shown(popup::LABEL) || shown(onboarding::LABEL) || shown(live::LABEL) && !live::only_asks(app)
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

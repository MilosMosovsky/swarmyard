//! The card that tells about a new model: what it would change in the user's own
//! config, with yes and no, or that it is in use already. Both come with the
//! release (`swarmyard::model_updates`), so an update of the app brings the card.

use crate::{config_view, live, tray};
use jiff::Timestamp;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Mutex;
use swarmyard::config::{self, Config, ModelConfig};
use swarmyard::config_edit::{self, ConfigEdit};
use swarmyard::model_updates::{self, Offer};
use swarmyard::store::{Store, StoreError, default_db_path};
use tauri::AppHandle;

/// Closed without an answer: asked again when the app starts the next time.
static LATER: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

/// Looks whether there is something to ask, and brings or takes away the card.
/// Reads files, so not on the main thread.
pub fn look(app: &AppHandle) {
    let offer = current();
    tray::on_main(app, move |app| live::offer(app, offer));
}

fn current() -> Option<Offer> {
    let store = Store::open(default_db_path()).ok()?;
    let cfg = Config::load_or_builtin(&config::default_path()).ok()?;
    let cfg = cfg.with_missing(swarmyard::installed::missing());
    let later = LATER.lock().unwrap_or_else(|e| e.into_inner()).clone();
    first(&store, &cfg, &later, can_run)
}

/// The first update that is not answered yet and that the user's CLI can run,
/// then the first news that is not read yet.
fn first(
    store: &Store,
    cfg: &Config,
    later: &BTreeSet<String>,
    can_run: impl Fn(&ModelConfig) -> bool,
) -> Option<Offer> {
    (model_updates::offers(cfg).into_iter())
        .chain(model_updates::news(cfg))
        .filter(|o| !later.contains(&o.id))
        .filter(|o| matches!(store.is_claimed(&key(&o.id)), Ok(false)))
        .find(|o| o.is_news() || model_updates::find(&o.id).is_some_and(|u| can_run(u.new_model())))
}

fn key(id: &str) -> String {
    format!("model-update:{id}")
}

/// For who starts with this version: what it brings is not news to them.
pub fn skip_news(store: &Store) -> Result<(), StoreError> {
    for news in model_updates::all_news() {
        store.claim_notification(&key(&news.id), Timestamp::now())?;
    }
    Ok(())
}

/// Whether the installed CLI has the model: an older CLI or a smaller plan may
/// not. Not known yet counts as no, and the next look asks again.
fn can_run(model: &ModelConfig) -> bool {
    match model.provider.as_str() {
        "antigravity" => config_view::cached_agy_models()
            .iter()
            .any(|m| m.cli_model_id == model.cli_model_id),
        "codex" => codex_list().is_some_and(|text| codex_has(&text, &model.cli_model_id)),
        // Claude Code's short names always mean the newest model.
        _ => true,
    }
}

/// The list Codex itself keeps of the models this account may use.
fn codex_list() -> Option<String> {
    let dir = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            let home = std::env::var_os("HOME")?;
            Some(PathBuf::from(home).join(".codex"))
        })?;
    std::fs::read_to_string(dir.join("models_cache.json")).ok()
}

fn codex_has(list: &str, id: &str) -> bool {
    let list: serde_json::Value = serde_json::from_str(list).unwrap_or_default();
    (list["models"].as_array().into_iter().flatten())
        .any(|m| m["slug"] == id && m["visibility"] == "list")
}

/// Yes: changes the config. One undo in the app takes all of it back.
pub fn accept(app: &AppHandle, id: &str) -> Result<(), String> {
    let update = id.to_string();
    config_edit::apply(&config::default_path(), &ConfigEdit::AdoptModel { update })?;
    remember(id);
    tray::lock(app).live.offer = None;
    tray::reread(app);
    Ok(())
}

/// No, or not now. No is for good.
pub fn close(app: &AppHandle, id: &str, for_good: bool) {
    if for_good {
        remember(id);
    }
    // Also after a no: the store may not have taken it.
    let mut later = LATER.lock().unwrap_or_else(|e| e.into_inner());
    later.insert(id.to_string());
    drop(later);
    tray::lock(app).live.offer = None;
}

fn remember(id: &str) {
    let res = Store::open(default_db_path())
        .and_then(|store| store.claim_notification(&key(id), Timestamp::now()));
    if let Err(err) = res {
        eprintln!("swarmyard-desktop: remember the answer about {id}: {err}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLD: &str = "providers: {antigravity: {}}
models:
  hydrogen: {name: Gemini 4 Hydrogen, provider: antigravity, cli_model_id: gemini-4-hydrogen, efforts: [high], quotas: [gemini]}
levels: {standard: [{model: hydrogen, effort: high}]}
kinds: {docs: standard}
";

    #[test]
    fn it_asks_once_and_only_for_what_the_cli_can_run() {
        let dir = std::env::temp_dir().join(format!("swarmyard-offer-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(dir.join("swarmyard.db")).unwrap();
        let cfg = Config::from_yaml(OLD, "test").unwrap();
        let none = BTreeSet::new();
        assert!(first(&store, &cfg, &none, |_| false).is_none());
        let offer = first(&store, &cfg, &none, |_| true).unwrap();
        assert_eq!(offer.name, "Gemini Helium");

        let later = BTreeSet::from([offer.id.clone()]);
        assert!(first(&store, &cfg, &later, |_| true).is_none());

        let at = Timestamp::now();
        store.claim_notification(&key(&offer.id), at).unwrap();
        assert!(first(&store, &cfg, &none, |_| true).is_none());
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn news_is_told_once_and_not_to_new_users() {
        let dir = std::env::temp_dir().join(format!("swarmyard-news-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = Config::from_yaml(config::DEFAULT_YAML, "test").unwrap();
        let none = BTreeSet::new();
        let store = Store::open(dir.join("old.db")).unwrap();
        // An older CLI has no say: there is nothing to switch to.
        let told = first(&store, &cfg, &none, |_| false).unwrap();
        assert!(told.is_news());
        store
            .claim_notification(&key(&told.id), Timestamp::now())
            .unwrap();
        assert!(first(&store, &cfg, &none, |_| true).is_none());

        let store = Store::open(dir.join("new.db")).unwrap();
        skip_news(&store).unwrap();
        assert!(first(&store, &cfg, &none, |_| true).is_none());
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn codex_lists_what_the_account_may_use() {
        let list = r#"{"models":[{"slug":"gpt-a","visibility":"list"},{"slug":"gpt-b","visibility":"hide"}]}"#;
        assert!(codex_has(list, "gpt-a"));
        for (text, id) in [
            (list, "gpt-b"),
            (list, "gpt-c"),
            ("", "gpt-a"),
            ("{}", "gpt-a"),
        ] {
            assert!(!codex_has(text, id), "{id} in {text:?}");
        }
    }
}

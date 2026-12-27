//! One live card for new providers and model releases. After each answer
//! take a fresh look at the user's tools, settings and remaining updates.

use crate::{config_view, live, provider_offer, tray};
use jiff::Timestamp;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use swarmyard::config::{self, Config, ModelConfig};
use swarmyard::config_edit::{self, ConfigEdit};
use swarmyard::model_updates::{self, Offer};
use swarmyard::store::{Store, StoreError, default_db_path};
use tauri::AppHandle;

/// One slot in the live window, shared by new providers and model updates.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Card {
    Model(Offer),
    Provider(provider_offer::Offer),
}

impl Card {
    fn id(&self) -> &str {
        match self {
            Self::Model(model) => &model.id,
            Self::Provider(provider) => &provider.id,
        }
    }
}

/// Closed without an answer: asked again when the app starts the next time.
static LATER: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

/// The periodic look also finds tools installed while the app was open.
/// Neither a version check nor a usage reader should hold up the live feed.
pub fn look(app: &AppHandle) {
    // A refresh, an answer or closing setup can overtake a slow reader.
    static LATEST: AtomicU64 = AtomicU64::new(0);
    let check = LATEST.fetch_add(1, Ordering::Relaxed) + 1;
    let app = app.clone();
    std::thread::spawn(move || {
        let Some((tools, offer)) = current() else {
            return;
        };
        tray::on_main(&app, move |app| {
            if LATEST.load(Ordering::Relaxed) != check {
                return;
            }
            tray::lock(app).tools = tools;
            live::offer(app, offer);
            tray::emit_snapshot(app);
        });
    });
}

fn current() -> Option<(Vec<provider_offer::Found>, Option<Card>)> {
    let store = Store::open(default_db_path()).ok()?;
    let cfg = Config::load_or_builtin(&config::default_path()).ok()?;
    let cfg = cfg.with_missing(swarmyard::installed::missing());
    let readings = store.view(|tx| tx.latest_readings()).ok()?;
    let tools = provider_offer::found(&cfg, &readings, &store);
    let later = LATER.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let offer = next(&store, &cfg, &tools, &later, can_run);
    Some((tools, offer))
}

pub(super) fn next(
    store: &Store,
    cfg: &Config,
    tools: &[provider_offer::Found],
    later: &BTreeSet<String>,
    can_run: impl Fn(&ModelConfig) -> bool,
) -> Option<Card> {
    provider_offer::first(cfg, tools, later)
        .map(Card::Provider)
        .or_else(|| first(store, cfg, later, can_run).map(Card::Model))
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

fn shown(app: &AppHandle, id: &str) -> Result<Card, String> {
    tray::lock(app)
        .live
        .offer
        .clone()
        .filter(|o| o.id() == id)
        .ok_or_else(|| "This offer is no longer available.".to_string())
}

/// One undo in the app takes the change back.
pub fn accept(app: &AppHandle, id: &str) -> Result<(), String> {
    match shown(app, id)? {
        Card::Provider(o) => provider_offer::apply(&[(o.provider.to_string(), true)].into())?,
        Card::Model(_) => {
            let update = id.to_string();
            config_edit::apply(&config::default_path(), &ConfigEdit::AdoptModel { update })?;
            remember(id);
        }
    }
    answered(app, id);
    tray::reread(app);
    Ok(())
}

pub fn close(app: &AppHandle, id: &str, for_good: bool) -> Result<(), String> {
    let card = shown(app, id)?;
    if for_good {
        match card {
            Card::Provider(o) => provider_offer::decline(o.provider)?,
            Card::Model(_) => remember(id),
        }
    }
    answered(app, id);
    Ok(())
}

fn answered(app: &AppHandle, id: &str) {
    LATER
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id.to_string());
    let _ = tray::lock(app).live.offer.take_if(|o| o.id() == id);
    look(app);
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

//! Switches modes and tells about it: the only writer of the mode and of what the
//! app remembers about suggestions. `adaptive` decides what there is to say.

use crate::adaptive::{self, Notice, Seen, Watch, Why};
use crate::tray;
use jiff::{SignedDuration, Timestamp};
use serde::Serialize;
use swarmyard::config::{self, Config};
use swarmyard::forecast::Forecast;
use swarmyard::modes::{self, Active, By};
use swarmyard::server::StatusResult;
use swarmyard::store::{Store, StoreError, Tx, default_db_path};
use swarmyard::{priority, profiles};
use tauri::AppHandle;

const WATCH_KEY: &str = "watch";
const AUTO_KEY: &str = "modes_auto";
const WARN_KEY: &str = "modes_warn";

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ModeView {
    pub id: &'static str,
    pub name: &'static str,
    pub about: &'static str,
}

/// What the pages show about modes.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ModesView {
    pub now: Timestamp,
    pub all: Vec<ModeView>,
    /// The mode of the user's own settings.
    pub home: String,
    /// What is on instead of it.
    pub active: Option<Active>,
    /// The app switches by itself.
    pub auto: bool,
    /// Changes of a provider are told.
    pub warn: bool,
}

/// A notice on the card, until it is answered.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Card {
    pub id: u64,
    #[serde(flatten)]
    pub notice: Notice,
    /// What was on before the app switched, for the way back.
    #[serde(skip)]
    before: Option<Active>,
}

/// What the card shows about modes.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct CardView {
    pub modes: Option<ModesView>,
    pub notices: Vec<Card>,
}

impl CardView {
    /// Whether the card is there for this: Burn shows as long as it is on.
    pub fn asks(&self) -> bool {
        let burns = |m: &ModesView| m.active.as_ref().is_some_and(Active::is_burn);
        !self.notices.is_empty() || self.modes.as_ref().is_some_and(burns)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Choice {
    Auto,
    Warn,
}

fn settings() -> Result<Config, String> {
    Config::load_or_builtin(&config::default_path())
        .map(|cfg| cfg.with_missing(swarmyard::installed::missing()))
        .map_err(|e| format!("Your settings could not be read: {e}"))
}

fn database() -> Result<Store, String> {
    Store::open(default_db_path()).map_err(|e| e.to_string())
}

/// The modes as they are now; `None` while the settings cannot be read.
pub fn view(cfg: &Config) -> Option<ModesView> {
    let store = Store::open_read_only_or_empty(default_db_path()).ok()?;
    view_of(&store, cfg, Timestamp::now()).ok()
}

fn view_of(store: &Store, cfg: &Config, now: Timestamp) -> Result<ModesView, StoreError> {
    let all = (modes::all().iter())
        .map(|m| ModeView {
            id: &m.id,
            name: &m.name,
            about: &m.about,
        })
        .collect();
    let home = modes::home(cfg).id.clone();
    store.view(|tx| {
        Ok(ModesView {
            now,
            all,
            active: modes::stored(tx)?.filter(|a| !a.is_over(now) && a.mode != home),
            home,
            auto: choice(tx, Choice::Auto)?,
            warn: choice(tx, Choice::Warn)?,
        })
    })
}

fn choice(tx: &Tx<'_>, which: Choice) -> Result<bool, StoreError> {
    Ok(match which {
        Choice::Auto => modes::read(tx, AUTO_KEY)?.unwrap_or(false),
        Choice::Warn => modes::read(tx, WARN_KEY)?.unwrap_or(true),
    })
}

pub fn choose(app: &AppHandle, which: Choice, on: bool) -> Result<(), String> {
    let key = match which {
        Choice::Auto => AUTO_KEY,
        Choice::Warn => WARN_KEY,
    };
    database()?
        .write_tx(|tx| modes::write(tx, key, &on))
        .map_err(|e: StoreError| e.to_string())?;
    tray::reread(app);
    Ok(())
}

/// The state after a switch to `mode`; the user's own mode is no mode at all.
fn switched(home: &str, mode: &str, until: Option<Timestamp>, by: By) -> Option<Active> {
    (mode != home).then(|| Active {
        mode: mode.to_string(),
        since: Timestamp::now(),
        until,
        by,
    })
}

/// Switches for the user. Burn needs `minutes`; the others stay on without.
pub fn set(app: &AppHandle, mode: &str, minutes: Option<u32>) -> Result<(), String> {
    let until = minutes
        .map(|m| Timestamp::now().checked_add(SignedDuration::from_mins(i64::from(m))))
        .transpose()
        .map_err(|e| e.to_string())?;
    let home = &modes::home(&settings()?).id;
    save(app, switched(home, mode, until, By::User))
}

/// Back to the user's own settings.
pub fn end(app: &AppHandle) -> Result<(), String> {
    save(app, None)
}

pub fn set_priority(app: &AppHandle, provider: Option<String>) -> Result<(), String> {
    save_priority(&database()?, &settings()?, provider)?;
    tray::reread(app);
    Ok(())
}

fn save_priority(store: &Store, cfg: &Config, provider: Option<String>) -> Result<(), String> {
    if let Some(name) = &provider
        && !cfg.enabled(name)
    {
        return Err(format!(
            "Can’t prioritize {name}. This provider isn’t available."
        ));
    }
    let active = provider.map(|provider| priority::Active {
        provider,
        since: Timestamp::now(),
    });
    store
        .write_tx(|tx| priority::store(tx, active.as_ref()))
        .map_err(|e| e.to_string())
}

/// Another hour of Burn, up to the longest time it may take.
pub fn extend(app: &AppHandle) -> Result<(), String> {
    let store = database()?;
    let on = store.view(modes::stored).map_err(|e| e.to_string())?;
    let now = Timestamp::now();
    match on.filter(|a| a.is_burn() && !a.is_over(now)) {
        Some(active) => save(app, Some(longer(active))),
        None => Err("Burn is not on any more.".into()),
    }
}

fn longer(active: Active) -> Active {
    let last = active.since.checked_add(modes::LONGEST_BURN).ok();
    let until = active
        .until
        .and_then(|u| u.checked_add(SignedDuration::from_hours(1)).ok())
        .min(last);
    Active {
        until: until.or(active.until),
        ..active
    }
}

fn save(app: &AppHandle, active: Option<Active>) -> Result<(), String> {
    database()?
        .write_tx(|tx| modes::store(tx, active.as_ref()))
        .map_err(|e: StoreError| e.to_string())?;
    // A question about another switch is answered with this one.
    tray::on_main(app, |app| {
        let notices = &mut tray::lock(app).notices;
        notices.retain(|c| matches!(c.notice, Notice::Provider { .. }));
    });
    tray::reread(app);
    Ok(())
}

/// Looks at a new reading: says what there is to say, and switches when the user
/// lets the app do that. Says whether it switched. Not on the main thread.
pub fn look(app: &AppHandle, status: &StatusResult, forecasts: &[Forecast]) -> bool {
    let seen = settings().and_then(|cfg| {
        let store = database()?;
        look_at(&store, &cfg, status, forecasts).map_err(|e| e.to_string())
    });
    let (out, before) = match seen {
        Ok(seen) => seen,
        Err(err) => {
            eprintln!("swarmyard-desktop: look at the pace: {err}");
            return false;
        }
    };
    let switched = out.switch.is_some();
    tray::on_main(app, move |app| {
        let mut tray = tray::lock(app);
        // A question that no longer fits goes away by itself.
        (tray.notices).retain(|c| match &c.notice {
            Notice::Suggest { wish, .. } => out.wish.as_ref() == Some(wish),
            Notice::Switched { .. } => !switched,
            _ => true,
        });
        for notice in out.notices {
            tray.tell(notice, before.clone());
        }
    });
    switched
}

/// Also gives the mode that was on before.
fn look_at(
    store: &Store,
    cfg: &Config,
    status: &StatusResult,
    forecasts: &[Forecast],
) -> Result<(adaptive::Outcome, Option<Active>), StoreError> {
    let home = &modes::home(cfg).id;
    store.write_tx(|tx| {
        let active = modes::stored(tx)?.filter(|a| !a.is_over(Timestamp::now()) && a.mode != *home);
        let mut watch: Watch = modes::read(tx, WATCH_KEY)?.unwrap_or_default();
        let old = watch.clone();
        let out = adaptive::step(
            &mut watch,
            &Seen {
                status,
                forecasts,
                home,
                recommended: profiles::suggest(cfg, &tx.latest_readings()?),
                active: active.as_ref(),
                auto: choice(tx, Choice::Auto)?,
                warn: choice(tx, Choice::Warn)?,
            },
        );
        if watch != old {
            modes::write(tx, WATCH_KEY, &watch)?;
        }
        if let Some(mode) = &out.switch {
            modes::store(tx, switched(home, mode, None, By::App).as_ref())?;
        }
        Ok((out, active))
    })
}

/// Ends a mode whose time is over and tells about it.
pub fn expire(app: &AppHandle) {
    let ended = database().and_then(|store| {
        store
            .write_tx(|tx| {
                let over = modes::stored(tx)?.filter(|a| a.is_over(Timestamp::now()));
                if over.is_some() {
                    modes::store(tx, None)?;
                }
                Ok(over)
            })
            .map_err(|e: StoreError| e.to_string())
    });
    match ended {
        Ok(Some(active)) if active.is_burn() => tray::on_main(app, |app| {
            let mut tray = tray::lock(app);
            let Some(to) = tray.modes().map(|m| m.home.clone()) else {
                return;
            };
            tray.tell(Notice::BurnEnded { to }, None);
        }),
        Ok(_) => {}
        Err(err) => eprintln!("swarmyard-desktop: end the mode: {err}"),
    }
    tray::reread(app);
}

/// The answer to a notice: yes switches, or undoes what the app switched. Any
/// answer takes it off the card.
pub fn answer(app: &AppHandle, id: u64, yes: bool) -> Result<(), String> {
    let found = tray::lock(app).notices.iter().find(|c| c.id == id).cloned();
    let Some(card) = found else { return Ok(()) };
    match &card.notice {
        Notice::Suggest { wish, .. } if yes => {
            let home = &modes::home(&settings()?).id;
            // A larger plan is the user's choice; the rest the app may take back.
            let by = match wish.why {
                Why::Upgrade => By::User,
                Why::Save | Why::Room => By::App,
            };
            save(app, switched(home, &wish.to, None, by))?;
        }
        Notice::Suggest { wish, .. } if wish.why == Why::Upgrade => {
            let to = wish.to.clone();
            database()?
                .write_tx(|tx| {
                    let mut watch: Watch = modes::read(tx, WATCH_KEY)?.unwrap_or_default();
                    watch.no_upgrade = Some(to);
                    modes::write(tx, WATCH_KEY, &watch)
                })
                .map_err(|e: StoreError| e.to_string())?;
        }
        Notice::Switched { .. } if yes => save(app, card.before.clone())?,
        _ => {}
    }
    tray::on_main(app, move |app| {
        let mut tray = tray::lock(app);
        tray.notices.retain(|c| c.id != id);
        tray.send_card(app);
    });
    Ok(())
}

impl Card {
    pub fn new(id: u64, notice: Notice, before: Option<Active>) -> Self {
        Self { id, notice, before }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> Timestamp {
        text.parse().unwrap()
    }

    fn burn(since: &str, until: &str) -> Active {
        Active {
            mode: modes::BURN.into(),
            since: at(since),
            until: Some(at(until)),
            by: By::User,
        }
    }

    #[test]
    fn an_hour_more_but_never_past_the_longest_time() {
        let one = longer(burn("2026-12-19T10:00:00Z", "2026-12-19T11:00:00Z"));
        assert_eq!(one.until, Some(at("2026-12-19T12:00:00Z")));
        let most = longer(burn("2026-12-19T10:00:00Z", "2026-12-21T09:30:00Z"));
        assert_eq!(most.until, Some(at("2026-12-21T10:00:00Z")));
        assert_eq!(longer(most.clone()), most);
    }

    #[test]
    fn the_users_own_mode_is_no_mode() {
        assert_eq!(switched("ultra", "ultra", None, By::User), None);
        let on = switched("ultra", "power", None, By::App).unwrap();
        assert_eq!((on.mode.as_str(), on.by), ("power", By::App));
    }

    #[test]
    fn priority_can_move_or_be_cleared_but_an_unknown_provider_leaves_it_alone() {
        let store = Store::open_memory().unwrap();
        let cfg = Config::from_yaml(swarmyard::config::DEFAULT_YAML, "default").unwrap();
        let set = |name: &str| save_priority(&store, &cfg, Some(name.into()));
        let current = || store.view(priority::stored).unwrap().map(|a| a.provider);
        set("codex").unwrap();
        assert_eq!(current().as_deref(), Some("codex"));
        assert!(set("unknown").is_err());
        assert_eq!(current().as_deref(), Some("codex"));
        set("claude").unwrap();
        assert_eq!(current().as_deref(), Some("claude"));
        save_priority(&store, &cfg, None).unwrap();
        assert_eq!(current(), None);
    }

    #[test]
    fn the_view_tells_what_is_on_and_what_the_user_allowed() {
        let store = Store::open_memory().unwrap();
        let cfg = Config::from_yaml(swarmyard::config::DEFAULT_YAML, "default").unwrap();
        let now = at("2026-12-19T10:30:00Z");
        let view = || view_of(&store, &cfg, now).unwrap();
        let first = view();
        assert_eq!((first.home.as_str(), first.all.len()), ("power", 4));
        assert_eq!((first.active, first.auto, first.warn), (None, false, true));

        let on = burn("2026-12-19T10:00:00Z", "2026-12-19T11:00:00Z");
        store
            .write_tx(|tx| {
                modes::store(tx, Some(&on))?;
                modes::write(tx, AUTO_KEY, &true)
            })
            .unwrap();
        assert_eq!((view().active, view().auto), (Some(on), true));
        let later = at("2026-12-19T11:00:00Z");
        assert_eq!(view_of(&store, &cfg, later).unwrap().active, None);
    }

    /// The pages switch modes; no tool of a chat may.
    #[test]
    fn no_setting_for_the_chat_switches_a_mode() {
        for change in swarmyard::settings::CHANGES {
            assert!(!change.op.contains("mode_") && !change.op.ends_with("_mode"));
            assert!(!change.example.contains("burn"), "{}", change.op);
        }
        let edit = r#"{"op":"apply_profile","profile":"burn"}"#;
        let edit: swarmyard::config_edit::ConfigEdit = serde_json::from_str(edit).unwrap();
        let dir = std::env::temp_dir().join(format!("swarmyard-burn-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("config.yaml");
        std::fs::write(&file, swarmyard::config::DEFAULT_YAML).unwrap();
        assert!(swarmyard::config_edit::apply(&file, &edit).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }
}

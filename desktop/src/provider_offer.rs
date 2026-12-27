//! Setup and the live card share provider choices and save them here.

use crate::swarm_view;
use jiff::Timestamp;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use swarmyard::config::{self, Config};
use swarmyard::config_edit::{self, ConfigEdit};
use swarmyard::detect::{self, State, Tool};
use swarmyard::provider::Reading;
use swarmyard::providers::Rank;
use swarmyard::store::{Store, default_db_path};

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Found {
    name: &'static str,
    state: State,
    label: &'static str,
    min_version: Option<&'static str>,
    /// None means this is an informational row, not a choice.
    checked: Option<bool>,
}

impl Found {
    pub fn offers(&self, name: &str) -> bool {
        self.name == name && self.checked.is_some()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Offer {
    pub id: String,
    pub provider: &'static str,
    models: Vec<&'static str>,
    state: State,
}

pub type Choices = BTreeMap<String, bool>;

/// No version in this key. An update must not ask again after a No.
fn key(name: &str) -> String {
    format!("provider:{name}")
}

// The tray polls every minute. Only collect and explicit setup may query usage.
pub fn found(cfg: &Config, readings: &BTreeMap<String, Reading>, store: &Store) -> Vec<Found> {
    describe(cfg, &detect::tools(readings), store)
}

pub fn setup(cfg: &Config, readings: &BTreeMap<String, Reading>, store: &Store) -> Vec<Found> {
    scan(cfg, readings, store).0
}

fn scan(
    cfg: &Config,
    readings: &BTreeMap<String, Reading>,
    store: &Store,
) -> (Vec<Found>, Vec<Reading>) {
    // When monitoring is off, keep the setup check in memory until Add or Finish.
    static CHECKS: std::sync::Mutex<BTreeMap<String, Reading>> =
        std::sync::Mutex::new(BTreeMap::new());
    let mut tools = detect::tools(readings);
    let mut fresh = Vec::new();
    for tool in &mut tools {
        let name = tool.provider;
        if tool.rank != Rank::Backup
            || cfg.providers.contains_key(name)
            || matches!(tool.state, State::NotSupported | State::UpdateNeeded)
        {
            continue;
        }
        let mut checks = CHECKS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(reading) = setup_reading(cfg, name, readings.get(name), &mut checks, || {
            // A Tauri command can already be on the async runtime.
            std::thread::scope(|scope| {
                scope
                    .spawn(|| {
                        let env = swarmyard::cli::CliEnv::new_default();
                        let reader = env.readers.get(name)?;
                        reader.configure(cfg);
                        Some(tauri::async_runtime::block_on(reader.read()))
                    })
                    .join()
                    .unwrap()
            })
        }) {
            tool.update_reading(&reading);
            fresh.push(reading);
        }
    }
    (describe(cfg, &tools, store), fresh)
}

fn setup_reading(
    cfg: &Config,
    name: &str,
    stored: Option<&Reading>,
    checks: &mut BTreeMap<String, Reading>,
    read: impl FnOnce() -> Option<Reading>,
) -> Option<Reading> {
    let now = Timestamp::now();
    let recent = |r: &Reading| {
        now.duration_since(r.taken_at)
            < jiff::SignedDuration::from_mins(cfg.stale_minutes(name) as i64)
    };
    // newer_err describes the latest attempt, but taken_at is the older success.
    if stored.is_some_and(|r| recent(r) || !r.newer_err.is_empty()) {
        checks.remove(name);
        return None;
    }
    if let Some(r) = checks.get(name).filter(|r| recent(r)) {
        return Some(r.clone());
    }
    let reading = read()?;
    checks.insert(name.into(), reading.clone());
    Some(reading)
}

fn describe(cfg: &Config, tools: &[Tool], store: &Store) -> Vec<Found> {
    tools
        .iter()
        .map(|tool| {
            let name = tool.provider;
            let checked = if !matches!(tool.state, State::Ready | State::NameOnly) {
                None
            } else if cfg.providers.contains_key(name) {
                Some(cfg.enabled(name))
            } else if config::more_providers().providers.contains_key(name) {
                Some(matches!(store.is_claimed(&key(name)), Ok(false)))
            } else {
                // A custom file may omit a main provider and all of its models.
                None
            };
            Found {
                name,
                state: tool.state,
                label: tool.state.label(),
                min_version: tool.min_version,
                checked,
            }
        })
        .collect()
}

/// Only a new provider needs an offer. A saved off switch is a choice too.
pub fn first(cfg: &Config, tools: &[Found], later: &BTreeSet<String>) -> Option<Offer> {
    let tool = tools.iter().find(|t| {
        t.checked == Some(true)
            && !cfg.providers.contains_key(t.name)
            && !later.contains(&key(t.name))
    })?;
    let models = config::more_providers()
        .models
        .values()
        .filter(|m| m.provider == tool.name)
        .map(|m| m.name.as_str())
        .collect();
    Some(Offer {
        id: key(tool.name),
        provider: tool.name,
        models,
        state: tool.state,
    })
}

pub fn decline(provider: &str) -> Result<(), String> {
    let store = Store::open(default_db_path()).map_err(|e| e.to_string())?;
    remember(&store, provider)
}

fn remember(store: &Store, provider: &str) -> Result<(), String> {
    store
        .claim_notification(&key(provider), Timestamp::now())
        .map(|_| ())
        .map_err(|e| format!("Could not save your answer. {e}"))
}

/// Never infer an answer from a missing name. A new tool may have appeared
/// while the user was on another page of setup.
pub fn apply(choices: &Choices) -> Result<(), String> {
    if choices.is_empty() {
        return Ok(());
    }
    let path = config::default_path();
    let cfg = Config::load_or_builtin(&path).map_err(|e| e.to_string())?;
    let store = Store::open(default_db_path()).map_err(|e| e.to_string())?;
    let readings = store
        .view(|tx| tx.latest_readings())
        .map_err(|e| e.to_string())?;
    let (tools, fresh) = scan(&cfg, &readings, &store);
    apply_in(
        &cfg,
        &tools,
        choices,
        &store,
        &fresh,
        |provider| {
            let binary = swarm_view::command_for_setup()?;
            ensure_support(&binary, provider, swarm_view::update_command_at)
        },
        |edit| config_edit::apply(&path, edit),
    )
}

fn apply_in(
    cfg: &Config,
    tools: &[Found],
    choices: &Choices,
    store: &Store,
    fresh: &[Reading],
    ensure: impl Fn(&str) -> Result<(), String>,
    save: impl Fn(&ConfigEdit) -> Result<(), String>,
) -> Result<(), String> {
    let mut edits = Vec::new();
    for (name, &on) in choices {
        if !tools.iter().any(|t| t.offers(name)) {
            return Err(format!(
                "{name} is no longer available. Check your providers again."
            ));
        }
        if on == cfg.enabled(name) {
            continue;
        }
        let provider = name.clone();
        if on && !cfg.providers.contains_key(name) {
            edits.push(ConfigEdit::AddProvider { provider });
        } else {
            edits.push(ConfigEdit::SetProviderEnabled {
                provider,
                enabled: on,
            });
        }
    }
    // A Homebrew upgrade can block setup. Check all additions before writing.
    for edit in &edits {
        if let ConfigEdit::AddProvider { provider } = edit {
            ensure(provider)?;
        }
    }
    for edit in &edits {
        if let ConfigEdit::AddProvider { provider } = edit
            && let Some(reading) = fresh.iter().find(|r| r.provider == *provider)
        {
            store.save_reading(reading).map_err(|e| e.to_string())?;
        }
        save(edit)?;
    }
    for (name, &on) in choices {
        if !on || !cfg.providers.contains_key(name) {
            remember(store, name)?;
        }
    }
    Ok(())
}

fn ensure_support(
    binary: &Path,
    provider: &str,
    update: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<(), String> {
    use swarmyard::cli::status::command_supports;
    if command_supports(binary, provider)? {
        return Ok(());
    }
    let target = binary.canonicalize().map_err(|e| e.to_string())?;
    swarmyard::update::replaceable(&target)
        .map_err(|e| format!("The swarmyard command needs an update. {e}"))?;
    update(binary)?;
    if command_supports(binary, provider)? {
        Ok(())
    } else {
        Err(format!(
            "The swarmyard command still cannot run {}. Update it and try again.",
            swarmyard::provider::product_name(provider)
        ))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use swarmyard::providers::PROVIDERS;

    struct Fixture {
        dir: PathBuf,
        cfg: Config,
        store: Store,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn program(path: &Path, script: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "provider-offer-{}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed),
                Timestamp::now().as_nanosecond()
            ));
            fs::create_dir(&dir).unwrap();
            program(&dir.join("grok"), "exit 1");
            Self {
                cfg: Config::from_yaml(config::DEFAULT_YAML, "test").unwrap(),
                store: Store::open(dir.join("answers.db")).unwrap(),
                dir,
            }
        }

        fn reading() -> Reading {
            serde_json::from_value(serde_json::json!({
                "provider":"grok", "status":"ok", "taken_at": Timestamp::now(),
                "windows":[{"quota":"weekly", "account":"", "used_pct":1, "resets_at":Timestamp::now(),
                    "length":jiff::SignedDuration::from_hours(168), "read_at":Timestamp::now(), "ok":true, "active":true}]
            })).unwrap()
        }

        fn tools(&self, reading: Option<Reading>) -> Vec<Tool> {
            detect::tools_in(
                PROVIDERS,
                std::slice::from_ref(&self.dir),
                &reading
                    .map(|r| (r.provider.clone(), r))
                    .into_iter()
                    .collect(),
                |_| Some("1.0.116".into()),
            )
        }

        fn found(&self) -> Vec<Found> {
            describe(&self.cfg, &self.tools(Some(Self::reading())), &self.store)
        }
    }

    #[test]
    fn setup_and_finish_share_one_check_and_respect_newer_failures() {
        let mut cfg = Config::from_yaml(config::DEFAULT_YAML, "test").unwrap();
        cfg.app.monitor_grok = false;
        let mut checks = BTreeMap::new();
        let reading = Fixture::reading();
        let first = setup_reading(&cfg, "grok", None, &mut checks, || Some(reading.clone()));
        assert_eq!(first, Some(reading.clone()));
        assert_eq!(
            setup_reading(&cfg, "grok", None, &mut checks, || panic!("duplicate read")),
            first
        );
        let mut failed = reading;
        failed.taken_at -= jiff::SignedDuration::from_hours(3);
        failed.newer_err = "not signed in".into();
        assert_eq!(
            setup_reading(&cfg, "grok", Some(&failed), &mut checks, || panic!(
                "retry after collect"
            )),
            None
        );
        assert!(checks.is_empty());
    }

    #[test]
    fn setup_and_popup_need_a_signed_in_reading_and_leave_settings_untouched() {
        let f = Fixture::new();
        let offer = |reading| {
            let found = describe(&f.cfg, &f.tools(reading), &f.store);
            (
                found[0].checked,
                first(&f.cfg, &found, &BTreeSet::new()).map(|o| o.state),
            )
        };
        assert_eq!(offer(None), (None, None));
        let mut reading = Fixture::reading();
        reading.newer_err = "not signed in".into();
        assert_eq!(offer(Some(reading)), (None, None));
        assert_eq!(
            offer(Some(Fixture::reading())),
            (Some(true), Some(State::Ready))
        );
        assert!(!f.cfg.providers.contains_key("grok"));
        assert!(!f.store.is_claimed(&key("grok")).unwrap());
    }

    #[test]
    fn only_ready_choices_can_be_added_or_answered() {
        let f = Fixture::new();
        let mut tools = f.tools(None);
        assert_eq!(tools[0].state, State::NotSignedIn);
        for state in [State::NotSupported, State::NotSignedIn, State::UpdateNeeded] {
            tools[0].state = state;
            let found = describe(&f.cfg, &tools, &f.store);
            assert_eq!(found[0].label, state.label());
            assert_eq!(found[0].checked, None);
            assert!(first(&f.cfg, &found, &BTreeSet::new()).is_none());
            assert!(
                apply_in(
                    &f.cfg,
                    &found,
                    &[("grok".into(), true)].into(),
                    &f.store,
                    &[],
                    |_| panic!("no command"),
                    |_| panic!("no write")
                )
                .is_err()
            );
        }
        assert!(!f.store.is_claimed(&key("grok")).unwrap());
        let only = f.found();
        assert_eq!(only.len(), 1);
        assert_eq!(only[0].checked, Some(true));
        program(&f.dir.join("codex"), "exit 1");
        let both = f.found();
        assert_eq!(
            both.iter().map(|t| (t.name, t.checked)).collect::<Vec<_>>(),
            [("codex", Some(true)), ("grok", Some(true))]
        );
    }

    #[test]
    fn unticked_is_remembered_but_unseen_is_not() {
        let f = Fixture::new();
        program(&f.dir.join("codex"), "exit 1");
        let path = f.dir.join("settings.yaml");
        for name in ["codex", "grok"] {
            apply_in(
                &f.cfg,
                &f.found(),
                &[(name.into(), false)].into(),
                &f.store,
                &[Fixture::reading()],
                |_| panic!("nothing to add"),
                |edit| config_edit::apply(&path, edit),
            )
            .unwrap();
            assert!(!Config::load(&path).unwrap().enabled("codex"));
            assert_eq!(
                first(&f.cfg, &f.found(), &BTreeSet::new()).is_some(),
                name == "codex"
            );
        }
        assert_eq!(f.found()[1].checked, Some(false));
        assert!(f.store.view(|tx| tx.latest_readings()).unwrap().is_empty());
    }

    #[test]
    fn model_and_provider_share_a_single_card() {
        use crate::model_offer::{Card, next};
        let f = Fixture::new();
        let pick = |later| next(&f.store, &f.cfg, &f.found(), &later, |_| true).unwrap();
        let Card::Provider(provider) = pick(BTreeSet::new()) else {
            panic!("expected provider first");
        };
        let card = pick(BTreeSet::from([provider.id]));
        assert!(matches!(card, Card::Model(_)));
        assert_eq!(serde_json::to_value(card).unwrap()["kind"], "model");
    }

    #[test]
    fn not_now_lasts_one_start_and_no_outlasts_an_update() {
        let f = Fixture::new();
        let empty = BTreeSet::new();
        let offer = first(&f.cfg, &f.found(), &empty).unwrap();
        assert_eq!(offer.state, State::Ready);
        assert!(!offer.models.is_empty());
        let later = BTreeSet::from([offer.id.clone()]);
        assert!(first(&f.cfg, &f.found(), &later).is_none());
        assert_eq!(first(&f.cfg, &f.found(), &empty).unwrap(), offer);
        remember(&f.store, offer.provider).unwrap();
        let reopened = Store::open(f.dir.join("answers.db")).unwrap();
        let next = describe(&f.cfg, &f.tools(Some(Fixture::reading())), &reopened);
        assert!(first(&f.cfg, &next, &empty).is_none());
    }

    const OLD: &str = r#"echo '{"providers":[]}'"#;
    const NEW: &str = r#"test "$*" = "status --json" || exit 1
echo '{"tools":[{"provider":"grok","state":"name_only"}]}'"#;

    #[test]
    fn finish_and_add_check_the_specific_runner_before_the_single_edit() {
        for with_main in [true, false] {
            let f = Fixture::new();
            if with_main {
                program(&f.dir.join("codex"), "exit 1");
            }
            let bin = f.dir.join("swarmyard");
            program(&bin, OLD);
            let found = f.found();
            let choices = found
                .iter()
                .map(|t| (t.name.into(), t.checked.unwrap()))
                .collect();
            let steps = RefCell::new(Vec::new());
            apply_in(
                &f.cfg,
                &found,
                &choices,
                &f.store,
                &[Fixture::reading()],
                |name| {
                    ensure_support(&bin, name, |exe| {
                        steps.borrow_mut().push("update");
                        program(exe, NEW);
                        Ok(())
                    })
                },
                |edit| {
                    assert_eq!(
                        edit,
                        &ConfigEdit::AddProvider {
                            provider: "grok".into()
                        }
                    );
                    steps.borrow_mut().push("add");
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(steps.into_inner(), ["update", "add"]);
            let saved = f.store.view(|tx| tx.latest_readings()).unwrap();
            assert!(saved["grok"].windows[0].ok);
            assert!(first(&f.cfg, &f.found(), &BTreeSet::new()).is_none());
            ensure_support(&bin, "grok", |_| panic!("already supported")).unwrap();
        }
    }

    #[test]
    fn a_failed_upgrade_or_a_homebrew_link_leaves_all_settings_and_answers_alone() {
        let f = Fixture::new();
        program(&f.dir.join("codex"), "exit 1");
        let bin = f.dir.join("swarmyard");
        let choices = [("codex".into(), false), ("grok".into(), true)].into();
        let attempt = || {
            apply_in(
                &f.cfg,
                &f.found(),
                &choices,
                &f.store,
                &[Fixture::reading()],
                |name| ensure_support(&bin, name, |_| Ok(())),
                |_| panic!("nothing may be saved"),
            )
            .unwrap_err()
        };
        program(
            &bin,
            r#"echo '{"tools":[{"provider":"codex","state":"ready"},{"provider":"grok","state":"not_supported"}]}'"#,
        );
        assert!(attempt().contains("still cannot run"));
        fs::remove_file(&bin).unwrap();
        let brew = f.dir.join("Cellar/swarmyard/0.3.2/bin/swarmyard");
        program(&brew, OLD);
        symlink(brew, &bin).unwrap();
        assert!(attempt().contains("brew upgrade swarmyard"));
        assert!(!f.store.is_claimed(&key("grok")).unwrap());
        assert!(!f.store.is_claimed(&key("codex")).unwrap());
    }
}

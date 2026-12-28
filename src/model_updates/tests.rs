use super::*;
use crate::config::ModelEntry;
use crate::config_edit::{ConfigEdit, apply, can_undo, undo};
use std::collections::BTreeSet;

/// The shipped config as it was before the newest entries in the list.
const BEFORE: &str = include_str!("default-before.yaml");

struct File {
    _dir: tempfile::TempDir,
    path: std::path::PathBuf,
}

impl File {
    fn new(text: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        std::fs::write(&path, text).unwrap();
        File { _dir: dir, path }
    }

    fn cfg(&self) -> Config {
        Config::load(&self.path).unwrap()
    }

    fn adopt(&self, id: &str) {
        let update = id.to_string();
        apply(&self.path, &ConfigEdit::AdoptModel { update }).unwrap();
    }
}

type Place = (String, String, bool);

/// The models and lists of a config, whatever its models are called in the file.
fn routes(cfg: &Config) -> (BTreeSet<String>, Vec<(String, Vec<Place>)>) {
    let cli = |id: &String| cfg.models[id].cli_model_id.clone();
    let mut lists = Vec::new();
    for (level, entries) in &cfg.levels {
        let places = |e: &ModelEntry| (cli(&e.model), e.effort.clone(), e.prioritize);
        lists.push((level.clone(), entries.iter().map(places).collect()));
    }
    for (kind, by) in &cfg.cells {
        for (difficulty, entries) in by {
            let places = by_preference(entries)
                .into_iter()
                .map(|e| (cli(&e.model), e.effort.clone(), e.prioritize));
            lists.push((format!("{kind} {difficulty}"), places.collect()));
        }
    }
    (cfg.models.keys().map(cli).collect(), lists)
}

/// Whoever says yes to everything has what a new user gets. When this fails, the
/// shipped lists were changed without an entry in `config/model-updates.json`. If
/// that was no new model, copy `config/default.yaml` over `default-before.yaml`.
#[test]
fn the_updates_lead_from_the_old_default_to_the_new_one() {
    let f = File::new(BEFORE);
    for offer in offers(&f.cfg()) {
        f.adopt(&offer.id);
    }
    assert_eq!(routes(&f.cfg()), routes(shipped()));
    assert!(offers(&f.cfg()).is_empty());
}

#[test]
fn the_shipped_config_has_nothing_left_to_update() {
    assert!(offers(shipped()).is_empty());
    let mut seen = BTreeSet::new();
    for update in all() {
        assert!(seen.insert(&update.id), "{} is there twice", update.id);
        assert!(!update.replaces.is_empty(), "{}", update.id);
        let new = update.new_model();
        assert_eq!(new.model_use, ModelUse::Tasks, "{}", update.id);
        for text in [&update.company, &update.why] {
            assert!(!text.trim().is_empty(), "{}", update.id);
        }
        // A chain would ask the same user twice: make it one entry.
        for r in &update.replaces {
            let target = all().iter().find(|u| {
                let m = u.new_model();
                m.provider == new.provider && m.cli_model_id == r.cli_model_id && r.effort.is_none()
            });
            assert!(target.is_none(), "{} replaces another update", update.id);
            if let Some(level) = &r.level {
                assert!(TIERS.contains(&level.as_str()), "{}", update.id);
            }
            if let Some(effort) = &r.with_effort {
                assert!(new.efforts.contains(effort), "{}", update.id);
            }
        }
    }
}

/// A file as somebody made it: own names, own weights, a star, an advisor list,
/// and the new model there already in one of the lists.
const OWN: &str = "providers:
  claude: {reserve: 10}
  antigravity: {}
models:
  opus: {name: Opus, provider: claude, cli_model_id: opus, efforts: [low, medium, high], quotas: [weekly]}
  quick: {name: My quick one, provider: antigravity, cli_model_id: gemini-4-hydrogen, efforts: [low, medium, high, xhigh], quotas: [gemini]}
  he: {name: He, provider: antigravity, cli_model_id: gemini-helium, efforts: [high], quotas: [gemini]}
levels:
  light: [{model: quick, effort: low}] # cheap
  standard:
    - {model: he, effort: high}
    - {model: quick, effort: high, prioritize: true}
  frontier: [{model: opus, effort: auto}]
kinds: {docs: light, review: frontier}
cells:
  docs:
    default: # even
      - {model: quick, weight: 40, effort: medium}
      - {model: opus, weight: 40, effort: high}
advisor:
  normal: [{model: quick, effort: xhigh}, {model: opus, effort: high}]
";

#[test]
fn it_changes_only_the_places_of_the_old_model_and_one_undo_takes_it_back() {
    let f = File::new(OWN);
    let offer = offers(&f.cfg()).remove(0);
    assert_eq!(
        (offer.id.as_str(), offer.name.as_str()),
        ("gemini-helium", "Gemini Helium")
    );
    let told: Vec<_> = (offer.changes.iter())
        .map(|c| {
            (
                c.list,
                c.name.as_str(),
                c.old.as_str(),
                c.new_effort.as_str(),
            )
        })
        .collect();
    assert_eq!(
        told,
        [
            ("level", "light", "My quick one", "low"),
            ("level", "standard", "My quick one", "high"),
            ("task", "docs", "My quick one", "medium"),
            ("advisor", "", "My quick one", "xhigh"),
        ]
    );

    f.adopt(&offer.id);
    let cfg = f.cfg();
    assert!(
        !cfg.models.contains_key("quick"),
        "nothing uses it any more"
    );
    assert_eq!(cfg.models["he"].name, "He", "the user's own name stays");
    assert_eq!(cfg.models["he"].efforts, ["low", "medium", "high", "xhigh"]);
    let entry = |effort: &str, prioritize| ModelEntry {
        model: "he".into(),
        effort: effort.into(),
        prioritize,
    };
    assert_eq!(cfg.levels["light"], [entry("low", false)]);
    assert_eq!(
        cfg.levels["standard"],
        [entry("high", true)],
        "once, with the star"
    );
    let pins: Vec<_> = (cfg.cells["docs"]["default"].iter())
        .map(|e| (e.model.as_str(), e.weight, e.effort.as_str()))
        .collect();
    assert_eq!(pins, [("he", 40, "medium"), ("opus", 40, "high")]);
    assert_eq!(cfg.advisor.normal[0], entry("xhigh", false));
    let text = std::fs::read_to_string(&f.path).unwrap();
    assert!(
        text.contains("# cheap") && text.contains("# even"),
        "{text}"
    );
    assert!(offers(&cfg).is_empty());

    assert!(can_undo(&f.path));
    undo(&f.path).unwrap();
    assert_eq!(std::fs::read_to_string(&f.path).unwrap(), OWN);
}

#[test]
fn an_old_file_with_one_model_per_effort_is_updated_too() {
    let f = File::new(crate::config::tests::PREVIOUS_DEFAULT_YAML);
    f.adopt("gemini-helium");
    let (models, lists) = routes(&f.cfg());
    assert!(models.contains("gemini-helium") && !models.contains("gemini-4-hydrogen"));
    let helium: Vec<_> = (lists.iter())
        .flat_map(|(name, places)| places.iter().map(move |p| (name.as_str(), p)))
        .filter(|(_, p)| p.0 == "gemini-helium")
        .map(|(name, p)| (name, p.1.as_str()))
        .collect();
    assert_eq!(helium, [("frontier", "xhigh"), ("standard", "high")]);
}

#[test]
fn nothing_is_offered_for_a_provider_that_is_off_or_not_installed() {
    let cfg = File::new(BEFORE).cfg();
    assert_eq!(offers(&cfg).len(), all().len());
    assert!(offers(&cfg.clone().with_missing(["antigravity".to_string()].into())).is_empty());
    let mut off = cfg;
    off.providers.get_mut("antigravity").unwrap().enabled = Some(false);
    assert!(offers(&off).is_empty());
}

#[test]
fn news_is_told_only_about_models_the_user_has() {
    let mut ids: BTreeSet<_> = all().iter().map(|u| &u.id).collect();
    for n in all_news() {
        assert!(ids.insert(&n.id), "{} is there twice", n.id);
        assert!(!n.why.trim().is_empty() && !n.company.trim().is_empty());
        let providers: BTreeSet<_> = (n.models.iter())
            .map(|m| &shipped().models[m].provider)
            .collect();
        assert_eq!(providers.len(), 1, "{}", n.id);
    }

    let told = news(&File::new(BEFORE).cfg());
    assert_eq!(told.len(), 1);
    assert!(told[0].is_news());
    assert_eq!(told[0].name, "Opus 5.6 and Sonnet 5.6");
    let own = File::new(OWN).cfg();
    assert_eq!(news(&own)[0].name, "Opus 5.6");

    // A fixed model does not move.
    let fixed = OWN.replace("cli_model_id: opus,", "cli_model_id: claude-opus-5-5,");
    assert!(news(&File::new(&fixed).cfg()).is_empty());
    assert!(news(&own.with_missing(["claude".to_string()].into())).is_empty());
}

/// `SWARMYARD_TRY=<copy of a config> cargo test try_the_updates -- --ignored --nocapture`
#[test]
#[ignore = "shows what the updates do to a copy of somebody's file"]
fn try_the_updates_on_a_copy() {
    let f = File::new(&std::fs::read_to_string(std::env::var("SWARMYARD_TRY").unwrap()).unwrap());
    for offer in offers(&f.cfg()) {
        println!("{}", serde_json::to_string_pretty(&offer).unwrap());
        let before = f.cfg();
        f.adopt(&offer.id);
        for d in crate::settings::differences(&before, &f.cfg()) {
            println!("{}: {} -> {}", d.what, d.old, d.new);
        }
    }
}

#[test]
fn an_update_for_one_level_leaves_the_same_model_elsewhere_alone() {
    let medium = "{model: neon, effort: medium}";
    let text = BEFORE.replace("  standard:\n", &format!("  standard:\n    - {medium}\n"));
    assert_ne!(text, BEFORE);
    let f = File::new(&text);
    let offer = (offers(&f.cfg()).into_iter())
        .find(|o| o.id == "gemini-helium-light")
        .unwrap();
    let places: Vec<_> = (offer.changes.iter())
        .map(|c| (c.list, c.name.as_str()))
        .collect();
    assert_eq!(places, [("level", "light")]);
    f.adopt(&offer.id);
    let cfg = f.cfg();
    let has = |level: &str, cli: &str| {
        (cfg.levels[level].iter())
            .any(|e| e.effort == "medium" && cfg.models[&e.model].cli_model_id == cli)
    };
    assert!(has("light", "gemini-helium") && !has("light", "gemini-4-neon"));
    assert!(has("standard", "gemini-4-neon"));
}

#[test]
fn a_new_model_of_an_added_provider_is_offered_only_to_who_added_it() {
    let update = ModelUpdate {
        id: "test".into(),
        company: "xAI".into(),
        model: "grok-4-7".into(),
        why: "It is newer.".into(),
        replaces: vec![Replaces {
            cli_model_id: "grok-old".into(),
            effort: None,
            level: None,
            with_effort: None,
        }],
    };
    let updates = [update];
    assert!(offers_of(&updates, shipped()).is_empty());

    let mut cfg = crate::providers::test_support::added(DEFAULT_YAML, "grok");
    assert!(offers_of(&updates, &cfg).is_empty(), "it is there already");
    cfg.models.get_mut("grok-4-7").unwrap().cli_model_id = "grok-old".into();
    let offer = offers_of(&updates, &cfg).remove(0);
    assert_eq!((offer.name.as_str(), offer.known), ("Grok 4.7", false));
    let places: Vec<_> = offer.changes.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(
        places,
        [
            "light",
            "standard",
            "frontier",
            "animation",
            "critique",
            "ui"
        ]
    );
    cfg.providers.get_mut("grok").unwrap().enabled = Some(false);
    assert!(offers_of(&updates, &cfg).is_empty());
}

//! Which models may do a step at all, by the settings and by what each provider can
//! do. Usage and pace come after this.

use crate::config::{
    Cell, CellSource, Config, ConfigError, Entry, IMAGE_KIND, TIERS, local_level_error,
};
use crate::provider::product_name;
use crate::providers;

pub(crate) fn can_edit(provider: &str) -> bool {
    providers::get(provider).is_some_and(|p| p.supported && p.can_edit)
}

/// Loading a config already dropped the providers without a runner.
pub(crate) fn provider_can_run(cfg: &Config, provider: &str, edits: bool) -> bool {
    cfg.enabled(provider) && (!edits || can_edit(provider))
}

fn runnable(cfg: &Config, mut entries: Vec<Entry>, edits: bool) -> Vec<Entry> {
    entries.retain(|e| provider_can_run(cfg, &cfg.models[&e.model].provider, edits));
    entries
}

/// A local model takes only light work, also when it is the last one left.
fn keep_local_light(cfg: &Config, kind: &str, difficulty: &str, entries: &mut Vec<Entry>) {
    if !cfg.light_work(kind, difficulty) {
        entries.retain(|e| !cfg.local_model(&e.model));
    }
}

/// The listed models whose provider is in use. When there is none, the closest level
/// that has some stands in: the same or a higher one first, then the strongest below.
/// A listed model that is only out of quota is still in use, so nobody stands in for it.
pub(crate) fn eligible_cell(
    cfg: &Config,
    kind: &str,
    difficulty: &str,
    edits: bool,
) -> Result<Cell, ConfigError> {
    let listed = cfg.listed_cell(kind, difficulty)?;
    // New settings may have no models yet. That is no fault of a provider.
    if cfg.models.is_empty() {
        return Ok(listed);
    }
    let entries = runnable(cfg, listed.entries.clone(), edits);
    if !entries.is_empty() {
        return Ok(Cell { entries, ..listed });
    }
    if kind == IMAGE_KIND {
        return Err(no_image_model(cfg, &listed.entries, edits));
    }
    let at = cfg.minimum_level(kind, difficulty);
    for tier in TIERS[..=at].iter().rev() {
        let mut entries = runnable(cfg, cfg.tier_entries(kind, tier, difficulty), edits);
        keep_local_light(cfg, kind, difficulty, &mut entries);
        if !entries.is_empty() {
            return Ok(Cell {
                key: listed.key,
                entries,
                source: CellSource::Levels,
                stand_in: true,
            });
        }
    }
    Err(nothing_runs(cfg, kind, difficulty, edits))
}

/// The models of the lightest level that has one in use.
pub(crate) fn cheapest_cell(
    cfg: &Config,
    kind: &str,
    difficulty: &str,
    edits: bool,
) -> Result<Cell, ConfigError> {
    let listed = cfg.listed_cell(kind, difficulty)?;
    for tier in TIERS {
        let mut entries = runnable(cfg, cfg.level_entries(kind, &[tier], difficulty), edits);
        keep_local_light(cfg, kind, difficulty, &mut entries);
        if kind == IMAGE_KIND {
            // The image list says which models can do the work. Keep the level's effort.
            entries.retain(|e| listed.entries.iter().any(|image| image.model == e.model));
        }
        if !entries.is_empty() {
            return Ok(Cell {
                key: format!("cheapest/{kind}/{difficulty}"),
                entries,
                source: CellSource::Levels,
                stand_in: *tier != TIERS[0],
            });
        }
    }
    if kind == IMAGE_KIND {
        // An image model need not be in a level.
        return eligible_cell(cfg, kind, difficulty, edits);
    }
    Err(nothing_runs(cfg, kind, difficulty, edits))
}

/// The models of one provider that the user asked for.
pub(crate) fn provider_cell(
    cfg: &Config,
    kind: &str,
    difficulty: &str,
    provider: &str,
    edits: bool,
) -> Result<Cell, ConfigError> {
    let mut cell = cfg.listed_cell(kind, difficulty)?;
    if let Some(why) = cfg.provider_problem(provider) {
        return Err(ConfigError::Message(why));
    }
    if providers::is_local(provider) && !cfg.light_work(kind, difficulty) {
        return Err(local_level_error(kind, difficulty));
    }
    let name = product_name(provider);
    if edits && !can_edit(provider) {
        return Err(ConfigError::Message(format!("{name} cannot edit files")));
    }
    cell.key = format!("provider/{provider}/{kind}/{difficulty}");
    cell.source = CellSource::Named;
    let matches = |e: &Entry| cfg.models[&e.model].provider == provider;
    cell.entries.retain(matches);
    if !cell.entries.is_empty() {
        return Ok(cell);
    }
    if kind == IMAGE_KIND {
        return Err(ConfigError::Message(format!(
            "{name} has no model configured to make images"
        )));
    }
    // A pin may have left this provider out.
    for level in &TIERS[cfg.minimum_level(kind, difficulty)..] {
        cell.entries = cfg.level_entries(kind, &[level], difficulty);
        cell.entries.retain(matches);
        if !cell.entries.is_empty() {
            return Ok(cell);
        }
    }
    Err(ConfigError::Message(format!(
        "{name} has no model for {kind} at {difficulty} difficulty"
    )))
}

/// Each provider once, by the name people know, in the order of the list.
fn products<'a>(providers: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
    let mut names = Vec::new();
    for name in providers.map(product_name) {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    names
}

fn no_image_model(cfg: &Config, listed: &[Entry], edits: bool) -> ConfigError {
    let makers = || (listed.iter()).map(|e| cfg.models[&e.model].provider.as_str());
    let in_use = products(makers().filter(|p| cfg.enabled(p)));
    ConfigError::Message(if listed.is_empty() {
        "no model here is configured to make images".into()
    } else if edits && !in_use.is_empty() {
        format!(
            "{} can make images here but cannot edit files",
            in_use.join(" and ")
        )
    } else {
        format!(
            "no enabled model here can make images: enable {} (or install one)",
            products(makers()).join(" or ")
        )
    })
}

fn nothing_runs(cfg: &Config, kind: &str, difficulty: &str, edits: bool) -> ConfigError {
    let configured = || cfg.providers.keys().map(String::as_str);
    let mut enabled = configured().filter(|p| cfg.enabled(p)).peekable();
    if enabled.peek().is_some()
        && enabled.all(providers::is_local)
        && !cfg.light_work(kind, difficulty)
    {
        return local_level_error(kind, difficulty);
    }
    let in_use = products(configured().filter(|p| cfg.enabled(p)));
    let able = products(configured().filter(|p| provider_can_run(cfg, p, edits)));
    let why = if in_use.is_empty() {
        "every configured provider is missing or switched off".into()
    } else if able.is_empty() {
        format!("this step edits files, and {} cannot", in_use.join(" and "))
    } else {
        format!("no level has a model of {}", able.join(" or "))
    };
    ConfigError::Message(format!("no model for {kind:?} can run: {why}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{DEFAULT_YAML, DIFFICULTIES};
    use crate::providers::{PROVIDER_ORDER, test_support::added};

    /// Saved before the design lists named every provider.
    const SAVED: &str = include_str!("../tests/fixtures/configs/v0.4.3.yaml");

    /// `cfg` with only these providers, the others not installed or switched off.
    fn only(cfg: &Config, keep: &[&str], installed: bool) -> Config {
        let mut cfg = cfg.clone();
        let others: Vec<String> = (cfg.providers.keys())
            .filter(|p| !keep.contains(&p.as_str()))
            .cloned()
            .collect();
        if !installed {
            return cfg.with_missing(others.into_iter().collect());
        }
        for name in others {
            cfg.providers.get_mut(&name).unwrap().enabled = Some(false);
        }
        cfg
    }

    /// Local models have a test of their own: they take light work only.
    fn remote_providers() -> impl Iterator<Item = &'static str> {
        (PROVIDER_ORDER.iter().copied()).filter(|p| !providers::is_local(p))
    }

    fn models(cell: &Cell) -> Vec<&str> {
        cell.entries.iter().map(|e| e.model.as_str()).collect()
    }

    #[test]
    fn one_provider_does_every_kind_of_task_but_images() {
        for (yaml, saved) in [(DEFAULT_YAML, false), (SAVED, true)] {
            let all = added(yaml, "grok");
            for provider in remote_providers() {
                let missing = only(&all, &[provider], false);
                let off = only(&all, &[provider], true);
                for kind in all.kind_names().iter().filter(|k| *k != IMAGE_KIND) {
                    for difficulty in DIFFICULTIES {
                        let at = format!("{provider}: {kind}/{difficulty}");
                        for cell in [Config::cell, Config::light_cell] {
                            let found = cell(&missing, kind, difficulty).unwrap();
                            assert!(!found.entries.is_empty(), "{at}");
                            let theirs = |e: &Entry| all.models[&e.model].provider == provider;
                            assert!(found.entries.iter().all(theirs), "{at}");
                            assert_eq!(cell(&off, kind, difficulty).unwrap(), found, "{at}");
                        }
                    }
                }
                let design = missing.cell("ui", "medium").unwrap();
                let listed = !saved || ["claude", "codex"].contains(&provider);
                assert_eq!(design.stand_in, !listed, "{provider}, saved: {saved}");
            }
        }
    }

    #[test]
    fn only_a_listed_model_makes_images() {
        let all = added(DEFAULT_YAML, "grok");
        for installed in [false, true] {
            for (provider, model, cheapest_stands_in) in
                [("codex", "sol", true), ("antigravity", "helium", false)]
            {
                let cfg = only(&all, &[provider], installed);
                assert_eq!(models(&cfg.cell(IMAGE_KIND, "medium").unwrap()), [model]);
                let cheapest = cfg.light_cell(IMAGE_KIND, "medium").unwrap();
                assert_eq!(models(&cheapest), [model]);
                assert_eq!(cheapest.stand_in, cheapest_stands_in);
            }
            for provider in ["claude", "grok"] {
                let cfg = only(&all, &[provider], installed);
                for cell in [Config::cell, Config::light_cell] {
                    let err = cell(&cfg, IMAGE_KIND, "low").unwrap_err().to_string();
                    assert!(err.contains("enable Codex or Antigravity"), "{err}");
                }
            }
        }
        // The message follows the settings, and a model outside the levels still counts.
        let mut own = all;
        let by = own.cells.get_mut(IMAGE_KIND).unwrap();
        by.get_mut("default").unwrap().retain(|e| e.model == "sol");
        for level in own.levels.values_mut() {
            level.retain(|e| e.model != "sol");
        }
        assert_eq!(models(&own.light_cell(IMAGE_KIND, "low").unwrap()), ["sol"]);
        let err = only(&own, &["claude"], true).cell(IMAGE_KIND, "low");
        let err = err.unwrap_err().to_string();
        assert!(
            err.contains("enable Codex (") && !err.contains("Antigravity"),
            "{err}"
        );
    }

    #[test]
    fn nobody_stands_in_while_a_listed_model_is_in_use() {
        let all = Config::from_yaml(SAVED, "saved").unwrap();
        let listed = all.cell("ui", "medium").unwrap();
        assert_eq!(models(&listed), ["astra", "opus"]);
        for (keep, left) in [("codex", "astra"), ("claude", "opus")] {
            for installed in [false, true] {
                let cfg = only(&all, &[keep, "antigravity"], installed);
                let cell = cfg.cell("ui", "medium").unwrap();
                assert_eq!(models(&cell), [left]);
                assert_eq!(cell.source, CellSource::Pinned);
                assert!(!cell.stand_in);
            }
        }
        // Several subscriptions: the lightest level stays the only one asked.
        let cheapest = all.light_cell("docs", "medium").unwrap();
        assert!(!cheapest.stand_in);
        assert!(cheapest.entries.iter().all(|e| e.level == TIERS[0]));
    }

    #[test]
    fn listed_models_at_their_limit_are_waited_for() {
        use crate::pace::{Input, PaceError, Step, plan};
        use crate::provider::{Reading, ReadingStatus, Window};
        use jiff::{SignedDuration, Timestamp};
        let config = Config::from_yaml(SAVED, "saved").unwrap();
        let now: Timestamp = "2026-12-10T12:00:00Z".parse().unwrap();
        let reading = |provider: &str, quota: &str, used_pct| {
            let window = Window {
                quota: quota.into(),
                account: String::new(),
                used_pct,
                resets_at: now + SignedDuration::from_hours(84),
                length: SignedDuration::from_hours(168),
                read_at: now,
                ok: true,
                active: true,
            };
            let reading = Reading {
                provider: provider.into(),
                taken_at: now,
                status: ReadingStatus::Ok,
                err: String::new(),
                windows: vec![window],
                credits: Vec::new(),
                available_credits: 0,
                plan: String::new(),
                newer_err: String::new(),
            };
            (provider.to_string(), reading)
        };
        let input = Input {
            config: &config,
            now,
            readings: [
                reading("claude", "weekly", 100.0),
                reading("codex", "weekly", 100.0),
                reading("antigravity", "gemini", 1.0),
            ]
            .into(),
            pending: Vec::new(),
            cursors: Default::default(),
            prefer: Vec::new(),
            exclude: Default::default(),
        };
        let step = |kind: &str| Step {
            kind: kind.into(),
            difficulty: "medium".into(),
            ..Default::default()
        };
        let err = plan(&input, &[step("ui")]).unwrap_err();
        assert!(matches!(err, PaceError::AtLimit { .. }), "{err}");
        // Antigravity itself is free: a task without a list of its own goes there.
        let docs = plan(&input, &[step("docs")]).unwrap();
        assert_eq!(docs.assignments[0].provider, "antigravity");
    }

    #[test]
    fn a_file_without_a_light_model_climbs_to_the_next_level() {
        let mut cfg = added(DEFAULT_YAML, "grok");
        let light = cfg.levels.get_mut(TIERS[0]).unwrap();
        light.retain(|e| e.model != "grok-4-7");
        let cell = only(&cfg, &["grok"], true).light_cell("triage", "low");
        let cell = cell.unwrap();
        assert!(cell.stand_in);
        assert_eq!(models(&cell), ["grok-4-7"]);
        assert_eq!(cell.entries[0].level, TIERS[1]);
    }

    #[test]
    fn a_strong_task_goes_down_when_the_upper_levels_are_empty() {
        let mut cfg = Config::from_yaml(DEFAULT_YAML, "default").unwrap();
        for tier in &TIERS[1..] {
            cfg.levels.get_mut(*tier).unwrap().clear();
        }
        let cell = cfg.cell("review", "medium").unwrap();
        assert!(cell.stand_in);
        assert!(cell.entries.iter().all(|e| e.level == TIERS[0]));
        cfg.levels.get_mut(TIERS[0]).unwrap().clear();
        let err = cfg.cell("review", "medium").unwrap_err().to_string();
        assert!(err.contains("no level has a model of"), "{err}");
    }

    #[test]
    fn without_any_provider_the_reason_is_said() {
        let all = added(DEFAULT_YAML, "grok");
        for installed in [false, true] {
            let cfg = only(&all, &[], installed);
            for cell in [Config::cell, Config::light_cell] {
                let err = cell(&cfg, "docs", "medium").unwrap_err().to_string();
                assert!(err.contains("missing or switched off"), "{err}");
            }
        }
    }

    #[test]
    fn a_local_model_alone_takes_light_reading_and_nothing_else() {
        use crate::providers::test_support::LOCAL;
        let cfg = Config::from_yaml(LOCAL, "local").unwrap();
        for cell in [Config::cell, Config::light_cell] {
            assert_eq!(models(&cell(&cfg, "triage", "low").unwrap()), ["toy"]);
            for (kind, difficulty) in [
                ("research", "low"),
                ("review", "medium"),
                ("triage", "ultrahard"),
            ] {
                let err = cell(&cfg, kind, difficulty).unwrap_err().to_string();
                assert!(err.contains("only takes light, read-only"), "{err}");
            }
        }
        for found in [
            cfg.cell_for_edits("mechanical", "low", true),
            cfg.light_cell_for_edits("mechanical", "low", true),
            provider_cell(&cfg, "mechanical", "low", "opencode", true),
        ] {
            let err = found.unwrap_err().to_string();
            assert!(err.contains("OpenCode") && err.contains("edit"), "{err}");
        }
    }

    /// Follows the provider facts, so it holds for whichever provider cannot edit.
    #[test]
    fn steps_that_edit_need_a_provider_that_can() {
        assert!(!can_edit("opencode") && !can_edit("unknown"));
        let all = added(DEFAULT_YAML, "grok");
        for provider in remote_providers() {
            let able = providers::get(provider).unwrap().can_edit;
            assert_eq!(can_edit(provider), able);
            let cfg = only(&all, &[provider], true);
            assert!(provider_can_run(&cfg, provider, false));
            assert_eq!(provider_can_run(&cfg, provider, true), able);
            for found in [
                cfg.cell_for_edits("docs", "medium", true),
                cfg.light_cell_for_edits("docs", "medium", true),
                provider_cell(&cfg, "docs", "medium", provider, true),
            ] {
                assert_eq!(found.is_ok(), able, "{provider}");
                if let Err(e) = found {
                    let err = e.to_string();
                    assert!(err.contains(product_name(provider)), "{err}");
                    assert!(err.contains("edit"), "{err}");
                }
            }
        }
        let mixed = all.cell_for_edits("docs", "medium", true).unwrap();
        let able = |e: &Entry| can_edit(&all.models[&e.model].provider);
        assert!(!mixed.entries.is_empty() && mixed.entries.iter().all(able));
    }
}

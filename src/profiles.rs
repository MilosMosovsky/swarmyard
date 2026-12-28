//! Built-in setup choices and the suggestion based on installed subscriptions.

use crate::config::{
    Config, DEFAULT_DIFFICULTY, Entry, IMAGE_KIND, ModelEntry, ModelUse, default_pin_weight,
};
use crate::provider::{Reading, plan_size};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::LazyLock;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    pub at_once: usize,
    pub agents: usize,
    pub hours: f64,
    pub weekly_share: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Profile {
    pub id: String,
    pub name: String,
    pub about: String,
    pub limits: Limits,
    pub kinds: BTreeMap<String, String>,
}

pub fn all() -> &'static [Profile] {
    static PROFILES: LazyLock<Vec<Profile>> = LazyLock::new(|| {
        serde_json::from_str(include_str!("../config/profiles.json"))
            .expect("valid built-in profiles")
    });
    &PROFILES
}

/// A job that every profile gives to certain models, as `cfg` is to get it.
#[derive(Debug, Clone, PartialEq)]
pub struct OwnModels {
    pub kind: String,
    /// For a job `cfg` does not know yet.
    pub description: String,
    pub models: Vec<ModelEntry>,
}

/// The shipped jobs with models of their own that `cfg` has no models for yet.
/// What the user chose stays. Without the first choice a job follows its level,
/// save for images, which need one of their models.
pub fn missing_own_models(cfg: &Config) -> Vec<OwnModels> {
    let shipped = crate::model_updates::shipped();
    let theirs = |entry: &Entry| {
        let model = &shipped.models[&entry.model];
        let same = cfg.models.iter().find(|(_, m)| {
            m.provider == model.provider
                && m.cli_model_id == model.cli_model_id
                && m.model_use == ModelUse::Tasks
        })?;
        Some(ModelEntry {
            model: same.0.clone(),
            effort: entry.effort.clone(),
            prioritize: entry.prioritize,
        })
    };
    (shipped.cells.iter())
        .filter(|(kind, _)| cfg.cells.get(*kind).is_none_or(BTreeMap::is_empty))
        .filter_map(|(kind, by)| {
            let models: Vec<_> = by[DEFAULT_DIFFICULTY].iter().map(theirs).collect();
            if kind != IMAGE_KIND {
                models.first()?.as_ref()?;
            }
            let models: Vec<_> = models.into_iter().flatten().collect();
            (!models.is_empty()).then(|| OwnModels {
                kind: kind.clone(),
                description: shipped.descriptions.get(kind).cloned().unwrap_or_default(),
                models,
            })
        })
        .collect()
}

/// `cfg` with the models a profile adds, to show what it will do.
pub fn with_own_models(cfg: &Config) -> Config {
    let mut cfg = cfg.clone();
    for own in missing_own_models(&cfg) {
        let entries = (own.models.into_iter().enumerate())
            .map(|(i, m)| Entry {
                model: m.model,
                weight: default_pin_weight(i),
                effort: m.effort,
                prioritize: m.prioritize,
                level: String::new(),
            })
            .collect();
        let by = BTreeMap::from([(DEFAULT_DIFFICULTY.to_string(), entries)]);
        cfg.cells.insert(own.kind, by);
    }
    cfg
}

/// Only installed and enabled providers count toward the suggestion.
pub fn suggest(cfg: &Config, readings: &BTreeMap<String, Reading>) -> &'static str {
    let large = cfg
        .providers
        .keys()
        .filter(|provider| cfg.enabled(provider))
        .filter(|provider| {
            let plan = readings.get(*provider).map_or("", |r| r.plan.as_str());
            plan_size(provider, plan) >= 2
        })
        .count();
    match large {
        0 => "occasional",
        1 => "power",
        _ => "ultra",
    }
}

pub fn of_config(cfg: &Config) -> Profile {
    Profile {
        id: "current".into(),
        name: "Current settings".into(),
        about: String::new(),
        limits: Limits {
            at_once: cfg.swarm.limits.at_once,
            agents: cfg.swarm.limits.agents,
            hours: cfg.swarm.limits.hours,
            weekly_share: cfg.swarm.weekly_share,
        },
        kinds: cfg.kinds.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DEFAULT_YAML;
    use crate::provider::ReadingStatus;

    #[test]
    fn built_in_profiles_cover_all_built_in_kinds() {
        let cfg = Config::from_yaml(DEFAULT_YAML, "default").unwrap();
        let expected = [
            ("occasional", 2, 6, 1.0, 5.0, vec!["architecture"]),
            ("power", 4, 14, 2.0, 10.0, vec!["architecture", "review"]),
            (
                "ultra",
                6,
                24,
                3.0,
                15.0,
                vec!["architecture", "review", "scientific", "verification"],
            ),
        ];
        assert_eq!(all().len(), expected.len());
        for (profile, (id, at_once, agents, hours, weekly_share, strong)) in
            all().iter().zip(expected)
        {
            assert_eq!(profile.id, id);
            assert_eq!(
                profile.limits,
                Limits {
                    at_once,
                    agents,
                    hours,
                    weekly_share
                }
            );
            assert_eq!(
                profile.kinds.keys().collect::<Vec<_>>(),
                cfg.kinds.keys().collect::<Vec<_>>()
            );
            for (kind, level) in &profile.kinds {
                let light = ["mechanical", "triage", "exploration"].contains(&kind.as_str())
                    || (id == "occasional" && ["docs", "browser"].contains(&kind.as_str()));
                let expected_level = if strong.contains(&kind.as_str()) {
                    "frontier"
                } else if light {
                    "light"
                } else {
                    "standard"
                };
                assert_eq!(level, expected_level, "{id}: {kind}");
            }
        }
        let current = of_config(&cfg);
        assert_eq!(
            current.limits,
            Limits {
                at_once: 4,
                agents: 20,
                hours: 2.0,
                weekly_share: 10.0
            }
        );
        assert_eq!(current.kinds, cfg.kinds);
    }

    #[test]
    fn a_shown_profile_has_every_model_of_a_list() {
        let shipped = Config::from_yaml(DEFAULT_YAML, "default").unwrap();
        let mut old = shipped.clone();
        old.cells.clear();
        assert_eq!(with_own_models(&old).cells, shipped.cells);
    }

    fn reading(provider: &str, plan: &str) -> Reading {
        Reading {
            provider: provider.into(),
            taken_at: jiff::Timestamp::default(),
            status: ReadingStatus::Ok,
            err: String::new(),
            windows: Vec::new(),
            credits: Vec::new(),
            available_credits: 0,
            plan: plan.into(),
            newer_err: String::new(),
        }
    }

    #[test]
    fn suggestion_counts_only_large_installed_enabled_plans() {
        let mut cfg = Config::from_yaml(DEFAULT_YAML, "default").unwrap();
        let mut readings = BTreeMap::new();
        assert_eq!(suggest(&cfg, &readings), "occasional");
        readings.insert("claude".into(), reading("claude", "Max 20x"));
        assert_eq!(suggest(&cfg, &readings), "power");
        readings.insert("codex".into(), reading("codex", "Pro"));
        assert_eq!(suggest(&cfg, &readings), "ultra");
        cfg.providers.get_mut("codex").unwrap().enabled = Some(false);
        assert_eq!(suggest(&cfg, &readings), "power");
        cfg = cfg.with_missing(["claude".to_string()].into());
        assert_eq!(suggest(&cfg, &readings), "occasional");
    }
}

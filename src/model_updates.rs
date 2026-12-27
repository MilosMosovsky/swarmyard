//! New models that replace older ones, shipped with each release.
//!
//! `config/model-updates.json` says which model came out and what it replaces.
//! Nobody's file changes by itself: the app shows what would change in this very
//! file and asks. `ConfigEdit::AdoptModel` then makes all of it one change, so
//! one undo takes it back.

use crate::config::{
    Config, DEFAULT_YAML, ModelConfig, ModelUse, TIERS, by_preference, more_providers,
};
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelUpdate {
    /// Never reused: a user who said no is not asked about it again.
    pub id: String,
    /// Who released the model, such as `Google`.
    pub company: String,
    /// Its name under `models` in the shipped config or among the providers to add.
    pub model: String,
    /// One sentence for the user.
    pub why: String,
    pub replaces: Vec<Replaces>,
}

/// Models that their CLI moved to by itself: the user is told, not asked.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelNews {
    /// Never reused, also not from `ModelUpdate`: who has read it is not told again.
    pub id: String,
    pub company: String,
    /// Their names under `models`, as in `ModelUpdate`, all of one provider.
    pub models: Vec<String>,
    pub why: String,
}

/// An older model of the same provider, at one effort or at all of them.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Replaces {
    pub cli_model_id: String,
    pub effort: Option<String>,
    /// Only in the list of this level; without it in every list.
    pub level: Option<String>,
    /// The effort of the new model; without it the effort stays.
    pub with_effort: Option<String>,
}

/// One place in the user's lists where the new model takes over.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Change {
    /// `level`, `task` or `advisor`.
    pub list: &'static str,
    /// The level or the kind of task; empty for the advisor.
    pub name: String,
    pub difficulty: Option<String>,
    pub old: String,
    pub old_effort: String,
    pub new_effort: String,
}

/// What the app asks the user, or only tells when there is nothing to change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Offer {
    pub id: String,
    pub company: String,
    pub provider: String,
    pub name: String,
    /// The user has the model already; only more places are new.
    pub known: bool,
    pub why: String,
    pub changes: Vec<Change>,
    /// What the CLI must offer before this can be used.
    #[serde(skip)]
    pub cli_model_id: String,
}

impl Offer {
    pub fn is_news(&self) -> bool {
        self.changes.is_empty()
    }
}

pub(crate) fn shipped() -> &'static Config {
    static SHIPPED: LazyLock<Config> = LazyLock::new(|| {
        Config::from_yaml(DEFAULT_YAML, "built-in default config").expect("valid built-in config")
    });
    &SHIPPED
}

/// A model by its name in the shipped config, or among the providers to add.
fn described(model: &str) -> &'static ModelConfig {
    shipped()
        .models
        .get(model)
        .unwrap_or_else(|| &more_providers().models[model])
}

pub fn all() -> &'static [ModelUpdate] {
    static UPDATES: LazyLock<Vec<ModelUpdate>> = LazyLock::new(|| {
        serde_json::from_str(include_str!("../config/model-updates.json"))
            .expect("valid built-in model updates")
    });
    &UPDATES
}

pub fn all_news() -> &'static [ModelNews] {
    static NEWS: LazyLock<Vec<ModelNews>> = LazyLock::new(|| {
        serde_json::from_str(include_str!("../config/model-news.json"))
            .expect("valid built-in model news")
    });
    &NEWS
}

pub fn find(id: &str) -> Option<&'static ModelUpdate> {
    all().iter().find(|u| u.id == id)
}

impl ModelUpdate {
    /// The new model as Swarmyard's own files describe it.
    pub fn new_model(&self) -> &'static ModelConfig {
        described(&self.model)
    }

    /// The effort the new model gets in place of this entry, if it replaces it.
    /// `level` is the level whose list the entry is in, if it is in one.
    pub(crate) fn instead(
        &self,
        cfg: &Config,
        level: Option<&str>,
        model: &str,
        effort: &str,
    ) -> Option<String> {
        let old = cfg.models.get(model)?;
        if old.provider != self.new_model().provider || old.model_use != ModelUse::Tasks {
            return None;
        }
        let by = self.replaces.iter().find(|r| {
            r.cli_model_id == old.cli_model_id
                && r.effort.as_deref().is_none_or(|e| e == effort)
                && (r.level.is_none() || r.level.as_deref() == level)
        })?;
        Some(by.with_effort.clone().unwrap_or_else(|| effort.to_string()))
    }

    /// Every place in `cfg` that this changes, in the order the settings show them.
    pub fn changes(&self, cfg: &Config) -> Vec<Change> {
        let mut out = Vec::new();
        let mut look = |list, name: &str, difficulty: Option<&str>, model: &str, effort: &str| {
            let level = (list == "level").then_some(name);
            if let Some(new_effort) = self.instead(cfg, level, model, effort) {
                out.push(Change {
                    list,
                    name: name.to_string(),
                    difficulty: difficulty.map(str::to_string),
                    old: cfg.models[model].name.clone(),
                    old_effort: effort.to_string(),
                    new_effort,
                });
            }
        };
        for &tier in TIERS {
            for e in cfg.levels.get(tier).into_iter().flatten() {
                look("level", tier, None, &e.model, &e.effort);
            }
        }
        for (kind, by) in &cfg.cells {
            for (difficulty, entries) in by {
                for e in by_preference(entries) {
                    look("task", kind, Some(difficulty), &e.model, &e.effort);
                }
            }
        }
        if !cfg.advisor.automatic {
            for e in cfg.advisor.normal.iter().chain(&cfg.advisor.last_resort) {
                look("advisor", "", None, &e.model, &e.effort);
            }
        }
        out
    }
}

/// The updates that would change something for a user with `cfg`, whose provider
/// is installed and in use.
pub fn offers(cfg: &Config) -> Vec<Offer> {
    offers_of(all(), cfg)
}

fn offers_of(updates: &[ModelUpdate], cfg: &Config) -> Vec<Offer> {
    (updates.iter())
        .filter(|u| {
            let provider = &u.new_model().provider;
            cfg.installed(provider) && cfg.enabled(provider)
        })
        .filter_map(|u| {
            let changes = u.changes(cfg);
            let new = u.new_model();
            (!changes.is_empty()).then(|| Offer {
                id: u.id.clone(),
                company: u.company.clone(),
                provider: new.provider.clone(),
                name: new.name.clone(),
                known: cfg
                    .models
                    .values()
                    .any(|m| m.provider == new.provider && m.cli_model_id == new.cli_model_id),
                why: u.why.clone(),
                changes,
                cli_model_id: new.cli_model_id.clone(),
            })
        })
        .collect()
}

/// The news about models that are in `cfg`, whose provider is installed and in use.
pub fn news(cfg: &Config) -> Vec<Offer> {
    (all_news().iter())
        .filter_map(|n| {
            let has = |m: &&ModelConfig| {
                cfg.installed(&m.provider)
                    && cfg.enabled(&m.provider)
                    && (cfg.models.values())
                        .any(|own| own.provider == m.provider && own.cli_model_id == m.cli_model_id)
            };
            let models: Vec<_> = (n.models.iter())
                .map(|id| described(id))
                .filter(has)
                .collect();
            let first = models.first()?;
            let names: Vec<_> = models.iter().map(|m| m.name.as_str()).collect();
            Some(Offer {
                id: n.id.clone(),
                company: n.company.clone(),
                provider: first.provider.clone(),
                name: names.join(" and "),
                known: true,
                why: n.why.clone(),
                changes: Vec::new(),
                cli_model_id: first.cli_model_id.clone(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests;

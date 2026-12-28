//! Safe, comment-preserving edits of the routing config for the app and chat tools.
//!
//! Method: the file is never re-serialised. A small position-tracking scanner
//! (block and flow maps and sequences, plain and quoted scalars, comments) finds
//! the byte span of the value an edit concerns, and the edit is a text splice at
//! that span, so comments, order, spacing and every other byte stay as written.
//! Before anything is written, the old and new texts are both parsed and the new
//! value tree must equal the old one with exactly the intended change applied;
//! the new text must also pass `Config::from_yaml`. Any mismatch leaves the file
//! alone. Writes are atomic (temp file, fsync, rename) under a lock file.

use crate::config::{
    AUTO_CHOOSER, AdvisorWho, CHOOSER_PROVIDERS, ChooserConfig, Config, DEFAULT_CHOOSER_PROVIDER,
    DEFAULT_DIFFICULTY, DEFAULT_YAML, DIFFICULTIES, EFFORT_AUTO, KNOWN_EFFORTS,
    MAX_DESCRIPTION_CHARS, MAX_SWARM_WEEKLY_SHARE, ModelConfig, ModelEntry, ModelUse, TIERS,
    default_pin_weight, default_quotas_for_provider, is_agy_model_id, more_providers,
    split_agy_effort_suffix,
};
use crate::model_updates::ModelUpdate;
use crate::providers;
use crate::runner::opencode::{LocalApp, refuse_model};
use crate::store::Store;
use jiff::{SignedDuration, Timestamp};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_yaml_ng::{Mapping, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

type R<T> = Result<T, String>;

const MAX_PINS: usize = 19;
const MAX_LEVEL_ENTRIES: usize = 64;
const MAX_ADVISORS: usize = 40;
const MAX_KIND_CHARS: usize = 60;
const MAX_MODEL_NAME_CHARS: usize = 80;
const MAX_KEYWORD_CHARS: usize = 80;
const MAX_RESERVE: f64 = 90.0;
const UNSAFE_YAML: &str = "The config file uses YAML formatting the app cannot edit safely, so nothing was changed; edit it by hand instead.";
const NOT_SAFE: &str = "The change could not be applied safely, so nothing was changed.";

pub type PinModel = ModelEntry;

fn default_auto() -> String {
    EFFORT_AUTO.to_string()
}

/// One level placement when adding a model.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LevelPlacement {
    pub level: String,
    #[serde(default = "default_auto")]
    pub effort: String,
}

/// One edit from the settings UI or `config_change` (`{op: ..., ...}`).
/// Paid usage is deliberately absent: it can only be changed in the file.
#[derive(Debug, Clone, PartialEq, Deserialize, JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum ConfigEdit {
    /// Replaces that level's list; order has no meaning, the pacer picks by pace.
    SetLevel {
        level: String,
        entries: Vec<ModelEntry>,
    },
    AddModel {
        name: String,
        provider: String,
        cli_model_id: String,
        #[serde(default)]
        efforts: Vec<String>,
        #[serde(default)]
        quotas: Option<Vec<String>>,
        #[serde(rename = "use", default)]
        model_use: Option<String>,
        #[serde(default)]
        levels: Vec<LevelPlacement>,
    },
    /// Adds a supported provider beside the main ones, with the models and level
    /// entries that come with this version. One that is there but off goes on again.
    AddProvider {
        provider: String,
        /// OpenCode requires both the server (ollama or lmstudio) and its model ID.
        server: Option<String>,
        model: Option<String>,
    },
    /// Remove a local provider and its selected model together.
    RemoveProvider {
        provider: String,
    },
    /// The model's ID never changes; only fields present are changed.
    EditModel {
        model: String,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        cli_model_id: Option<String>,
        #[serde(default)]
        efforts: Option<Vec<String>>,
        #[serde(default)]
        quotas: Option<Vec<String>>,
        #[serde(rename = "use", default)]
        model_use: Option<String>,
    },
    /// Also removes the model from levels, tasks, advisor and chooser; refused
    /// only if a task would be left with nothing, naming that task.
    RemoveModel {
        model: String,
    },
    SetKindTier {
        kind: String,
        tier: String,
    },
    /// Ordered, first preferred; an empty list removes the pin.
    SetPins {
        kind: String,
        difficulty: String,
        models: Vec<ModelEntry>,
    },
    SetReserve {
        provider: String,
        reserve: f64,
    },
    SetProviderEnabled {
        provider: String,
        enabled: bool,
    },
    SetChooserEnabled {
        enabled: bool,
    },
    AddKind {
        kind: String,
        #[serde(default)]
        description: String,
        tier: Option<String>,
        #[serde(default)]
        models: Vec<ModelEntry>,
    },
    SetKindDescription {
        kind: String,
        description: String,
    },
    RemoveKind {
        kind: String,
    },
    SetChooserModel {
        provider: String,
        cli_model_id: String,
    },
    SetSwarmWeeklyShare {
        weekly_share: f64,
    },
    /// Apply a built-in setup choice, with optional changes made by the user.
    ApplyProfile {
        profile: String,
        limits: Option<crate::profiles::Limits>,
        kinds: Option<BTreeMap<String, String>>,
        card: Option<crate::config::CardPreferences>,
    },
    /// Put a newly released model in the places of the one it replaces. `update`
    /// is an ID from the list that comes with this version.
    AdoptModel {
        update: String,
    },
    SetSwarmLimits {
        at_once: Option<usize>,
        agents: Option<usize>,
        hours: Option<f64>,
    },
    /// Ends automatic advisor selection and saves explicit lists.
    SetAdvisors {
        normal: Vec<ModelEntry>,
        last_resort: Vec<ModelEntry>,
    },
    /// Restores automatic advisor selection.
    SetAdvisorsAutomatic {},
    SetAdvisorWho {
        who: String,
    },
    /// Off: `advise` answers that the advisor is switched off.
    SetAdvisorEnabled {
        enabled: bool,
    },
    /// Built-in word: switches on or off; custom word: on adds it, off removes it.
    SetKeyword {
        word: String,
        on: bool,
    },
    /// Whether tool calls are recorded in the local log.
    SetUsageEnabled {
        enabled: bool,
    },
    /// Whether the log keeps what calls asked and answered.
    SetUsageText {
        enabled: bool,
    },
    /// How many days the log is kept.
    SetUsageKeepDays {
        days: u32,
    },
    /// The desktop palette, in both light and dark mode.
    SetTheme {
        theme: crate::config::AppTheme,
    },
    /// Read Grok usage while Grok is not enabled for work.
    SetMonitorGrok {
        enabled: bool,
    },
    /// Whether new releases are installed without asking.
    SetAutoUpdate {
        enabled: bool,
    },
    /// The activity display and its interaction settings, changed in one undo.
    SetCardStyle {
        card: crate::config::CardPreferences,
    },
    /// Toggle activity without changing how it is shown.
    SetLiveCard {
        enabled: bool,
    },
}

// ---------------------------------------------------------------------------
// Plans: an edit resolved to concrete file changes.

#[derive(Debug, Clone, PartialEq, Eq)]
struct Pin {
    model: String,
    weight: i32,
    effort: String,
    prioritize: bool,
}

/// The last key of a list entry; left out when it is off.
fn priority_flow(on: bool) -> &'static str {
    if on { ", prioritize: true" } else { "" }
}

impl Pin {
    fn of(e: &crate::config::Entry) -> Self {
        Self {
            model: e.model.clone(),
            weight: e.weight,
            effort: e.effort.clone(),
            prioritize: e.prioritize,
        }
    }

    fn flow(&self) -> String {
        format!(
            "{{model: {}, weight: {}, effort: {}{}}}",
            scalar(&self.model),
            self.weight,
            scalar(&self.effort),
            priority_flow(self.prioritize)
        )
    }
}

fn entry_flow(e: &ModelEntry) -> String {
    format!(
        "{{model: {}, effort: {}{}}}",
        scalar(&e.model),
        scalar(&e.effort),
        priority_flow(e.prioritize)
    )
}

fn flow_seq_strings(items: &[String]) -> String {
    format!(
        "[{}]",
        items
            .iter()
            .map(|s| scalar(s))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

fn flow_model_map(
    name: &str,
    provider: &str,
    cli_model_id: &str,
    efforts: &[String],
    quotas: &[String],
    model_use: ModelUse,
) -> String {
    let mut parts = vec![
        format!("name: {}", scalar(name)),
        format!("provider: {}", scalar(provider)),
        format!("cli_model_id: {}", scalar(cli_model_id)),
        format!("efforts: {}", flow_seq_strings(efforts)),
        format!("quotas: {}", flow_seq_strings(quotas)),
    ];
    if model_use == ModelUse::OnRequest {
        parts.push("use: on_request".to_string());
    }
    format!("{{{}}}", parts.join(", "))
}

#[derive(Debug, Clone)]
enum Leaf {
    Scalar(String),
    /// Any single-line flow YAML value (sequence or map) verified through serde_yaml_ng.
    FlowYaml(String),
    /// Weighted pin list under `cells`; an empty list deletes the path.
    Pins(Vec<Pin>),
    /// `{model, effort}` list under `levels` or `advisor`; an empty list writes `[]`.
    Entries(Vec<ModelEntry>),
    Remove,
}

#[derive(Debug, Clone)]
struct Plan {
    path: Vec<String>,
    leaf: Leaf,
}

fn plan(edit: &ConfigEdit, cfg: &Config, raw: &Value) -> R<Vec<Plan>> {
    let s = |v: &str| v.to_string();
    match edit {
        ConfigEdit::SetLevel { level, entries } => plan_set_level(cfg, raw, level, entries),
        ConfigEdit::AddModel {
            name,
            provider,
            cli_model_id,
            efforts,
            quotas,
            model_use,
            levels,
        } => plan_add_model(
            cfg,
            raw,
            name,
            provider,
            cli_model_id,
            efforts,
            quotas.as_deref(),
            model_use.as_deref(),
            levels,
        ),
        ConfigEdit::AddProvider {
            provider,
            server,
            model,
        } => {
            if providers::is_local(provider) {
                plan_local(cfg, raw, provider, server.as_deref(), model.as_deref())
            } else if server.is_some() || model.is_some() {
                Err("Only OpenCode takes a local server and model.".into())
            } else {
                plan_add_provider(cfg, provider)
            }
        }
        ConfigEdit::RemoveProvider { provider } => {
            if !providers::is_local(provider) {
                return Err(
                    "Only local providers can be removed. You can switch other providers off."
                        .into(),
                );
            }
            if !cfg.providers.contains_key(provider) {
                return Err(no_provider(cfg, provider));
            }
            let mut plans = match local_entry(cfg, provider)? {
                Some(id) => plan_remove_model(cfg, raw, id)?,
                None => Vec::new(),
            };
            plans.push(Plan {
                path: vec!["providers".into(), provider.into()],
                leaf: Leaf::Remove,
            });
            Ok(plans)
        }
        ConfigEdit::EditModel {
            model,
            name,
            cli_model_id,
            efforts,
            quotas,
            model_use,
        } => plan_edit_model(
            cfg,
            raw,
            model,
            name.as_deref(),
            cli_model_id.as_deref(),
            efforts.as_deref(),
            quotas.as_deref(),
            model_use.as_deref(),
        ),
        ConfigEdit::RemoveModel { model } => plan_remove_model(cfg, raw, model),
        ConfigEdit::SetKindTier { kind, tier } => {
            check_tier(tier)?;
            if !cfg.kind_names().contains(kind) {
                return Err(no_kind(cfg, kind));
            }
            Ok(vec![Plan {
                path: vec![s("kinds"), s(kind)],
                leaf: Leaf::Scalar(scalar(tier)),
            }])
        }
        ConfigEdit::SetReserve { provider, reserve } => {
            if !cfg.providers.contains_key(provider) {
                return Err(no_provider(cfg, provider));
            }
            if providers::is_local(provider) {
                return Err("Local models have no weekly quota to reserve.".into());
            }
            if !reserve.is_finite() || !(0.0..=MAX_RESERVE).contains(reserve) {
                return Err(format!("Reserve must be a number from 0 to {MAX_RESERVE}."));
            }
            Ok(vec![Plan {
                path: vec![s("providers"), s(provider), s("reserve")],
                leaf: Leaf::Scalar(reserve.to_string()),
            }])
        }
        ConfigEdit::SetProviderEnabled { provider, enabled } => {
            if !cfg.providers.contains_key(provider) {
                return Err(no_provider(cfg, provider));
            }
            Ok(vec![Plan {
                path: vec![s("providers"), s(provider), s("enabled")],
                leaf: Leaf::Scalar(enabled.to_string()),
            }])
        }
        ConfigEdit::SetChooserEnabled { enabled } => Ok(vec![Plan {
            path: vec![s("chooser"), s("enabled")],
            leaf: Leaf::Scalar(enabled.to_string()),
        }]),
        ConfigEdit::SetPins {
            kind,
            difficulty,
            models,
        } => Ok(vec![plan_pins(cfg, kind, difficulty, models)?]),
        ConfigEdit::AddKind {
            kind,
            description,
            tier,
            models,
        } => plan_add_kind(cfg, kind, description, tier.as_deref(), models),
        ConfigEdit::SetKindDescription { kind, description } => {
            if !cfg.kind_names().contains(kind) {
                return Err(no_kind(cfg, kind));
            }
            check_description(description)?;
            let leaf = if description.trim().is_empty() {
                Leaf::Remove
            } else {
                Leaf::Scalar(scalar(description))
            };
            Ok(vec![Plan {
                path: vec![s("descriptions"), s(kind)],
                leaf,
            }])
        }
        ConfigEdit::RemoveKind { kind } => {
            let names = cfg.kind_names();
            if !names.contains(kind) {
                return Err(no_kind(cfg, kind));
            }
            if names.len() <= 1 {
                return Err("You need at least one task kind.".to_string());
            }
            Ok(vec![
                Plan {
                    path: vec![s("kinds"), s(kind)],
                    leaf: Leaf::Remove,
                },
                Plan {
                    path: vec![s("cells"), s(kind)],
                    leaf: Leaf::Remove,
                },
                Plan {
                    path: vec![s("descriptions"), s(kind)],
                    leaf: Leaf::Remove,
                },
            ])
        }
        ConfigEdit::SetChooserModel {
            provider,
            cli_model_id,
        } => {
            if provider == AUTO_CHOOSER {
                return Ok(vec![
                    Plan {
                        path: vec![s("chooser"), s("provider")],
                        leaf: Leaf::Scalar(scalar(provider)),
                    },
                    Plan {
                        path: vec![s("chooser"), s("cli_model_id")],
                        leaf: Leaf::Remove,
                    },
                ]);
            }
            if !CHOOSER_PROVIDERS.contains(&provider.as_str()) {
                return Err(format!(
                    "{provider:?} is not a supported chooser provider; use claude, codex or antigravity."
                ));
            }
            check_cli_model_id(provider, cli_model_id, false)?;
            if cfg.is_on_request_cli_model(provider, cli_model_id) {
                return Err(format!(
                    "{cli_model_id:?} is an on-request model and cannot be used as the chooser."
                ));
            }
            Ok(vec![
                Plan {
                    path: vec![s("chooser"), s("provider")],
                    leaf: Leaf::Scalar(scalar(provider)),
                },
                Plan {
                    path: vec![s("chooser"), s("cli_model_id")],
                    leaf: Leaf::Scalar(scalar(cli_model_id)),
                },
            ])
        }
        ConfigEdit::SetSwarmWeeklyShare { weekly_share } => {
            if !weekly_share.is_finite()
                || *weekly_share <= 0.0
                || *weekly_share > MAX_SWARM_WEEKLY_SHARE
            {
                return Err(format!(
                    "Weekly share must be a number above 0 and at most {MAX_SWARM_WEEKLY_SHARE}."
                ));
            }
            Ok(vec![Plan {
                path: vec![s("swarm"), s("weekly_share")],
                leaf: Leaf::Scalar(weekly_share.to_string()),
            }])
        }
        ConfigEdit::SetSwarmLimits {
            at_once,
            agents,
            hours,
        } => {
            let fields = [
                ("at_once", at_once.map(|v| v.to_string())),
                ("agents", agents.map(|v| v.to_string())),
                ("hours", hours.map(|v| v.to_string())),
            ];
            Ok(fields
                .into_iter()
                .filter_map(|(name, value)| {
                    value.map(|value| Plan {
                        path: vec![s("swarm"), s("limits"), s(name)],
                        leaf: Leaf::Scalar(value),
                    })
                })
                .collect())
        }
        ConfigEdit::AdoptModel { update } => plan_replace(cfg, raw, model_update(update)?),
        ConfigEdit::ApplyProfile {
            profile,
            limits,
            kinds,
            card,
        } => {
            let profile = crate::profiles::all()
                .iter()
                .find(|p| p.id == *profile)
                .ok_or_else(|| format!("Unknown profile {profile:?}."))?;
            let limits = limits.as_ref().unwrap_or(&profile.limits);
            let mut plans = plan(
                &ConfigEdit::SetSwarmLimits {
                    at_once: Some(limits.at_once),
                    agents: Some(limits.agents),
                    hours: Some(limits.hours),
                },
                cfg,
                raw,
            )?;
            plans.extend(plan(
                &ConfigEdit::SetSwarmWeeklyShare {
                    weekly_share: limits.weekly_share,
                },
                cfg,
                raw,
            )?);
            plans.extend(plan(
                &ConfigEdit::SetChooserEnabled { enabled: true },
                cfg,
                raw,
            )?);
            plans.extend(plan(
                &ConfigEdit::SetChooserModel {
                    provider: AUTO_CHOOSER.to_string(),
                    cli_model_id: String::new(),
                },
                cfg,
                raw,
            )?);
            if let Some(card) = card {
                plans.extend(plan(&ConfigEdit::SetCardStyle { card: *card }, cfg, raw)?);
            }
            let names = cfg.kind_names();
            for (kind, tier) in &profile.kinds {
                if names.contains(kind) {
                    let tier = kinds.as_ref().and_then(|k| k.get(kind)).unwrap_or(tier);
                    plans.extend(plan(
                        &ConfigEdit::SetKindTier {
                            kind: kind.clone(),
                            tier: tier.clone(),
                        },
                        cfg,
                        raw,
                    )?);
                }
            }
            for own in crate::profiles::missing_own_models(cfg) {
                let models = own.models.iter().map(ModelEntry::of).collect();
                let edit = if names.contains(&own.kind) {
                    ConfigEdit::SetPins {
                        kind: own.kind,
                        difficulty: DEFAULT_DIFFICULTY.to_string(),
                        models,
                    }
                } else {
                    ConfigEdit::AddKind {
                        tier: profile.kinds.get(&own.kind).cloned(),
                        kind: own.kind,
                        description: own.description,
                        models,
                    }
                };
                plans.extend(plan(&edit, cfg, raw)?);
            }
            Ok(plans)
        }
        ConfigEdit::SetAdvisors {
            normal,
            last_resort,
        } => plan_set_advisors(cfg, raw, normal, last_resort),
        ConfigEdit::SetAdvisorsAutomatic {} => Ok(vec![
            Plan {
                path: vec![s("advisor"), s("normal")],
                leaf: Leaf::Remove,
            },
            Plan {
                path: vec![s("advisor"), s("last_resort")],
                leaf: Leaf::Remove,
            },
            Plan {
                path: vec![s("advisor"), s("premium")],
                leaf: Leaf::Remove,
            },
            Plan {
                path: vec![s("advisor"), s("models")],
                leaf: Leaf::Remove,
            },
        ]),
        ConfigEdit::SetAdvisorWho { who } => {
            let Some(parsed) = AdvisorWho::parse(who) else {
                return Err(format!(
                    "{who:?} is not a valid advisor rule; use other_company or any_other_model."
                ));
            };
            Ok(vec![Plan {
                path: vec![s("advisor"), s("who")],
                leaf: Leaf::Scalar(scalar(parsed.as_str())),
            }])
        }
        ConfigEdit::SetAdvisorEnabled { enabled } => {
            Ok(vec![flag(&["advisor", "enabled"], *enabled)])
        }
        ConfigEdit::SetKeyword { word, on } => plan_set_keyword(cfg, word, *on),
        ConfigEdit::SetUsageEnabled { enabled } => Ok(vec![flag(&["usage", "enabled"], *enabled)]),
        ConfigEdit::SetUsageText { enabled } => Ok(vec![flag(&["usage", "text"], *enabled)]),
        ConfigEdit::SetUsageKeepDays { days } => {
            let range = crate::config::KEEP_DAYS_RANGE;
            if !range.contains(days) {
                return Err(format!(
                    "The log can be kept from {} to {} days.",
                    range.start(),
                    range.end()
                ));
            }
            Ok(vec![Plan {
                path: vec![s("usage"), s("keep_days")],
                leaf: Leaf::Scalar(days.to_string()),
            }])
        }
        ConfigEdit::SetTheme { theme } => Ok(vec![Plan {
            path: vec![s("app"), s("theme")],
            leaf: Leaf::Scalar(serde_json::to_string(theme).map_err(|e| e.to_string())?),
        }]),
        ConfigEdit::SetMonitorGrok { enabled } => {
            Ok(vec![flag(&["app", "monitor_grok"], *enabled)])
        }
        ConfigEdit::SetAutoUpdate { enabled } => Ok(vec![flag(&["app", "auto_update"], *enabled)]),
        ConfigEdit::SetCardStyle { card } => {
            let previous = cfg.app.card();
            let mut plans = Vec::new();
            if previous.live_card != card.live_card {
                plans.extend(plan(
                    &ConfigEdit::SetLiveCard {
                        enabled: card.live_card,
                    },
                    cfg,
                    raw,
                )?);
            }
            if previous.card_style != card.card_style {
                plans.push(Plan {
                    path: vec![s("app"), s("card_style")],
                    leaf: Leaf::Scalar(
                        serde_json::to_string(&card.card_style).map_err(|e| e.to_string())?,
                    ),
                });
            }
            if previous.dock_hover != card.dock_hover {
                plans.push(flag(&["app", "dock_hover"], card.dock_hover));
            }
            Ok(plans)
        }
        ConfigEdit::SetLiveCard { enabled } => Ok(vec![flag(&["app", "live_card"], *enabled)]),
    }
}

/// Converts a legacy `tier:`/`effort:`/`advisors:` file to the `levels:` form
/// on the first level or model edit. Files that already have `levels:` return no plans.
fn migrate_legacy_levels(cfg: &Config, raw: &Value) -> Vec<Plan> {
    let mut plans = migrate_legacy_advisors_block(cfg, raw);
    if path_get(raw, &["levels".to_string()]).is_some() {
        return plans;
    }
    plans.extend(migrate_joined_models(cfg, raw));
    for (id, m) in &cfg.models {
        let model_path = vec!["models".to_string(), id.clone()];
        let Some(raw_m) = path_get(raw, &model_path).and_then(Value::as_mapping) else {
            continue;
        };
        if raw_m.contains_key("tier") {
            plans.push(Plan {
                path: vec!["models".to_string(), id.clone(), "tier".to_string()],
                leaf: Leaf::Remove,
            });
        }
        let had_legacy_effort = raw_m.contains_key("effort");
        if had_legacy_effort {
            plans.push(Plan {
                path: vec!["models".to_string(), id.clone(), "effort".to_string()],
                leaf: Leaf::Remove,
            });
        }
        let raw_cid = raw_m
            .get("cli_model_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if raw_cid != m.cli_model_id {
            plans.push(Plan {
                path: vec!["models".to_string(), id.clone(), "cli_model_id".to_string()],
                leaf: Leaf::Scalar(scalar(&m.cli_model_id)),
            });
            plans.push(Plan {
                path: vec!["models".to_string(), id.clone(), "efforts".to_string()],
                leaf: Leaf::FlowYaml(flow_seq_strings(&m.efforts)),
            });
        } else if had_legacy_effort && !raw_m.contains_key("efforts") {
            plans.push(Plan {
                path: vec!["models".to_string(), id.clone(), "efforts".to_string()],
                leaf: Leaf::FlowYaml(flow_seq_strings(&m.efforts)),
            });
        }
    }
    for &tier in TIERS {
        let entries = cfg.levels.get(tier).cloned().unwrap_or_default();
        plans.push(Plan {
            path: vec!["levels".to_string(), tier.to_string()],
            leaf: Leaf::Entries(entries),
        });
    }
    plans
}

/// Writes models that `Config` joined from one-per-effort entries, and the pins that named those.
fn migrate_joined_models(cfg: &Config, raw: &Value) -> Vec<Plan> {
    let listed = |block: &str| -> Vec<String> {
        path_get(raw, &[block.to_string()])
            .and_then(Value::as_mapping)
            .map(|m| {
                m.keys()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    };
    let (in_models, in_advisors) = (listed("models"), listed("advisors"));
    let gone: Vec<&String> = in_models
        .iter()
        .filter(|id| !cfg.models.contains_key(*id))
        .collect();
    if gone.is_empty() {
        return Vec::new();
    }
    let mut plans: Vec<Plan> = cfg
        .models
        .iter()
        .filter(|(id, _)| !in_models.contains(id) && !in_advisors.contains(id))
        .map(|(id, m)| Plan {
            path: vec!["models".to_string(), id.clone()],
            leaf: Leaf::FlowYaml(flow_model_map(
                &m.name,
                &m.provider,
                &m.cli_model_id,
                &m.efforts,
                &m.quotas,
                m.model_use,
            )),
        })
        .collect();
    for (kind, by_diff) in &cfg.cells {
        for (diff, entries) in by_diff {
            let path = vec!["cells".to_string(), kind.clone(), diff.clone()];
            let renamed = path_get(raw, &path)
                .and_then(Value::as_sequence)
                .into_iter()
                .flatten()
                .filter_map(|v| v.get("model")?.as_str())
                .any(|id| gone.iter().any(|g| *g == id));
            if renamed {
                let pins = entries.iter().map(Pin::of).collect();
                plans.push(Plan {
                    path,
                    leaf: Leaf::Pins(pins),
                });
            }
        }
    }
    plans.extend(gone.into_iter().map(|id| Plan {
        path: vec!["models".to_string(), id.clone()],
        leaf: Leaf::Remove,
    }));
    plans
}

/// Moves any models from a legacy top-level `advisors:` block into `models:` with `use: on_request`.
fn migrate_legacy_advisors_block(cfg: &Config, raw: &Value) -> Vec<Plan> {
    let Some(adv_map) = path_get(raw, &["advisors".to_string()]).and_then(Value::as_mapping) else {
        return Vec::new();
    };
    let mut plans = Vec::new();
    for key in adv_map.keys() {
        let Some(id) = key.as_str() else { continue };
        if let Some(m) = cfg.models.get(id) {
            plans.push(Plan {
                path: vec!["models".to_string(), id.to_string()],
                leaf: Leaf::FlowYaml(flow_model_map(
                    &m.name,
                    &m.provider,
                    &m.cli_model_id,
                    &m.efforts,
                    &m.quotas,
                    ModelUse::OnRequest,
                )),
            });
        }
    }
    plans.push(Plan {
        path: vec!["advisors".to_string()],
        leaf: Leaf::Remove,
    });
    plans
}

fn check_entry_effort(model_id: &str, m: &ModelConfig, effort: &str) -> R<String> {
    if effort.is_empty() {
        return Err(valid_efforts_msg(model_id, m));
    }
    if effort == EFFORT_AUTO {
        return Ok(EFFORT_AUTO.to_string());
    }
    if m.efforts.iter().any(|e| e == effort) {
        return Ok(effort.to_string());
    }
    Err(valid_efforts_msg(model_id, m))
}

fn valid_efforts_msg(model_id: &str, m: &ModelConfig) -> String {
    if m.efforts.is_empty() {
        format!("Model {model_id:?} does not use effort levels; use {EFFORT_AUTO:?}.")
    } else {
        let mut allowed = vec![EFFORT_AUTO];
        allowed.extend(m.efforts.iter().map(String::as_str));
        format!(
            "Pick a supported effort ({}) for {model_id:?}.",
            allowed.join(", ")
        )
    }
}

fn plan_set_level(cfg: &Config, raw: &Value, level: &str, entries: &[ModelEntry]) -> R<Vec<Plan>> {
    check_tier(level)?;
    if entries.len() > MAX_LEVEL_ENTRIES {
        return Err(format!(
            "A level can list at most {MAX_LEVEL_ENTRIES} entries."
        ));
    }
    let mut seen = BTreeSet::new();
    let mut validated = Vec::with_capacity(entries.len());
    for e in entries {
        let Some(m) = cfg.models.get(&e.model) else {
            return Err(no_tasks_model(cfg, &e.model));
        };
        check_local_level(&m.provider, level)?;
        if m.model_use == ModelUse::OnRequest {
            return Err(format!(
                "{:?} is an on-request model and cannot be added to a level.",
                e.model
            ));
        }
        let effort = check_entry_effort(&e.model, m, &e.effort)?;
        if !seen.insert((e.model.clone(), effort.clone())) {
            return Err(format!(
                "{:?} with effort {effort:?} is listed twice in {level}.",
                e.model
            ));
        }
        validated.push(ModelEntry {
            model: e.model.clone(),
            effort,
            prioritize: e.prioritize,
        });
    }
    let mut plans = migrate_legacy_levels(cfg, raw);
    // Replace or append the target level's plan.
    let target_path = vec!["levels".to_string(), level.to_string()];
    if let Some(existing) = plans.iter_mut().find(|p| p.path == target_path) {
        existing.leaf = Leaf::Entries(validated);
    } else {
        plans.push(Plan {
            path: target_path,
            leaf: Leaf::Entries(validated),
        });
    }
    Ok(plans)
}

fn check_model_name(raw_name: &str) -> R<String> {
    if raw_name.chars().any(char::is_control) {
        return Err("Model names cannot include control characters.".to_string());
    }
    let trimmed = raw_name.trim();
    if trimmed.is_empty() {
        return Err("Enter a model name.".to_string());
    }
    if trimmed.chars().count() > MAX_MODEL_NAME_CHARS {
        return Err(format!(
            "Model names can be at most {MAX_MODEL_NAME_CHARS} characters."
        ));
    }
    Ok(trimmed.to_string())
}

fn slugify_model_id(name: &str) -> R<String> {
    let mut out = String::new();
    let mut prev_dash = false;
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            prev_dash = false;
        } else if !out.is_empty() && !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        return Err("Model names need at least one ASCII letter or number.".to_string());
    }
    if out.len() > MAX_KIND_CHARS {
        out.truncate(MAX_KIND_CHARS);
        while out.ends_with('-') {
            out.pop();
        }
    }
    Ok(out)
}

fn check_cli_model_id(provider: &str, cli_model_id: &str, has_efforts: bool) -> R<String> {
    let cid = cli_model_id.trim();
    if cid.is_empty()
        || cid.chars().any(|c| c.is_whitespace() || c.is_control())
        || cid.starts_with('-')
    {
        return Err("Enter a valid CLI model ID.".to_string());
    }
    if provider == "antigravity" {
        if !is_agy_model_id(cid) {
            return Err("Antigravity runs Gemini models only (gemini-*).".to_string());
        }
        if has_efforts && split_agy_effort_suffix(cid).is_some() {
            return Err(
                "For Antigravity models with efforts, enter the base Gemini model ID without the effort suffix."
                    .to_string(),
            );
        }
    }
    Ok(cid.to_string())
}

fn check_efforts_list(efforts: &[String]) -> R<Vec<String>> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(efforts.len());
    for e in efforts {
        if !KNOWN_EFFORTS.contains(&e.as_str()) {
            return Err(format!(
                "{e:?} is not a supported effort; use {}.",
                KNOWN_EFFORTS.join(", ")
            ));
        }
        if !seen.insert(e.as_str()) {
            return Err(format!("Effort {e:?} is listed twice."));
        }
        out.push(e.clone());
    }
    Ok(out)
}

fn check_quotas_list(quotas: &[String]) -> R<Vec<String>> {
    if quotas.is_empty() {
        return Err("Pick at least one quota for the model.".to_string());
    }
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(quotas.len());
    for q in quotas {
        let trimmed = q.trim();
        if trimmed.is_empty() || trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err("Quota names cannot be empty or contain spaces.".to_string());
        }
        if seen.insert(trimmed.to_string()) {
            out.push(trimmed.to_string());
        }
    }
    Ok(out)
}

fn parse_model_use(raw_use: Option<&str>) -> R<Option<ModelUse>> {
    match raw_use {
        None => Ok(None),
        Some(s) => ModelUse::parse(s).map(Some).ok_or_else(|| {
            format!("{s:?} is not a valid model use; use \"tasks\" or \"on_request\".")
        }),
    }
}

#[allow(clippy::too_many_arguments)]
fn plan_add_model(
    cfg: &Config,
    raw: &Value,
    raw_name: &str,
    provider: &str,
    raw_cli_id: &str,
    raw_efforts: &[String],
    raw_quotas: Option<&[String]>,
    raw_use: Option<&str>,
    placements: &[LevelPlacement],
) -> R<Vec<Plan>> {
    let name = check_model_name(raw_name)?;
    let id = slugify_model_id(&name)?;
    if cfg.models.contains_key(&id) {
        return Err(format!("There is already a model called {id:?}."));
    }
    if !cfg.providers.contains_key(provider) {
        return Err(no_provider(cfg, provider));
    }
    let efforts = check_efforts_list(raw_efforts)?;
    let cli_model_id = check_cli_model_id(provider, raw_cli_id, !efforts.is_empty())?;
    let quotas = match raw_quotas {
        Some(qs) => check_quotas_list(qs)?,
        None => default_quotas_for_provider(provider),
    };
    let model_use = parse_model_use(raw_use)?.unwrap_or(ModelUse::Tasks);
    if model_use == ModelUse::OnRequest && !placements.is_empty() {
        return Err("An on-request model cannot be placed in a level.".to_string());
    }
    let temp_model = ModelConfig {
        name: name.clone(),
        provider: provider.to_string(),
        cli_model_id: cli_model_id.clone(),
        wrapper: crate::config::default_wrapper(provider).to_string(),
        efforts: efforts.clone(),
        usual_effort: String::new(),
        raise_for: Vec::new(),
        quotas: quotas.clone(),
        model_use,
    };
    let mut seen_placements = BTreeSet::new();
    for p in placements {
        check_tier(&p.level)?;
        check_local_level(provider, &p.level)?;
        let eff = check_entry_effort(&id, &temp_model, &p.effort)?;
        if !seen_placements.insert((p.level.clone(), eff)) {
            return Err(format!(
                "Level {:?} with effort {:?} is listed twice.",
                p.level, p.effort
            ));
        }
    }

    let mut plans = migrate_legacy_levels(cfg, raw);
    plans.push(Plan {
        path: vec!["models".to_string(), id.clone()],
        leaf: Leaf::FlowYaml(flow_model_map(
            &name,
            provider,
            &cli_model_id,
            &efforts,
            &quotas,
            model_use,
        )),
    });

    for &tier in TIERS {
        let added: Vec<ModelEntry> = placements
            .iter()
            .filter(|p| p.level == tier)
            .map(|p| ModelEntry {
                model: id.clone(),
                effort: p.effort.clone(),
                prioritize: false,
            })
            .collect();
        if added.is_empty() {
            continue;
        }
        let mut entries = cfg.levels.get(tier).cloned().unwrap_or_default();
        entries.extend(added);
        let target_path = vec!["levels".to_string(), tier.to_string()];
        if let Some(existing) = plans.iter_mut().find(|p| p.path == target_path) {
            existing.leaf = Leaf::Entries(entries);
        } else {
            plans.push(Plan {
                path: target_path,
                leaf: Leaf::Entries(entries),
            });
        }
    }
    Ok(plans)
}

#[allow(clippy::too_many_arguments)]
fn plan_edit_model(
    cfg: &Config,
    raw: &Value,
    model_id: &str,
    raw_name: Option<&str>,
    raw_cli_id: Option<&str>,
    raw_efforts: Option<&[String]>,
    raw_quotas: Option<&[String]>,
    raw_use: Option<&str>,
) -> R<Vec<Plan>> {
    let Some(current) = cfg.models.get(model_id) else {
        return Err(no_any_model(cfg, model_id));
    };
    let next_name = match raw_name {
        Some(n) => Some(check_model_name(n)?),
        None => None,
    };
    let next_efforts = match raw_efforts {
        Some(es) => Some(check_efforts_list(es)?),
        None => None,
    };
    let effective_efforts = next_efforts.as_deref().unwrap_or(&current.efforts);
    let next_cli_id = match raw_cli_id {
        Some(cid) => Some(check_cli_model_id(
            &current.provider,
            cid,
            !effective_efforts.is_empty(),
        )?),
        None => None,
    };
    // Guard: if `efforts` became non-empty while keeping an old suffix CLI ID, catch it early.
    if next_cli_id.is_none() && next_efforts.is_some() && !effective_efforts.is_empty() {
        check_cli_model_id(&current.provider, &current.cli_model_id, true)?;
    }
    let next_quotas = match raw_quotas {
        Some(qs) => Some(check_quotas_list(qs)?),
        None => None,
    };
    let next_use = parse_model_use(raw_use)?;
    let switching_to_on_request =
        current.model_use == ModelUse::Tasks && next_use == Some(ModelUse::OnRequest);

    if switching_to_on_request {
        check_tasks_survive_without(cfg, model_id)?;
    }

    let in_block = |block: &str| path_get(raw, &[block.into(), model_id.into()]).is_some();
    // Joined from one model per effort: the file has no entry of this name yet.
    let joined = !in_block("models") && !in_block("advisors");
    // An older file says which models take tasks by tier, so that changes with it.
    let rewrites = next_use.is_some_and(|u| u != current.model_use)
        || next_efforts.is_some()
        || next_cli_id.is_some();
    let mut plans = if joined || rewrites {
        migrate_legacy_levels(cfg, raw)
    } else if in_block("advisors") {
        migrate_legacy_advisors_block(cfg, raw)
    } else {
        Vec::new()
    };

    if let Some(name) = next_name {
        plans.push(Plan {
            path: vec![
                "models".to_string(),
                model_id.to_string(),
                "name".to_string(),
            ],
            leaf: Leaf::Scalar(scalar(&name)),
        });
    }
    if let Some(ref cid) = next_cli_id {
        plans.push(Plan {
            path: vec![
                "models".to_string(),
                model_id.to_string(),
                "cli_model_id".to_string(),
            ],
            leaf: Leaf::Scalar(scalar(cid)),
        });
    }
    if let Some(ref effs) = next_efforts {
        plans.push(Plan {
            path: vec![
                "models".to_string(),
                model_id.to_string(),
                "efforts".to_string(),
            ],
            leaf: Leaf::FlowYaml(flow_seq_strings(effs)),
        });
    }
    if let Some(qs) = next_quotas {
        plans.push(Plan {
            path: vec![
                "models".to_string(),
                model_id.to_string(),
                "quotas".to_string(),
            ],
            leaf: Leaf::FlowYaml(flow_seq_strings(&qs)),
        });
    }
    if let Some(u) = next_use {
        let use_path = vec![
            "models".to_string(),
            model_id.to_string(),
            "use".to_string(),
        ];
        let leaf = match u {
            ModelUse::Tasks => Leaf::Remove,
            ModelUse::OnRequest => Leaf::Scalar("on_request".to_string()),
        };
        plans.push(Plan {
            path: use_path,
            leaf,
        });
    }

    if switching_to_on_request {
        append_task_and_level_removal_plans(cfg, model_id, &mut plans);
        if cfg.chooser_uses_model(model_id) && cfg.chooser.enabled {
            plans.push(flag(&["chooser", "enabled"], false));
        }
    } else if let Some(ref effs) = next_efforts {
        // Reset any fixed effort on this model that is no longer supported to `"auto"`.
        let valid = |e: &str| e == EFFORT_AUTO || effs.iter().any(|x| x == e);
        for &tier in TIERS {
            let Some(cur) = cfg.levels.get(tier) else {
                continue;
            };
            if cur.iter().any(|e| e.model == model_id && !valid(&e.effort)) {
                let mut seen = BTreeSet::new();
                let updated: Vec<ModelEntry> = cur
                    .iter()
                    .map(|e| {
                        let effort = if e.model == model_id && !valid(&e.effort) {
                            EFFORT_AUTO.to_string()
                        } else {
                            e.effort.clone()
                        };
                        ModelEntry {
                            model: e.model.clone(),
                            effort,
                            prioritize: e.prioritize,
                        }
                    })
                    .filter(|e| seen.insert((e.model.clone(), e.effort.clone())))
                    .collect();
                upsert_plan(
                    &mut plans,
                    vec!["levels".to_string(), tier.to_string()],
                    Leaf::Entries(updated),
                );
            }
        }
        for (kind, by_diff) in &cfg.cells {
            for (diff, entries) in by_diff {
                if entries
                    .iter()
                    .any(|e| e.model == model_id && !valid(&e.effort))
                {
                    let pins: Vec<Pin> = entries
                        .iter()
                        .map(|e| Pin {
                            model: e.model.clone(),
                            weight: e.weight,
                            effort: if e.model == model_id && !valid(&e.effort) {
                                EFFORT_AUTO.to_string()
                            } else {
                                e.effort.clone()
                            },
                            prioritize: e.prioritize,
                        })
                        .collect();
                    plans.push(Plan {
                        path: vec!["cells".to_string(), kind.clone(), diff.clone()],
                        leaf: Leaf::Pins(pins),
                    });
                }
            }
        }
        if !cfg.advisor.automatic {
            for (field, list) in [
                ("normal", &cfg.advisor.normal),
                ("last_resort", &cfg.advisor.last_resort),
            ] {
                if list
                    .iter()
                    .any(|e| e.model == model_id && !valid(&e.effort))
                {
                    let updated: Vec<ModelEntry> = list
                        .iter()
                        .map(|e| ModelEntry {
                            model: e.model.clone(),
                            effort: if e.model == model_id && !valid(&e.effort) {
                                EFFORT_AUTO.to_string()
                            } else {
                                e.effort.clone()
                            },
                            prioritize: e.prioritize,
                        })
                        .collect();
                    plans.push(Plan {
                        path: vec!["advisor".to_string(), field.to_string()],
                        leaf: Leaf::Entries(updated),
                    });
                }
            }
        }
    }

    // Keep chooser pointed at a valid CLI model ID if this model's CLI ID or efforts changed.
    if !switching_to_on_request && cfg.chooser_uses_model(model_id) {
        let updated_model = ModelConfig {
            name: current.name.clone(),
            provider: current.provider.clone(),
            cli_model_id: next_cli_id
                .clone()
                .unwrap_or_else(|| current.cli_model_id.clone()),
            wrapper: current.wrapper.clone(),
            efforts: effective_efforts.to_vec(),
            usual_effort: current.usual_effort.clone(),
            raise_for: current.raise_for.clone(),
            quotas: current.quotas.clone(),
            model_use: next_use.unwrap_or(current.model_use),
        };
        if !updated_model.matches_cli_model_id(&cfg.chooser.cli_model_id) {
            let replacement = match updated_model.efforts.first() {
                Some(first) => updated_model.resolved_cli_model_id(first),
                None => updated_model.cli_model_id.clone(),
            };
            plans.push(Plan {
                path: vec!["chooser".to_string(), "cli_model_id".to_string()],
                leaf: Leaf::Scalar(scalar(&replacement)),
            });
        }
    }

    Ok(plans)
}

fn check_tasks_survive_without(cfg: &Config, model_id: &str) -> R<()> {
    let mut stranded = Vec::new();
    for (kind, by_diff) in &cfg.cells {
        let touches = by_diff
            .values()
            .any(|es| es.iter().any(|e| e.model == model_id));
        if !touches {
            continue;
        }
        let remaining_diffs = by_diff
            .values()
            .filter(|es| es.iter().any(|e| e.model != model_id))
            .count();
        if remaining_diffs == 0 && !cfg.kinds.contains_key(kind) {
            stranded.push(kind.as_str());
        }
    }
    if !stranded.is_empty() {
        return Err(format!(
            "Cannot remove {model_id:?} from tasks because {} would be left with no models; add another model or give the task a level first.",
            stranded.join(", ")
        ));
    }
    Ok(())
}

fn upsert_plan(plans: &mut Vec<Plan>, path: Vec<String>, leaf: Leaf) {
    if let Some(existing) = plans.iter_mut().find(|p| p.path == path) {
        existing.leaf = leaf;
    } else {
        plans.push(Plan { path, leaf });
    }
}

fn append_task_and_level_removal_plans(cfg: &Config, model_id: &str, plans: &mut Vec<Plan>) {
    for &tier in TIERS {
        let cur = cfg.levels.get(tier).cloned().unwrap_or_default();
        if cur.iter().any(|e| e.model == model_id) {
            let kept: Vec<ModelEntry> = cur.into_iter().filter(|e| e.model != model_id).collect();
            upsert_plan(
                plans,
                vec!["levels".to_string(), tier.to_string()],
                Leaf::Entries(kept),
            );
        }
    }
    for (kind, by_diff) in &cfg.cells {
        for (diff, entries) in by_diff {
            if entries.iter().any(|e| e.model == model_id) {
                let kept: Vec<Pin> = by_preference_entries(entries)
                    .into_iter()
                    .filter(|e| e.model != model_id)
                    .enumerate()
                    .map(|(idx, e)| Pin {
                        model: e.model.clone(),
                        weight: default_pin_weight(idx),
                        effort: e.effort.clone(),
                        prioritize: e.prioritize,
                    })
                    .collect();
                plans.push(Plan {
                    path: vec!["cells".to_string(), kind.clone(), diff.clone()],
                    leaf: Leaf::Pins(kept),
                });
            }
        }
    }
}

fn by_preference_entries(entries: &[crate::config::Entry]) -> Vec<&crate::config::Entry> {
    crate::config::by_preference(entries)
}

fn plan_remove_model(cfg: &Config, raw: &Value, model_id: &str) -> R<Vec<Plan>> {
    if !cfg.models.contains_key(model_id) {
        return Err(no_any_model(cfg, model_id));
    }
    check_tasks_survive_without(cfg, model_id)?;

    let mut plans = migrate_legacy_levels(cfg, raw);
    append_task_and_level_removal_plans(cfg, model_id, &mut plans);

    if !cfg.advisor.automatic {
        if cfg.advisor.normal.iter().any(|e| e.model == model_id) {
            let kept: Vec<ModelEntry> = cfg
                .advisor
                .normal
                .iter()
                .filter(|e| e.model != model_id)
                .cloned()
                .collect();
            plans.push(Plan {
                path: vec!["advisor".to_string(), "normal".to_string()],
                leaf: Leaf::Entries(kept),
            });
        }
        if cfg.advisor.last_resort.iter().any(|e| e.model == model_id) {
            let kept: Vec<ModelEntry> = cfg
                .advisor
                .last_resort
                .iter()
                .filter(|e| e.model != model_id)
                .cloned()
                .collect();
            plans.push(Plan {
                path: vec!["advisor".to_string(), "last_resort".to_string()],
                leaf: Leaf::Entries(kept),
            });
        }
    } else if path_get(
        raw,
        &[
            "advisor".to_string(),
            "models".to_string(),
            model_id.to_string(),
        ],
    )
    .is_some()
    {
        plans.push(Plan {
            path: vec![
                "advisor".to_string(),
                "models".to_string(),
                model_id.to_string(),
            ],
            leaf: Leaf::Remove,
        });
    }

    if cfg.chooser_uses_model(model_id) && cfg.chooser.enabled {
        plans.push(flag(&["chooser", "enabled"], false));
    }

    // Drop any plans targeting `models.<model_id>.*` from migration and remove the model itself.
    plans.retain(|p| !(p.path.len() >= 2 && p.path[0] == "models" && p.path[1] == model_id));
    plans.push(Plan {
        path: vec!["models".to_string(), model_id.to_string()],
        leaf: Leaf::Remove,
    });
    Ok(plans)
}

/// Hand-written settings can have more than one model on a server. Changing
/// the server or removing the provider in that case would affect them all.
fn local_entry<'a>(cfg: &'a Config, provider: &str) -> R<Option<&'a str>> {
    let mut ids = cfg
        .models
        .iter()
        .filter(|(_, m)| m.provider == provider)
        .map(|(id, _)| id.as_str());
    let first = ids.next();
    if ids.next().is_some() {
        return Err("OpenCode has several models. Edit those models individually.".into());
    }
    Ok(first)
}

/// Keep the same key across server and model changes so pins and user
/// preferences still point to the selected model. Never save the template ID.
fn plan_local(
    cfg: &Config,
    raw: &Value,
    provider: &str,
    server: Option<&str>,
    model: Option<&str>,
) -> R<Vec<Plan>> {
    let Some(app) = server.and_then(LocalApp::from_token) else {
        return Err(format!(
            "Choose a local server ({}) and its model.",
            LocalApp::ALL.map(LocalApp::token).join(" or ")
        ));
    };
    let model = model.ok_or("Choose a local model.")?;
    if let Some(why) = refuse_model(model) {
        return Err(why.to_string());
    }
    check_cli_model_id(provider, model, false)?;
    let mut plans = Vec::new();
    if cfg.local_app() != Some(app) {
        plans.push(Plan {
            path: vec!["providers".into(), provider.into(), "server".into()],
            leaf: Leaf::Scalar(app.token().into()),
        });
    }
    if cfg.providers.contains_key(provider) && !cfg.enabled(provider) {
        plans.push(flag(&["providers", provider, "enabled"], true));
    }
    if let Some(id) = local_entry(cfg, provider)? {
        if cfg.models[id].cli_model_id != model {
            for field in ["name", "cli_model_id"] {
                plans.push(Plan {
                    path: vec!["models".into(), id.into(), field.into()],
                    leaf: Leaf::Scalar(scalar(model)),
                });
            }
        }
        return Ok(plans);
    }
    let more = more_providers();
    let id = local_entry(more, provider)?.ok_or("No local model template.")?;
    if cfg.models.contains_key(id) {
        return Err(format!("There is already a model called {id:?}."));
    }
    plans.extend(migrate_legacy_levels(cfg, raw));
    plans.push(Plan {
        path: vec!["models".into(), id.into()],
        leaf: Leaf::FlowYaml(flow_model_map(
            model,
            provider,
            model,
            &[],
            &[],
            ModelUse::Tasks,
        )),
    });
    let light = TIERS[0];
    let mut entries = cfg.levels[light].clone();
    entries.extend(more.levels[light].iter().filter(|e| e.model == id).cloned());
    upsert_plan(
        &mut plans,
        vec!["levels".into(), light.into()],
        Leaf::Entries(entries),
    );
    Ok(plans)
}

/// Only the provider itself: `add_provider_text` adds its models after it.
fn plan_add_provider(cfg: &Config, provider: &str) -> R<Vec<Plan>> {
    if cfg.providers.contains_key(provider) {
        return Ok(match cfg.enabled(provider) {
            true => Vec::new(),
            false => vec![flag(&["providers", provider, "enabled"], true)],
        });
    }
    let more = more_providers();
    let Some(known) = providers::get(provider) else {
        return Err(format!("Swarmyard knows no provider called {provider:?}."));
    };
    if !known.supported {
        return Err(format!(
            "This version of Swarmyard cannot run {} yet.",
            known.product
        ));
    }
    if !more.providers.contains_key(provider) {
        return Err(format!(
            "Swarmyard has no list of models for {}. Add the provider in the config file.",
            known.product
        ));
    }
    Ok(vec![Plan {
        path: vec!["providers".to_string(), provider.to_string()],
        leaf: Leaf::FlowYaml("{}".to_string()),
    }])
}

fn model_update(id: &str) -> R<&'static ModelUpdate> {
    crate::model_updates::find(id)
        .ok_or_else(|| format!("This version knows no model update {id:?}."))
}

/// The new model of an update in the user's own file.
fn adopted<'c>(cfg: &'c Config, update: &ModelUpdate) -> Option<(&'c String, &'c ModelConfig)> {
    let new = update.new_model();
    cfg.models.iter().find(|(_, m)| {
        m.provider == new.provider
            && m.cli_model_id == new.cli_model_id
            && m.model_use == ModelUse::Tasks
    })
}

/// Every list with a replaced model gets the new one in its place, with the same
/// weight and star. Where the new one is in the list already, the old one goes.
fn plan_replace(cfg: &Config, raw: &Value, update: &ModelUpdate) -> R<Vec<Plan>> {
    let Some((id, _)) = adopted(cfg, update) else {
        return Err(format!(
            "{} is not in the config yet.",
            update.new_model().name
        ));
    };
    let swap = |level: Option<&str>, e: &ModelEntry| match update
        .instead(cfg, level, &e.model, &e.effort)
    {
        Some(effort) => ModelEntry {
            model: id.clone(),
            effort,
            prioritize: e.prioritize,
        },
        None => e.clone(),
    };
    let mut plans = migrate_legacy_levels(cfg, raw);
    for &tier in TIERS {
        let old = cfg.levels.get(tier).map_or(&[][..], Vec::as_slice);
        let mut new: Vec<ModelEntry> = Vec::new();
        for e in old.iter().map(|e| swap(Some(tier), e)) {
            match new
                .iter_mut()
                .find(|n| (&n.model, &n.effort) == (&e.model, &e.effort))
            {
                Some(same) => same.prioritize |= e.prioritize,
                None => new.push(e),
            }
        }
        if new != old {
            let path = vec!["levels".to_string(), tier.to_string()];
            upsert_plan(&mut plans, path, Leaf::Entries(new));
        }
    }
    for (kind, by) in &cfg.cells {
        for (difficulty, entries) in by {
            let replaced =
                |e: &crate::config::Entry| update.instead(cfg, None, &e.model, &e.effort);
            if !entries.iter().any(|e| replaced(e).is_some()) {
                continue;
            }
            let mut pins: Vec<Pin> = Vec::new();
            for e in entries {
                let pin = Pin {
                    model: replaced(e).map_or(&e.model, |_| id).clone(),
                    weight: e.weight,
                    effort: replaced(e).unwrap_or_else(|| e.effort.clone()),
                    prioritize: e.prioritize,
                };
                match pins.iter_mut().find(|p| p.model == pin.model) {
                    Some(same) if same.weight >= pin.weight => {}
                    Some(same) => *same = pin,
                    None => pins.push(pin),
                }
            }
            let path = vec!["cells".to_string(), kind.clone(), difficulty.clone()];
            upsert_plan(&mut plans, path, Leaf::Pins(pins));
        }
    }
    if !cfg.advisor.automatic {
        let mut seen = BTreeSet::new();
        for (field, list) in [
            ("normal", &cfg.advisor.normal),
            ("last_resort", &cfg.advisor.last_resort),
        ] {
            let new: Vec<_> = (list.iter().map(|e| swap(None, e)))
                .filter(|e| seen.insert(e.model.clone()))
                .collect();
            if new != *list {
                let path = vec!["advisor".to_string(), field.to_string()];
                upsert_plan(&mut plans, path, Leaf::Entries(new));
            }
        }
    }
    Ok(plans)
}

fn plan_set_advisors(
    cfg: &Config,
    raw: &Value,
    normal: &[ModelEntry],
    last_resort: &[ModelEntry],
) -> R<Vec<Plan>> {
    if normal.len() + last_resort.len() > MAX_ADVISORS {
        return Err(format!(
            "Advisor lists can hold at most {MAX_ADVISORS} models in total."
        ));
    }
    let mut seen = BTreeSet::new();
    let mut validate_list = |list: &[ModelEntry]| -> R<Vec<ModelEntry>> {
        let mut out = Vec::with_capacity(list.len());
        for e in list {
            let Some(m) = cfg.models.get(&e.model) else {
                return Err(no_any_model(cfg, &e.model));
            };
            if !providers::is_main(&m.provider) {
                return Err(format!(
                    "{:?} cannot advise yet: {} only does tasks.",
                    e.model,
                    crate::provider::product_name(&m.provider)
                ));
            }
            let effort = check_entry_effort(&e.model, m, &e.effort)?;
            if !seen.insert(e.model.clone()) {
                return Err(format!(
                    "{:?} is listed more than once in the advisor lists.",
                    e.model
                ));
            }
            out.push(ModelEntry {
                model: e.model.clone(),
                effort,
                prioritize: false,
            });
        }
        Ok(out)
    };
    let clean_normal = validate_list(normal)?;
    let clean_last = validate_list(last_resort)?;

    let mut plans = migrate_legacy_advisors_block(cfg, raw);
    plans.push(Plan {
        path: vec!["advisor".to_string(), "premium".to_string()],
        leaf: Leaf::Remove,
    });
    plans.push(Plan {
        path: vec!["advisor".to_string(), "models".to_string()],
        leaf: Leaf::Remove,
    });
    plans.push(Plan {
        path: vec!["advisor".to_string(), "normal".to_string()],
        leaf: Leaf::Entries(clean_normal),
    });
    plans.push(Plan {
        path: vec!["advisor".to_string(), "last_resort".to_string()],
        leaf: Leaf::Entries(clean_last),
    });
    Ok(plans)
}

fn normalize_keyword(raw_word: &str) -> R<String> {
    if raw_word.chars().any(char::is_control) {
        return Err("Trigger words cannot include control characters.".to_string());
    }
    let word: String = raw_word
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    if word.is_empty() || !word.chars().any(char::is_alphanumeric) {
        return Err("Enter a trigger word or phrase.".to_string());
    }
    if word.chars().count() > MAX_KEYWORD_CHARS {
        return Err(format!(
            "Trigger words can be at most {MAX_KEYWORD_CHARS} characters."
        ));
    }
    Ok(word)
}

fn plan_set_keyword(cfg: &Config, raw_word: &str, on: bool) -> R<Vec<Plan>> {
    let word = normalize_keyword(raw_word)?;
    let is_builtin = crate::trigger::is_builtin_keyword(&word);
    let mut add: Vec<String> = cfg.swarm.keywords.add.clone();
    let mut off: Vec<String> = cfg.swarm.keywords.off.clone();

    if is_builtin {
        add.retain(|w| !w.eq_ignore_ascii_case(&word));
        if on {
            off.retain(|w| !w.eq_ignore_ascii_case(&word));
        } else if !off.iter().any(|w| w.eq_ignore_ascii_case(&word)) {
            off.push(word);
        }
    } else {
        off.retain(|w| !w.eq_ignore_ascii_case(&word));
        if on {
            if !add.iter().any(|w| w.eq_ignore_ascii_case(&word)) {
                add.push(word);
            }
        } else {
            add.retain(|w| !w.eq_ignore_ascii_case(&word));
        }
    }

    let list_leaf = |items: Vec<String>| {
        if items.is_empty() {
            Leaf::Remove
        } else {
            Leaf::FlowYaml(flow_seq_strings(&items))
        }
    };
    Ok(vec![
        Plan {
            path: vec![
                "swarm".to_string(),
                "keywords".to_string(),
                "add".to_string(),
            ],
            leaf: list_leaf(add),
        },
        Plan {
            path: vec![
                "swarm".to_string(),
                "keywords".to_string(),
                "off".to_string(),
            ],
            leaf: list_leaf(off),
        },
    ])
}

fn flag(path: &[&str], on: bool) -> Plan {
    Plan {
        path: path.iter().map(|p| (*p).to_string()).collect(),
        leaf: Leaf::Scalar(on.to_string()),
    }
}

fn no_kind(cfg: &Config, kind: &str) -> String {
    format!(
        "There is no task kind called {kind:?}; the task kinds are {}.",
        cfg.kind_names().join(", ")
    )
}

fn no_provider(cfg: &Config, provider: &str) -> String {
    let names: Vec<&str> = cfg.providers.keys().map(String::as_str).collect();
    format!(
        "There is no provider called {provider:?}; the providers are {}.",
        names.join(", ")
    )
}

/// Routing leaves a local model out of every other level.
fn check_local_level(provider: &str, level: &str) -> R<()> {
    if crate::providers::is_local(provider) && level != TIERS[0] {
        return Err(format!(
            "Local models only take light, read-only steps, so they belong in the {} level.",
            TIERS[0]
        ));
    }
    Ok(())
}

/// Routing would drop such a pin, and leave the task without a model.
fn check_local_pins(cfg: &Config, light: bool, pins: &[Pin]) -> R<()> {
    if light || !pins.iter().any(|p| cfg.local_model(&p.model)) {
        return Ok(());
    }
    Err("Local models only take light, read-only steps. Pin them to a task of the light level, and not at ultrahard.".into())
}

fn no_tasks_model(cfg: &Config, model: &str) -> String {
    let names: Vec<&str> = cfg
        .models
        .iter()
        .filter(|(_, m)| m.model_use == ModelUse::Tasks)
        .map(|(id, _)| id.as_str())
        .collect();
    format!(
        "There is no model called {model:?}; the models are {}.",
        names.join(", ")
    )
}

fn no_any_model(cfg: &Config, model: &str) -> String {
    let names: Vec<&str> = cfg.models.keys().map(String::as_str).collect();
    format!(
        "There is no model called {model:?}; the models are {}.",
        names.join(", ")
    )
}

fn validate_pins(cfg: &Config, models: &[ModelEntry]) -> R<Vec<Pin>> {
    if models.len() > MAX_PINS {
        return Err(format!("A pin can list at most {MAX_PINS} models."));
    }
    let mut pins = Vec::new();
    for (i, pm) in models.iter().enumerate() {
        let Some(m) = cfg.models.get(&pm.model) else {
            return Err(no_tasks_model(cfg, &pm.model));
        };
        if m.model_use == ModelUse::OnRequest {
            return Err(format!(
                "{:?} is an on-request model and cannot be pinned to a step.",
                pm.model
            ));
        }
        if models[..i].iter().any(|p| p.model == pm.model) {
            return Err(format!("{:?} is listed twice.", pm.model));
        }
        let effort = check_entry_effort(&pm.model, m, &pm.effort)?;
        pins.push(Pin {
            model: pm.model.clone(),
            weight: default_pin_weight(i),
            effort,
            prioritize: pm.prioritize,
        });
    }
    Ok(pins)
}

/// The same models in the same order keep their own weights and their place in
/// the file: changing an effort must not change which model is preferred. More models
/// at the end come after them.
fn keep_weights(pins: Vec<Pin>, current: &[crate::config::Entry]) -> Vec<Pin> {
    let preferred = crate::config::by_preference(current);
    let same = preferred.len() <= pins.len()
        && preferred.iter().zip(&pins).all(|(e, p)| e.model == p.model);
    let Some(last) = preferred.last().filter(|_| same) else {
        return pins;
    };
    let added = pins[preferred.len()..].iter().enumerate();
    let added = added.map(|(i, pin)| Pin {
        weight: default_pin_weight(preferred.len() + i)
            .min(last.weight - 1 - i as i32)
            .max(1),
        ..pin.clone()
    });
    let kept = current.iter().filter_map(|e| {
        let pin = pins.iter().find(|p| p.model == e.model)?;
        Some(Pin {
            weight: e.weight,
            ..pin.clone()
        })
    });
    kept.chain(added).collect()
}

fn plan_pins(cfg: &Config, kind: &str, difficulty: &str, models: &[ModelEntry]) -> R<Plan> {
    if !cfg.kind_names().iter().any(|k| k == kind) {
        return Err(no_kind(cfg, kind));
    }
    if difficulty != DEFAULT_DIFFICULTY && !DIFFICULTIES.contains(&difficulty) {
        return Err(format!(
            "{difficulty:?} is not a difficulty; use default, low, medium or ultrahard."
        ));
    }
    let current = cfg.cells.get(kind).and_then(|by| by.get(difficulty));
    let shipped = (current.is_none()).then(|| crate::profiles::shipped_list(cfg, kind));
    let known = current.or(shipped.as_ref().and_then(Option::as_ref));
    let pins = keep_weights(validate_pins(cfg, models)?, known.map_or(&[], |v| v));
    let hardest = if difficulty == DEFAULT_DIFFICULTY {
        "medium"
    } else {
        difficulty
    };
    check_local_pins(cfg, cfg.light_work(kind, hardest), &pins)?;
    if pins.is_empty() {
        let others = cfg
            .cells
            .get(kind)
            .is_some_and(|by| by.keys().any(|d| d != difficulty));
        if !cfg.kinds.contains_key(kind) && !others {
            return Err(format!(
                "Task kind {kind:?} would be left with no tier and no pins; set its tier first."
            ));
        }
    }
    Ok(Plan {
        path: vec!["cells".into(), kind.into(), difficulty.into()],
        leaf: Leaf::Pins(pins),
    })
}

fn normalize_kind_key(raw: &str) -> R<String> {
    if raw.chars().any(|c| c == '/' || c.is_control()) {
        return Err("Task names cannot include '/' or control characters.".to_string());
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Enter a task name.".to_string());
    }
    let mut key = String::with_capacity(trimmed.len());
    let mut in_space = false;
    for c in trimmed.chars() {
        if c == ' ' {
            if !in_space {
                key.push('-');
                in_space = true;
            }
        } else {
            in_space = false;
            for lc in c.to_lowercase() {
                key.push(lc);
            }
        }
    }
    if key.chars().count() > MAX_KIND_CHARS {
        return Err(format!(
            "Task names can be at most {MAX_KIND_CHARS} characters."
        ));
    }
    if !key
        .chars()
        .all(|c| c.is_alphanumeric() || c == '-' || c == '_')
    {
        return Err(
            "Use only letters, numbers, hyphens, spaces, or underscores in a task name."
                .to_string(),
        );
    }
    Ok(key)
}

fn check_description(description: &str) -> R<()> {
    if description.chars().count() > MAX_DESCRIPTION_CHARS {
        return Err(format!(
            "Descriptions can be at most {MAX_DESCRIPTION_CHARS} characters."
        ));
    }
    Ok(())
}

fn plan_add_kind(
    cfg: &Config,
    raw_kind: &str,
    description: &str,
    tier: Option<&str>,
    models: &[ModelEntry],
) -> R<Vec<Plan>> {
    let key = normalize_kind_key(raw_kind)?;
    if cfg.kind_names().iter().any(|k| k == &key) {
        return Err(format!("There is already a task called {key:?}."));
    }
    check_description(description)?;
    if let Some(t) = tier {
        check_tier(t)?;
    } else if models.is_empty() {
        return Err("Pick a minimum tier or at least one model.".to_string());
    }
    let shipped = crate::profiles::shipped_list(cfg, &key).unwrap_or_default();
    let pins = keep_weights(validate_pins(cfg, models)?, &shipped);
    check_local_pins(cfg, tier == Some(TIERS[0]), &pins)?;

    let mut plans = Vec::new();
    if let Some(t) = tier {
        plans.push(Plan {
            path: vec!["kinds".into(), key.clone()],
            leaf: Leaf::Scalar(scalar(t)),
        });
    }
    if !pins.is_empty() {
        plans.push(Plan {
            path: vec!["cells".into(), key.clone(), DEFAULT_DIFFICULTY.into()],
            leaf: Leaf::Pins(pins),
        });
    }
    if !description.trim().is_empty() {
        plans.push(Plan {
            path: vec!["descriptions".into(), key],
            leaf: Leaf::Scalar(scalar(description)),
        });
    }
    Ok(plans)
}

fn check_tier(tier: &str) -> R<()> {
    if TIERS.contains(&tier) {
        Ok(())
    } else {
        Err(format!(
            "{tier:?} is not a tier; use light, standard or frontier."
        ))
    }
}

/// Plain when safe, otherwise double-quoted.
fn scalar(s: &str) -> String {
    let plain = !s.is_empty()
        && s.chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-' | '/'))
        && s.parse::<f64>().is_err()
        && !matches!(
            s.to_ascii_lowercase().as_str(),
            "true" | "false" | "yes" | "no" | "on" | "off" | "null" | "y" | "n" | "inf" | "nan"
        );
    if plain {
        s.to_string()
    } else {
        serde_json::to_string(s).unwrap_or_else(|_| format!("\"{s}\""))
    }
}

// ---------------------------------------------------------------------------
// Scanner: a syntax tree with byte spans.

#[derive(Debug)]
struct Node {
    kind: Kind,
    start: usize,
    end: usize,
}

#[derive(Debug)]
enum Kind {
    /// `start == end` is where a value would go (just after the colon).
    Null,
    Scalar(String),
    Map(MapNode),
    Seq(SeqNode),
}

#[derive(Debug)]
struct MapNode {
    flow: bool,
    col: usize,
    entries: Vec<Entry>,
}

#[derive(Debug)]
struct Entry {
    key: String,
    key_start: usize,
    value: Node,
}

impl Entry {
    fn end(&self) -> usize {
        self.value.end
    }
}

#[derive(Debug)]
struct SeqNode {
    flow: bool,
    col: usize,
    items: Vec<Item>,
}

#[derive(Debug)]
struct Item {
    /// Position of the `-` (block) or of the node (flow).
    start: usize,
    node: Node,
}

struct Parser<'a> {
    s: &'a str,
    b: &'a [u8],
    pos: usize,
}

fn is_ws(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\r' | b'\n')
}

impl<'a> Parser<'a> {
    fn new(s: &'a str) -> Self {
        Self {
            s,
            b: s.as_bytes(),
            pos: 0,
        }
    }

    fn eof(&self) -> bool {
        self.pos >= self.b.len()
    }

    fn peek(&self) -> Option<u8> {
        self.b.get(self.pos).copied()
    }

    fn at_eol(&self, pos: usize) -> bool {
        pos >= self.b.len() || self.b[pos] == b'\n' || self.b[pos] == b'\r'
    }

    fn col(&self, pos: usize) -> usize {
        pos - line_start(self.b, pos)
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t')) {
            self.pos += 1;
        }
    }

    fn skip_trivia(&mut self) {
        while let Some(c) = self.peek() {
            if is_ws(c) {
                self.pos += 1;
            } else if c == b'#' && (self.pos == 0 || is_ws(self.b[self.pos - 1])) {
                while !matches!(self.peek(), None | Some(b'\n')) {
                    self.pos += 1;
                }
            } else {
                break;
            }
        }
    }

    fn is_dash(&self, pos: usize) -> bool {
        self.b.get(pos) == Some(&b'-') && self.b.get(pos + 1).is_none_or(|&c| is_ws(c))
    }

    fn document(mut self) -> R<Node> {
        for line in self.s.lines() {
            if line.trim_end() == "---" || line.trim_end() == "..." {
                return Err(UNSAFE_YAML.into());
            }
        }
        self.skip_trivia();
        if self.eof() {
            return Ok(Node {
                kind: Kind::Null,
                start: self.pos,
                end: self.pos,
            });
        }
        let c = self.col(self.pos);
        let node = self.block_collection(c)?;
        self.skip_trivia();
        if !self.eof() {
            return Err(UNSAFE_YAML.into());
        }
        Ok(node)
    }

    /// Value of a `key:` or `-` whose rest of line is empty.
    fn block_value(&mut self, parent_col: isize, in_map: bool) -> R<Node> {
        let here = self.pos;
        self.skip_trivia();
        if self.eof() {
            return Ok(null_at(here));
        }
        let c = self.col(self.pos) as isize;
        if c > parent_col || (in_map && c == parent_col && self.is_dash(self.pos)) {
            self.block_collection(c as usize)
        } else {
            Ok(null_at(here))
        }
    }

    fn block_collection(&mut self, col: usize) -> R<Node> {
        if self.is_dash(self.pos) {
            self.block_seq(col)
        } else if self.try_key(self.pos).is_some() {
            self.block_map(col)
        } else {
            self.inline()
        }
    }

    fn block_map(&mut self, col: usize) -> R<Node> {
        let start = self.pos;
        let mut entries: Vec<Entry> = Vec::new();
        loop {
            let key_start = self.pos;
            let (key, colon) = self
                .try_key(key_start)
                .ok_or_else(|| UNSAFE_YAML.to_string())?;
            self.pos = colon + 1;
            self.skip_ws();
            let value = if self.at_eol(self.pos) || self.peek() == Some(b'#') {
                self.pos = colon + 1;
                self.block_value(col as isize, true)?
            } else {
                self.inline()?
            };
            entries.push(Entry {
                key,
                key_start,
                value,
            });
            self.skip_trivia();
            if self.eof() {
                break;
            }
            let c = self.col(self.pos);
            if c == col && !self.is_dash(self.pos) {
                continue;
            }
            if c > col {
                return Err(UNSAFE_YAML.into());
            }
            break;
        }
        let end = entries.last().map_or(start, Entry::end);
        Ok(Node {
            kind: Kind::Map(MapNode {
                flow: false,
                col,
                entries,
            }),
            start,
            end,
        })
    }

    fn block_seq(&mut self, col: usize) -> R<Node> {
        let start = self.pos;
        let mut items: Vec<Item> = Vec::new();
        loop {
            let dash = self.pos;
            self.pos += 1;
            self.skip_ws();
            let node = if self.at_eol(self.pos) || self.peek() == Some(b'#') {
                self.pos = dash + 1;
                self.block_value(col as isize, false)?
            } else {
                let c = self.col(self.pos);
                self.block_collection(c)?
            };
            items.push(Item { start: dash, node });
            self.skip_trivia();
            if self.eof() {
                break;
            }
            let c = self.col(self.pos);
            if c == col && self.is_dash(self.pos) {
                continue;
            }
            if c > col {
                return Err(UNSAFE_YAML.into());
            }
            break;
        }
        let end = items.last().map_or(start, |i| i.node.end);
        Ok(Node {
            kind: Kind::Seq(SeqNode {
                flow: false,
                col,
                items,
            }),
            start,
            end,
        })
    }

    /// `key:` at `pos`: returns the key and the colon position.
    fn try_key(&self, pos: usize) -> Option<(String, usize)> {
        let c = *self.b.get(pos)?;
        if matches!(c, b'"' | b'\'') {
            let (key, end) = quoted(self.s, pos).ok()?;
            let mut i = end;
            while matches!(self.b.get(i), Some(b' ' | b'\t')) {
                i += 1;
            }
            if self.b.get(i) == Some(&b':') && self.b.get(i + 1).is_none_or(|&c| is_ws(c)) {
                return Some((key, i));
            }
            return None;
        }
        if matches!(
            c,
            b'{' | b'[' | b'-' | b'?' | b'|' | b'>' | b'&' | b'*' | b'!' | b'#'
        ) {
            if c == b'-' && !self.is_dash(pos) {
                // a plain scalar such as `-x: 1`
            } else {
                return None;
            }
        }
        let mut i = pos;
        while i < self.b.len() {
            match self.b[i] {
                b'\n' => return None,
                b':' if self.b.get(i + 1).is_none_or(|&c| is_ws(c)) => {
                    let key = self.s[pos..i].trim_end();
                    return (!key.is_empty()).then(|| (key.to_string(), i));
                }
                b'#' if i > pos && is_ws(self.b[i - 1]) => return None,
                _ => i += 1,
            }
        }
        None
    }

    /// A value on the same line as its key (or dash): flow collection or scalar.
    fn inline(&mut self) -> R<Node> {
        match self.peek() {
            Some(b'{' | b'[') => self.flow(),
            Some(b'"' | b'\'') => {
                let (v, end) = quoted(self.s, self.pos)?;
                let start = self.pos;
                self.pos = end;
                Ok(Node {
                    kind: Kind::Scalar(v),
                    start,
                    end,
                })
            }
            Some(b'|' | b'>' | b'&' | b'*' | b'!' | b'%' | b'@' | b'`') => Err(UNSAFE_YAML.into()),
            _ => {
                let start = self.pos;
                let mut i = start;
                while i < self.b.len() && !self.at_eol(i) {
                    if self.b[i] == b'#' && i > start && is_ws(self.b[i - 1]) {
                        break;
                    }
                    i += 1;
                }
                let text = self.s[start..i].trim_end();
                self.pos = start + text.len();
                Ok(scalar_node(text, start))
            }
        }
    }

    fn flow(&mut self) -> R<Node> {
        match self.peek() {
            Some(b'{') => self.flow_map(),
            Some(b'[') => self.flow_seq(),
            Some(b'"' | b'\'') => self.inline(),
            Some(b'|' | b'>' | b'&' | b'*' | b'!' | b'%' | b'@' | b'`') => Err(UNSAFE_YAML.into()),
            _ => Ok(self.flow_plain()),
        }
    }

    fn flow_plain(&mut self) -> Node {
        let start = self.pos;
        let mut i = start;
        while i < self.b.len() {
            let c = self.b[i];
            let next_ws = self
                .b
                .get(i + 1)
                .is_none_or(|&n| is_ws(n) || matches!(n, b',' | b'}' | b']'));
            if matches!(c, b',' | b'}' | b']' | b'\n' | b'\r')
                || (c == b':' && next_ws)
                || (c == b'#' && i > start && is_ws(self.b[i - 1]))
            {
                break;
            }
            i += 1;
        }
        let text = self.s[start..i].trim_end();
        self.pos = start + text.len();
        scalar_node(text, start)
    }

    fn flow_map(&mut self) -> R<Node> {
        let start = self.pos;
        self.pos += 1;
        let mut entries = Vec::new();
        loop {
            self.skip_trivia();
            match self.peek() {
                None => return Err(UNSAFE_YAML.into()),
                Some(b'}') => {
                    self.pos += 1;
                    break;
                }
                _ => {}
            }
            let key_start = self.pos;
            let kn = self.flow()?;
            let Kind::Scalar(key) = kn.kind else {
                return Err(UNSAFE_YAML.into());
            };
            self.skip_trivia();
            let value = if self.peek() == Some(b':') {
                let colon = self.pos;
                self.pos += 1;
                self.skip_trivia();
                if matches!(self.peek(), Some(b',' | b'}')) {
                    null_at(colon + 1)
                } else {
                    self.flow()?
                }
            } else {
                null_at(kn.end)
            };
            entries.push(Entry {
                key,
                key_start,
                value,
            });
            self.skip_trivia();
            if self.peek() == Some(b',') {
                self.pos += 1;
            }
        }
        Ok(Node {
            kind: Kind::Map(MapNode {
                flow: true,
                col: 0,
                entries,
            }),
            start,
            end: self.pos,
        })
    }

    fn flow_seq(&mut self) -> R<Node> {
        let start = self.pos;
        self.pos += 1;
        let mut items = Vec::new();
        loop {
            self.skip_trivia();
            match self.peek() {
                None => return Err(UNSAFE_YAML.into()),
                Some(b']') => {
                    self.pos += 1;
                    break;
                }
                _ => {}
            }
            let istart = self.pos;
            let node = self.flow()?;
            items.push(Item {
                start: istart,
                node,
            });
            self.skip_trivia();
            if self.peek() == Some(b',') {
                self.pos += 1;
            }
        }
        Ok(Node {
            kind: Kind::Seq(SeqNode {
                flow: true,
                col: 0,
                items,
            }),
            start,
            end: self.pos,
        })
    }
}

fn null_at(pos: usize) -> Node {
    Node {
        kind: Kind::Null,
        start: pos,
        end: pos,
    }
}

fn scalar_node(text: &str, start: usize) -> Node {
    Node {
        kind: Kind::Scalar(text.to_string()),
        start,
        end: start + text.len(),
    }
}

/// Quoted scalar starting at `pos`; returns its value and the end offset.
fn quoted(s: &str, pos: usize) -> R<(String, usize)> {
    let b = s.as_bytes();
    let q = b[pos];
    let mut i = pos + 1;
    let mut out = String::new();
    let mut seg = i;
    while i < b.len() {
        if q == b'"' && b[i] == b'\\' {
            i += 2;
            continue;
        }
        if b[i] == q {
            if q == b'\'' && b.get(i + 1) == Some(&q) {
                out.push_str(&s[seg..=i]);
                i += 2;
                seg = i;
                continue;
            }
            out.push_str(&s[seg..i]);
            if q == b'"' {
                out = out.replace("\\\"", "\"").replace("\\\\", "\\");
            }
            return Ok((out, i + 1));
        }
        i += 1;
    }
    Err(UNSAFE_YAML.into())
}

fn line_start(b: &[u8], pos: usize) -> usize {
    b[..pos.min(b.len())]
        .iter()
        .rposition(|&c| c == b'\n')
        .map_or(0, |i| i + 1)
}

/// End of the line's content (before `\r\n` / `\n`).
fn content_end(b: &[u8], pos: usize) -> usize {
    let mut i = pos;
    while i < b.len() && b[i] != b'\n' && b[i] != b'\r' {
        i += 1;
    }
    i
}

/// Offset just past the line's newline (or the end of the text).
fn after_line(b: &[u8], pos: usize) -> usize {
    let e = content_end(b, pos);
    if e < b.len() {
        if b[e] == b'\r' && b.get(e + 1) == Some(&b'\n') {
            e + 2
        } else {
            e + 1
        }
    } else {
        e
    }
}

// ---------------------------------------------------------------------------
// Splices.

#[derive(Debug, Clone)]
struct Splice {
    start: usize,
    end: usize,
    text: String,
}

fn apply_splices(text: &str, mut splices: Vec<Splice>) -> R<String> {
    splices.sort_by_key(|s| (s.start, s.end));
    let mut merged: Vec<Splice> = Vec::new();
    for s in splices {
        match merged.last_mut() {
            Some(prev) if prev.start == s.start && prev.end == prev.start && s.end == s.start => {
                prev.text.push_str(&s.text);
            }
            Some(prev) if s.start < prev.end && prev.text.is_empty() && s.text.is_empty() => {
                prev.end = prev.end.max(s.end);
            }
            Some(prev) if s.start < prev.end => return Err(NOT_SAFE.into()),
            _ => merged.push(s),
        }
    }
    let mut out = String::with_capacity(text.len() + 64);
    let mut at = 0;
    for s in &merged {
        out.push_str(&text[at..s.start]);
        out.push_str(&s.text);
        at = s.end;
    }
    out.push_str(&text[at..]);
    Ok(out)
}

// ---------------------------------------------------------------------------
// Editor.

struct Doc<'a> {
    text: &'a str,
    b: &'a [u8],
    root: Node,
    eol: &'static str,
    step: usize,
}

type Chain<'n> = Vec<(&'n MapNode, usize)>;

enum Walk<'n> {
    Found(&'n Node, Chain<'n>),
    /// `parent` has no `path[depth]`.
    Missing(&'n Node, usize, Chain<'n>),
}

fn walk<'n>(root: &'n Node, path: &[String]) -> Walk<'n> {
    let mut cur = root;
    let mut chain: Chain = Vec::new();
    for (i, seg) in path.iter().enumerate() {
        match &cur.kind {
            Kind::Map(m) => match m.entries.iter().position(|e| &e.key == seg) {
                Some(idx) => {
                    chain.push((m, idx));
                    cur = &m.entries[idx].value;
                }
                None => return Walk::Missing(cur, i, chain),
            },
            _ => return Walk::Missing(cur, i, chain),
        }
    }
    Walk::Found(cur, chain)
}

impl<'a> Doc<'a> {
    fn parse(text: &'a str) -> R<Self> {
        let root = Parser::new(text).document()?;
        let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
        let mut step = 2;
        if let Kind::Map(m) = &root.kind {
            for e in &m.entries {
                if let Kind::Map(c) = &e.value.kind
                    && !c.flow
                    && c.col > m.col
                {
                    step = c.col - m.col;
                    break;
                }
            }
        }
        Ok(Self {
            text,
            b: text.as_bytes(),
            root,
            eol,
            step,
        })
    }

    fn splices(&self, plan: &Plan) -> R<Vec<Splice>> {
        match &plan.leaf {
            Leaf::Remove => self.remove(&plan.path),
            Leaf::Pins(p) if p.is_empty() => self.remove(&plan.path),
            Leaf::Entries(es) if es.is_empty() => {
                self.set(&plan.path, &Leaf::FlowYaml("[]".to_string()))
            }
            leaf => self.set(&plan.path, leaf),
        }
    }

    fn sp(start: usize, end: usize, text: impl Into<String>) -> Splice {
        Splice {
            start,
            end,
            text: text.into(),
        }
    }

    /// Insert whole `lines` after the line containing `pos`.
    fn insert_after_line(&self, pos: usize, lines: &[String]) -> Splice {
        let after = after_line(self.b, pos);
        let has_newline = after > content_end(self.b, pos);
        if has_newline {
            let text: String = lines.iter().map(|l| format!("{l}{}", self.eol)).collect();
            Self::sp(after, after, text)
        } else {
            let text: String = lines.iter().map(|l| format!("{}{l}", self.eol)).collect();
            Self::sp(after, after, text)
        }
    }

    fn append_at_eof(&self, lines: &[String]) -> Splice {
        let len = self.b.len();
        if len == 0 || self.b[len - 1] == b'\n' {
            let text: String = lines.iter().map(|l| format!("{l}{}", self.eol)).collect();
            Self::sp(len, len, text)
        } else {
            let text: String = lines.iter().map(|l| format!("{}{l}", self.eol)).collect();
            Self::sp(len, len, text)
        }
    }

    fn block_lines(&self, rest: &[String], leaf: &Leaf, indent: usize) -> Vec<String> {
        let mut out = Vec::new();
        for (i, seg) in rest.iter().enumerate() {
            let pad = " ".repeat(indent + i * self.step);
            let last = i + 1 == rest.len();
            match (last, leaf) {
                (true, Leaf::Scalar(t) | Leaf::FlowYaml(t)) => {
                    out.push(format!("{pad}{}: {t}", scalar(seg)));
                }
                (true, Leaf::Entries(es)) if es.is_empty() => {
                    out.push(format!("{pad}{}: []", scalar(seg)));
                }
                _ => out.push(format!("{pad}{}:", scalar(seg))),
            }
        }
        let pad = " ".repeat(indent + rest.len() * self.step);
        match leaf {
            Leaf::Pins(pins) => {
                for p in pins {
                    out.push(format!("{pad}- {}", p.flow()));
                }
            }
            Leaf::Entries(entries) => {
                for e in entries {
                    out.push(format!("{pad}- {}", entry_flow(e)));
                }
            }
            _ => {}
        }
        out
    }

    fn flow_text(rest: &[String], leaf: &Leaf) -> String {
        match rest.split_first() {
            None => match leaf {
                Leaf::Scalar(t) | Leaf::FlowYaml(t) => t.clone(),
                Leaf::Pins(p) => format!(
                    "[{}]",
                    p.iter().map(Pin::flow).collect::<Vec<_>>().join(", ")
                ),
                Leaf::Entries(es) => format!(
                    "[{}]",
                    es.iter().map(entry_flow).collect::<Vec<_>>().join(", ")
                ),
                Leaf::Remove => String::new(),
            },
            Some((k, tail)) => format!("{{{}: {}}}", scalar(k), Self::flow_text(tail, leaf)),
        }
    }

    fn set(&self, path: &[String], leaf: &Leaf) -> R<Vec<Splice>> {
        match walk(&self.root, path) {
            Walk::Found(node, chain) => self.replace(node, &chain, leaf),
            Walk::Missing(parent, depth, chain) => self.insert(parent, depth, &chain, path, leaf),
        }
    }

    fn parent_colon_after(&self, chain: &Chain) -> R<usize> {
        let Some((map, idx)) = chain.last() else {
            return Err(UNSAFE_YAML.into());
        };
        let key_start = map.entries[*idx].key_start;
        let (_, colon) = Parser::new(self.text)
            .try_key(key_start)
            .ok_or_else(|| UNSAFE_YAML.to_string())?;
        Ok(colon + 1)
    }

    fn replace(&self, node: &Node, chain: &Chain, leaf: &Leaf) -> R<Vec<Splice>> {
        let in_flow = chain.last().is_none_or(|(m, _)| m.flow);
        match (leaf, &node.kind) {
            (Leaf::Scalar(t), Kind::Scalar(_)) => Ok(vec![Self::sp(node.start, node.end, t)]),
            (Leaf::Scalar(t), Kind::Null) => {
                Ok(vec![Self::sp(node.start, node.start, format!(" {t}"))])
            }
            (Leaf::FlowYaml(t), Kind::Scalar(_)) => Ok(vec![Self::sp(node.start, node.end, t)]),
            (Leaf::FlowYaml(t), Kind::Null) => {
                Ok(vec![Self::sp(node.start, node.start, format!(" {t}"))])
            }
            (Leaf::FlowYaml(t), Kind::Seq(seq)) if seq.flow => {
                Ok(vec![Self::sp(node.start, node.end, t)])
            }
            (Leaf::FlowYaml(t), Kind::Map(map)) if map.flow => {
                Ok(vec![Self::sp(node.start, node.end, t)])
            }
            (Leaf::FlowYaml(t), Kind::Seq(seq)) => {
                let after_colon = self.parent_colon_after(chain)?;
                let mut out = vec![Self::sp(after_colon, after_colon, format!(" {t}"))];
                if let Some(first) = seq.items.first() {
                    out.push(self.delete_lines(first.start, node.end));
                }
                Ok(out)
            }
            (Leaf::FlowYaml(t), Kind::Map(map)) => {
                let after_colon = self.parent_colon_after(chain)?;
                let mut out = vec![Self::sp(after_colon, after_colon, format!(" {t}"))];
                if let Some(first) = map.entries.first() {
                    out.push(self.delete_lines(first.key_start, node.end));
                }
                Ok(out)
            }
            (Leaf::Pins(pins), Kind::Seq(seq)) if seq.flow => Ok(Self::change_in_place(seq, pins)
                .unwrap_or_else(|| {
                    vec![Self::sp(
                        node.start,
                        node.end,
                        Self::flow_text(&[], &Leaf::Pins(pins.clone())),
                    )]
                })),
            (Leaf::Pins(pins), Kind::Seq(seq)) => self.replace_block_seq(seq, node, pins),
            (Leaf::Pins(pins), Kind::Null) => {
                if in_flow {
                    return Ok(vec![Self::sp(
                        node.start,
                        node.start,
                        format!(" {}", Self::flow_text(&[], &Leaf::Pins(pins.clone()))),
                    )]);
                }
                let key_col = chain.last().map_or(0, |(m, _)| m.col);
                let pad = " ".repeat(key_col + self.step);
                let lines: Vec<String> = pins
                    .iter()
                    .map(|p| format!("{pad}- {}", p.flow()))
                    .collect();
                Ok(vec![self.insert_after_line(node.start, &lines)])
            }
            (Leaf::Entries(entries), Kind::Seq(seq)) if seq.flow => Ok(vec![Self::sp(
                node.start,
                node.end,
                Self::flow_text(&[], &Leaf::Entries(entries.clone())),
            )]),
            (Leaf::Entries(entries), Kind::Seq(seq)) => {
                self.replace_block_entries_seq(seq, node, entries)
            }
            (Leaf::Entries(entries), Kind::Null) => {
                if in_flow {
                    return Ok(vec![Self::sp(
                        node.start,
                        node.start,
                        format!(" {}", Self::flow_text(&[], &Leaf::Entries(entries.clone()))),
                    )]);
                }
                let key_col = chain.last().map_or(0, |(m, _)| m.col);
                let pad = " ".repeat(key_col + self.step);
                let lines: Vec<String> = entries
                    .iter()
                    .map(|e| format!("{pad}- {}", entry_flow(e)))
                    .collect();
                Ok(vec![self.insert_after_line(node.start, &lines)])
            }
            _ => Err(UNSAFE_YAML.into()),
        }
    }

    fn change_in_place(seq: &SeqNode, pins: &[Pin]) -> Option<Vec<Splice>> {
        if seq.items.len() != pins.len() {
            return None;
        }
        let mut out = Vec::new();
        for (item, pin) in seq.items.iter().zip(pins) {
            let old = pin_of_node(&item.node)?;
            if old.model != pin.model {
                return None;
            }
            if old != *pin {
                out.push(Self::sp(item.node.start, item.node.end, pin.flow()));
            }
        }
        Some(out)
    }

    fn replace_block_seq(&self, seq: &SeqNode, node: &Node, pins: &[Pin]) -> R<Vec<Splice>> {
        if let Some(out) = Self::change_in_place(seq, pins) {
            return Ok(out);
        }
        let old: Vec<Option<Pin>> = seq.items.iter().map(|i| pin_of_node(&i.node)).collect();
        let matched = match_items(&old, pins);
        let mut out = Vec::new();
        let kept: Vec<bool> = {
            let mut k = vec![false; seq.items.len()];
            for m in matched.iter().flatten() {
                k[*m] = true;
            }
            k
        };
        for (i, item) in seq.items.iter().enumerate() {
            if !kept[i] {
                out.push(self.delete_lines(item.start, item.node.end));
            }
        }
        let pad = " ".repeat(seq.col);
        let mut pending: Vec<String> = Vec::new();
        for (j, pin) in pins.iter().enumerate() {
            match matched[j] {
                None => pending.push(format!("{pad}- {}", pin.flow())),
                Some(i) => {
                    if !pending.is_empty() {
                        let at = line_start(self.b, seq.items[i].start);
                        let text: String = pending
                            .drain(..)
                            .map(|l| format!("{l}{}", self.eol))
                            .collect();
                        out.push(Self::sp(at, at, text));
                    }
                }
            }
        }
        if !pending.is_empty() {
            let last = seq.items.last().map_or(node.end, |i| i.node.end);
            out.push(self.insert_after_line(last, &pending));
        }
        Ok(out)
    }

    fn replace_block_entries_seq(
        &self,
        seq: &SeqNode,
        node: &Node,
        entries: &[ModelEntry],
    ) -> R<Vec<Splice>> {
        let old: Vec<Option<ModelEntry>> =
            seq.items.iter().map(|i| entry_of_node(&i.node)).collect();
        let matched = match_items(&old, entries);
        let mut out = Vec::new();
        let kept: Vec<bool> = {
            let mut k = vec![false; seq.items.len()];
            for m in matched.iter().flatten() {
                k[*m] = true;
            }
            k
        };
        for (i, item) in seq.items.iter().enumerate() {
            if !kept[i] {
                out.push(self.delete_lines(item.start, item.node.end));
            }
        }
        let pad = " ".repeat(seq.col);
        let mut pending: Vec<String> = Vec::new();
        for (j, entry) in entries.iter().enumerate() {
            match matched[j] {
                None => pending.push(format!("{pad}- {}", entry_flow(entry))),
                Some(i) => {
                    if !pending.is_empty() {
                        let at = line_start(self.b, seq.items[i].start);
                        let text: String = pending
                            .drain(..)
                            .map(|l| format!("{l}{}", self.eol))
                            .collect();
                        out.push(Self::sp(at, at, text));
                    }
                }
            }
        }
        if !pending.is_empty() {
            let last = seq.items.last().map_or(node.end, |i| i.node.end);
            out.push(self.insert_after_line(last, &pending));
        }
        Ok(out)
    }

    /// Delete the whole lines from the one holding `start` to the one holding `end`.
    fn delete_lines(&self, start: usize, end: usize) -> Splice {
        let from = line_start(self.b, start);
        let to = after_line(self.b, end.saturating_sub(1).max(start));
        let mut from = from;
        if to == self.b.len() && (to == 0 || self.b[to - 1] != b'\n') && from > 0 {
            from -= if from >= 2 && self.b[from - 2] == b'\r' {
                2
            } else {
                1
            };
        }
        Self::sp(from, to, "")
    }

    fn insert(
        &self,
        parent: &Node,
        depth: usize,
        chain: &Chain,
        path: &[String],
        leaf: &Leaf,
    ) -> R<Vec<Splice>> {
        let rest = &path[depth..];
        let is_root = std::ptr::eq(parent, &self.root);
        match &parent.kind {
            Kind::Map(m) if m.flow => {
                let entry = format!(
                    "{}: {}",
                    scalar(&rest[0]),
                    Self::flow_text(&rest[1..], leaf)
                );
                Ok(vec![match m.entries.last() {
                    Some(last) => Self::sp(last.end(), last.end(), format!(", {entry}")),
                    None => Self::sp(parent.start, parent.end, format!("{{{entry}}}")),
                }])
            }
            Kind::Map(m) => {
                let lines = self.block_lines(rest, leaf, m.col);
                if is_root {
                    Ok(vec![self.append_at_eof(&lines)])
                } else {
                    let last = m.entries.last().map_or(parent.end, Entry::end);
                    Ok(vec![self.insert_after_line(last, &lines)])
                }
            }
            Kind::Null if is_root => Ok(vec![self.append_at_eof(&self.block_lines(rest, leaf, 0))]),
            Kind::Null => {
                let Some((m, _)) = chain.last() else {
                    return Err(UNSAFE_YAML.into());
                };
                if m.flow {
                    let text = format!(" {}", Self::flow_text(rest, leaf));
                    return Ok(vec![Self::sp(parent.start, parent.start, text)]);
                }
                let lines = self.block_lines(rest, leaf, m.col + self.step);
                Ok(vec![self.insert_after_line(parent.start, &lines)])
            }
            _ => Err(UNSAFE_YAML.into()),
        }
    }

    fn remove(&self, path: &[String]) -> R<Vec<Splice>> {
        let Walk::Found(_, chain) = walk(&self.root, path) else {
            return Ok(Vec::new());
        };
        let mut j = chain.len() - 1;
        while j > 0 && chain[j].0.entries.len() == 1 {
            j -= 1;
        }
        let (map, idx) = chain[j];
        let e = &map.entries[idx];
        if !map.flow {
            let ls = line_start(self.b, e.key_start);
            if !self.text[ls..e.key_start].trim().is_empty() {
                return Err(UNSAFE_YAML.into());
            }
            return Ok(vec![
                self.delete_lines(e.key_start, e.end().max(e.key_start + 1)),
            ]);
        }
        let n = map.entries.len();
        let own_end = e.end().max(e.key_start);
        Ok(vec![if n == 1 {
            let (open, close) = self.flow_span(e.key_start, own_end)?;
            Self::sp(open, close, "{}")
        } else if idx + 1 < n {
            Self::sp(e.key_start, map.entries[idx + 1].key_start, "")
        } else {
            Self::sp(map.entries[idx - 1].end(), own_end, "")
        }])
    }

    fn flow_span(&self, a: usize, b: usize) -> R<(usize, usize)> {
        let open = self.b[..a]
            .iter()
            .rposition(|&c| c == b'{')
            .ok_or_else(|| UNSAFE_YAML.to_string())?;
        let close = self.b[b..]
            .iter()
            .position(|&c| c == b'}')
            .ok_or_else(|| UNSAFE_YAML.to_string())?;
        Ok((open, b + close + 1))
    }
}

fn pin_of_node(node: &Node) -> Option<Pin> {
    let Kind::Map(m) = &node.kind else {
        return None;
    };
    let get = |k: &str| -> Option<String> {
        match &m.entries.iter().find(|e| e.key == k)?.value.kind {
            Kind::Scalar(s) => Some(s.clone()),
            _ => None,
        }
    };
    Some(Pin {
        model: get("model")?,
        weight: get("weight")?.parse().ok()?,
        effort: get("effort")?,
        prioritize: get("prioritize").is_some_and(|on| on == "true"),
    })
}

fn entry_of_node(node: &Node) -> Option<ModelEntry> {
    let Kind::Map(m) = &node.kind else {
        return None;
    };
    let get = |k: &str| -> Option<String> {
        match &m.entries.iter().find(|e| e.key == k)?.value.kind {
            Kind::Scalar(s) => Some(s.clone()),
            _ => None,
        }
    };
    Some(ModelEntry {
        model: get("model")?,
        effort: get("effort")?,
        prioritize: get("prioritize").is_some_and(|on| on == "true"),
    })
}

fn pin_of_value(v: &Value) -> Option<Pin> {
    let m = v.as_mapping()?;
    let get = |k: &str| m.get(k);
    Some(Pin {
        model: get("model")?.as_str()?.to_string(),
        weight: i32::try_from(get("weight")?.as_i64()?).ok()?,
        effort: get("effort")?.as_str()?.to_string(),
        prioritize: get("prioritize").and_then(Value::as_bool).unwrap_or(false),
    })
}

fn entry_of_value(v: &Value) -> Option<ModelEntry> {
    let m = v.as_mapping()?;
    Some(ModelEntry {
        model: m.get("model")?.as_str()?.to_string(),
        effort: m.get("effort")?.as_str()?.to_string(),
        prioritize: (m.get("prioritize").and_then(Value::as_bool)).unwrap_or(false),
    })
}

fn match_items<T: PartialEq>(old: &[Option<T>], new: &[T]) -> Vec<Option<usize>> {
    let mut next = 0;
    new.iter()
        .map(|p| {
            let found = (next..old.len()).find(|&i| old[i].as_ref() == Some(p));
            if let Some(i) = found {
                next = i + 1;
            }
            found
        })
        .collect()
}

// ---------------------------------------------------------------------------
// The independent check: the same change applied to the parsed old value.

fn apply_expected(v: &mut Value, plan: &Plan) -> R<()> {
    match &plan.leaf {
        Leaf::Remove => value_remove(v, &plan.path),
        Leaf::Scalar(t) | Leaf::FlowYaml(t) => {
            let leaf: Value = serde_yaml_ng::from_str(t).map_err(|_| NOT_SAFE.to_string())?;
            value_set(v, &plan.path, leaf);
        }
        Leaf::Pins(pins) if pins.is_empty() => value_remove(v, &plan.path),
        Leaf::Pins(pins) => {
            let old_items: Vec<Value> = path_get(v, &plan.path)
                .and_then(|s| s.as_sequence().cloned())
                .unwrap_or_default();
            let old_pins: Vec<Option<Pin>> = old_items.iter().map(pin_of_value).collect();
            let matched = match_items(&old_pins, pins);
            let items = pins
                .iter()
                .zip(matched)
                .map(|(p, m)| match m {
                    Some(i) => old_items[i].clone(),
                    None => {
                        let mut mp = Mapping::new();
                        mp.insert("model".into(), p.model.clone().into());
                        mp.insert("weight".into(), i64::from(p.weight).into());
                        mp.insert("effort".into(), p.effort.clone().into());
                        if p.prioritize {
                            mp.insert("prioritize".into(), true.into());
                        }
                        Value::Mapping(mp)
                    }
                })
                .collect();
            value_set(v, &plan.path, Value::Sequence(items));
        }
        Leaf::Entries(entries) => {
            let old_items: Vec<Value> = path_get(v, &plan.path)
                .and_then(|s| s.as_sequence().cloned())
                .unwrap_or_default();
            let old_entries: Vec<Option<ModelEntry>> =
                old_items.iter().map(entry_of_value).collect();
            let matched = match_items(&old_entries, entries);
            let items = entries
                .iter()
                .zip(matched)
                .map(|(e, m)| match m {
                    Some(i) => old_items[i].clone(),
                    None => {
                        let mut mp = Mapping::new();
                        mp.insert("model".into(), e.model.clone().into());
                        mp.insert("effort".into(), e.effort.clone().into());
                        if e.prioritize {
                            mp.insert("prioritize".into(), true.into());
                        }
                        Value::Mapping(mp)
                    }
                })
                .collect();
            value_set(v, &plan.path, Value::Sequence(items));
        }
    }
    Ok(())
}

fn expected_value(old: &Value, plans: &[Plan]) -> R<Value> {
    let mut v = old.clone();
    for plan in plans {
        apply_expected(&mut v, plan)?;
    }
    Ok(v)
}

fn path_get<'v>(v: &'v Value, path: &[String]) -> Option<&'v Value> {
    path.iter()
        .try_fold(v, |cur, seg| cur.as_mapping()?.get(seg.as_str()))
}

fn value_set(v: &mut Value, path: &[String], leaf: Value) {
    let Some((head, tail)) = path.split_first() else {
        *v = leaf;
        return;
    };
    if !v.is_mapping() {
        *v = Value::Mapping(Mapping::new());
    }
    let Value::Mapping(m) = v else { return };
    let slot = m.entry(Value::String(head.clone())).or_insert(Value::Null);
    value_set(slot, tail, leaf);
}

fn value_remove(v: &mut Value, path: &[String]) {
    let Some((head, tail)) = path.split_first() else {
        return;
    };
    let Value::Mapping(m) = v else { return };
    if tail.is_empty() {
        m.remove(head.as_str());
        return;
    }
    let emptied = match m.get_mut(head.as_str()) {
        Some(child) => {
            value_remove(child, tail);
            child.as_mapping().is_some_and(Mapping::is_empty)
        }
        None => false,
    };
    if emptied {
        m.remove(head.as_str());
    }
}

// ---------------------------------------------------------------------------
// Pure text pipeline.

/// The first validation problem as one sentence.
fn sentence(e: &crate::config::ConfigError) -> String {
    use crate::config::ConfigError;
    let first = match e {
        ConfigError::Invalid { msg, .. } => msg
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && *l != "invalid:")
            .unwrap_or("it is not valid")
            .to_string(),
        ConfigError::Parse { source, .. } => format!("it is not valid YAML ({source})"),
        other => other.to_string(),
    };
    let first = first.replace('\n', " ");
    let first = first.trim_end_matches('.');
    format!("{first}.")
}

/// Safety net: the new tree must be the old tree plus exactly these changes.
fn verify_plans(old_text: &str, new_text: &str, plans: &[Plan]) -> R<()> {
    let old_v: Value = serde_yaml_ng::from_str(old_text).map_err(|_| NOT_SAFE.to_string())?;
    let new_v: Value = serde_yaml_ng::from_str(new_text).map_err(|_| NOT_SAFE.to_string())?;
    if new_v == expected_value(&old_v, plans)? {
        Ok(())
    } else {
        Err(NOT_SAFE.into())
    }
}

#[cfg(test)]
fn verify(old_text: &str, new_text: &str, plan: &Plan) -> R<()> {
    verify_plans(old_text, new_text, std::slice::from_ref(plan))
}

/// Compute the new text for `edit`; `Ok(None)` when nothing would change.
fn edit_text(text: &str, edit: &ConfigEdit) -> R<Option<String>> {
    match edit {
        ConfigEdit::AdoptModel { update } => adopt_text(text, model_update(update)?, edit),
        ConfigEdit::AddProvider { provider, .. } if !providers::is_local(provider) => {
            add_provider_text(text, provider, edit)
        }
        _ => planned_text(text, edit),
    }
}

/// The provider first, then each of its models with its places in the levels, and
/// last its places in the lists that tasks have of their own.
fn add_provider_text(text: &str, provider: &str, edit: &ConfigEdit) -> R<Option<String>> {
    let Some(mut now) = planned_text(text, edit)? else {
        return Ok(None);
    };
    let had = Config::from_yaml(text, "config").map_err(|e| sentence(&e))?;
    if had.providers.contains_key(provider) {
        return Ok(Some(now)); // only switched on: its models are the user's by now
    }
    let more = more_providers();
    for (id, new) in more.models.iter().filter(|(_, m)| m.provider == provider) {
        let levels = (TIERS.iter())
            .flat_map(|&level| more.levels[level].iter().map(move |e| (level, e)))
            .filter(|(_, e)| e.model == *id)
            .map(|(level, e)| LevelPlacement {
                level: level.to_string(),
                effort: e.effort.clone(),
            })
            .collect();
        now = planned_text(&now, &add_model(new, levels))?.unwrap_or(now);
    }
    // The provider works without these places, so a list that cannot be edited safely,
    // such as one with settings of a newer version, stays as it is.
    let pinned = text_with(&now, &|cfg, _| Ok(plan_added_pins(cfg, more, provider)));
    Ok(Some(pinned.ok().flatten().unwrap_or(now)))
}

/// An added backup goes to the end of the lists it has a place in. The user's own
/// weights stay, and a list that is not there is not made.
fn plan_added_pins(cfg: &Config, more: &Config, provider: &str) -> Vec<Plan> {
    let of = |e: &crate::config::Entry| cfg.models[&e.model].provider.as_str();
    let mut plans = Vec::new();
    for (kind, by) in &more.cells {
        for (difficulty, added) in by {
            let Some(current) = cfg.cells.get(kind).and_then(|by| by.get(difficulty)) else {
                continue;
            };
            // A main provider that the list leaves out stands in when the others are
            // not in use. A backup in the list would get the work before it, also when
            // that provider is switched on again later.
            let left_out = (cfg.providers.keys())
                .filter(|p| providers::is_main(p))
                .any(|p| !current.iter().any(|e| of(e) == p));
            if left_out {
                continue;
            }
            let mut pins: Vec<Pin> = current.iter().map(Pin::of).collect();
            for e in added {
                let theirs = more.models[&e.model].provider == provider;
                if theirs && pins.len() < MAX_PINS && !pins.iter().any(|p| p.model == e.model) {
                    let last = pins
                        .iter()
                        .map(|p| p.weight)
                        .min()
                        .unwrap_or(default_pin_weight(0));
                    pins.push(Pin {
                        weight: (last - 1).max(1),
                        ..Pin::of(e)
                    });
                }
            }
            if pins.len() > current.len() {
                plans.push(Plan {
                    path: vec!["cells".into(), kind.clone(), difficulty.clone()],
                    leaf: Leaf::Pins(pins),
                });
            }
        }
    }
    plans
}

/// Adds a model as Swarmyard's own files describe it.
fn add_model(new: &ModelConfig, levels: Vec<LevelPlacement>) -> ConfigEdit {
    ConfigEdit::AddModel {
        name: new.name.clone(),
        provider: new.provider.clone(),
        cli_model_id: new.cli_model_id.clone(),
        efforts: new.efforts.clone(),
        quotas: Some(new.quotas.clone()),
        model_use: Some(new.model_use.as_str().to_string()),
        levels,
    }
}

/// The new model first, then its places, then the old one goes if nothing uses
/// it: each step plans on what the one before it wrote.
fn adopt_text(text: &str, update: &ModelUpdate, edit: &ConfigEdit) -> R<Option<String>> {
    let read = |text: &str| Config::from_yaml(text, "config").map_err(|e| sentence(&e));
    let before = read(text)?;
    if update.changes(&before).is_empty() {
        return Ok(None);
    }
    let mut now = text.to_string();
    let mut step = |edit: &ConfigEdit| -> R<Config> {
        if let Some(new) = planned_text(&now, edit)? {
            now = new;
        }
        read(&now)
    };
    let new = update.new_model();
    match adopted(&before, update) {
        None => {
            step(&add_model(new, Vec::new()))?;
        }
        Some((id, theirs)) => {
            let mut efforts = theirs.efforts.clone();
            efforts.extend(new.efforts.iter().cloned());
            efforts.sort_by_key(|e| KNOWN_EFFORTS.iter().position(|k| k == e));
            efforts.dedup();
            if efforts != theirs.efforts {
                step(&ConfigEdit::EditModel {
                    model: id.clone(),
                    name: None,
                    cli_model_id: None,
                    efforts: Some(efforts),
                    quotas: None,
                    model_use: None,
                })?;
            }
        }
    }
    let after = step(edit)?;
    for (id, old) in &before.models {
        let replaced = old.provider == new.provider
            && update
                .replaces
                .iter()
                .any(|r| r.cli_model_id == old.cli_model_id);
        if replaced && !after.uses_model(id) {
            step(&ConfigEdit::RemoveModel { model: id.clone() })?;
        }
    }
    Ok((now != text).then_some(now))
}

fn planned_text(text: &str, edit: &ConfigEdit) -> R<Option<String>> {
    text_with(text, &|cfg, raw| plan(edit, cfg, raw))
}

/// The text with the changes `plans_for` finds for it; `None` when there are none.
fn text_with(text: &str, plans_for: &dyn Fn(&Config, &Value) -> R<Vec<Plan>>) -> R<Option<String>> {
    let old_cfg = Config::from_yaml(text, "config").map_err(|e| {
        format!(
            "The config file has a problem, so nothing was changed: {}",
            sentence(&e)
        )
    })?;
    let raw_v: Value = serde_yaml_ng::from_str(text).map_err(|_| UNSAFE_YAML.to_string())?;
    let plans = plans_for(&old_cfg, &raw_v)?;
    let mut new_text = text.to_string();
    for p in &plans {
        let doc = Doc::parse(&new_text)?;
        let splices = doc.splices(p)?;
        new_text = apply_splices(&new_text, splices)?;
    }
    if new_text == text {
        return Ok(None);
    }
    verify_plans(text, &new_text, &plans)?;
    let new_cfg = Config::from_yaml(&new_text, "config")
        .map_err(|e| format!("That change was not saved: {}", sentence(&e)))?;
    // Writing an entry anew would drop what a newer version keeps in it.
    let (had, has) = (old_cfg.unknown_settings(), new_cfg.unknown_settings());
    if has.len() < had.len() {
        return Err(format!(
            "That change was not saved: it would remove settings this version of Swarmyard does not know ({}). Update Swarmyard with `swarmyard update`, or correct them in the config file, and try again.",
            had.join(", ")
        ));
    }
    Ok(Some(new_text))
}

/// Writes a file of an older form in today's form, once, when the server starts.
/// The old one stays beside it. What it says does not change, or nothing is
/// written: such a file can be read either way.
///
/// Like `adopt_automatic_chooser`, only the server does this, and only a week after
/// this version first ran: a session of an old version may not read today's form.
pub fn upgrade_form(path: &Path, store: &Store, now: Timestamp) {
    match old_sessions_ended("current-form-seen", store, now) {
        Ok(true) => {}
        Ok(false) => return,
        Err(err) => return eprintln!("swarmyard: the config file keeps its form: {err}"),
    }
    match try_upgrade_form(path) {
        Ok(None) => {}
        Ok(Some(old)) => eprintln!(
            "swarmyard: the config file now has the current form; the old one is {}",
            old.display()
        ),
        Err(err) => eprintln!("swarmyard: the config file keeps its older form: {err}"),
    }
}

fn try_upgrade_form(path: &Path) -> R<Option<PathBuf>> {
    let target = resolve(path);
    if !target.exists() {
        return Ok(None);
    }
    let _lock = Lock::take(&target)?;
    let Some(current) = read_current(&target)? else {
        return Ok(None);
    };
    let text = std::str::from_utf8(&current).map_err(|_| UNSAFE_YAML.to_string())?;
    let Some(new_text) = text_with(text, &|cfg, raw| Ok(migrate_legacy_levels(cfg, raw)))? else {
        return Ok(None);
    };
    let read = |text: &str| Config::from_yaml(text, "config").map_err(|e| sentence(&e));
    let (before, after) = (read(text)?, read(&new_text)?);
    let same = before.models == after.models
        && before.levels == after.levels
        && before.cells == after.cells
        && before.kinds == after.kinds
        && before.effective_advisors() == after.effective_advisors();
    if !same {
        return Err("it would not mean the same".into());
    }
    let perms = std::fs::metadata(&target).ok().map(|m| m.permissions());
    let old = sibling(&target, "", ".old-form");
    if old.exists() {
        return Err(format!("{} is in the way", old.display()));
    }
    if read_current(&target)?.as_deref() != Some(&current[..]) {
        return Err(CHANGED_MSG.into());
    }
    write_atomic(&old, &current, perms.as_ref())?;
    write_atomic(&target, new_text.as_bytes(), perms.as_ref())?;
    Ok(Some(old))
}

// ---------------------------------------------------------------------------
// Files: lock, atomic write, backup and undo.

fn sha_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn io_msg(what: &str, e: &std::io::Error) -> String {
    format!("Could not {what} the config file ({e}); nothing was changed.")
}

/// The file an edit really touches: a symlink is followed, the link is kept.
fn resolve(path: &Path) -> PathBuf {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() => {
            std::fs::canonicalize(path).unwrap_or_else(|_| match std::fs::read_link(path) {
                Ok(l) if l.is_absolute() => l,
                Ok(l) => path.parent().unwrap_or(Path::new(".")).join(l),
                Err(_) => path.to_path_buf(),
            })
        }
        _ => path.to_path_buf(),
    }
}

fn sibling(target: &Path, prefix: &str, suffix: &str) -> PathBuf {
    let name = target.file_name().map_or_else(
        || "config.yaml".into(),
        |n| n.to_string_lossy().into_owned(),
    );
    target
        .parent()
        .unwrap_or(Path::new("."))
        .join(format!("{prefix}{name}{suffix}"))
}

/// App-owned names: `config.yaml.bak` could be the user's own backup.
fn backup_path(target: &Path) -> PathBuf {
    sibling(target, ".", ".swarmyard-undo")
}

fn backup_sum_path(target: &Path) -> PathBuf {
    sibling(target, ".", ".swarmyard-undo.sha256")
}

/// Exclusive lock on a sidecar file, held until dropped.
struct Lock(File);

impl Lock {
    fn take(target: &Path) -> R<Self> {
        if let Some(dir) = target.parent() {
            std::fs::create_dir_all(dir).map_err(|e| io_msg("create the folder of", &e))?;
        }
        let f = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(sibling(target, ".", ".lock"))
            .map_err(|e| io_msg("lock", &e))?;
        f.lock().map_err(|e| io_msg("lock", &e))?;
        Ok(Self(f))
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn read_current(target: &Path) -> R<Option<Vec<u8>>> {
    match std::fs::read(target) {
        Ok(b) => Ok(Some(b)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io_msg("read", &e)),
    }
}

fn write_atomic(dest: &Path, bytes: &[u8], perms: Option<&std::fs::Permissions>) -> R<()> {
    let tmp = sibling(
        dest,
        ".",
        &format!(".{}.tmp", uuid::Uuid::new_v4().simple()),
    );
    let result = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        f.write_all(bytes)?;
        match perms {
            Some(p) => f.set_permissions(p.clone())?,
            #[cfg(unix)]
            None => {
                use std::os::unix::fs::PermissionsExt;
                f.set_permissions(std::fs::Permissions::from_mode(0o644))?;
            }
            #[cfg(not(unix))]
            None => {}
        }
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, dest)?;
        if let Some(dir) = dest.parent()
            && let Ok(d) = File::open(dir)
        {
            let _ = d.sync_all();
        }
        Ok(())
    })();
    if let Err(e) = result {
        let _ = std::fs::remove_file(&tmp);
        return Err(io_msg("write", &e));
    }
    Ok(())
}

const CHANGED_MSG: &str = "The config file was changed by something else while saving, so nothing was written; try again.";

/// The model that picked in every config file before `auto`.
const FORMER_CHOOSER_MODEL: &str = include_str!("../config/former-chooser-model.txt");

/// How long sessions that run a version without `auto` are given to end. Such a
/// version refuses the whole file once it says `auto`.
const OLD_SESSIONS_END: SignedDuration = SignedDuration::from_hours(7 * 24);

/// Whether a version with the feature `first` first ran here long enough ago.
fn old_sessions_ended(first: &str, store: &Store, now: Timestamp) -> R<bool> {
    let text = |e: crate::store::StoreError| e.to_string();
    store.claim_notification(first, now).map_err(text)?;
    let seen = store.claimed_at(first).map_err(text)?;
    Ok(seen.is_some_and(|at| now.duration_since(at) >= OLD_SESSIONS_END))
}

/// Only the server does this: the app can be newer than the installed command,
/// which then could not read the file.
///
/// Once per computer: a file that still names the picking AI every file started
/// with gets the automatic choice, a week after this version first ran. Who
/// wants that one can choose it again.
pub fn adopt_automatic_chooser(path: &Path, store: &Store, now: Timestamp) {
    if let Err(err) = try_adopt(path, store, now) {
        eprintln!("swarmyard: could not set the automatic choice of Pacer AI: {err}");
    }
}

fn try_adopt(path: &Path, store: &Store, now: Timestamp) -> R<()> {
    if !old_sessions_ended("automatic-chooser-seen", store, now)?
        || !store
            .claim_notification("automatic-chooser", now)
            .map_err(|e| e.to_string())?
    {
        return Ok(());
    }
    let old = |c: &ChooserConfig| {
        c.enabled
            && c.provider == DEFAULT_CHOOSER_PROVIDER
            && c.cli_model_id == FORMER_CHOOSER_MODEL.trim()
    };
    if !path.exists() || !Config::load(path).is_ok_and(|cfg| old(&cfg.chooser)) {
        return Ok(());
    }
    apply(
        path,
        &ConfigEdit::SetChooserModel {
            provider: AUTO_CHOOSER.to_string(),
            cli_model_id: String::new(),
        },
    )
}

/// Edit the config at `path`, keeping comments and formatting, or explain in one
/// sentence why not (the file is then untouched). A missing file starts from the
/// bundled default. Safe to call from several threads or processes at once.
pub fn apply(path: &Path, edit: &ConfigEdit) -> Result<(), String> {
    apply_with(path, edit, &|| {})
}

fn apply_with(path: &Path, edit: &ConfigEdit, before_commit: &dyn Fn()) -> R<()> {
    apply_inner(path, edit, before_commit, false)
}

/// Chat changes may keep or reduce the swarm limits. Check under the same lock
/// as the write, including the limits that a profile would set.
pub(crate) fn apply_from_chat(path: &Path, edit: &ConfigEdit) -> R<()> {
    apply_inner(path, edit, &|| {}, true)
}

fn apply_inner(path: &Path, edit: &ConfigEdit, before_commit: &dyn Fn(), from_chat: bool) -> R<()> {
    let target = resolve(path);
    let _lock = Lock::take(&target)?;
    let current = read_current(&target)?;
    let base: Vec<u8> = current
        .clone()
        .unwrap_or_else(|| DEFAULT_YAML.as_bytes().to_vec());
    let text = std::str::from_utf8(&base).map_err(|_| {
        "The config file is not valid UTF-8 text, so nothing was changed.".to_string()
    })?;
    let Some(new_text) = edit_text(text, edit)? else {
        return Ok(());
    };
    if from_chat {
        let before = Config::from_yaml(text, "config")
            .map_err(|e| sentence(&e))?
            .swarm;
        let after = Config::from_yaml(&new_text, "config")
            .map_err(|e| sentence(&e))?
            .swarm;
        if after.weekly_share > before.weekly_share
            || after.limits.at_once > before.limits.at_once
            || after.limits.agents > before.limits.agents
            || after.limits.hours > before.limits.hours
        {
            return Err(format!(
                "Raising what a swarm may use cannot be done with chat tools; change it in the app or in {}.",
                path.display()
            ));
        }
    }
    let perms = std::fs::metadata(&target).ok().map(|m| m.permissions());
    before_commit();
    if read_current(&target)? != current {
        return Err(CHANGED_MSG.into());
    }
    write_atomic(&backup_path(&target), &base, perms.as_ref())?;
    write_atomic(
        &backup_sum_path(&target),
        sha_hex(new_text.as_bytes()).as_bytes(),
        perms.as_ref(),
    )?;
    write_atomic(&target, new_text.as_bytes(), perms.as_ref())
}

/// Restore the content from before the last edit made through `apply`. Refuses
/// when the file was changed by anyone else since then.
pub fn undo(path: &Path) -> Result<(), String> {
    undo_with(path, &|| {})
}

fn undo_with(path: &Path, before_commit: &dyn Fn()) -> R<()> {
    let target = resolve(path);
    let _lock = Lock::take(&target)?;
    let (Some(backup), Some(sum)) = (
        read_current(&backup_path(&target))?,
        read_current(&backup_sum_path(&target))?,
    ) else {
        return Err("There is nothing to undo.".into());
    };
    let current = read_current(&target)?;
    let expected = String::from_utf8_lossy(&sum).trim().to_string();
    if current.as_deref().map(sha_hex).as_deref() != Some(expected.as_str()) {
        return Err(
            "The config file was changed outside the app since the last edit, so it cannot be undone."
                .into(),
        );
    }
    let perms = std::fs::metadata(&target).ok().map(|m| m.permissions());
    before_commit();
    if read_current(&target)? != current {
        return Err(CHANGED_MSG.into());
    }
    write_atomic(&target, &backup, perms.as_ref())?;
    let _ = std::fs::remove_file(backup_sum_path(&target));
    let _ = std::fs::remove_file(backup_path(&target));
    Ok(())
}

/// Whether `undo` would succeed now.
pub fn can_undo(path: &Path) -> bool {
    let target = resolve(path);
    let (Ok(Some(_)), Ok(Some(sum)), Ok(Some(cur))) = (
        read_current(&backup_path(&target)),
        read_current(&backup_sum_path(&target)),
        read_current(&target),
    ) else {
        return false;
    };
    String::from_utf8_lossy(&sum).trim() == sha_hex(&cur)
}

#[cfg(test)]
mod tests;

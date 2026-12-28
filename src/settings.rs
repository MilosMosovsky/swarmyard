//! The settings in plain words: the one place that says what the config means
//! to a person. The chat tools and the app both read it, and a change is
//! reported as the difference between two readings, so what the answer says
//! is what the file now says.

use crate::config::{
    AdvisorWho, Config, DEFAULT_DIFFICULTY, DIFFICULTIES, EFFORT_AUTO, KNOWN_EFFORTS, ModelConfig,
    ModelEntry, ModelUse, TIERS, by_preference,
};
use crate::provider::product_name;
use crate::trigger::BUILT_IN_KEYWORDS;
use serde::{Deserialize, Serialize};

const NOT_SET: &str = "not set";
const NONE_TEXT: &str = "none";
/// A description in an answer is cut here; the file keeps all of it.
const SHORT_TEXT: usize = 80;

/// One line of the settings: what it is and what it is now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Setting {
    pub what: String,
    pub value: String,
}

/// One setting that is not what it was.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Difference {
    pub what: String,
    pub old: String,
    pub new: String,
}

fn entry_words(model: &str, effort: &str, prioritize: bool) -> String {
    let first = if prioritize { ", prioritized" } else { "" };
    format!("{model} ({effort}{first})")
}

fn setting(what: impl Into<String>, value: impl Into<String>) -> Setting {
    Setting {
        what: what.into(),
        value: value.into(),
    }
}

fn on_off(on: bool) -> &'static str {
    if on { "on" } else { "off" }
}

fn percent(v: f64) -> String {
    format!("{v}%")
}

fn short(text: &str) -> String {
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.is_empty() {
        return NOT_SET.to_string();
    }
    if flat.chars().count() <= SHORT_TEXT {
        return flat;
    }
    let cut: String = flat.chars().take(SHORT_TEXT - 1).collect();
    format!("{cut}…")
}

fn model_label(id: &str, m: &ModelConfig) -> String {
    format!("{id} ({})", product_name(&m.provider))
}

fn format_model_summary(m: &ModelConfig) -> String {
    let efforts = if m.efforts.is_empty() {
        "no effort flag".to_string()
    } else {
        format!("efforts {}", m.efforts.join("/"))
    };
    let quotas = if crate::providers::is_local(&m.provider) {
        "no quota".into()
    } else {
        format!("quotas {}", m.quotas.join("+"))
    };
    let use_text = match m.model_use {
        ModelUse::Tasks if crate::providers::is_local(&m.provider) => {
            "for small, read-only jobs after other providers"
        }
        ModelUse::Tasks => "for tasks",
        ModelUse::OnRequest => "on request only",
    };
    format!(
        "{}, id {}, {efforts}, {quotas}, {use_text}",
        m.name, m.cli_model_id
    )
}

fn format_entries(entries: &[ModelEntry]) -> String {
    if entries.is_empty() {
        NONE_TEXT.to_string()
    } else {
        entries
            .iter()
            .map(|e| entry_words(&e.model, &e.effort, e.prioritize))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn format_word_list(words: &[String]) -> String {
    if words.is_empty() {
        NONE_TEXT.to_string()
    } else {
        words.join(", ")
    }
}

/// Every setting a person can ask about, in reading order.
pub fn describe(cfg: &Config) -> Vec<Setting> {
    let mut out = Vec::new();
    for (name, p) in &cfg.providers {
        let product = product_name(name);
        if !cfg.installed(name) {
            out.push(setting(
                format!("{product}: used for work"),
                "no, it is not installed",
            ));
            continue;
        }
        out.push(setting(
            format!("{product}: used for work"),
            if cfg.enabled(name) { "yes" } else { "no" },
        ));
        if crate::providers::is_local(name) {
            if let Some(app) = cfg.local_app() {
                out.push(setting(format!("{product}: local server"), app.product()));
            }
            continue;
        }
        out.push(setting(
            format!("{product}: weekly quota kept for you"),
            percent(p.reserve.unwrap_or(0.0)),
        ));
    }
    for (id, m) in &cfg.models {
        out.push(setting(
            format!("Model {}", model_label(id, m)),
            format_model_summary(m),
        ));
    }
    for &tier in TIERS {
        let entries = cfg.levels.get(tier).map_or(&[][..], Vec::as_slice);
        out.push(setting(
            format!("Level {tier}: models"),
            format_entries(entries),
        ));
    }
    for kind in cfg.kind_names() {
        out.push(setting(
            format!("Task {kind}: lowest level"),
            cfg.kinds.get(&kind).map_or(NOT_SET, String::as_str),
        ));
        for (difficulty, entries) in cfg.cells.get(&kind).into_iter().flatten() {
            let models: Vec<String> = by_preference(entries)
                .iter()
                .map(|e| entry_words(&e.model, &e.effort, e.prioritize))
                .collect();
            out.push(setting(
                format!("Task {kind}: pinned models ({difficulty})"),
                if models.is_empty() {
                    NOT_SET.to_string()
                } else {
                    models.join(", ")
                },
            ));
        }
        out.push(setting(
            format!("Task {kind}: description"),
            short(cfg.descriptions.get(&kind).map_or("", String::as_str)),
        ));
    }
    out.push(setting(
        "Swarm: agents at once",
        cfg.swarm.limits.at_once.to_string(),
    ));
    out.push(setting(
        "Swarm: agents in total",
        cfg.swarm.limits.agents.to_string(),
    ));
    out.push(setting(
        "Swarm: hours awake",
        cfg.swarm.limits.hours.to_string(),
    ));
    out.push(setting(
        "Swarm: share of each weekly quota",
        percent(cfg.swarm.weekly_share),
    ));
    let kw_view = crate::trigger::keywords_view(&cfg.swarm.keywords);
    let off_words: Vec<String> = kw_view
        .built_in
        .iter()
        .filter(|k| !k.on)
        .map(|k| k.word.to_string())
        .collect();
    out.push(setting(
        "Swarm: built-in trigger words switched off",
        format_word_list(&off_words),
    ));
    out.push(setting(
        "Swarm: custom trigger words",
        format_word_list(&kw_view.added),
    ));
    out.push(setting(
        "Chooser (AI picks between close models)",
        if cfg.chooser.provider == crate::config::AUTO_CHOOSER && cfg.chooser.enabled {
            "on, automatic".to_string()
        } else if cfg.chooser.cli_model_id.is_empty() {
            on_off(cfg.chooser.enabled).to_string()
        } else {
            format!(
                "{}, {} {}",
                on_off(cfg.chooser.enabled),
                product_name(&cfg.chooser.provider),
                cfg.chooser.cli_model_id
            )
        },
    ));
    let (normal, last_resort) = cfg.effective_advisors();
    out.push(setting("Advisor", on_off(cfg.advisor.enabled)));
    out.push(setting(
        "Advisor: who may advise",
        match cfg.advisor.who {
            AdvisorWho::OtherCompany if cfg.advisor_who_explicit => {
                "only another company's model (other_company)"
            }
            AdvisorWho::OtherCompany => {
                "another company's model; when none can, one of the same company, and the answer says so (other_company, not set in the file)"
            }
            AdvisorWho::AnyOtherModel => "any other model (any_other_model)",
        },
    ));
    out.push(setting(
        "Advisor: selection",
        if cfg.advisor.automatic {
            "automatic (frontier models, on-request models as last resort)"
        } else {
            "custom list"
        },
    ));
    out.push(setting("Advisor: normal models", format_entries(&normal)));
    out.push(setting(
        "Advisor: last-resort models",
        format_entries(&last_resort),
    ));
    out.push(setting("Usage records", on_off(cfg.usage.enabled)));
    out.push(setting(
        "Theme",
        match cfg.app.theme {
            crate::config::AppTheme::Plum => "Plum",
            crate::config::AppTheme::Blue => "Classic Blue",
        },
    ));
    let card = cfg.app.card();
    let style = match card.card_style {
        crate::config::CardStyle::Bubble => "Floating bubble",
        crate::config::CardStyle::DockLeft => "Swarm Dock on the left",
        crate::config::CardStyle::DockRight => "Swarm Dock on the right",
    };
    out.push(setting(
        "Agent activity",
        if card.live_card { style } else { "Off" },
    ));
    if card.live_card && card.card_style != crate::config::CardStyle::Bubble {
        out.push(setting("Open dock on hover", on_off(card.dock_hover)));
    }
    out.push(setting("Monitor Grok usage", on_off(cfg.app.monitor_grok)));
    out.push(setting("Automatic updates", on_off(cfg.app.auto_update)));
    out
}

/// What differs between two readings of the file, in reading order of `after`
/// and then of what was taken away.
pub fn differences(before: &Config, after: &Config) -> Vec<Difference> {
    let (old, new) = (describe(before), describe(after));
    let find = |list: &[Setting], what: &str| {
        list.iter()
            .find(|s| s.what == what)
            .map(|s| s.value.clone())
            .unwrap_or_else(|| NOT_SET.to_string())
    };
    let mut out = Vec::new();
    for s in &new {
        let was = find(&old, &s.what);
        if was != s.value {
            out.push(Difference {
                what: s.what.clone(),
                old: was,
                new: s.value.clone(),
            });
        }
    }
    for s in &old {
        if !new.iter().any(|n| n.what == s.what) {
            out.push(Difference {
                what: s.what.clone(),
                old: s.value.clone(),
                new: NOT_SET.to_string(),
            });
        }
    }
    out
}

/// The advisor configuration, as `snapshot.config.advisor` shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Default)]
pub struct AdvisorView {
    pub enabled: bool,
    pub automatic: bool,
    pub who: AdvisorWho,
    /// `who` is written in the file, so `other_company` never falls back.
    pub who_explicit: bool,
    pub normal: Vec<ModelEntry>,
    pub last_resort: Vec<ModelEntry>,
}

pub fn advisor_view(cfg: &Config) -> AdvisorView {
    let (normal, last_resort) = cfg.effective_advisors();
    AdvisorView {
        enabled: cfg.advisor.enabled,
        automatic: cfg.advisor.automatic,
        who: cfg.advisor.who,
        who_explicit: cfg.advisor_who_explicit,
        normal,
        last_resort,
    }
}

/// What a person may ask for, one entry for each [`ConfigEdit`] operation. A
/// test keeps this list and the operations the same.
///
/// [`ConfigEdit`]: crate::config_edit::ConfigEdit
#[derive(Debug, Clone, Copy)]
pub struct ChangeKind {
    pub op: &'static str,
    pub does: &'static str,
    pub example: &'static str,
}

pub const CHANGES: &[ChangeKind] = &[
    ChangeKind {
        op: "set_level",
        does: "Replace the model-and-effort entries of one level (light, standard or frontier).",
        example: r#"{"op":"set_level","level":"standard","entries":[{"model":"fast","effort":"auto"}]}"#,
    },
    ChangeKind {
        op: "add_model",
        does: "Add a model with its display name, provider, CLI model ID, supported efforts, quotas, use (tasks or on_request) and initial levels.",
        example: r#"{"op":"add_model","name":"Fast","provider":"claude","cli_model_id":"claude-fast","efforts":["low","medium","high"],"quotas":null,"use":"tasks","levels":[{"level":"light","effort":"auto"}]}"#,
    },
    ChangeKind {
        op: "add_provider",
        does: "Add a supported backup provider and its models. When the main providers are ahead of pace or unavailable, the backup can take work. For Grok, xAI receives prompts and project files for those tasks. To add or switch a local model, set provider to opencode, server to ollama or lmstudio and model to the exact local ID. OpenCode takes only small, read-only jobs on this computer.",
        example: r#"{"op":"add_provider","provider":"grok"}"#,
    },
    ChangeKind {
        op: "remove_provider",
        does: "Remove OpenCode, its local model and its assignments.",
        example: r#"{"op":"remove_provider","provider":"opencode"}"#,
    },
    ChangeKind {
        op: "edit_model",
        does: "Edit an existing model's display name, CLI model ID, supported efforts, quotas or use (switching to on_request removes it from levels, tasks and chooser).",
        example: r#"{"op":"edit_model","model":"fast","name":"Fast Coder","efforts":["medium","high"]}"#,
    },
    ChangeKind {
        op: "remove_model",
        does: "Remove a model from the config and from any levels, task pins, advisor lists and chooser that use it.",
        example: r#"{"op":"remove_model","model":"fast"}"#,
    },
    ChangeKind {
        op: "set_kind_tier",
        does: "Set the lowest level of models a kind of task may use (light, standard or frontier).",
        example: r#"{"op":"set_kind_tier","kind":"docs","tier":"standard"}"#,
    },
    ChangeKind {
        op: "set_pins",
        does: "Name the models a kind of task uses, best first, for one difficulty (default, low, medium or ultrahard). An empty list removes the pin.",
        example: r#"{"op":"set_pins","kind":"docs","difficulty":"default","models":[{"model":"fast","effort":"auto"}]}"#,
    },
    ChangeKind {
        op: "set_reserve",
        does: "Keep a share of a provider's weekly quota for the user, from 0 to 90 percent.",
        example: r#"{"op":"set_reserve","provider":"claude","reserve":20}"#,
    },
    ChangeKind {
        op: "set_provider_enabled",
        does: "Use a provider for work, or stop using it.",
        example: r#"{"op":"set_provider_enabled","provider":"codex","enabled":false}"#,
    },
    ChangeKind {
        op: "set_chooser_enabled",
        does: "Switch the AI that picks between models that are close on pace.",
        example: r#"{"op":"set_chooser_enabled","enabled":false}"#,
    },
    ChangeKind {
        op: "add_kind",
        does: "Add a kind of task, with a lowest level or pinned models.",
        example: r#"{"op":"add_kind","kind":"translation","description":"translate texts","tier":"light"}"#,
    },
    ChangeKind {
        op: "set_kind_description",
        does: "Change what a kind of task is for. An empty text removes it.",
        example: r#"{"op":"set_kind_description","kind":"docs","description":"docs and specs"}"#,
    },
    ChangeKind {
        op: "remove_kind",
        does: "Remove a kind of task.",
        example: r#"{"op":"remove_kind","kind":"translation"}"#,
    },
    ChangeKind {
        op: "set_chooser_model",
        does: "Choose the model of the AI that picks between close models.",
        example: r#"{"op":"set_chooser_model","provider":"antigravity","cli_model_id":"gemini-fast-low"}"#,
    },
    ChangeKind {
        op: "set_swarm_weekly_share",
        does: "Set how much of each provider's weekly quota one swarm may use, in percent. Chat tools can only lower this share.",
        example: r#"{"op":"set_swarm_weekly_share","weekly_share":5}"#,
    },
    ChangeKind {
        op: "set_swarm_limits",
        does: "Set how many agents may work at once in all swarms together (a positive whole number), and how many in total (1 to 40) and for how many hours awake (0.5 to 6) in each swarm. Chat tools can only lower these limits.",
        example: r#"{"op":"set_swarm_limits","at_once":2,"agents":6,"hours":1}"#,
    },
    ChangeKind {
        op: "apply_profile",
        does: "Set the occasional, power or ultra profile, optionally adjusting its limits and task levels, and switch the model picker to automatic. Chat tools cannot raise swarm limits.",
        example: r#"{"op":"apply_profile","profile":"occasional","limits":{"at_once":2,"agents":6,"hours":1,"weekly_share":5},"kinds":{"docs":"standard"}}"#,
    },
    ChangeKind {
        op: "adopt_model",
        does: "Put a newly released model in every place of the one it replaces. The app offers these; one undo takes all of it back.",
        example: r#"{"op":"adopt_model","update":"new-model"}"#,
    },
    ChangeKind {
        op: "set_advisors",
        does: "Save explicit normal and last-resort advisor lists, ending automatic advisor selection.",
        example: r#"{"op":"set_advisors","normal":[{"model":"strong","effort":"auto"}],"last_resort":[]}"#,
    },
    ChangeKind {
        op: "set_advisors_automatic",
        does: "Return advisor selection to automatic (all frontier models, plus on-request models as last resort).",
        example: r#"{"op":"set_advisors_automatic"}"#,
    },
    ChangeKind {
        op: "set_advisor_who",
        does: "Set who may answer an advisor request: only another company's model (other_company) or any other model (any_other_model). While the file does not set it, a model of the same company answers when no other company can, and the answer says so.",
        example: r#"{"op":"set_advisor_who","who":"any_other_model"}"#,
    },
    ChangeKind {
        op: "set_advisor_enabled",
        does: "Switch the advisor (second opinions) on or off.",
        example: r#"{"op":"set_advisor_enabled","enabled":false}"#,
    },
    ChangeKind {
        op: "set_keyword",
        does: "Switch a built-in swarm trigger word on or off, or add/remove your own trigger word or phrase.",
        example: r#"{"op":"set_keyword","word":"ultracode","on":false}"#,
    },
    ChangeKind {
        op: "set_usage_enabled",
        does: "Keep the local log of this server's tool calls, or stop it.",
        example: r#"{"op":"set_usage_enabled","enabled":false}"#,
    },
    ChangeKind {
        op: "set_usage_text",
        does: "Keep what calls asked and answered in the local log (tokens hidden), or only what they chose.",
        example: r#"{"op":"set_usage_text","enabled":false}"#,
    },
    ChangeKind {
        op: "set_usage_keep_days",
        does: "How many days the local log is kept, from 1 to 3650.",
        example: r#"{"op":"set_usage_keep_days","days":30}"#,
    },
    ChangeKind {
        op: "set_theme",
        does: "Choose the app theme, plum (default) or blue (Classic Blue). Both follow system light and dark mode.",
        example: r#"{"op":"set_theme","theme":"blue"}"#,
    },
    ChangeKind {
        op: "set_card_style",
        does: "Choose how to show agent activity (bubble, dock_left or dock_right). The dock opens on click unless dock_hover is on.",
        example: r#"{"op":"set_card_style","card":{"live_card":true,"card_style":"dock_left","dock_hover":false}}"#,
    },
    ChangeKind {
        op: "set_live_card",
        does: "Show a small card in the app while agents are at work, or not.",
        example: r#"{"op":"set_live_card","enabled":false}"#,
    },
    ChangeKind {
        op: "set_monitor_grok",
        does: "Track personal Grok usage while Grok is not enabled for work. Enabled providers always report usage.",
        example: r#"{"op":"set_monitor_grok","enabled":false}"#,
    },
    ChangeKind {
        op: "set_auto_update",
        does: "Install new releases of Swarmyard by themselves, or only when asked.",
        example: r#"{"op":"set_auto_update","enabled":false}"#,
    },
];

/// Names that go into a change, so nobody has to guess them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ValidValues {
    pub levels: Vec<String>,
    pub difficulties: Vec<String>,
    pub providers: Vec<String>,
    /// Models with `use: tasks` that levels and task pins can use.
    pub models: Vec<String>,
    /// Models with `use: on_request` (usable as advisors, never placed in levels or task pins).
    pub on_request_models: Vec<String>,
    pub efforts: Vec<String>,
    pub model_uses: Vec<String>,
    pub advisor_who: Vec<String>,
    pub tasks: Vec<String>,
    pub built_in_keywords: Vec<String>,
}

pub fn valid_values(cfg: &Config) -> ValidValues {
    let strings = |list: &[&str]| list.iter().map(|s| (*s).to_string()).collect();
    let mut difficulties: Vec<String> = vec![DEFAULT_DIFFICULTY.to_string()];
    difficulties.extend(DIFFICULTIES.iter().map(|d| (*d).to_string()));
    let mut efforts = vec![EFFORT_AUTO.to_string()];
    efforts.extend(KNOWN_EFFORTS.iter().map(|e| (*e).to_string()));
    ValidValues {
        levels: strings(TIERS),
        difficulties,
        providers: cfg.providers.keys().cloned().collect(),
        models: cfg
            .models
            .iter()
            .filter(|(_, m)| m.model_use == ModelUse::Tasks)
            .map(|(id, _)| id.clone())
            .collect(),
        on_request_models: cfg
            .models
            .iter()
            .filter(|(_, m)| m.model_use == ModelUse::OnRequest)
            .map(|(id, _)| id.clone())
            .collect(),
        efforts,
        model_uses: strings(&["tasks", "on_request"]),
        advisor_who: strings(&["other_company", "any_other_model"]),
        tasks: cfg.kind_names(),
        built_in_keywords: BUILT_IN_KEYWORDS
            .iter()
            .map(|k| k.word.to_string())
            .collect(),
    }
}

/// Said whenever someone asks for what the tools cannot do.
pub fn not_possible_here(path: &str) -> String {
    format!(
        "Allowing paid usage, turning an on-request model into a tasks model, and anything outside the config file cannot be changed with these tools. You can switch an on-request model to tasks in the app's Config tab, or edit the config file ({path}) yourself."
    )
}

#[cfg(test)]
mod tests;

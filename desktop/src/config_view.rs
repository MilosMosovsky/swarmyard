//! View of the routing config for the popup's second page.

use crate::mode_control::{self, ModesView};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use swarmyard::config::{
    AUTO_CHOOSER, ChooserConfig, Config, ConfigError, DEFAULT_CHOOSER_PROVIDER, KNOWN_EFFORTS,
    ModelConfig, ModelEntry, ModelUse, TIERS, by_preference, default_model_name,
    default_quotas_for_provider, is_agy_model_id, provider_rank, quota_choices_for_provider,
    split_agy_effort_suffix,
};
use swarmyard::config_edit;
use swarmyard::installed;
use swarmyard::provider::Reading;
use swarmyard::runner::opencode::LocalApp;
use swarmyard::settings::{self, AdvisorView};
use swarmyard::store::{Store, default_db_path};
use swarmyard::trigger::{self, KeywordsView};

/// All three windows need provider names before their first snapshot arrives.
pub fn provider_script() -> String {
    let catalog: Vec<_> = swarmyard::providers::PROVIDERS
        .iter()
        .map(|p| {
            let mut fact = serde_json::json!({
                "name": p.name,
                "product": p.product,
                "company": p.company,
                "program": p.program,
                "rank": p.rank,
                "supported": p.supported,
                "host": trigger::Host::parse(p.program).map(trigger::Host::display),
            });
            if p.rank == swarmyard::providers::Rank::Local {
                let servers = LocalApp::ALL.map(|app| (app.token(), app.product()));
                fact["servers"] = serde_json::json!(BTreeMap::from(servers));
                fact["unsupported_from"] = serde_json::json!(p.unsupported_from);
            }
            fact
        })
        .collect();
    format!(
        "\nwindow.__SWARMYARD_PROVIDERS__ = {};",
        serde_json::Value::Array(catalog)
    )
}

const DEFAULT_DIFFICULTY: &str = "default";
const DIFFICULTY_ORDER: &[&str] = &[DEFAULT_DIFFICULTY, "low", "medium", "ultrahard"];

#[derive(Debug, Clone, PartialEq, Serialize, Default)]
pub struct ConfigView {
    pub path: String,
    pub error: Option<String>,
    pub providers: Vec<ProviderView>,
    pub models: Vec<ModelView>,
    pub levels: Vec<LevelView>,
    pub kinds: Vec<KindView>,
    pub chooser: ChooserView,
    pub advisor: AdvisorView,
    pub suggested_models: Vec<SuggestedModelView>,
    pub pace_slack: f64,
    /// Whether the last change made in the app can be taken back.
    pub can_undo: bool,
    /// Whether the live card shows; `None` while the file cannot be read.
    #[serde(flatten)]
    pub card: Option<swarmyard::config::CardPreferences>,
    pub theme: swarmyard::config::AppTheme,
    pub auto_update: Option<bool>,
    pub monitor_grok: Option<bool>,
}

impl ConfigView {
    /// The level that gives a model this effort, else the first that has the model.
    pub fn level_of(&self, model: &str, effort: Option<&str>) -> Option<&str> {
        let with = |fits: &dyn Fn(&ModelEntry) -> bool| {
            (self.levels.iter())
                .find(|l| l.entries.iter().any(|e| e.model == model && fits(e)))
                .map(|l| l.level.as_str())
        };
        with(&|e| Some(e.effort.as_str()) == effort).or_else(|| with(&|_| true))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProviderView {
    pub name: String,
    /// What is not installed is not shown.
    pub installed: bool,
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server: Option<LocalApp>,
    pub reserve: f64,
    #[serde(skip)]
    pub paid: bool,
    pub accounts: Vec<String>,
    pub default_quotas: Vec<String>,
    pub quota_choices: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModelView {
    pub id: String,
    pub name: String,
    pub provider: String,
    pub cli_model_id: String,
    pub efforts: Vec<String>,
    #[serde(rename = "use")]
    pub model_use: ModelUse,
    pub quotas: Vec<String>,
    pub quota_choices: Vec<String>,
    pub used_by: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LevelView {
    pub level: String,
    pub entries: Vec<ModelEntry>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct KindView {
    pub kind: String,
    /// `None` for a kind that only has pinned cells.
    pub min_tier: Option<String>,
    pub description: String,
    pub pinned: Vec<PinnedView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PinnedView {
    pub difficulty: String,
    pub models: Vec<ModelEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SuggestedModelView {
    pub provider: String,
    pub name: String,
    pub cli_model_id: String,
    pub efforts: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ChooserOptionView {
    pub provider: String,
    pub cli_model_id: String,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Default)]
pub struct ChooserView {
    pub enabled: bool,
    pub provider: String,
    pub cli_model_id: String,
    /// Who picks now when the choice is automatic.
    pub found: Option<ChooserOptionView>,
    pub options: Vec<ChooserOptionView>,
}

/// What one reading of the config file gives the popup.
pub struct Loaded {
    pub view: ConfigView,
    /// `None` when the file fails to parse.
    pub capacity: Option<usize>,
    pub swarm_limits: Option<swarmyard::config::SwarmLimitConfig>,
    pub swarm_weekly_share: Option<f64>,
    pub swarm_keywords: KeywordsView,
    /// The settings of the local log; off while the file is broken, because
    /// the server then records nothing either.
    pub usage: swarmyard::config::UsageConfig,
    pub modes: Option<ModesView>,
}

pub fn load_all(path: &Path) -> Loaded {
    let home = std::env::var_os("HOME");
    let loaded = Config::load_or_builtin(path).map(|cfg| cfg.with_missing(installed::missing()));
    let swarm_limits = loaded.as_ref().ok().map(|cfg| cfg.swarm.limits);
    let share = loaded.as_ref().ok().map(|cfg| cfg.swarm.weekly_share);
    let swarm_keywords = match &loaded {
        Ok(cfg) => trigger::keywords_view(&cfg.swarm.keywords),
        Err(_) => KeywordsView::default(),
    };
    let usage = match &loaded {
        Ok(cfg) => cfg.usage.clone(),
        Err(_) => swarmyard::config::UsageConfig {
            enabled: false,
            ..Default::default()
        },
    };
    let discovered = cached_agy_models();
    let suggested = match &loaded {
        Ok(cfg) => suggested_models_for(cfg, &discovered),
        Err(_) => Vec::new(),
    };
    let found = loaded.as_ref().ok().and_then(found_chooser);
    let modes = loaded.as_ref().ok().and_then(mode_control::view);
    let capacity = loaded.as_ref().ok().map(|cfg| {
        if let Some(active) = modes.as_ref().and_then(|m| m.active.as_ref()) {
            swarmyard::modes::applied(cfg, &active.mode)
                .swarm
                .limits
                .at_once
        } else {
            cfg.swarm.limits.at_once
        }
    });
    let mut view = describe(path, home.as_deref().map(Path::new), loaded);
    view.chooser.found = found;
    view.suggested_models = suggested;
    view.can_undo = config_edit::can_undo(path);
    // Offer only what would work, but always show the current choice.
    let chooser = &mut view.chooser;
    let current = (chooser.provider.clone(), chooser.cli_model_id.clone());
    chooser.options.retain(|o| {
        (&o.provider, &o.cli_model_id) == (&current.0, &current.1)
            || o.provider == AUTO_CHOOSER
            || swarmyard::chooser::can_run_on(&o.provider)
    });
    Loaded {
        view,
        capacity,
        swarm_limits,
        swarm_weekly_share: share,
        swarm_keywords,
        usage,
        modes,
    }
}

/// Who picks when that is left to Swarmyard.
fn found_chooser(cfg: &Config) -> Option<ChooserOptionView> {
    let store = Store::open_read_only_or_empty(default_db_path()).ok()?;
    let readings = store.view(|tx| tx.latest_readings()).ok()?;
    picks_now(cfg, &readings, |who| {
        swarmyard::chooser::can_run_on(&who.provider)
    })
}

fn picks_now(
    cfg: &Config,
    readings: &BTreeMap<String, Reading>,
    usable: impl Fn(&ChooserConfig) -> bool,
) -> Option<ChooserOptionView> {
    let found = swarmyard::chooser::resolved(cfg, readings, usable);
    (found.enabled && found != cfg.chooser).then(|| ChooserOptionView {
        label: label_for_cli_model(cfg, &found.provider, &found.cli_model_id),
        provider: found.provider,
        cli_model_id: found.cli_model_id,
    })
}

/// A failed load keeps the path and the error and leaves every list empty.
pub fn describe(
    path: &Path,
    home: Option<&Path>,
    loaded: Result<Config, ConfigError>,
) -> ConfigView {
    let path = display_path(path, home);
    match loaded {
        Ok(cfg) => from_config(path, &cfg),
        Err(e) => ConfigView {
            path,
            error: Some(e.to_string()),
            ..ConfigView::default()
        },
    }
}

fn display_path(path: &Path, home: Option<&Path>) -> String {
    if let Some(home) = home.filter(|h| !h.as_os_str().is_empty())
        && let Ok(rest) = path.strip_prefix(home)
    {
        return if rest.as_os_str().is_empty() {
            "~".to_string()
        } else {
            format!("~/{}", rest.display())
        };
    }
    path.display().to_string()
}

fn model_used_by(
    cfg: &Config,
    id: &str,
    advisor_normal: &[ModelEntry],
    advisor_last_resort: &[ModelEntry],
) -> Vec<String> {
    let mut used_by = Vec::new();
    for &tier in TIERS {
        if cfg
            .levels
            .get(tier)
            .is_some_and(|es| es.iter().any(|e| e.model == id))
        {
            used_by.push(format!("level:{tier}"));
        }
    }
    for (kind, by_diff) in &cfg.cells {
        if by_diff
            .values()
            .any(|entries| entries.iter().any(|e| e.model == id))
        {
            used_by.push(format!("task:{kind}"));
        }
    }
    if advisor_normal
        .iter()
        .chain(advisor_last_resort.iter())
        .any(|e| e.model == id)
    {
        used_by.push("advisor".to_string());
    }
    if cfg.chooser_uses_model(id) {
        used_by.push("chooser".to_string());
    }
    used_by
}

fn from_config(path: String, cfg: &Config) -> ConfigView {
    let mut providers: Vec<ProviderView> = cfg
        .providers
        .iter()
        .map(|(name, p)| {
            let extra_quotas = cfg
                .models
                .values()
                .filter(|m| &m.provider == name)
                .flat_map(|m| m.quotas.iter().map(String::as_str));
            ProviderView {
                name: name.clone(),
                installed: cfg.installed(name),
                enabled: cfg.enabled(name),
                server: if swarmyard::providers::is_local(name) {
                    cfg.local_app()
                } else {
                    None
                },
                reserve: p.reserve.unwrap_or(0.0),
                paid: cfg.allows_paid_usage(name),
                accounts: p.accounts.iter().map(|a| a.name.clone()).collect(),
                default_quotas: default_quotas_for_provider(name),
                quota_choices: quota_choices_for_provider(name, extra_quotas),
            }
        })
        .collect();
    providers.sort_by_key(|p| (provider_rank(&p.name), p.name.clone()));

    let (adv_normal, adv_last_resort) = cfg.effective_advisors();

    // On-request models sit after task models; within each group sort by provider, lowest level, id.
    let mut models: Vec<(&String, &ModelConfig)> = cfg.models.iter().collect();
    models.sort_by_key(|(id, m)| {
        let lowest_level = TIERS
            .iter()
            .position(|&t| {
                cfg.levels
                    .get(t)
                    .is_some_and(|es| es.iter().any(|e| &e.model == *id))
            })
            .unwrap_or(TIERS.len());
        (
            m.model_use == ModelUse::OnRequest,
            provider_rank(&m.provider),
            m.provider.clone(),
            lowest_level,
            (*id).clone(),
        )
    });
    let models = models
        .into_iter()
        .map(|(id, m)| ModelView {
            id: id.clone(),
            name: m.name.clone(),
            provider: m.provider.clone(),
            cli_model_id: m.cli_model_id.clone(),
            efforts: m.efforts.clone(),
            model_use: m.model_use,
            quotas: m.quotas.clone(),
            quota_choices: quota_choices_for_provider(
                &m.provider,
                m.quotas.iter().map(String::as_str),
            ),
            used_by: model_used_by(cfg, id, &adv_normal, &adv_last_resort),
        })
        .collect();

    let levels: Vec<LevelView> = TIERS
        .iter()
        .map(|&level| LevelView {
            level: level.to_string(),
            entries: cfg.levels.get(level).cloned().unwrap_or_default(),
        })
        .collect();

    let mut kinds: Vec<KindView> = cfg
        .kind_names()
        .into_iter()
        .map(|kind| {
            let mut pinned: Vec<PinnedView> = cfg
                .cells
                .get(&kind)
                .into_iter()
                .flatten()
                .map(|(difficulty, entries)| PinnedView {
                    difficulty: difficulty.clone(),
                    models: by_preference(entries)
                        .into_iter()
                        .map(|e| ModelEntry {
                            model: e.model.clone(),
                            effort: e.effort.clone(),
                            prioritize: e.prioritize,
                        })
                        .collect(),
                })
                .collect();
            pinned.sort_by_key(|p| difficulty_rank(&p.difficulty));
            KindView {
                min_tier: cfg.kinds.get(&kind).cloned(),
                description: cfg.descriptions.get(&kind).cloned().unwrap_or_default(),
                kind,
                pinned,
            }
        })
        .collect();
    kinds.sort_by_key(|k| {
        (
            k.min_tier.as_deref().map_or(TIERS.len(), tier_rank),
            k.kind.clone(),
        )
    });

    ConfigView {
        path,
        error: None,
        providers,
        models,
        levels,
        kinds,
        chooser: ChooserView {
            enabled: cfg.chooser.enabled,
            provider: cfg.chooser.provider.clone(),
            cli_model_id: cfg.chooser.cli_model_id.clone(),
            found: None,
            options: chooser_options(cfg),
        },
        advisor: settings::advisor_view(cfg),
        suggested_models: Vec::new(),
        pace_slack: cfg.pace_slack,
        can_undo: false,
        card: Some(cfg.app.card()),
        theme: cfg.app.theme,
        auto_update: Some(cfg.app.auto_update),
        monitor_grok: cfg.grok_monitor(),
    }
}

fn format_model_effort_label(name: &str, effort: &str) -> String {
    format!("{name} ({effort})")
}

fn label_for_cli_model(cfg: &Config, provider: &str, cli_model_id: &str) -> String {
    if let Some(m) = cfg
        .models
        .values()
        .find(|m| m.provider == provider && m.matches_cli_model_id(cli_model_id))
    {
        if m.is_agy()
            && !m.efforts.is_empty()
            && let Some(eff) = m
                .efforts
                .iter()
                .find(|e| m.resolved_cli_model_id(e) == cli_model_id)
        {
            return format_model_effort_label(&m.name, eff);
        }
        return m.name.clone();
    }
    chooser_option_label(cli_model_id)
}

fn push_model_chooser_options<F>(m: &ModelConfig, entry_effort: Option<&str>, push_opt: &mut F)
where
    F: FnMut(&str, &str, String),
{
    if !m.is_agy() || m.efforts.is_empty() {
        push_opt(&m.provider, &m.cli_model_id, m.name.clone());
        return;
    }
    if let Some(lowest) = m.efforts.first() {
        let cid = m.resolved_cli_model_id(lowest);
        push_opt(
            &m.provider,
            &cid,
            format_model_effort_label(&m.name, lowest),
        );
    }
    if let Some(eff) = entry_effort {
        let resolved = m.resolve_effort(eff, "low");
        if !resolved.is_empty() {
            let cid = m.resolved_cli_model_id(&resolved);
            push_opt(
                &m.provider,
                &cid,
                format_model_effort_label(&m.name, &resolved),
            );
        }
    }
}

fn chooser_options(cfg: &Config) -> Vec<ChooserOptionView> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    let mut push_opt = |provider: &str, cli_model_id: &str, label: String| {
        if !swarmyard::providers::is_main(provider)
            || cli_model_id.is_empty()
            || cfg.is_on_request_cli_model(provider, cli_model_id)
        {
            return;
        }
        if seen.insert((provider.to_string(), cli_model_id.to_string())) {
            out.push(ChooserOptionView {
                provider: provider.to_string(),
                cli_model_id: cli_model_id.to_string(),
                label,
            });
        }
    };

    let cur_provider = if cfg.chooser.provider.is_empty() {
        DEFAULT_CHOOSER_PROVIDER
    } else {
        cfg.chooser.provider.as_str()
    };
    push_opt(
        cur_provider,
        &cfg.chooser.cli_model_id,
        label_for_cli_model(cfg, cur_provider, &cfg.chooser.cli_model_id),
    );

    let light_entries = cfg.levels.get("light").map_or(&[][..], Vec::as_slice);
    if !light_entries.is_empty() {
        for entry in light_entries {
            let Some(m) = cfg.models.get(&entry.model) else {
                continue;
            };
            if m.model_use == ModelUse::Tasks {
                push_model_chooser_options(m, Some(&entry.effort), &mut push_opt);
            }
        }
    } else {
        for m in cfg.models.values() {
            if m.model_use == ModelUse::Tasks {
                push_model_chooser_options(m, None, &mut push_opt);
            }
        }
    }

    out.sort_by_key(|o| {
        (
            provider_rank(&o.provider),
            o.provider.clone(),
            o.label.clone(),
            o.cli_model_id.clone(),
        )
    });
    out.insert(
        0,
        ChooserOptionView {
            provider: AUTO_CHOOSER.to_string(),
            cli_model_id: String::new(),
            label: "Automatic".to_string(),
        },
    );
    out
}

fn chooser_option_label(cli_model_id: &str) -> String {
    let parts: Vec<&str> = cli_model_id
        .split(['-', '_'])
        .filter(|p| !p.is_empty())
        .collect();
    if parts.is_empty() {
        return cli_model_id.to_string();
    }
    if parts[0].eq_ignore_ascii_case("gemini") && parts.len() >= 3 {
        let last = *parts.last().unwrap();
        if parts.len() >= 4 && KNOWN_EFFORTS.contains(&last) {
            let head: Vec<String> = parts[..parts.len() - 1]
                .iter()
                .map(|p| title_word(p))
                .collect();
            return format!("{} ({last})", head.join(" "));
        }
        return parts
            .iter()
            .map(|p| title_word(p))
            .collect::<Vec<_>>()
            .join(" ");
    }
    if parts[0].eq_ignore_ascii_case("gpt") && parts.len() >= 2 {
        let mut out = format!("GPT-{}", parts[1]);
        for p in &parts[2..] {
            out.push(' ');
            out.push_str(&title_word(p));
        }
        return out;
    }
    parts
        .iter()
        .map(|p| title_word(p))
        .collect::<Vec<_>>()
        .join(" ")
}

fn title_word(w: &str) -> String {
    let mut chars = w.chars();
    match chars.next() {
        None => String::new(),
        Some(first) => {
            let mut out: String = first.to_uppercase().collect();
            out.push_str(chars.as_str());
            out
        }
    }
}

/// Parses `agy models` stdout into base Gemini model suggestions with grouped efforts.
pub fn parse_agy_models(output: &str) -> Vec<SuggestedModelView> {
    let mut order: Vec<String> = Vec::new();
    let mut efforts_by_base: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let lower_line = trimmed.to_ascii_lowercase();
        if lower_line.starts_with("error:")
            || lower_line.starts_with("warning:")
            || lower_line.starts_with("usage:")
        {
            continue;
        }
        for raw_tok in trimmed.split_whitespace() {
            let tok = raw_tok.trim_matches(|c: char| {
                matches!(
                    c,
                    '"' | '\'' | ',' | ';' | ':' | '(' | ')' | '[' | ']' | '{' | '}' | '|' | '*'
                )
            });
            if !is_agy_model_id(tok)
                || !tok
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            {
                continue;
            }
            if let Some((base, eff)) = split_agy_effort_suffix(tok) {
                if !efforts_by_base.contains_key(base) {
                    order.push(base.to_string());
                }
                let list = efforts_by_base.entry(base.to_string()).or_default();
                if !list.iter().any(|existing| existing == eff) {
                    list.push(eff.to_string());
                }
            } else if !efforts_by_base.contains_key(tok) {
                order.push(tok.to_string());
                efforts_by_base.insert(tok.to_string(), Vec::new());
            }
        }
    }

    order
        .into_iter()
        .map(|base| {
            let mut efforts = efforts_by_base.remove(&base).unwrap_or_default();
            efforts.sort_by_key(|e| {
                KNOWN_EFFORTS
                    .iter()
                    .position(|k| *k == e.as_str())
                    .unwrap_or(KNOWN_EFFORTS.len())
            });
            SuggestedModelView {
                provider: "antigravity".to_string(),
                name: default_model_name(&base),
                cli_model_id: base,
                efforts,
            }
        })
        .collect()
}

/// Filters CLI-discovered models down to providers in `cfg` and models not yet in `cfg`.
pub fn suggested_models_for(
    cfg: &Config,
    discovered: &[SuggestedModelView],
) -> Vec<SuggestedModelView> {
    discovered
        .iter()
        .filter(|s| {
            cfg.providers.contains_key(&s.provider)
                && !cfg.models.values().any(|m| {
                    m.provider == s.provider
                        && (m.cli_model_id == s.cli_model_id
                            || m.matches_cli_model_id(&s.cli_model_id))
                })
        })
        .cloned()
        .collect()
}

#[cfg(test)]
pub fn cached_agy_models() -> Vec<SuggestedModelView> {
    Vec::new()
}

#[cfg(not(test))]
pub fn cached_agy_models() -> Vec<SuggestedModelView> {
    use std::process::{Command, Stdio};
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};

    const TTL: Duration = Duration::from_secs(600);
    const TIMEOUT: Duration = Duration::from_secs(3);

    #[derive(Default)]
    struct Cache {
        items: Vec<SuggestedModelView>,
        refreshed_at: Option<Instant>,
        probing: bool,
    }

    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    let mutex = CACHE.get_or_init(|| Mutex::new(Cache::default()));
    let mut guard = mutex.lock().unwrap_or_else(|e| e.into_inner());
    let stale = guard.refreshed_at.is_none_or(|t| t.elapsed() >= TTL);
    if stale && !guard.probing {
        let agy_bin = installed::find_command(&installed::path_dirs(), "agy");
        let Some(agy_bin) = agy_bin else {
            guard.refreshed_at = Some(Instant::now());
            return guard.items.clone();
        };
        guard.probing = true;
        std::thread::spawn(move || {
            let parsed = Command::new(agy_bin)
                .arg("models")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .ok()
                .and_then(|mut child| {
                    let deadline = Instant::now() + TIMEOUT;
                    loop {
                        match child.try_wait() {
                            Ok(Some(status)) if status.success() => {
                                return child.wait_with_output().ok();
                            }
                            Ok(Some(_)) | Err(_) => return None,
                            Ok(None) if Instant::now() >= deadline => {
                                let _ = child.kill();
                                let _ = child.wait();
                                return None;
                            }
                            Ok(None) => std::thread::sleep(Duration::from_millis(40)),
                        }
                    }
                })
                .and_then(|out| String::from_utf8(out.stdout).ok())
                .map(|text| parse_agy_models(&text))
                .unwrap_or_default();
            if let Some(m) = CACHE.get() {
                let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
                g.items = parsed;
                g.refreshed_at = Some(Instant::now());
                g.probing = false;
            }
        });
    }
    guard.items.clone()
}

fn tier_rank(tier: &str) -> usize {
    TIERS.iter().position(|t| *t == tier).unwrap_or(TIERS.len())
}

fn difficulty_rank(d: &str) -> usize {
    DIFFICULTY_ORDER
        .iter()
        .position(|x| *x == d)
        .unwrap_or(DIFFICULTY_ORDER.len())
}

#[cfg(test)]
pub fn load(path: &Path) -> ConfigView {
    load_all(path).view
}

#[cfg(test)]
mod tests {
    use super::*;
    use swarmyard::config::AdvisorWho;

    const YAML: &str = include_str!("../../config/default.yaml");

    fn view(yaml: &str) -> ConfigView {
        let cfg = Config::from_yaml(yaml, "test.yaml").unwrap();
        describe(
            Path::new("/Users/me/.config/swarmyard/config.yaml"),
            Some(Path::new("/Users/me")),
            Ok(cfg),
        )
    }

    #[test]
    fn grok_has_a_monitor_switch_only_when_idle_and_never_chooses() {
        let yaml = r#"
providers: {grok: {}}
models:
  sample: {provider: grok, cli_model_id: sample}
levels:
  light: [{model: sample}]
kinds: {review: light}
app: {monitor_grok: false}
"#;
        let mut cfg = Config::from_yaml(yaml, "test.yaml").unwrap();
        let enabled = from_config(String::new(), &cfg);
        assert_eq!(enabled.monitor_grok, None);
        assert!(enabled.chooser.options.iter().all(|o| o.provider != "grok"));
        cfg.providers.get_mut("grok").unwrap().enabled = Some(false);
        assert_eq!(from_config(String::new(), &cfg).monitor_grok, Some(false));
    }

    #[test]
    fn who_picks_is_a_provider_that_is_on_and_can_run_the_picker() {
        let mut cfg = Config::from_yaml(YAML, "test.yaml").unwrap();
        cfg.providers.get_mut("claude").unwrap().enabled = Some(false);
        cfg.providers.get_mut("antigravity").unwrap().enabled = Some(false);
        let picks = |cfg: &Config, usable: bool| {
            picks_now(cfg, &BTreeMap::new(), |_| usable).map(|who| who.provider)
        };
        assert_eq!(picks(&cfg, true).as_deref(), Some("codex"));
        // A Codex CLI that cannot run the picker is not said to pick.
        assert_eq!(picks(&cfg, false), None);
        cfg.providers.get_mut("codex").unwrap().enabled = Some(false);
        assert_eq!(picks(&cfg, true), None);
    }

    #[test]
    fn the_effort_decides_the_level_of_a_model_in_two() {
        let entry = |model: &str, effort: &str| ModelEntry {
            prioritize: false,
            model: model.to_string(),
            effort: effort.to_string(),
        };
        let level = |level: &str, entries| LevelView {
            level: level.to_string(),
            entries,
        };
        let v = ConfigView {
            levels: vec![
                level("light", vec![entry("small", "auto")]),
                level("standard", vec![entry("both", "high")]),
                level("frontier", vec![entry("both", "xhigh")]),
            ],
            ..ConfigView::default()
        };
        assert_eq!(v.level_of("small", Some("high")), Some("light"));
        assert_eq!(v.level_of("both", Some("high")), Some("standard"));
        assert_eq!(v.level_of("both", Some("xhigh")), Some("frontier"));
        assert_eq!(v.level_of("both", None), Some("standard"));
        assert_eq!(v.level_of("other", None), None);
    }

    #[test]
    fn default_config_shows_levels_models_and_on_request() {
        let v = view(YAML);
        assert_eq!(v.path, "~/.config/swarmyard/config.yaml");
        assert_eq!(v.error, None);
        assert_eq!(
            v.levels
                .iter()
                .map(|l| l.level.as_str())
                .collect::<Vec<_>>(),
            ["light", "standard", "frontier"]
        );
        let kinds: Vec<_> = v.kinds.iter().map(|k| k.kind.as_str()).collect();
        let first_standard = v
            .kinds
            .iter()
            .position(|k| k.min_tier.as_deref() == Some("standard"))
            .unwrap();
        let first_frontier = v
            .kinds
            .iter()
            .position(|k| k.min_tier.as_deref() == Some("frontier"))
            .unwrap();
        assert!(first_standard < first_frontier);
        assert!(kinds.windows(2).all(|w| w[0] != w[1]));
        let plain = v.kinds.iter().find(|k| k.kind == "implementation").unwrap();
        assert!(plain.min_tier.is_some());
        assert!(v.models.iter().any(|m| m.model_use == ModelUse::OnRequest));
        assert_eq!(v.models.last().unwrap().model_use, ModelUse::OnRequest);
        let names: Vec<_> = v.providers.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["claude", "codex", "antigravity"]);
        let claude = &v.providers[0];
        assert_eq!(claude.default_quotas, ["weekly"]);
        assert_eq!(claude.quota_choices, ["weekly", "five_hour", "fable"]);
    }

    #[test]
    fn pinned_cells_keep_order_model_ids_and_used_by() {
        let yaml = "\
providers:
  claude: {enabled: true, reserve: 10}
models:
  Sonnet-X: {provider: claude, cli_model_id: sonnet, wrapper: claude-agent, tier: standard}
  opus: {provider: claude, cli_model_id: opus, wrapper: claude-agent, tier: frontier}
kinds:
  zeta: light
  alpha: standard
  review: frontier
cells:
  zeta:
    ultrahard:
      - {model: opus, weight: 1, effort: xhigh}
    low:
      - {model: Sonnet-X, weight: 1, effort: medium}
      - {model: opus, weight: 1, effort: high}
  pinned_only:
    default:
      - {model: opus, weight: 1, effort: high}
chooser:
  enabled: true
  provider: claude
  cli_model_id: sonnet
";
        let v = view(yaml);
        let order: Vec<_> = v.kinds.iter().map(|k| k.kind.as_str()).collect();
        assert_eq!(order, ["zeta", "alpha", "review", "pinned_only"]);
        let zeta = &v.kinds[0];
        let diffs: Vec<_> = zeta.pinned.iter().map(|p| p.difficulty.as_str()).collect();
        assert_eq!(diffs, ["low", "ultrahard"]);
        let low: Vec<_> = zeta.pinned[0]
            .models
            .iter()
            .map(|m| (m.model.as_str(), m.effort.as_str()))
            .collect();
        assert_eq!(low, [("Sonnet-X", "medium"), ("opus", "high")]);
        assert_eq!(v.kinds[3].min_tier, None);
        let sonnet = v.models.iter().find(|m| m.id == "Sonnet-X").unwrap();
        assert_eq!(sonnet.used_by, ["level:standard", "task:zeta", "chooser"]);
        let opus = v.models.iter().find(|m| m.id == "opus").unwrap();
        assert_eq!(
            opus.used_by,
            ["level:frontier", "task:pinned_only", "task:zeta", "advisor"]
        );
        assert_eq!(v.providers[0].reserve, 10.0);
    }

    #[test]
    fn a_broken_config_keeps_path_and_error_only() {
        let err = Config::from_yaml("kinds: [not, a, map]", "bad.yaml").unwrap_err();
        let v = describe(
            Path::new("/Users/me/cfg.yaml"),
            Some(Path::new("/Users/me")),
            Err(err),
        );
        assert_eq!(v.path, "~/cfg.yaml");
        assert!(v.error.as_deref().is_some_and(|e| e.contains("bad.yaml")));
        assert!(
            v.providers.is_empty()
                && v.models.is_empty()
                && v.levels.is_empty()
                && v.kinds.is_empty()
        );
    }

    #[test]
    fn missing_file_is_an_error_with_the_path() {
        let v = load(Path::new("/definitely/not/here.yaml"));
        assert_eq!(v.path, "/definitely/not/here.yaml");
        assert!(v.error.is_some());
        assert!(v.kinds.is_empty());
    }

    #[test]
    fn home_is_shortened_only_on_a_path_boundary() {
        let home = Some(Path::new("/Users/me"));
        assert_eq!(display_path(Path::new("/Users/me"), home), "~");
        assert_eq!(
            display_path(Path::new("/Users/mex/c.yaml"), home),
            "/Users/mex/c.yaml"
        );
        assert_eq!(display_path(Path::new("/etc/c.yaml"), home), "/etc/c.yaml");
        assert_eq!(
            display_path(Path::new("/Users/me/c.yaml"), None),
            "/Users/me/c.yaml"
        );
    }

    #[test]
    fn advisor_view_reports_automatic_and_custom_lists() {
        let v = view(YAML);
        assert!(v.advisor.enabled);
        assert!(v.advisor.automatic);
        assert_eq!(v.advisor.who, AdvisorWho::OtherCompany);
        assert!(!v.advisor.normal.is_empty());
        assert!(!v.advisor.last_resort.is_empty());

        let custom = "\
providers: {claude: {}}
models:
  fast: {name: Fast, provider: claude, cli_model_id: c-fast, efforts: [low, high]}
  deep: {name: Deep, provider: claude, cli_model_id: c-deep, efforts: [high, xhigh], use: on_request}
levels:
  light: [{model: fast, effort: auto}]
  standard: []
  frontier: []
kinds: {docs: light}
advisor:
  enabled: true
  who: any_other_model
  normal: [{model: fast, effort: high}]
  last_resort: [{model: deep, effort: xhigh}]
";
        let cv = view(custom);
        assert!(!cv.advisor.automatic);
        assert_eq!(cv.advisor.who, AdvisorWho::AnyOtherModel);
        assert_eq!(
            cv.advisor.normal,
            vec![ModelEntry {
                prioritize: false,
                model: "fast".into(),
                effort: "high".into()
            }]
        );
        assert_eq!(
            cv.advisor.last_resort,
            vec![ModelEntry {
                prioritize: false,
                model: "deep".into(),
                effort: "xhigh".into()
            }]
        );
    }

    #[test]
    fn serializes_to_contract_i_shape() {
        let v = serde_json::to_value(view(YAML)).unwrap();
        let obj = v.as_object().unwrap();
        for key in [
            "path",
            "error",
            "providers",
            "models",
            "levels",
            "kinds",
            "chooser",
            "advisor",
            "suggested_models",
            "pace_slack",
            "can_undo",
            "live_card",
            "card_style",
            "dock_hover",
            "theme",
            "auto_update",
            "monitor_grok",
        ] {
            assert!(obj.contains_key(key), "{key}");
        }
        assert!(v["error"].is_null());
        assert_eq!(v["levels"].as_array().unwrap().len(), 3);
        let first_model = v["models"][0].as_object().unwrap();
        for key in [
            "id",
            "name",
            "provider",
            "cli_model_id",
            "efforts",
            "use",
            "quotas",
            "quota_choices",
            "used_by",
        ] {
            assert!(first_model.contains_key(key), "model missing {key}");
        }
        assert!(v["advisor"]["automatic"].is_boolean());
        assert!(v["advisor"]["who"].is_string());
        assert!(v["advisor"]["normal"].is_array());
        assert!(v["advisor"]["last_resort"].is_array());
        assert!(v["suggested_models"].is_array());
    }

    #[test]
    fn chooser_options_follow_config_without_hardcoded_models() {
        let custom = "\
providers: {claude: {}}
models:
  alpha: {name: Alpha Fast, provider: claude, cli_model_id: alpha-1, efforts: [low, medium]}
  beta: {name: Beta Deep, provider: claude, cli_model_id: beta-1, efforts: [high], use: on_request}
levels:
  light: [{model: alpha, effort: auto}]
  standard: []
  frontier: []
kinds: {docs: light}
chooser:
  enabled: true
  provider: claude
  cli_model_id: alpha-1
";
        let cv = view(custom);
        assert_eq!(cv.chooser.options[0].provider, AUTO_CHOOSER);
        assert_eq!(
            cv.chooser.options[1..],
            vec![ChooserOptionView {
                provider: "claude".into(),
                cli_model_id: "alpha-1".into(),
                label: "Alpha Fast".into(),
            }]
        );
    }

    #[test]
    fn agy_suggestions_group_efforts_and_exclude_existing_models() {
        let raw = "\
Available models:
  gemini-5-nova-low
  gemini-5-nova-high
  gemini-5-nova-medium
  gemini-5-lite
  claude-something-ignored
";
        let parsed = parse_agy_models(raw);
        assert_eq!(
            parsed,
            vec![
                SuggestedModelView {
                    provider: "antigravity".into(),
                    name: "Gemini 5 Nova".into(),
                    cli_model_id: "gemini-5-nova".into(),
                    efforts: vec!["low".into(), "medium".into(), "high".into()],
                },
                SuggestedModelView {
                    provider: "antigravity".into(),
                    name: "Gemini 5 Lite".into(),
                    cli_model_id: "gemini-5-lite".into(),
                    efforts: Vec::new(),
                },
            ]
        );

        let cfg = Config::from_yaml(
            "\
providers: {antigravity: {}}
models:
  nova: {name: Nova, provider: antigravity, cli_model_id: gemini-5-nova, efforts: [low, medium, high]}
levels: {light: [{model: nova, effort: auto}], standard: [], frontier: []}
kinds: {docs: light}
",
            "test.yaml",
        )
        .unwrap();
        let filtered = suggested_models_for(&cfg, &parsed);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].cli_model_id, "gemini-5-lite");
    }

    #[test]
    fn foreign_single_provider_setup_with_two_last_resort_advisors_drives_view_plan_and_advise() {
        use jiff::{SignedDuration, Timestamp};
        use std::collections::HashMap;
        use swarmyard::pace::{self, Input, Step};
        use swarmyard::provider::{Reading, ReadingStatus, Window};

        let foreign_yaml = "\
providers:
  claude:
    reserve: 10
models:
  breeze:   {name: Breeze Mini,     provider: claude, cli_model_id: acme-breeze-1, efforts: [low, medium],         quotas: [weekly, five_hour]}
  forge:    {name: Forge Workhorse, provider: claude, cli_model_id: acme-forge-2,  efforts: [medium, high, xhigh], quotas: [weekly]}
  oracle-a: {name: Oracle Alpha,    provider: claude, cli_model_id: acme-oracle-a, efforts: [high, xhigh],         quotas: [weekly, alpha_cap], use: on_request}
  oracle-b: {name: Oracle Beta,     provider: claude, cli_model_id: acme-oracle-b, efforts: [high, xhigh],         quotas: [weekly, beta_cap],  use: on_request}
levels:
  light:
    - {model: breeze, effort: auto}
  standard:
    - {model: forge, effort: medium}
  frontier:
    - {model: forge, effort: xhigh}
kinds:
  triage: light
  implementation: standard
  review: frontier
chooser:
  enabled: true
  provider: claude
  cli_model_id: acme-breeze-1
advisor:
  enabled: true
  who: any_other_model
  normal:
    - {model: forge,  effort: auto}
    - {model: breeze, effort: medium}
  last_resort:
    - {model: oracle-a, effort: xhigh}
    - {model: oracle-b, effort: high}
";
        let shipped = Config::from_yaml(YAML, "default.yaml").unwrap();
        let shipped_names: BTreeSet<String> = shipped
            .models
            .iter()
            .flat_map(|(id, m)| {
                [
                    id.to_lowercase(),
                    m.name.to_lowercase(),
                    m.cli_model_id.to_lowercase(),
                ]
            })
            .collect();

        let cfg = Config::from_yaml(foreign_yaml, "foreign.yaml").unwrap();
        for (id, m) in &cfg.models {
            for candidate in [
                id.to_lowercase(),
                m.name.to_lowercase(),
                m.cli_model_id.to_lowercase(),
            ] {
                assert!(
                    !shipped_names.contains(&candidate),
                    "foreign model {candidate:?} overlaps default.yaml"
                );
            }
        }
        assert_eq!(cfg.providers.len(), 1);

        // 1. Snapshot view (`config_view`).
        let v = describe(
            Path::new("/Users/me/.config/swarmyard/config.yaml"),
            Some(Path::new("/Users/me")),
            Ok(cfg.clone()),
        );
        assert_eq!(v.providers.len(), 1);
        assert_eq!(v.models.len(), 4);
        assert!(!v.advisor.automatic);
        assert_eq!(v.advisor.who, AdvisorWho::AnyOtherModel);
        assert_eq!(v.advisor.normal.len(), 2);
        assert_eq!(v.advisor.last_resort.len(), 2);
        let forge_view = v.models.iter().find(|m| m.id == "forge").unwrap();
        assert_eq!(
            forge_view.used_by,
            ["level:standard", "level:frontier", "advisor"]
        );
        let breeze_view = v.models.iter().find(|m| m.id == "breeze").unwrap();
        assert_eq!(breeze_view.used_by, ["level:light", "advisor", "chooser"]);

        // 2. `plan`: routes across levels with fixed efforts and never proposes `on_request` models.
        let now: Timestamp = "2026-12-18T12:00:00Z".parse().unwrap();
        let week = SignedDuration::from_hours(7 * 24);
        let win = |quota: &str, used_pct: f64| Window {
            quota: quota.to_string(),
            account: String::new(),
            used_pct,
            resets_at: Timestamp::from_millisecond(now.as_millisecond() + 84 * 3_600_000).unwrap(),
            length: week,
            read_at: now,
            ok: true,
            active: true,
        };
        fn make_input(c: &Config, now: Timestamp, windows: Vec<Window>) -> Input<'_> {
            Input {
                config: c,
                now,
                readings: BTreeMap::from([(
                    "claude".to_string(),
                    Reading {
                        provider: "claude".to_string(),
                        taken_at: now,
                        status: ReadingStatus::Ok,
                        err: String::new(),
                        windows,
                        credits: Vec::new(),
                        available_credits: 0,
                        newer_err: String::new(),
                        plan: String::new(),
                    },
                )]),
                pending: Vec::new(),
                cursors: HashMap::new(),
                prefer: Vec::new(),
                exclude: BTreeSet::new(),
            }
        }

        let planned = pace::plan(
            &make_input(
                &cfg,
                now,
                vec![
                    win("weekly", 20.0),
                    win("five_hour", 10.0),
                    win("alpha_cap", 0.0),
                    win("beta_cap", 0.0),
                ],
            ),
            &[
                Step {
                    kind: "triage".into(),
                    difficulty: "low".into(),
                    ..Step::default()
                },
                Step {
                    kind: "implementation".into(),
                    difficulty: "medium".into(),
                    ..Step::default()
                },
                Step {
                    kind: "review".into(),
                    difficulty: "ultrahard".into(),
                    ..Step::default()
                },
            ],
        )
        .unwrap();
        assert_eq!(planned.assignments[0].model, "breeze");
        assert_eq!(planned.assignments[0].cli_model_id, "acme-breeze-1");
        assert_eq!(planned.assignments[0].effort, "medium");
        assert_eq!(planned.assignments[1].model, "forge");
        assert_eq!(planned.assignments[1].effort, "medium");
        assert_eq!(planned.assignments[2].model, "forge");
        assert_eq!(planned.assignments[2].effort, "xhigh");

        // Even when `weekly` is ahead of pace (80% used halfway through the week),
        // `plan` never assigns `oracle-a` or `oracle-b`.
        let ahead_plan = pace::plan(
            &make_input(
                &cfg,
                now,
                vec![
                    win("weekly", 80.0),
                    win("alpha_cap", 5.0),
                    win("beta_cap", 5.0),
                ],
            ),
            &[Step {
                kind: "review".into(),
                difficulty: "ultrahard".into(),
                ..Step::default()
            }],
        )
        .unwrap();
        assert_eq!(ahead_plan.assignments[0].model, "forge");

        // 3. `advise`: caller `acme-forge-2` never advises itself (`any_other_model`),
        // uses normal advisor `breeze` when under pace, and fails over between the two
        // last-resort advisors (`oracle-a` and `oracle-b`) on `ultrahard` when ahead of pace.
        let advise_for = |difficulty: &str, windows: Vec<Window>| {
            let mut adv_cfg = cfg.clone();
            // Build the exact advisor cell excluding caller `acme-forge-2`, as `advisor::request` does.
            let entries: Vec<_> = adv_cfg
                .advisor_entries(difficulty)
                .into_iter()
                .filter(|e| !adv_cfg.models[&e.model].matches_cli_model_id("acme-forge-2"))
                .collect();
            adv_cfg.cells.insert(
                "advise".into(),
                BTreeMap::from([(difficulty.to_string(), entries)]),
            );
            let inp = make_input(&adv_cfg, now, windows);
            pace::plan(
                &inp,
                &[Step {
                    kind: "advise".into(),
                    difficulty: difficulty.into(),
                    ..Step::default()
                }],
            )
            .unwrap()
            .assignments
            .remove(0)
        };

        // Under pace on medium -> normal advisor `breeze` (never `forge` itself, never last-resort).
        let normal_pick = advise_for(
            "medium",
            vec![
                win("weekly", 20.0),
                win("five_hour", 10.0),
                win("alpha_cap", 0.0),
                win("beta_cap", 0.0),
            ],
        );
        assert_eq!(normal_pick.model, "breeze");
        assert_eq!(normal_pick.effort, "medium");

        // Under pace on ultrahard -> still normal advisor `breeze` (weight 50 beats last-resort weight 1).
        let under_ultra = advise_for(
            "ultrahard",
            vec![
                win("weekly", 20.0),
                win("five_hour", 10.0),
                win("alpha_cap", 0.0),
                win("beta_cap", 0.0),
            ],
        );
        assert_eq!(under_ultra.model, "breeze");

        // Normal advisor `breeze` ahead of pace on `five_hour` (80% used halfway through window),
        // `alpha_cap` under pace and `beta_cap` at 96% limit -> first last-resort `oracle-a`.
        let lr_first = advise_for(
            "ultrahard",
            vec![
                win("weekly", 20.0),
                win("five_hour", 80.0),
                win("alpha_cap", 10.0),
                win("beta_cap", 96.0),
            ],
        );
        assert_eq!(lr_first.model, "oracle-a");
        assert_eq!(lr_first.cli_model_id, "acme-oracle-a");
        assert_eq!(lr_first.effort, "xhigh");

        // Normal advisor `breeze` ahead of pace and `alpha_cap` at 96% limit -> second last-resort `oracle-b`.
        let lr_second = advise_for(
            "ultrahard",
            vec![
                win("weekly", 20.0),
                win("five_hour", 80.0),
                win("alpha_cap", 96.0),
                win("beta_cap", 10.0),
            ],
        );
        assert_eq!(lr_second.model, "oracle-b");
        assert_eq!(lr_second.cli_model_id, "acme-oracle-b");
        assert_eq!(lr_second.effort, "high");
    }

    /// For `scripts/readme-pictures.py`: `SWARMYARD_VIEW=<file> cargo test -- --ignored write_the_view`
    #[test]
    #[ignore = "writes the settings of the default config as the page gets them"]
    fn write_the_view_of_the_default_config() {
        let cfg = Config::from_yaml(YAML, "config/default.yaml");
        let mut view = describe(Path::new("config.yaml"), None, cfg);
        for p in &mut view.providers {
            p.installed = true;
        }
        let file = std::env::var("SWARMYARD_VIEW").unwrap();
        std::fs::write(format!("{file}.js"), provider_script()).unwrap();
        std::fs::write(file, serde_json::to_vec(&view).unwrap()).unwrap();
    }

    #[test]
    fn no_default_config_model_name_appears_in_desktop_dist_or_non_test_rust_code() {
        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("workspace root");
        let shipped = Config::from_yaml(YAML, "config/default.yaml").unwrap();
        let mut forbidden = BTreeSet::new();
        for (id, m) in shipped
            .models
            .iter()
            .chain(&swarmyard::config::more_providers().models)
        {
            forbidden.insert(id.to_lowercase());
            forbidden.insert(m.name.to_lowercase());
            forbidden.insert(m.cli_model_id.to_lowercase());
        }
        assert!(!forbidden.is_empty());

        let mut hits = Vec::new();

        // 1. Every file in `desktop/dist` (stripping JS/CSS/HTML comments so code and UI text are checked).
        let dist_dir = workspace_root.join("desktop/dist");
        for file in collect_files(&dist_dir) {
            let Ok(raw) = std::fs::read_to_string(&file) else {
                continue;
            };
            let ext = file.extension().and_then(|e| e.to_str()).unwrap_or("");
            let cleaned = match ext {
                "js" | "mjs" | "css" => strip_c_like_comments(&raw),
                "html" => strip_html_and_script_comments(&raw),
                _ => raw,
            };
            scan_text_for_terms(&file, workspace_root, &cleaned, &forbidden, &mut hits);
        }

        // 2. Every non-test Rust item in `src/` and `desktop/src/` (even comments in non-test Rust are checked).
        for rel_dir in ["src", "desktop/src"] {
            for file in collect_files(&workspace_root.join(rel_dir)) {
                if file.extension().and_then(|e| e.to_str()) != Some("rs") {
                    continue;
                }
                let fname = file.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if fname == "tests.rs"
                    || fname.ends_with("_tests.rs")
                    || file
                        .components()
                        .any(|c| c.as_os_str() == std::ffi::OsStr::new("tests"))
                {
                    continue;
                }
                let raw = std::fs::read_to_string(&file).unwrap();
                let non_test = strip_rust_cfg_test_items(&raw);
                scan_text_for_terms(&file, workspace_root, &non_test, &forbidden, &mut hits);
            }
        }

        assert!(
            hits.is_empty(),
            "Default config model names appeared in desktop/dist or non-test Rust code:\n{}",
            hits.join("\n")
        );
    }

    fn collect_files(dir: &Path) -> Vec<std::path::PathBuf> {
        let mut out = Vec::new();
        let Ok(entries) = std::fs::read_dir(dir) else {
            return out;
        };
        let mut entries: Vec<_> = entries.flatten().map(|e| e.path()).collect();
        entries.sort();
        for path in entries {
            if path.is_dir() {
                out.extend(collect_files(&path));
            } else if path.is_file() {
                out.push(path);
            }
        }
        out
    }

    fn scan_text_for_terms(
        file: &Path,
        root: &Path,
        text: &str,
        terms: &BTreeSet<String>,
        hits: &mut Vec<String>,
    ) {
        let rel = file.strip_prefix(root).unwrap_or(file);
        for (line_idx, line) in text.lines().enumerate() {
            let lower = line.to_lowercase();
            for term in terms {
                if contains_whole_term(&lower, term) {
                    hits.push(format!(
                        "{}:{}: found {:?} in {}",
                        rel.display(),
                        line_idx + 1,
                        term,
                        line.trim()
                    ));
                }
            }
        }
    }

    fn contains_whole_term(haystack: &str, term: &str) -> bool {
        let bytes = haystack.as_bytes();
        let mut from = 0;
        while let Some(pos) = haystack[from..].find(term) {
            let start = from + pos;
            let end = start + term.len();
            let before_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
            let after_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
            if before_ok && after_ok {
                return true;
            }
            from = start + 1;
        }
        false
    }

    /// Blanks out `//` and `/* ... */` comments while keeping strings and line numbers intact.
    fn strip_c_like_comments(src: &str) -> String {
        let bytes = src.as_bytes();
        let mut out = src.as_bytes().to_vec();
        let mut i = 0;
        let mut quote: Option<u8> = None;
        while i < bytes.len() {
            if let Some(q) = quote {
                if bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if bytes[i] == q {
                    quote = None;
                }
                i += 1;
                continue;
            }
            if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                while i < bytes.len() && bytes[i] != b'\n' {
                    out[i] = b' ';
                    i += 1;
                }
                continue;
            }
            if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                out[i] = b' ';
                out[i + 1] = b' ';
                i += 2;
                while i < bytes.len() {
                    if bytes[i] == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                        out[i] = b' ';
                        out[i + 1] = b' ';
                        i += 2;
                        break;
                    }
                    if bytes[i] != b'\n' {
                        out[i] = b' ';
                    }
                    i += 1;
                }
                continue;
            }
            if matches!(bytes[i], b'"' | b'\'' | b'`') {
                quote = Some(bytes[i]);
            }
            i += 1;
        }
        String::from_utf8(out).unwrap_or_else(|_| src.to_string())
    }

    fn strip_html_and_script_comments(src: &str) -> String {
        let mut out = src.as_bytes().to_vec();
        let bytes = src.as_bytes();
        let mut i = 0;
        while i + 4 <= bytes.len() {
            if &bytes[i..i + 4] == b"<!--" {
                let mut j = i;
                while j < bytes.len() {
                    if j + 3 <= bytes.len() && &bytes[j..j + 3] == b"-->" {
                        out[j] = b' ';
                        out[j + 1] = b' ';
                        out[j + 2] = b' ';
                        j += 3;
                        break;
                    }
                    if out[j] != b'\n' {
                        out[j] = b' ';
                    }
                    j += 1;
                }
                i = j;
                continue;
            }
            i += 1;
        }
        String::from_utf8(out).unwrap_or_else(|_| src.to_string())
    }

    /// Blanks out `#[cfg(test)]` items in Rust files while preserving line numbers.
    fn strip_rust_cfg_test_items(src: &str) -> String {
        let bytes = src.as_bytes();
        let mut out = bytes.to_vec();
        let needle = b"#[cfg(test)]";
        let mut i = 0;
        while i + needle.len() <= bytes.len() {
            let Some(rel) = src[i..].find("#[cfg(test)]") else {
                break;
            };
            let start = i + rel;
            let mut j = start + needle.len();
            let mut depth = 0usize;
            let mut saw_brace = false;
            while j < bytes.len() {
                // Line comment
                if bytes[j] == b'/' && j + 1 < bytes.len() && bytes[j + 1] == b'/' {
                    while j < bytes.len() && bytes[j] != b'\n' {
                        j += 1;
                    }
                    continue;
                }
                // Block comment
                if bytes[j] == b'/' && j + 1 < bytes.len() && bytes[j + 1] == b'*' {
                    j += 2;
                    while j + 1 < bytes.len() && !(bytes[j] == b'*' && bytes[j + 1] == b'/') {
                        j += 1;
                    }
                    j = (j + 2).min(bytes.len());
                    continue;
                }
                // Raw string `r#"..."#`
                if bytes[j] == b'r' && j + 1 < bytes.len() && matches!(bytes[j + 1], b'#' | b'"') {
                    let mut hashes = 0usize;
                    let mut k = j + 1;
                    while k < bytes.len() && bytes[k] == b'#' {
                        hashes += 1;
                        k += 1;
                    }
                    if k < bytes.len() && bytes[k] == b'"' {
                        k += 1;
                        while k < bytes.len() {
                            if bytes[k] == b'"'
                                && k + hashes < bytes.len()
                                && bytes[k + 1..=k + hashes].iter().all(|&b| b == b'#')
                            {
                                k += hashes + 1;
                                break;
                            }
                            k += 1;
                        }
                        j = k;
                        continue;
                    }
                }
                // Normal string `"..."`
                if bytes[j] == b'"' {
                    j += 1;
                    while j < bytes.len() {
                        if bytes[j] == b'\\' {
                            j += 2;
                            continue;
                        }
                        if bytes[j] == b'"' {
                            j += 1;
                            break;
                        }
                        j += 1;
                    }
                    continue;
                }
                // Char literal `'x'` or `'\x'` (not lifetime `'a`)
                if bytes[j] == b'\'' && j + 2 < bytes.len() {
                    if bytes[j + 1] == b'\\' {
                        let mut k = j + 2;
                        while k < bytes.len() && bytes[k] != b'\'' && bytes[k] != b'\n' {
                            k += 1;
                        }
                        if k < bytes.len() && bytes[k] == b'\'' {
                            j = k + 1;
                            continue;
                        }
                    } else if bytes[j + 2] == b'\'' {
                        j += 3;
                        continue;
                    }
                }
                if bytes[j] == b'{' {
                    depth += 1;
                    saw_brace = true;
                } else if bytes[j] == b'}' {
                    depth = depth.saturating_sub(1);
                    if saw_brace && depth == 0 {
                        j += 1;
                        break;
                    }
                } else if bytes[j] == b';' && !saw_brace && depth == 0 {
                    j += 1;
                    break;
                }
                j += 1;
            }
            for b in &mut out[start..j.min(bytes.len())] {
                if *b != b'\n' {
                    *b = b' ';
                }
            }
            i = j;
        }
        String::from_utf8(out).unwrap_or_else(|_| src.to_string())
    }
}

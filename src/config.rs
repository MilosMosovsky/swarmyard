//! Loads and validates the routing configuration (YAML).

use crate::provider::QUOTA_WEEKLY;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;
use thiserror::Error;

pub const DIFFICULTIES: &[&str] = &["low", "medium", "ultrahard"];
pub const DEFAULT_DIFFICULTY: &str = "default";
pub const DEFAULT_STALE_MINUTES: u64 = 75;
pub const CLAUDE_DEFAULT_RESERVE: f64 = 10.0;
pub const WRAPPERS: &[&str] = &["claude-agent", "codex-wrapper", "agy-wrapper"];
pub const AGY_MODEL_PREFIX: &str = "gemini-";
pub const TIERS: &[&str] = &["light", "standard", "frontier"];
pub const ULTRAHARD_TIER: &str = "frontier";

const TIER_WEIGHTS: &[i32] = &[50, 30, 10];
const PREMIUM_WEIGHT: i32 = 1;
const DEFAULT_CHOOSER_TIMEOUT_SECONDS: u64 = 45;
const DEFAULT_USAGE_THRESHOLD: f64 = 95.0;
const DEFAULT_MIN_HOURS_TO_RESET: f64 = 12.0;
const DEFAULT_EXPIRY_WARNING_HOURS: f64 = 48.0;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("read config: {0}")]
    Io(#[from] std::io::Error),
    #[error("parse config {path}: {source}")]
    Parse {
        path: String,
        source: serde_yaml_ng::Error,
    },
    #[error("config {path}: {msg}")]
    Invalid { path: String, msg: String },
    #[error("{0}")]
    Message(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaudeAccount {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub config_dir: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ProviderConfig {
    #[serde(default)]
    pub enabled: Option<bool>,
    /// Percent of the weekly quota kept free for interactive use.
    #[serde(default)]
    pub reserve: Option<f64>,
    /// How old the newest reading may be before the provider counts as unknown.
    #[serde(default)]
    pub stale_minutes: u64,
    /// Configured Claude Code accounts (CLAUDE_CONFIG_DIR style); empty means default `~/.claude`.
    #[serde(default)]
    pub accounts: Vec<ClaudeAccount>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelConfig {
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub cli_model_id: String,
    #[serde(default)]
    pub wrapper: String,
    #[serde(default)]
    pub quotas: Vec<String>,
    #[serde(default)]
    pub tier: String,
    /// Fixed effort for models whose CLI ID carries it; empty means follow step difficulty.
    #[serde(default)]
    pub effort: String,
    /// Set for models listed under `advisors`.
    #[serde(skip)]
    pub premium: bool,
}

impl ModelConfig {
    pub fn origin(&self) -> Option<&'static str> {
        provider_origin(&self.provider)
    }

    pub fn effort_for(&self, difficulty: &str) -> &str {
        if !self.effort.is_empty() {
            return &self.effort;
        }
        match difficulty {
            "low" => "medium",
            "medium" => "high",
            "ultrahard" => "xhigh",
            _ => "",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ChooserConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub cli_model_id: String,
    #[serde(default)]
    pub timeout_seconds: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub weight: i32,
    #[serde(default)]
    pub effort: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ResetAdviceConfig {
    #[serde(default)]
    pub usage_threshold: f64,
    #[serde(default)]
    pub min_hours_to_reset: f64,
    #[serde(default)]
    pub expiry_warning_hours: f64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cell {
    pub key: String,
    pub entries: Vec<Entry>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderConfig>,
    #[serde(default)]
    pub models: BTreeMap<String, ModelConfig>,
    #[serde(default)]
    pub advisors: BTreeMap<String, ModelConfig>,
    #[serde(default)]
    pub kinds: BTreeMap<String, String>,
    #[serde(default)]
    pub cells: BTreeMap<String, BTreeMap<String, Vec<Entry>>>,
    #[serde(default)]
    pub chooser: ChooserConfig,
    #[serde(default)]
    pub pending_estimates: BTreeMap<String, f64>,
    #[serde(default)]
    pub pace_slack: f64,
    #[serde(default)]
    pub reset_advice: ResetAdviceConfig,
}

type RawDiffMap = BTreeMap<String, Option<Vec<Entry>>>;
type RawCells = BTreeMap<String, Option<RawDiffMap>>;

/// Raw YAML shape allowing null mapping entries (e.g. `claude:` or `foo:`) so validation
/// handles them identically to the Go YAML loader.
#[derive(Debug, Default, Deserialize)]
struct RawConfig {
    #[serde(default)]
    providers: BTreeMap<String, Option<ProviderConfig>>,
    #[serde(default)]
    models: BTreeMap<String, Option<ModelConfig>>,
    #[serde(default)]
    advisors: BTreeMap<String, Option<ModelConfig>>,
    #[serde(default)]
    kinds: BTreeMap<String, String>,
    #[serde(default)]
    cells: RawCells,
    #[serde(default)]
    chooser: Option<ChooserConfig>,
    #[serde(default)]
    pending_estimates: Option<BTreeMap<String, f64>>,
    #[serde(default)]
    pace_slack: f64,
    #[serde(default)]
    reset_advice: Option<ResetAdviceConfig>,
}

impl Config {
    /// Load, apply defaults, and validate a routing config file.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let raw = std::fs::read_to_string(path)?;
        Self::from_yaml(&raw, &path.display().to_string())
    }

    /// Like `load`, but when `path` is the default location and the file does not
    /// exist, uses the built-in default config. Any other path must exist.
    pub fn load_or_builtin(path: &Path) -> Result<Self, ConfigError> {
        match std::fs::read_to_string(path) {
            Ok(raw) => Self::from_yaml(&raw, &path.display().to_string()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && builtin_applies(path) => {
                Self::from_yaml(DEFAULT_YAML, "built-in default config")
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Parse, apply defaults, and validate a routing config from YAML text.
    pub fn from_yaml(yaml: &str, label: &str) -> Result<Self, ConfigError> {
        let raw: RawConfig =
            serde_yaml_ng::from_str(yaml).map_err(|source| ConfigError::Parse {
                path: label.to_string(),
                source,
            })?;

        let providers = raw
            .providers
            .into_iter()
            .map(|(k, v)| (k, v.unwrap_or_default()))
            .collect();

        let mut empty_models = BTreeSet::new();
        let mut models = BTreeMap::new();
        for (id, m) in raw.models {
            match m {
                Some(mc) => {
                    models.insert(id, mc);
                }
                None => {
                    empty_models.insert(id);
                }
            }
        }

        let mut advisors = BTreeMap::new();
        for (id, m) in raw.advisors {
            if models.contains_key(&id) || empty_models.contains(&id) {
                return Err(ConfigError::Invalid {
                    path: label.to_string(),
                    msg: format!("model {id:?} is listed under both models and advisors"),
                });
            }
            match m {
                Some(mc) => {
                    advisors.insert(id, mc);
                }
                None => {
                    empty_models.insert(id);
                }
            }
        }

        let cells = raw
            .cells
            .into_iter()
            .map(|(kind, by_diff)| {
                let map = by_diff
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(diff, entries)| (diff, entries.unwrap_or_default()))
                    .collect();
                (kind, map)
            })
            .collect();

        let mut cfg = Self {
            providers,
            models,
            advisors,
            kinds: raw.kinds,
            cells,
            chooser: raw.chooser.unwrap_or_default(),
            pending_estimates: raw.pending_estimates.unwrap_or_default(),
            pace_slack: raw.pace_slack,
            reset_advice: raw.reset_advice.unwrap_or_default(),
        };

        cfg.merge_advisors(label)?;
        cfg.apply_defaults();
        cfg.validate(label, &empty_models)?;
        Ok(cfg)
    }

    fn merge_advisors(&mut self, label: &str) -> Result<(), ConfigError> {
        let advisors = std::mem::take(&mut self.advisors);
        for (id, mut m) in advisors {
            if self.models.contains_key(&id) {
                return Err(ConfigError::Invalid {
                    path: label.to_string(),
                    msg: format!("model {id:?} is listed under both models and advisors"),
                });
            }
            m.premium = true;
            self.models.insert(id, m);
        }
        Ok(())
    }

    fn apply_defaults(&mut self) {
        for (name, p) in &mut self.providers {
            if p.enabled.is_none() {
                p.enabled = Some(true);
            }
            if p.reserve.is_none() {
                p.reserve = Some(if name == "claude" {
                    CLAUDE_DEFAULT_RESERVE
                } else {
                    0.0
                });
            }
            if p.stale_minutes == 0 {
                p.stale_minutes = DEFAULT_STALE_MINUTES;
            }
        }
        for m in self.models.values_mut() {
            if m.quotas.is_empty() {
                m.quotas = vec![QUOTA_WEEKLY.to_string()];
            }
        }
        for (diff, default_val) in [("low", 0.2), ("medium", 0.5), ("ultrahard", 1.5)] {
            self.pending_estimates
                .entry(diff.to_string())
                .or_insert(default_val);
        }
        if self.chooser.timeout_seconds == 0 {
            self.chooser.timeout_seconds = DEFAULT_CHOOSER_TIMEOUT_SECONDS;
        }
        if self.reset_advice.usage_threshold == 0.0 {
            self.reset_advice.usage_threshold = DEFAULT_USAGE_THRESHOLD;
        }
        if self.reset_advice.min_hours_to_reset == 0.0 {
            self.reset_advice.min_hours_to_reset = DEFAULT_MIN_HOURS_TO_RESET;
        }
        if self.reset_advice.expiry_warning_hours == 0.0 {
            self.reset_advice.expiry_warning_hours = DEFAULT_EXPIRY_WARNING_HOURS;
        }
    }

    fn validate(&self, label: &str, empty_models: &BTreeSet<String>) -> Result<(), ConfigError> {
        let mut errs: Vec<String> = Vec::new();

        if self.providers.is_empty() {
            errs.push("no providers defined".to_string());
        }
        for (name, p) in &self.providers {
            let reserve = p.reserve.unwrap_or(0.0);
            if reserve.is_nan() || !(0.0..100.0).contains(&reserve) {
                errs.push(format!(
                    "provider {name:?}: reserve {reserve} must be in [0, 100)"
                ));
            }
            if !p.accounts.is_empty() {
                if name != "claude" {
                    errs.push(format!(
                        "provider {name:?}: accounts is only supported for claude"
                    ));
                }
                let mut seen_names = BTreeSet::new();
                let mut seen_dirs = BTreeSet::new();
                for acc in &p.accounts {
                    let acc_name = acc.name.trim();
                    let acc_dir = acc.config_dir.trim();
                    if acc_name.is_empty() {
                        errs.push(format!("provider {name:?}: account name is required"));
                    } else if !seen_names.insert(acc_name) {
                        errs.push(format!(
                            "provider {name:?}: duplicate account name {:?}",
                            acc.name
                        ));
                    }
                    if acc_dir.is_empty() {
                        errs.push(format!(
                            "provider {name:?}: account {:?} config_dir is required",
                            acc.name
                        ));
                    } else if !seen_dirs.insert(acc_dir) {
                        errs.push(format!(
                            "provider {name:?}: duplicate account config_dir {:?}",
                            acc.config_dir
                        ));
                    }
                }
            }
        }

        for id in empty_models {
            errs.push(format!("model {id:?} is empty"));
        }

        let mut sorted_wrappers: Vec<&str> = WRAPPERS.to_vec();
        sorted_wrappers.sort_unstable();
        let wrappers_list = sorted_wrappers.join(", ");

        for (id, m) in &self.models {
            if !self.providers.contains_key(&m.provider) {
                errs.push(format!(
                    "model {id:?}: provider {:?} is not defined under providers",
                    m.provider
                ));
            }
            if !WRAPPERS.contains(&m.wrapper.as_str()) {
                errs.push(format!(
                    "model {id:?}: wrapper {:?} is not one of {wrappers_list}",
                    m.wrapper
                ));
            }
            if m.cli_model_id.is_empty() {
                errs.push(format!("model {id:?}: cli_model_id is required"));
            }
            if m.wrapper == "agy-wrapper" && !is_agy_model_id(&m.cli_model_id) {
                errs.push(format!(
                    "model {id:?}: agy-wrapper runs only Gemini models (cli_model_id {:?} must start with {AGY_MODEL_PREFIX:?})",
                    m.cli_model_id
                ));
            }
            if !TIERS.contains(&m.tier.as_str()) {
                errs.push(format!(
                    "model {id:?}: tier {:?} must be one of {}",
                    m.tier,
                    TIERS.join(", ")
                ));
            }
        }

        if self.cells.is_empty() && self.kinds.is_empty() {
            errs.push("no kinds or cells defined".to_string());
        }
        for (kind, tier) in &self.kinds {
            if !TIERS.contains(&tier.as_str()) {
                errs.push(format!(
                    "kind {kind:?}: tier {tier:?} must be one of {}",
                    TIERS.join(", ")
                ));
            }
        }
        if self.chooser.enabled && !is_agy_model_id(&self.chooser.cli_model_id) {
            errs.push(format!(
                "chooser: cli_model_id {:?} must be a Gemini model (it runs through agy)",
                self.chooser.cli_model_id
            ));
        }

        for (kind, by_diff) in &self.cells {
            if by_diff.is_empty() {
                errs.push(format!("cell kind {kind:?} has no difficulties"));
            }
            for (diff, entries) in by_diff {
                let key = cell_key(kind, diff);
                if diff != DEFAULT_DIFFICULTY && !is_difficulty(diff) {
                    errs.push(format!(
                        "cell {key}: difficulty {diff:?} must be one of {}, {DEFAULT_DIFFICULTY}",
                        DIFFICULTIES.join(", ")
                    ));
                }
                if entries.is_empty() {
                    errs.push(format!("cell {key} is empty"));
                }
                let mut seen = BTreeSet::new();
                for e in entries {
                    match self.models.get(&e.model) {
                        None if !empty_models.contains(&e.model) => {
                            errs.push(format!(
                                "cell {key}: model {:?} is not defined under models",
                                e.model
                            ));
                        }
                        Some(m) if m.premium => {
                            errs.push(format!(
                                "cell {key}: model {:?} is advisor-only and cannot be pinned to a step",
                                e.model
                            ));
                        }
                        _ => {}
                    }
                    if !seen.insert(e.model.as_str()) {
                        errs.push(format!("cell {key}: model {:?} listed twice", e.model));
                    }
                    if e.weight <= 0 {
                        errs.push(format!(
                            "cell {key}: model {:?} weight {} must be positive",
                            e.model, e.weight
                        ));
                    }
                    if e.effort.is_empty() {
                        errs.push(format!("cell {key}: model {:?} needs an effort", e.model));
                    }
                }
            }
        }

        if self.pace_slack.is_nan() || !(0.0..100.0).contains(&self.pace_slack) {
            errs.push(format!(
                "pace_slack {} must be in [0, 100)",
                self.pace_slack
            ));
        }
        for (d, &v) in &self.pending_estimates {
            if v.is_nan() || v < 0.0 {
                errs.push(format!("pending_estimates.{d} must not be negative"));
            }
        }

        if !errs.is_empty() {
            errs.sort();
            return Err(ConfigError::Invalid {
                path: label.to_string(),
                msg: format!("invalid:\n  {}", errs.join("\n  ")),
            });
        }
        Ok(())
    }

    pub fn cell(&self, kind: &str, difficulty: &str) -> Result<Cell, ConfigError> {
        let by_diff = self.cells.get(kind);
        let min_tier = self.kinds.get(kind);
        if by_diff.is_none() && min_tier.is_none() {
            return Err(ConfigError::Message(format!(
                "unknown task kind {kind:?}; valid kinds: {}",
                self.kind_names().join(", ")
            )));
        }
        if !is_difficulty(difficulty) {
            return Err(ConfigError::Message(format!(
                "unknown difficulty {difficulty:?}; valid: {}",
                DIFFICULTIES.join(", ")
            )));
        }
        if let Some(map) = by_diff {
            if let Some(entries) = map.get(difficulty) {
                return Ok(Cell {
                    key: cell_key(kind, difficulty),
                    entries: entries.clone(),
                });
            }
            if let Some(entries) = map.get(DEFAULT_DIFFICULTY) {
                return Ok(Cell {
                    key: cell_key(kind, DEFAULT_DIFFICULTY),
                    entries: entries.clone(),
                });
            }
        }
        let Some(min_tier) = min_tier else {
            return Err(ConfigError::Message(format!(
                "kind {kind:?} has no cell for difficulty {difficulty:?} and no default"
            )));
        };
        let resolved_tier = if difficulty == "ultrahard" {
            ULTRAHARD_TIER
        } else {
            min_tier.as_str()
        };
        Ok(Cell {
            key: cell_key(kind, difficulty),
            entries: self.tier_entries(resolved_tier, difficulty),
        })
    }

    pub fn advisor_entries(&self, difficulty: &str) -> Vec<Entry> {
        let mut out = self.tier_entries(ULTRAHARD_TIER, difficulty);
        if difficulty != "ultrahard" {
            return out;
        }
        for (id, m) in &self.models {
            if m.premium {
                out.push(Entry {
                    model: id.clone(),
                    weight: PREMIUM_WEIGHT,
                    effort: m.effort_for(difficulty).to_string(),
                });
            }
        }
        out
    }

    pub fn tier_entries(&self, min_tier: &str, difficulty: &str) -> Vec<Entry> {
        let Some(lo) = TIERS.iter().position(|&t| t == min_tier) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for (id, m) in &self.models {
            if m.premium {
                continue;
            }
            let Some(pos) = TIERS.iter().position(|&t| t == m.tier) else {
                continue;
            };
            if pos < lo {
                continue;
            }
            out.push(Entry {
                model: id.clone(),
                weight: TIER_WEIGHTS[pos - lo],
                effort: m.effort_for(difficulty).to_string(),
            });
        }
        out
    }

    pub fn kind_names(&self) -> Vec<String> {
        let mut set = BTreeSet::new();
        for k in self.cells.keys() {
            set.insert(k.clone());
        }
        for k in self.kinds.keys() {
            set.insert(k.clone());
        }
        set.into_iter().collect()
    }

    pub fn target(&self, provider: &str) -> f64 {
        if let Some(p) = self.providers.get(provider) {
            return 100.0 - p.reserve.unwrap_or(0.0);
        }
        100.0
    }

    pub fn enabled(&self, provider: &str) -> bool {
        self.providers
            .get(provider)
            .is_some_and(|p| p.enabled.unwrap_or(false))
    }

    pub fn stale_minutes(&self, provider: &str) -> u64 {
        self.providers
            .get(provider)
            .map_or(DEFAULT_STALE_MINUTES, |p| p.stale_minutes)
    }

    pub fn claude_accounts(&self) -> Vec<ClaudeAccount> {
        self.providers
            .get("claude")
            .map(|p| p.accounts.clone())
            .unwrap_or_default()
    }

    pub fn require_adapters(&self, adapters: &[&str]) -> Result<(), ConfigError> {
        let known: BTreeSet<&str> = adapters.iter().copied().collect();
        let missing: Vec<&str> = self
            .providers
            .keys()
            .map(String::as_str)
            .filter(|name| !known.contains(name))
            .collect();
        if !missing.is_empty() {
            let known_list: Vec<&str> = known.into_iter().collect();
            return Err(ConfigError::Message(format!(
                "provider {} has no adapter (known: {})",
                missing.join(", "),
                known_list.join(", ")
            )));
        }
        Ok(())
    }
}

pub fn is_agy_model_id(id: &str) -> bool {
    id.starts_with(AGY_MODEL_PREFIX) && id.len() > AGY_MODEL_PREFIX.len()
}

pub fn provider_origin(provider: &str) -> Option<&'static str> {
    match provider {
        "claude" => Some("anthropic"),
        "codex" => Some("openai"),
        "antigravity" => Some("google"),
        _ => None,
    }
}

/// Returns `PACEYARD_CONFIG` or `~/.config/paceyard/config.yaml`.
/// The routing config shipped with paceyard (`config/default.yaml`), used when
/// the user has not written their own; `paceyard config` prints it.
pub const DEFAULT_YAML: &str = include_str!("../config/default.yaml");

/// Whether a missing `path` falls back to `DEFAULT_YAML`: only for the default
/// location, however it was given (workers inherit it through PACEYARD_CONFIG).
/// Any other missing path is an error, so a typo is not silently ignored.
fn builtin_applies(path: &Path) -> bool {
    path == home_default_path()
}

fn home_default_path() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default()
        .join(".config")
        .join(crate::APP_NAME)
        .join("config.yaml")
}

pub fn default_path() -> PathBuf {
    if let Ok(p) = std::env::var(crate::CONFIG_ENV)
        && !p.is_empty()
    {
        return PathBuf::from(p);
    }
    home_default_path()
}

/// Reloads the config file whenever its mtime or size changes.
pub struct ConfigReloader {
    path: PathBuf,
    load: Box<dyn Fn() -> Result<Config, ConfigError> + Send + Sync>,
    state: Mutex<Option<CachedConfig>>,
}

struct CachedConfig {
    cfg: Arc<Config>,
    modified: SystemTime,
    len: u64,
}

impl ConfigReloader {
    pub fn new<F>(path: PathBuf, load: F) -> Self
    where
        F: Fn() -> Result<Config, ConfigError> + Send + Sync + 'static,
    {
        Self {
            path,
            load: Box::new(load),
            state: Mutex::new(None),
        }
    }

    pub fn get(&self) -> Result<Arc<Config>, ConfigError> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let (modified, len) = match std::fs::metadata(&self.path) {
            Ok(meta) => (meta.modified()?, meta.len()),
            // No file at the default location: the built-in config, which never changes.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && builtin_applies(&self.path) => {
                (SystemTime::UNIX_EPOCH, u64::MAX)
            }
            Err(e) => {
                return Err(ConfigError::Invalid {
                    path: self.path.display().to_string(),
                    msg: e.to_string(),
                });
            }
        };
        if let Some(cached) = guard.as_ref()
            && cached.modified == modified
            && cached.len == len
        {
            return Ok(Arc::clone(&cached.cfg));
        }
        let cfg = Arc::new((self.load)()?);
        *guard = Some(CachedConfig {
            cfg: Arc::clone(&cfg),
            modified,
            len,
        });
        Ok(cfg)
    }
}

fn cell_key(kind: &str, difficulty: &str) -> String {
    format!("{kind}/{difficulty}")
}

fn is_difficulty(d: &str) -> bool {
    DIFFICULTIES.contains(&d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_default_config_falls_back_to_the_built_in_one() {
        let mut guard = crate::runner::test_support::ProcessGuard::acquire();
        let home = tempfile::tempdir().unwrap();
        guard.set_env("HOME", home.path());
        guard.remove_env(crate::CONFIG_ENV);

        let default = default_path();
        assert_eq!(default, home.path().join(".config/paceyard/config.yaml"));
        let cfg = Config::load_or_builtin(&default).unwrap();
        assert!(!cfg.kind_names().is_empty());
        let reloader = ConfigReloader::new(default.clone(), {
            let p = default.clone();
            move || Config::load_or_builtin(&p)
        });
        assert!(reloader.get().is_ok());

        // A path given explicitly must exist.
        let other = home.path().join("typo.yaml");
        assert!(Config::load_or_builtin(&other).is_err());
        // Workers inherit the default path through PACEYARD_CONFIG; it still falls back.
        guard.set_env(crate::CONFIG_ENV, &default);
        assert!(Config::load_or_builtin(&default).is_ok());
        guard.set_env(crate::CONFIG_ENV, &other);
        assert!(
            Config::load_or_builtin(&default_path()).is_err(),
            "a path set through PACEYARD_CONFIG must exist"
        );
    }
    use std::fs;
    use tempfile::TempDir;

    const VALID_YAML: &str = r#"
providers:
  claude: {}
  codex: {}
models:
  opus:   {provider: claude, cli_model_id: opus,  wrapper: claude-agent, tier: standard}
  sonnet: {provider: claude, cli_model_id: sonnet, wrapper: claude-agent, tier: standard}
  fable:  {provider: claude, cli_model_id: fable, wrapper: claude-agent, tier: standard, quotas: [weekly, fable]}
  sol:    {provider: codex,  cli_model_id: gpt-6.2-sol, wrapper: codex-wrapper, tier: standard}
cells:
  implementation:
    default:
      - {model: sol, weight: 50, effort: medium}
      - {model: sonnet, weight: 20, effort: high}
"#;

    const TIERED_YAML: &str = r#"
providers: {claude: {}, codex: {}, antigravity: {}}
models:
  haiku:    {provider: claude, cli_model_id: haiku, wrapper: claude-agent, tier: light}
  sonnet:   {provider: claude, cli_model_id: sonnet, wrapper: claude-agent, tier: standard}
  opus:     {provider: claude, cli_model_id: opus, wrapper: claude-agent, tier: frontier}
  carbon:   {provider: antigravity, cli_model_id: gemini-4-carbon-high, wrapper: agy-wrapper, tier: frontier, effort: high, quotas: [gemini]}
  astra:    {provider: codex, cli_model_id: gpt-6.3-astra, wrapper: codex-wrapper, tier: frontier}
kinds: {exploration: light, review: frontier, ui: standard}
cells:
  ui:
    medium: [{model: astra, weight: 50, effort: high}]
"#;

    fn write_cfg(dir: &TempDir, body: &str) -> PathBuf {
        let p = dir.path().join("config.yaml");
        fs::write(&p, body).unwrap();
        p
    }

    #[test]
    fn load_valid_config_resolves_default_difficulty() {
        let dir = TempDir::new().unwrap();
        let cfg = Config::load(&write_cfg(&dir, VALID_YAML)).unwrap();
        let cell = cfg.cell("implementation", "ultrahard").unwrap();
        assert_eq!(cell.key, "implementation/default");
        assert_eq!(cell.entries.len(), 2);
        assert_eq!(cell.entries[0].model, "sol");
        assert_eq!(cfg.models["opus"].quotas, vec!["weekly"]);
    }

    #[test]
    fn unknown_kind_lists_valid_kinds() {
        let dir = TempDir::new().unwrap();
        let cfg = Config::load(&write_cfg(&dir, VALID_YAML)).unwrap();
        let err = cfg.cell("poetry", "low").unwrap_err();
        assert!(err.to_string().contains("implementation"), "got {err}");
    }

    #[test]
    fn cell_naming_undefined_model_fails() {
        let dir = TempDir::new().unwrap();
        let body = VALID_YAML.replacen("model: sonnet", "model: haiku", 1);
        let err = Config::load(&write_cfg(&dir, &body)).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("implementation/default") && msg.contains("haiku"),
            "got {msg}"
        );
    }

    #[test]
    fn validation_rejects_bad_values() {
        let cases = [
            (
                "negative weight",
                VALID_YAML.replacen("weight: 20", "weight: -1", 1),
            ),
            (
                "empty cell",
                "\nproviders: {claude: {}}\nmodels: {opus: {provider: claude, cli_model_id: opus, wrapper: claude-agent, tier: standard}}\ncells: {review: {medium: []}}\n".to_string(),
            ),
            (
                "unknown wrapper",
                VALID_YAML.replacen("wrapper: codex-wrapper, tier: standard", "wrapper: shell", 1),
            ),
            (
                "unknown difficulty",
                VALID_YAML.replacen("default:", "extreme:", 1),
            ),
            (
                "unknown provider",
                VALID_YAML.replacen("provider: codex,", "provider: grok,", 1),
            ),
        ];
        for (name, body) in cases {
            let dir = TempDir::new().unwrap();
            assert!(
                Config::load(&write_cfg(&dir, &body)).is_err(),
                "{name}: want validation error"
            );
        }
    }

    #[test]
    fn reserve_defaults() {
        let dir = TempDir::new().unwrap();
        let cfg = Config::load(&write_cfg(&dir, VALID_YAML)).unwrap();
        assert_eq!(cfg.target("claude"), 90.0);
        assert_eq!(cfg.target("codex"), 100.0);
        assert_eq!(cfg.pending_estimates["ultrahard"], 1.5);
        assert_eq!(cfg.reset_advice.usage_threshold, 95.0);
    }

    #[test]
    fn shipped_default_config_loads() {
        let shipped = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("config")
            .join("default.yaml");
        let cfg = Config::load(&shipped).unwrap();
        for kind in [
            "mechanical",
            "triage",
            "exploration",
            "research",
            "browser",
            "implementation",
            "ui",
            "animation",
            "critique",
            "review",
            "architecture",
            "docs",
            "scientific",
            "verification",
        ] {
            cfg.cell(kind, "medium")
                .unwrap_or_else(|e| panic!("kind {kind}: {e}"));
        }
        assert!(cfg.claude_accounts().is_empty());
    }

    #[test]
    fn reloader_follows_edits_and_reports_invalid_ones() {
        let dir = TempDir::new().unwrap();
        let path = write_cfg(&dir, VALID_YAML);
        let load_path = path.clone();
        let reloader = ConfigReloader::new(path.clone(), move || Config::load(&load_path));
        let cfg = reloader.get().unwrap();
        assert_eq!(cfg.kind_names().len(), 1);
        let again = reloader.get().unwrap();
        assert!(
            Arc::ptr_eq(&cfg, &again),
            "unchanged file should not reload"
        );

        let edited = format!(
            "{VALID_YAML}  docs:\n    default:\n      - {{model: sonnet, weight: 50, effort: high}}\n"
        );
        fs::write(&path, &edited).unwrap();
        let updated = reloader.get().unwrap();
        assert_eq!(updated.kind_names().len(), 2);

        fs::write(&path, format!("{edited}  bad: [\n")).unwrap();
        assert!(reloader.get().is_err(), "invalid edit should be reported");
        // Still reported on subsequent call until fixed.
        assert!(reloader.get().is_err());
    }

    #[test]
    fn require_adapters_names_missing_provider() {
        let dir = TempDir::new().unwrap();
        let cfg = Config::load(&write_cfg(&dir, VALID_YAML)).unwrap();
        cfg.require_adapters(&["claude", "codex"]).unwrap();
        let err = cfg.require_adapters(&["claude"]).unwrap_err();
        assert!(err.to_string().contains("codex"), "got {err}");
    }

    fn fmt_entries(cfg: &Config, kind: &str, diff: &str) -> String {
        let c = cfg.cell(kind, diff).unwrap();
        let parts: Vec<String> = c
            .entries
            .iter()
            .map(|e| format!("{}:{}:{}", e.model, e.weight, e.effort))
            .collect();
        format!("{} {}", c.key, parts.join(" "))
    }

    #[test]
    fn kind_tier_expands_to_every_model_at_or_above_it() {
        let dir = TempDir::new().unwrap();
        let cfg = Config::load(&write_cfg(&dir, TIERED_YAML)).unwrap();
        let cases = [
            (
                ("exploration", "low"),
                "exploration/low astra:10:medium carbon:10:high haiku:50:medium opus:10:medium sonnet:30:medium",
            ),
            (
                ("exploration", "ultrahard"),
                "exploration/ultrahard astra:50:xhigh carbon:50:high opus:50:xhigh",
            ),
            (
                ("review", "medium"),
                "review/medium astra:50:high carbon:50:high opus:50:high",
            ),
            (("ui", "medium"), "ui/medium astra:50:high"),
            (
                ("ui", "low"),
                "ui/low astra:30:medium carbon:30:high opus:30:medium sonnet:50:medium",
            ),
        ];
        for ((kind, diff), want) in cases {
            assert_eq!(fmt_entries(&cfg, kind, diff), want, "{kind}/{diff}");
        }
        assert_eq!(cfg.kind_names().join(","), "exploration,review,ui");
    }

    #[test]
    fn tier_must_be_known() {
        let cases = [
            (
                "model tier",
                TIERED_YAML.replacen("tier: light}", "tier: tiny}", 1),
            ),
            (
                "kind tier",
                TIERED_YAML.replacen("review: frontier", "review: genius", 1),
            ),
            ("no tier", TIERED_YAML.replacen(", tier: light}", "}", 1)),
        ];
        for (name, y) in cases {
            let err = Config::from_yaml(&y, name).unwrap_err();
            assert!(
                err.to_string().contains("tier"),
                "{name}: want tier error, got {err}"
            );
        }
    }

    #[test]
    fn agy_runs_only_gemini_models() {
        let cases = [
            (
                "claude through agy",
                TIERED_YAML.replacen(
                    "cli_model_id: gemini-4-carbon-high",
                    "cli_model_id: claude-opus-5-5-high",
                    1,
                ),
            ),
            (
                "gpt through agy",
                TIERED_YAML.replacen(
                    "cli_model_id: gemini-4-carbon-high",
                    "cli_model_id: gpt-6.3-astra",
                    1,
                ),
            ),
            (
                "non-gemini chooser",
                format!(
                    "{TIERED_YAML}chooser: {{enabled: true, cli_model_id: claude-sonnet-5-5-low}}\n"
                ),
            ),
        ];
        for (name, y) in cases {
            let err = Config::from_yaml(&y, name).unwrap_err();
            assert!(
                err.to_string().contains("Gemini"),
                "{name}: want Gemini-only error, got {err}"
            );
        }
    }

    #[test]
    fn shipped_config_keeps_fable_out_of_every_plan_cell() {
        let shipped = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("config")
            .join("default.yaml");
        let cfg = Config::load(&shipped).unwrap();
        let has_fable = |es: &[Entry]| es.iter().any(|e| e.model == "fable");

        for kind in cfg.kind_names() {
            for &d in DIFFICULTIES {
                let c = cfg.cell(&kind, d).unwrap();
                assert!(!has_fable(&c.entries), "{kind}/{d} offered fable");
            }
        }
        for &d in DIFFICULTIES {
            let got = has_fable(&cfg.advisor_entries(d));
            let want = d == "ultrahard";
            assert_eq!(
                got, want,
                "advisor {d}: fable eligible = {got}, want {want}"
            );
        }
    }

    #[test]
    fn advisor_models_cannot_be_pinned_or_listed_twice() {
        let adv_fable = "advisors:\n  fable: {provider: claude, cli_model_id: fable, wrapper: claude-agent, tier: frontier}\n";
        let pinned = format!(
            "{}{adv_fable}",
            TIERED_YAML.replacen("model: astra, weight", "model: fable, weight", 1)
        );
        let err = Config::from_yaml(&pinned, "pinned").unwrap_err();
        assert!(err.to_string().contains("advisor-only"), "got {err}");

        let adv_opus = "advisors:\n  opus: {provider: claude, cli_model_id: fable, wrapper: claude-agent, tier: frontier}\n";
        let dup = format!("{TIERED_YAML}{adv_opus}");
        let err = Config::from_yaml(&dup, "dup").unwrap_err();
        assert!(err.to_string().contains("both"), "got {err}");
    }

    #[test]
    fn claude_accounts_loading_and_validation() {
        let with_accounts = r#"
providers:
  claude:
    reserve: 10
    accounts:
      - name: primary
        config_dir: ~/.claude
      - name: secondary
        config_dir: ~/.claude-secondary
  codex: {}
models:
  opus: {provider: claude, cli_model_id: opus, wrapper: claude-agent, tier: frontier}
kinds: {review: frontier}
"#;
        let cfg = Config::from_yaml(with_accounts, "accounts").unwrap();
        assert_eq!(
            cfg.claude_accounts(),
            vec![
                ClaudeAccount {
                    name: "primary".to_string(),
                    config_dir: "~/.claude".to_string(),
                },
                ClaudeAccount {
                    name: "secondary".to_string(),
                    config_dir: "~/.claude-secondary".to_string(),
                },
            ]
        );

        let bad_cases = [
            (
                "empty account name",
                with_accounts.replacen("name: primary", "name: ''", 1),
                "account name is required",
            ),
            (
                "empty config_dir",
                with_accounts.replacen("config_dir: ~/.claude", "config_dir: ''", 1),
                "config_dir is required",
            ),
            (
                "duplicate account name",
                with_accounts.replacen("name: secondary", "name: primary", 1),
                "duplicate account name",
            ),
            (
                "duplicate config_dir",
                with_accounts.replacen(
                    "config_dir: ~/.claude-secondary",
                    "config_dir: ~/.claude",
                    1,
                ),
                "duplicate account config_dir",
            ),
            (
                "accounts on non-claude provider",
                r#"
providers:
  claude: {}
  codex:
    accounts:
      - name: main
        config_dir: ~/.codex
models:
  opus: {provider: claude, cli_model_id: opus, wrapper: claude-agent, tier: frontier}
kinds: {review: frontier}
"#
                .to_string(),
                "only supported for claude",
            ),
        ];

        for (label, yaml, want_sub) in bad_cases {
            let err = Config::from_yaml(&yaml, label).unwrap_err();
            assert!(
                err.to_string().contains(want_sub),
                "{label}: want {want_sub:?}, got {err}"
            );
        }
    }
}

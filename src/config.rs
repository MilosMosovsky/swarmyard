//! Loads and validates the routing configuration (YAML).

use crate::eligibility;
use crate::outdated::{RESTART, is_outdated};
use crate::pace::why::{Mode, Reason};
use crate::provider::QUOTA_WEEKLY;
use crate::providers::{self, PROVIDERS, Provider, Rank};
pub use crate::providers::{
    AGY_DEFAULT_EFFORTS, CHOOSER_PROVIDERS, CLAUDE_DEFAULT_RESERVE, KNOWN_EFFORTS, PROVIDER_ORDER,
    WRAPPERS,
};
use crate::runner::opencode::{LocalApp, LocalServer, refuse_model};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;
use thiserror::Error;

pub const DIFFICULTIES: &[&str] = &["low", "medium", "ultrahard"];
pub const DEFAULT_DIFFICULTY: &str = "default";
pub const EFFORT_AUTO: &str = "auto";
pub const DEFAULT_STALE_MINUTES: u64 = 75;
pub const AGY_MODEL_PREFIX: &str = "gemini-";
pub const TIERS: &[&str] = &["light", "standard", "frontier"];
pub const ULTRAHARD_TIER: &str = "frontier";
pub const MAX_DESCRIPTION_CHARS: usize = 500;
/// Let Swarmyard find the provider and the model that pick.
pub const AUTO_CHOOSER: &str = "auto";
pub const DEFAULT_CHOOSER_PROVIDER: &str = providers::ANTIGRAVITY.name;

const TIER_WEIGHTS: &[i32] = &[50, 30, 10];
/// Below the main models of the same level and above those of the next one.
const BACKUP_WEIGHTS: &[i32] = &[40, 20, 5];
/// After the backups of the light level. Local models get no other work.
const LOCAL_WEIGHT: i32 = 35;
const LAST_RESORT_WEIGHT: i32 = 1;
const DEFAULT_CHOOSER_TIMEOUT_SECONDS: u64 = 45;
const DEFAULT_USAGE_THRESHOLD: f64 = 95.0;
const DEFAULT_MIN_HOURS_TO_RESET: f64 = 12.0;
const DEFAULT_EXPIRY_WARNING_HOURS: f64 = 48.0;
pub const DEFAULT_SWARM_WEEKLY_SHARE: f64 = 10.0;
pub const MAX_SWARM_WEEKLY_SHARE: f64 = 100.0;
const MAX_KEYWORD_CHARS: usize = 80;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("Could not read config: {0}.")]
    Io(#[from] std::io::Error),
    #[error("Config {path} is not valid YAML: {source}.")]
    Parse {
        path: String,
        source: serde_yaml_ng::Error,
    },
    #[error("Config {path} is not valid: {msg}")]
    Invalid { path: String, msg: String },
    #[error("{RESTART}.")]
    Outdated,
    #[error("{0}")]
    Message(String),
}

impl ConfigError {
    /// What is wrong with the file in truth: nothing, when this process is older
    /// than the installed program.
    fn of_file(self) -> Self {
        if matches!(self, Self::Parse { .. } | Self::Invalid { .. }) && is_outdated() {
            Self::Outdated
        } else {
            self
        }
    }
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
    /// Keep using the provider at its limit, where extra usage or credits cost money.
    #[serde(default)]
    pub allow_paid_usage: bool,
    /// How old the newest reading may be before the provider counts as unknown.
    #[serde(default)]
    pub stale_minutes: u64,
    /// Configured Claude Code accounts (CLAUDE_CONFIG_DIR style); empty means default `~/.claude`.
    #[serde(default)]
    pub accounts: Vec<ClaudeAccount>,
    /// Local server name. Use `Config::local_app` to resolve it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub server: String,
}

/// Whether the pacer may give a model regular work or keep it for explicit requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ModelUse {
    #[default]
    Tasks,
    OnRequest,
}

impl ModelUse {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tasks => "tasks",
            Self::OnRequest => "on_request",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "tasks" => Some(Self::Tasks),
            "on_request" => Some(Self::OnRequest),
            _ => None,
        }
    }
}

fn default_auto_effort() -> String {
    EFFORT_AUTO.to_string()
}

/// Shared `{model, effort}` entry used by levels, task pins, and advisor lists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ModelEntry {
    pub model: String,
    #[serde(default = "default_auto_effort")]
    pub effort: String,
    /// Goes before the others of its list, also ahead of pace, until its quota
    /// is used up. Several share the work by pace.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub prioritize: bool,
}

impl ModelEntry {
    /// Without the weight, which an edit gives by the order of the list.
    pub(crate) fn of(e: &Entry) -> Self {
        Self {
            model: e.model.clone(),
            effort: e.effort.clone(),
            prioritize: e.prioritize,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelConfig {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub cli_model_id: String,
    #[serde(default)]
    pub wrapper: String,
    #[serde(default)]
    pub efforts: Vec<String>,
    /// What `auto` means for this model, save that an `ultrahard` step gets the
    /// next higher one. Empty: the difficulty alone decides.
    #[serde(default)]
    pub usual_effort: String,
    /// Kinds of task whose `medium` steps get that next higher effort as well.
    #[serde(default)]
    pub raise_for: Vec<String>,
    #[serde(default)]
    pub quotas: Vec<String>,
    #[serde(rename = "use", default)]
    pub model_use: ModelUse,
}

impl ModelConfig {
    pub fn origin(&self) -> Option<&'static str> {
        provider_origin(&self.provider)
    }

    pub fn is_agy(&self) -> bool {
        self.wrapper == providers::ANTIGRAVITY.wrapper
            || self.provider == providers::ANTIGRAVITY.name
    }

    /// Resolves `"auto"` (or a fixed entry effort) against what this model supports,
    /// for work that is no task, such as advice.
    pub fn resolve_effort(&self, entry_effort: &str, difficulty: &str) -> String {
        self.effort_when(entry_effort, difficulty, difficulty == "ultrahard")
    }

    /// The same for a step of this kind.
    pub fn resolve_effort_for(&self, kind: &str, entry_effort: &str, difficulty: &str) -> String {
        let raised = difficulty == "ultrahard"
            || (difficulty == "medium" && self.raise_for.iter().any(|k| k == kind));
        self.effort_when(entry_effort, difficulty, raised)
    }

    /// `raised`: one effort above the usual one, where the model has a usual one.
    fn effort_when(&self, entry_effort: &str, difficulty: &str, raised: bool) -> String {
        if self.efforts.is_empty() {
            return String::new();
        }
        if !entry_effort.is_empty() && entry_effort != EFFORT_AUTO {
            return entry_effort.to_string();
        }
        let target = match effort_rank(&self.usual_effort) {
            usual if usual < KNOWN_EFFORTS.len() => {
                KNOWN_EFFORTS[(usual + usize::from(raised)).min(KNOWN_EFFORTS.len() - 1)]
            }
            _ => difficulty_effort(difficulty),
        };
        if self.efforts.iter().any(|e| e == target) {
            return target.to_string();
        }
        let target_idx = effort_rank(target);
        let below = self
            .efforts
            .iter()
            .filter(|e| effort_rank(e) <= target_idx)
            .max_by_key(|e| effort_rank(e));
        if let Some(best) = below {
            return best.clone();
        }
        self.efforts
            .iter()
            .min_by_key(|e| effort_rank(e))
            .cloned()
            .unwrap_or_default()
    }

    /// The one place that builds the CLI model ID when the CLI carries effort as a suffix.
    pub fn resolved_cli_model_id(&self, effort: &str) -> String {
        if self.is_agy() && !self.efforts.is_empty() && !effort.is_empty() && effort != EFFORT_AUTO
        {
            format!("{}-{effort}", self.cli_model_id)
        } else {
            self.cli_model_id.clone()
        }
    }

    /// Matches either the base CLI model ID or any assembled Antigravity `<base>-<effort>` ID.
    pub fn matches_cli_model_id(&self, asked: &str) -> bool {
        if asked.is_empty() {
            return false;
        }
        if self.cli_model_id == asked {
            return true;
        }
        self.is_agy()
            && self
                .efforts
                .iter()
                .any(|e| self.resolved_cli_model_id(e) == asked)
    }
}

/// A Claude session on an older version of a model than the newest known one.
#[derive(Debug, PartialEq, Eq)]
pub struct OlderClaude {
    /// Its name with that older version.
    pub runs: String,
    pub alias: String,
    pub newest: String,
    pub newest_id: String,
}

/// Whether `asked` is a full Claude ID (`claude-<family>-5-5`, also with `[1m]`) of
/// the family that the CLI calls `alias`.
fn is_full_claude_id(asked: &str, alias: &str) -> bool {
    !alias.is_empty()
        && (asked.strip_prefix("claude-"))
            .and_then(|rest| rest.strip_prefix(alias))
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(['-', '[']))
}

/// The one job only some models can do, so no other stands in for them.
pub const IMAGE_KIND: &str = "image";
const EXPLORATION_KIND: &str = "exploration";

pub fn difficulty_effort(difficulty: &str) -> &'static str {
    match difficulty {
        "low" => "medium",
        "medium" => "high",
        "ultrahard" => "xhigh",
        _ => "high",
    }
}

fn effort_rank(effort: &str) -> usize {
    KNOWN_EFFORTS
        .iter()
        .position(|e| *e == effort)
        .unwrap_or(KNOWN_EFFORTS.len())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChooserConfig {
    pub enabled: bool,
    pub provider: String,
    pub cli_model_id: String,
    pub timeout_seconds: u64,
}

impl Default for ChooserConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            provider: String::new(),
            cli_model_id: String::new(),
            timeout_seconds: 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub weight: i32,
    #[serde(default)]
    pub effort: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub prioritize: bool,
    #[serde(skip)]
    pub level: String,
}

/// The weight of a prioritized model while it is chosen: above all others.
pub const PRIORITY_WEIGHT: i32 = 1_000_000;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ResetAdviceConfig {
    #[serde(default)]
    pub usage_threshold: f64,
    #[serde(default)]
    pub min_hours_to_reset: f64,
    #[serde(default)]
    pub expiry_warning_hours: f64,
}

/// Who put the models into a cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CellSource {
    /// The levels, where main providers come before the others.
    #[default]
    Levels,
    /// The user's own list for a task, in the user's order.
    Pinned,
    /// The user asked for this model or provider by name.
    Named,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cell {
    pub key: String,
    pub entries: Vec<Entry>,
    pub source: CellSource,
    /// No provider of the models listed for this is in use; these are others.
    pub stand_in: bool,
}

/// What a caller asked for, before pacing chooses a model.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelChoice {
    #[default]
    Best,
    Cheapest,
    Provider(String),
    Model(String),
}

impl ModelChoice {
    pub fn named(&self) -> Option<&str> {
        match self {
            Self::Model(model) => Some(model),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SwarmKeywordsConfig {
    #[serde(default)]
    pub add: Vec<String>,
    #[serde(default)]
    pub off: Vec<String>,
}

/// The shared concurrency limit applies immediately. Per-swarm budgets apply at start.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SwarmLimitConfig {
    pub at_once: usize,
    pub agents: usize,
    pub hours: f64,
}

impl Default for SwarmLimitConfig {
    fn default() -> Self {
        Self {
            at_once: 4,
            agents: 20,
            hours: 2.0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SwarmConfig {
    #[serde(default = "default_swarm_weekly_share")]
    pub weekly_share: f64,
    #[serde(default)]
    pub limits: SwarmLimitConfig,
    #[serde(default)]
    pub keywords: SwarmKeywordsConfig,
}

fn default_swarm_weekly_share() -> f64 {
    DEFAULT_SWARM_WEEKLY_SHARE
}

impl Default for SwarmConfig {
    fn default() -> Self {
        Self {
            weekly_share: DEFAULT_SWARM_WEEKLY_SHARE,
            limits: SwarmLimitConfig::default(),
            keywords: SwarmKeywordsConfig::default(),
        }
    }
}

fn yes() -> bool {
    true
}

/// Who may answer a second-opinion request; never the asking model itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AdvisorWho {
    #[default]
    OtherCompany,
    AnyOtherModel,
}

impl AdvisorWho {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OtherCompany => "other_company",
            Self::AnyOtherModel => "any_other_model",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "other_company" => Some(Self::OtherCompany),
            "any_other_model" => Some(Self::AnyOtherModel),
            _ => None,
        }
    }
}

/// How `advise` picks its helpers (`advisor:`). Without an explicit list,
/// `automatic` is `true` and Frontier models (plus `on_request` models as last
/// resort) are used.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdvisorConfig {
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(default = "yes")]
    pub automatic: bool,
    #[serde(default)]
    pub who: AdvisorWho,
    #[serde(default)]
    pub normal: Vec<ModelEntry>,
    #[serde(default)]
    pub last_resort: Vec<ModelEntry>,
}

impl Default for AdvisorConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            automatic: true,
            who: AdvisorWho::OtherCompany,
            normal: Vec::new(),
            last_resort: Vec::new(),
        }
    }
}

/// The local log (`usage:`): which tools were called and what they chose, which
/// agents ran and the tokens they used, and while `text` is on, what was asked
/// and answered. It stays on this Mac.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageConfig {
    #[serde(default = "yes")]
    pub enabled: bool,
    /// Keep what each call asked and answered, without tokens.
    #[serde(default = "yes")]
    pub text: bool,
    /// Days the log is kept; see [`UsageConfig::days`].
    #[serde(default = "default_keep_days")]
    pub keep_days: u32,
}

pub const DEFAULT_KEEP_DAYS: u32 = 90;
/// The range of `usage.keep_days`.
pub const KEEP_DAYS_RANGE: std::ops::RangeInclusive<u32> = 1..=3650;

fn default_keep_days() -> u32 {
    DEFAULT_KEEP_DAYS
}

impl UsageConfig {
    /// Days the log is kept, within [`KEEP_DAYS_RANGE`] whatever the file says.
    pub fn days(&self) -> u32 {
        self.keep_days
            .clamp(*KEEP_DAYS_RANGE.start(), *KEEP_DAYS_RANGE.end())
    }

    /// Whether texts are written: they are part of the log.
    pub fn keeps_text(&self) -> bool {
        self.enabled && self.text
    }
}

impl Default for UsageConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            text: true,
            keep_days: DEFAULT_KEEP_DAYS,
        }
    }
}

#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum CardStyle {
    #[default]
    Bubble,
    DockLeft,
    DockRight,
}

/// Turning off agent activity keeps the last style and interaction choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CardPreferences {
    pub live_card: bool,
    pub card_style: CardStyle,
    pub dock_hover: bool,
}

/// Files written before the theme picker have no preference and open in Plum.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum AppTheme {
    #[default]
    Plum,
    Blue,
}

/// Keep these fields explicit so serde_ignored sees misspelled app settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub theme: AppTheme,
    pub live_card: bool,
    pub card_style: CardStyle,
    pub dock_hover: bool,
    /// Install new releases of the app and of the command by themselves.
    pub auto_update: bool,
    /// Read personal Grok usage when its CLI is installed.
    pub monitor_grok: bool,
}

impl AppConfig {
    pub fn card(&self) -> CardPreferences {
        CardPreferences {
            live_card: self.live_card,
            card_style: self.card_style,
            dock_hover: self.dock_hover,
        }
    }
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            theme: AppTheme::default(),
            live_card: true,
            card_style: CardStyle::Bubble,
            dock_hover: false,
            auto_update: true,
            monitor_grok: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderConfig>,
    #[serde(default)]
    pub models: BTreeMap<String, ModelConfig>,
    #[serde(default)]
    pub levels: BTreeMap<String, Vec<ModelEntry>>,
    #[serde(default)]
    pub kinds: BTreeMap<String, String>,
    #[serde(default)]
    pub cells: BTreeMap<String, BTreeMap<String, Vec<Entry>>>,
    #[serde(default)]
    pub descriptions: BTreeMap<String, String>,
    #[serde(default)]
    pub chooser: ChooserConfig,
    #[serde(default)]
    pub pending_estimates: BTreeMap<String, f64>,
    #[serde(default)]
    pub pace_slack: f64,
    #[serde(default)]
    pub reset_advice: ResetAdviceConfig,
    #[serde(default)]
    pub swarm: SwarmConfig,
    #[serde(default)]
    pub advisor: AdvisorConfig,
    #[serde(default)]
    pub usage: UsageConfig,
    #[serde(default)]
    pub app: AppConfig,
    /// Legacy Part H advisor switches, kept only while an old file stays in automatic mode.
    #[serde(skip)]
    advisor_legacy_off: BTreeSet<String>,
    #[serde(skip)]
    advisor_legacy_no_last_resort: bool,
    /// The file says who may advise, so nobody else steps in.
    #[serde(skip)]
    pub(crate) advisor_who_explicit: bool,
    /// Providers whose CLI is not on this Mac, as of now. Never read from or written to the file.
    #[serde(skip)]
    missing: BTreeSet<String>,
    /// A lower mode is on: each model thinks a step less.
    #[serde(skip)]
    think_less: bool,
    #[serde(skip)]
    pub(crate) prioritized: Option<String>,
    /// The mode that changed these settings.
    #[serde(skip)]
    pub(crate) mode: Option<Mode>,
    #[serde(skip)]
    ignored: IgnoredSettings,
    /// Tests use an ephemeral loopback port, never the user's running server.
    #[cfg(test)]
    #[serde(skip)]
    pub(crate) test_server: Option<LocalServer>,
}

/// The editor protects every skipped reference. The note names each model once.
#[derive(Debug, Clone, PartialEq, Default)]
struct IgnoredSettings {
    paths: Vec<String>,
    unknown_fields: usize,
    unsupported: BTreeMap<String, Vec<String>>,
}

// ---------------------------------------------------------------------------
// Raw YAML decoding: the one place that also reads the older file form. None of
// these types may have `deny_unknown_fields`: a file written by a newer version
// has to stay readable (see `Config::unknown_settings`).

/// `ModelEntry` as the file has it. That one is strict, for what a tool sends.
#[derive(Debug, Deserialize)]
struct RawModelEntry {
    model: String,
    #[serde(default = "default_auto_effort")]
    effort: String,
    #[serde(default)]
    prioritize: bool,
}

fn entries_of(raw: Option<Vec<RawModelEntry>>) -> Vec<ModelEntry> {
    let entry = |e: RawModelEntry| ModelEntry {
        model: e.model,
        effort: e.effort,
        prioritize: e.prioritize,
    };
    raw.into_iter().flatten().map(entry).collect()
}

/// What the user switched off or kept for themselves must not be ignored because of
/// a typo. Any other unknown setting only gets a note.
fn misspelled_switch(path: &str) -> Option<String> {
    let name = path.rsplit('.').next().unwrap_or(path);
    ([
        "enabled",
        "reserve",
        "use",
        "auto_update",
        "monitor_grok",
        "live_card",
        "dock_hover",
        "weekly_share",
    ]
    .iter())
    .find(|known| typos(name, known) <= if known.len() < 5 { 1 } else { 2 })
    .map(|known| format!("{path}: did you mean {known}?"))
}

/// How many letters to add, remove or change to get from one word to the other.
fn typos(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.chars().enumerate() {
        let mut above_left = std::mem::replace(&mut row[0], i + 1);
        for (j, y) in b.iter().enumerate() {
            let here = (above_left + usize::from(x != *y)).min(row[j].min(row[j + 1]) + 1);
            above_left = std::mem::replace(&mut row[j + 1], here);
        }
    }
    row[b.len()]
}

fn words(text: &str) -> Vec<String> {
    (text.split(|c: char| !c.is_alphanumeric()))
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// Reads the file and names the settings in it that this version does not know.
fn read_raw(yaml: &str) -> Result<(RawConfig, Vec<String>), serde_yaml_ng::Error> {
    let mut unknown = Vec::new();
    let raw = serde_ignored::deserialize(serde_yaml_ng::Deserializer::from_str(yaml), |path| {
        // An optional block adds a `?` to the path.
        let path = path.to_string();
        let named: Vec<&str> = path.split('.').filter(|part| *part != "?").collect();
        unknown.push(named.join("."));
    })?;
    Ok((raw, unknown))
}

#[derive(Debug, Default, Deserialize)]
struct RawModelConfig {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    provider: String,
    #[serde(default)]
    cli_model_id: String,
    #[serde(default)]
    wrapper: Option<String>,
    #[serde(default)]
    efforts: Option<Vec<String>>,
    #[serde(default)]
    usual_effort: Option<String>,
    #[serde(default)]
    raise_for: Option<Vec<String>>,
    #[serde(default)]
    quotas: Vec<String>,
    #[serde(rename = "use", default)]
    model_use: Option<ModelUse>,
    // Legacy fields on models (`tier:` and `effort:`), converted into `levels:`.
    #[serde(default)]
    tier: Option<String>,
    #[serde(default)]
    effort: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct RawCellEntry {
    #[serde(default)]
    model: String,
    #[serde(default)]
    weight: Option<i32>,
    #[serde(default)]
    effort: String,
    #[serde(default)]
    prioritize: bool,
}

#[derive(Debug, Default, Deserialize)]
struct RawSwarmConfig {
    #[serde(default)]
    weekly_share: Option<f64>,
    #[serde(default)]
    limits: Option<SwarmLimitConfig>,
    #[serde(default)]
    keywords: Option<SwarmKeywordsConfig>,
}

#[derive(Debug, Default, Deserialize)]
struct RawAdvisorConfig {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    who: Option<AdvisorWho>,
    #[serde(default)]
    normal: Option<Vec<RawModelEntry>>,
    #[serde(default)]
    last_resort: Option<Vec<RawModelEntry>>,
    // Legacy Part H fields (`premium` and `models`).
    #[serde(default)]
    premium: Option<bool>,
    #[serde(default)]
    models: Option<BTreeMap<String, bool>>,
}

type RawDiffMap = BTreeMap<String, Option<Vec<RawCellEntry>>>;
type RawCells = BTreeMap<String, Option<RawDiffMap>>;

#[derive(Debug, Default, Deserialize)]
struct RawConfig {
    #[serde(default)]
    providers: BTreeMap<String, Option<ProviderConfig>>,
    #[serde(default)]
    models: BTreeMap<String, Option<RawModelConfig>>,
    #[serde(default)]
    advisors: BTreeMap<String, Option<RawModelConfig>>,
    #[serde(default)]
    levels: Option<BTreeMap<String, Option<Vec<RawModelEntry>>>>,
    #[serde(default)]
    kinds: BTreeMap<String, String>,
    #[serde(default)]
    cells: RawCells,
    #[serde(default)]
    descriptions: Option<BTreeMap<String, String>>,
    #[serde(default)]
    chooser: Option<ChooserConfig>,
    #[serde(default)]
    pending_estimates: Option<BTreeMap<String, f64>>,
    #[serde(default)]
    pace_slack: f64,
    #[serde(default)]
    reset_advice: Option<ResetAdviceConfig>,
    #[serde(default)]
    swarm: Option<RawSwarmConfig>,
    #[serde(default)]
    advisor: Option<RawAdvisorConfig>,
    #[serde(default)]
    usage: Option<UsageConfig>,
    #[serde(default)]
    app: Option<AppConfig>,
}

impl RawConfig {
    // Drop future models before interpreting their wrappers, efforts or legacy tiers.
    fn retain_supported(
        &mut self,
        facts: &[Provider],
        ignored: &mut IgnoredSettings,
        errs: &mut Vec<String>,
    ) {
        if self.providers.is_empty() {
            errs.push("no providers defined".to_string());
        }
        let skipped = &mut ignored.unsupported;
        self.providers.retain(|name, _| {
            let Some(provider) = facts.iter().find(|p| p.name == name) else {
                errs.push(format!("unknown provider {name:?}"));
                return false;
            };
            if !provider.supported {
                ignored.paths.push(format!("providers.{name}"));
                skipped.insert(name.clone(), Vec::new());
            }
            provider.supported
        });

        // A pin emptied by filtering was valid in the file.
        for (kind, by_diff) in &self.cells {
            if by_diff.as_ref().is_none_or(BTreeMap::is_empty) {
                errs.push(format!("cell kind {kind:?} has no difficulties"));
            }
            for (diff, entries) in by_diff.iter().flatten() {
                if entries.as_ref().is_none_or(Vec::is_empty) {
                    errs.push(format!("cell {} is empty", cell_key(kind, diff)));
                }
            }
        }
        if skipped.is_empty() {
            return;
        }

        let mut ids = BTreeSet::new();
        for (section, models) in [
            ("models", &mut self.models),
            ("advisors", &mut self.advisors),
        ] {
            models.retain(|id, raw| {
                let Some(list) = raw.as_ref().and_then(|m| skipped.get_mut(&m.provider)) else {
                    return true;
                };
                ignored.paths.push(format!("{section}.{id}"));
                list.push(id.clone());
                ids.insert(id.clone());
                false
            });
        }
        if let Some(chooser) = &mut self.chooser
            && skipped.contains_key(&chooser.provider)
        {
            ignored.paths.push("chooser".into());
            chooser.enabled = false;
            chooser.provider = AUTO_CHOOSER.into();
            chooser.cli_model_id.clear();
        }

        let mut keep = |id: &str, path: &str| {
            if ids.contains(id) {
                ignored.paths.push(format!("{path}.{id}"));
                return false;
            }
            true
        };
        for (kind, by_diff) in &mut self.cells {
            let Some(by_diff) = by_diff else { continue };
            by_diff.retain(|diff, entries| {
                let Some(entries) = entries else { return false };
                let path = format!("cells.{kind}.{diff}");
                entries.retain(|e| keep(&e.model, &path));
                // Ordinary tasks can use their level again. Only the pinned models can make images.
                !entries.is_empty() || kind == IMAGE_KIND
            });
        }
        for (tier, entries) in self.levels.iter_mut().flatten() {
            if let Some(entries) = entries {
                let path = format!("levels.{tier}");
                entries.retain(|e| keep(&e.model, &path));
            }
        }
        if let Some(advisor) = &mut self.advisor {
            if let Some(entries) = &mut advisor.normal {
                entries.retain(|e| keep(&e.model, "advisor.normal"));
            }
            if let Some(entries) = &mut advisor.last_resort {
                entries.retain(|e| keep(&e.model, "advisor.last_resort"));
            }
            if let Some(models) = &mut advisor.models {
                models.retain(|id, _| keep(id, "advisor.models"));
            }
        }
    }
}

fn empty_levels() -> BTreeMap<String, Vec<ModelEntry>> {
    TIERS
        .iter()
        .map(|t| ((*t).to_string(), Vec::new()))
        .collect()
}

pub fn default_wrapper(provider: &str) -> &'static str {
    providers::get(provider).map_or("", |p| p.wrapper)
}

pub fn default_quotas_for_provider(provider: &str) -> Vec<String> {
    providers::get(provider)
        .map_or(Some(QUOTA_WEEKLY), |p| p.default_quota)
        .into_iter()
        .map(str::to_string)
        .collect()
}

pub fn quota_choices_for_provider<'a>(
    provider: &str,
    extra: impl IntoIterator<Item = &'a str>,
) -> Vec<String> {
    let mut out = default_quotas_for_provider(provider);
    if let Some(p) = providers::get(provider) {
        out.extend(p.extra_quotas.iter().map(|q| q.to_string()));
    }
    for q in extra {
        if !q.is_empty() && !out.iter().any(|existing| existing == q) {
            out.push(q.to_string());
        }
    }
    out
}

pub fn default_efforts_for_provider(provider: &str) -> Vec<String> {
    let list = providers::get(provider).map_or(KNOWN_EFFORTS, |p| p.efforts);
    list.iter().map(|s| (*s).to_string()).collect()
}

pub fn default_model_name(id: &str) -> String {
    if id.chars().any(|c| c.is_uppercase()) {
        return id.to_string();
    }
    let parts: Vec<String> = id
        .split(['-', '_'])
        .filter(|p| !p.is_empty())
        .map(|w| {
            let mut chars = w.chars();
            match chars.next() {
                None => String::new(),
                Some(first) => first.to_uppercase().chain(chars).collect(),
            }
        })
        .collect();
    if parts.is_empty() {
        id.to_string()
    } else {
        parts.join(" ")
    }
}

/// Splits an Antigravity `<base>-<effort>` CLI model ID when `<base>` is still a valid `gemini-*` ID.
pub fn split_agy_effort_suffix(cli_model_id: &str) -> Option<(&str, &'static str)> {
    for &effort in KNOWN_EFFORTS {
        if let Some(base) = cli_model_id
            .strip_suffix(effort)
            .and_then(|s| s.strip_suffix('-'))
            && is_agy_model_id(base)
        {
            return Some((base, effort));
        }
    }
    None
}

/// What the shipped config says about a CLI model.
fn builtin_model(provider: &str, cli_model_id: &str) -> Option<&'static RawModelConfig> {
    // Config construction itself needs these defaults.
    static BUILTIN: std::sync::OnceLock<[RawConfig; 2]> = std::sync::OnceLock::new();
    BUILTIN
        .get_or_init(|| {
            [DEFAULT_YAML, MORE_PROVIDERS_YAML]
                .map(|yaml| serde_yaml_ng::from_str(yaml).unwrap_or_default())
        })
        .iter()
        .flat_map(|raw| raw.models.values())
        .flatten()
        .find(|m| m.provider == provider && m.cli_model_id == cli_model_id)
}

/// Keep custom labels, but use the catalog's versioned name when a live
/// agent would otherwise show only the title-cased key of an older config.
pub fn live_model_name<'a>(id: &str, provider: &str, cli_model_id: &str, name: &'a str) -> &'a str {
    if name == default_model_name(id)
        && let Some(shipped) = builtin_model(provider, cli_model_id).and_then(|m| m.name.as_deref())
    {
        return shipped;
    }
    name
}

/// The usual effort the shipped config gives a CLI model, empty when it gives none,
/// and the kinds of task it raises it for.
fn builtin_usual_effort(provider: &str, cli_model_id: &str) -> (String, Vec<String>) {
    let shipped = builtin_model(provider, cli_model_id);
    (
        shipped
            .and_then(|m| m.usual_effort.clone())
            .unwrap_or_default(),
        shipped
            .and_then(|m| m.raise_for.clone())
            .unwrap_or_default(),
    )
}

/// The shipped name of a CLI model, when `name` is that name with an older
/// version. An ID without a version moves to the newest model by itself, but a
/// saved config keeps the name from when it was written. Own names stay.
fn newer_builtin_name(provider: &str, cli_model_id: &str, name: &str) -> Option<String> {
    let split = |n: &str| -> Option<(String, Vec<u32>)> {
        let (family, version) = n.rsplit_once(' ')?;
        let version: Option<Vec<u32>> = version.split('.').map(|p| p.parse().ok()).collect();
        Some((family.to_string(), version?))
    };
    let shipped = builtin_model(provider, cli_model_id)?.name.clone()?;
    let ((family, now), (own, then)) = (split(&shipped)?, split(name)?);
    (family == own && then < now).then_some(shipped)
}

/// The efforts the shipped config lists for a CLI model; empty when it has none.
fn builtin_efforts(provider: &str, cli_model_id: &str) -> Vec<String> {
    static BUILTIN: std::sync::OnceLock<Option<Config>> = std::sync::OnceLock::new();
    BUILTIN
        .get_or_init(|| Config::from_yaml(DEFAULT_YAML, "built-in default config").ok())
        .iter()
        .flat_map(|c| c.models.values())
        .find(|m| m.provider == provider && m.cli_model_id == cli_model_id)
        .map(|m| m.efforts.clone())
        .unwrap_or_default()
}

pub(crate) fn default_pin_weight(index: usize) -> i32 {
    match index {
        0 => 50,
        1 => 20,
        _ => (20 - index as i32).max(1),
    }
}

impl Config {
    /// Load, apply defaults, and validate a routing config file.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let raw = std::fs::read_to_string(path)?;
        Self::from_yaml(&raw, &path.display().to_string()).map_err(ConfigError::of_file)
    }

    /// Like `load`, but when `path` is the default location and the file does not
    /// exist, uses the built-in default config. Any other path must exist.
    pub fn load_or_builtin(path: &Path) -> Result<Self, ConfigError> {
        match std::fs::read_to_string(path) {
            Ok(raw) => {
                Self::from_yaml(&raw, &path.display().to_string()).map_err(ConfigError::of_file)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && builtin_applies(path) => {
                Self::from_yaml(DEFAULT_YAML, "built-in default config")
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Parse, apply defaults, and validate a routing config from YAML text.
    pub fn from_yaml(yaml: &str, label: &str) -> Result<Self, ConfigError> {
        Self::from_yaml_with_providers(yaml, label, PROVIDERS)
    }

    pub(crate) fn from_yaml_with_providers(
        yaml: &str,
        label: &str,
        facts: &[Provider],
    ) -> Result<Self, ConfigError> {
        let (mut raw, unknown) = read_raw(yaml).map_err(|source| ConfigError::Parse {
            path: label.to_string(),
            source,
        })?;
        let mut errs: Vec<String> = unknown
            .iter()
            .filter_map(|p| misspelled_switch(p))
            .collect();
        let mut ignored = IgnoredSettings {
            unknown_fields: unknown.len(),
            paths: unknown,
            ..Default::default()
        };
        raw.retain_supported(facts, &mut ignored, &mut errs);
        let providers = raw
            .providers
            .into_iter()
            .map(|(k, v)| (k, v.unwrap_or_default()))
            .collect();

        let mut empty_models = BTreeSet::new();
        let has_explicit_levels = raw.levels.is_some();
        let mut levels = empty_levels();
        if let Some(raw_levels) = raw.levels {
            for (level, entries) in raw_levels {
                if !TIERS.contains(&level.as_str()) {
                    errs.push(format!(
                        "level {level:?} must be one of {}",
                        TIERS.join(", ")
                    ));
                } else {
                    levels.insert(level, entries_of(entries));
                }
            }
        }

        let any_legacy_tier = raw
            .models
            .values()
            .flatten()
            .any(|m| m.tier.is_some() || m.effort.is_some())
            || !raw.advisors.is_empty();
        let any_new_model_field = raw
            .models
            .values()
            .flatten()
            .any(|m| m.name.is_some() || m.efforts.is_some() || m.model_use.is_some());
        let legacy_mode = !has_explicit_levels && (any_legacy_tier || !any_new_model_field);

        let mut models = BTreeMap::new();
        // Old Antigravity models, one per effort, that nobody gave a name of their own.
        let mut one_per_effort: Vec<String> = Vec::new();
        let mut all_raw_models: Vec<(String, Option<RawModelConfig>, bool)> = raw
            .models
            .into_iter()
            .map(|(id, m)| (id, m, false))
            .collect();
        for (id, m) in raw.advisors {
            if all_raw_models
                .iter()
                .any(|(existing, _, _)| existing == &id)
            {
                return Err(ConfigError::Invalid {
                    path: label.to_string(),
                    msg: format!("model {id:?} is listed under both models and advisors."),
                });
            }
            all_raw_models.push((id, m, true));
        }

        for (id, opt_rm, from_legacy_advisors) in all_raw_models {
            let Some(rm) = opt_rm else {
                empty_models.insert(id);
                continue;
            };
            if has_explicit_levels && (rm.tier.is_some() || rm.effort.is_some()) {
                errs.push(format!(
                    "model {id:?}: tier and effort belong under levels, not on the model"
                ));
            }
            let model_use = match (from_legacy_advisors, rm.model_use) {
                (true, Some(ModelUse::Tasks)) => {
                    errs.push(format!(
                        "model {id:?}: models under advisors cannot have use: tasks"
                    ));
                    ModelUse::OnRequest
                }
                (true, _) => ModelUse::OnRequest,
                (false, Some(u)) => u,
                (false, None) => ModelUse::Tasks,
            };
            let wrapper = rm
                .wrapper
                .unwrap_or_else(|| default_wrapper(&rm.provider).to_string());
            let is_agy = wrapper == providers::ANTIGRAVITY.wrapper
                || rm.provider == providers::ANTIGRAVITY.name;

            let (cli_model_id, efforts, legacy_entry_effort) = if !has_explicit_levels {
                let legacy_eff = rm.effort.clone().unwrap_or_default();
                if is_agy
                    && rm.efforts.is_none()
                    && let Some((base, suffix)) = split_agy_effort_suffix(&rm.cli_model_id)
                {
                    if !legacy_eff.is_empty() && legacy_eff != suffix {
                        errs.push(format!(
                            "model {id:?}: effort {legacy_eff:?} does not match cli_model_id suffix {suffix:?}"
                        ));
                    }
                    if rm.name.is_none() {
                        one_per_effort.push(id.clone());
                    }
                    (
                        base.to_string(),
                        vec![suffix.to_string()],
                        suffix.to_string(),
                    )
                } else if !legacy_eff.is_empty() {
                    let effs = rm.efforts.unwrap_or_else(|| vec![legacy_eff.clone()]);
                    (rm.cli_model_id, effs, legacy_eff)
                } else {
                    let effs = rm
                        .efforts
                        .unwrap_or_else(|| default_efforts_for_provider(&rm.provider));
                    (rm.cli_model_id, effs, EFFORT_AUTO.to_string())
                }
            } else {
                let had_explicit_efforts = rm.efforts.is_some();
                let effs = rm
                    .efforts
                    .unwrap_or_else(|| default_efforts_for_provider(&rm.provider));
                if is_agy
                    && had_explicit_efforts
                    && !effs.is_empty()
                    && split_agy_effort_suffix(&rm.cli_model_id).is_some()
                {
                    errs.push(format!(
                        "model {id:?}: cli_model_id {:?} must be the base Gemini ID without an effort suffix when efforts are listed",
                        rm.cli_model_id
                    ));
                }
                (rm.cli_model_id, effs, EFFORT_AUTO.to_string())
            };

            if !has_explicit_levels {
                match rm.tier.as_deref() {
                    Some(t) if TIERS.contains(&t) => {
                        if model_use == ModelUse::Tasks {
                            levels.get_mut(t).expect("tier exists").push(ModelEntry {
                                model: id.clone(),
                                effort: legacy_entry_effort,
                                prioritize: false,
                            });
                        }
                    }
                    Some(bad) => {
                        errs.push(format!(
                            "model {id:?}: tier {bad:?} must be one of {}",
                            TIERS.join(", ")
                        ));
                    }
                    None if legacy_mode && model_use == ModelUse::Tasks => {
                        errs.push(format!(
                            "model {id:?}: tier must be one of {}",
                            TIERS.join(", ")
                        ));
                    }
                    None => {}
                }
            }

            let name = rm
                .name
                .map(|n| n.trim().to_string())
                .filter(|n| !n.is_empty())
                .map(|n| newer_builtin_name(&rm.provider, &cli_model_id, &n).unwrap_or(n))
                .unwrap_or_else(|| default_model_name(&id));

            // A file from before this setting, or without it, follows the shipped one.
            // The kinds belong to that effort: with an own one, only own kinds count.
            let (usual_effort, raise_for) = match rm.usual_effort {
                Some(own) => (own, rm.raise_for.unwrap_or_default()),
                None => {
                    let (usual, kinds) = builtin_usual_effort(&rm.provider, &cli_model_id);
                    (usual, rm.raise_for.unwrap_or(kinds))
                }
            };
            if !usual_effort.is_empty() && !efforts.contains(&usual_effort) && !efforts.is_empty() {
                errs.push(format!(
                    "model {id:?}: usual_effort {usual_effort:?} must be one of {}",
                    efforts.join(", ")
                ));
            }

            models.insert(
                id,
                ModelConfig {
                    usual_effort,
                    raise_for,
                    name,
                    provider: rm.provider,
                    cli_model_id,
                    wrapper,
                    efforts,
                    quotas: rm.quotas,
                    model_use,
                },
            );
        }

        let cells = raw
            .cells
            .into_iter()
            .map(|(kind, by_diff)| {
                let map = by_diff
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(diff, entries)| {
                        let converted = entries
                            .unwrap_or_default()
                            .into_iter()
                            .enumerate()
                            .map(|(idx, e)| Entry {
                                model: e.model,
                                weight: e.weight.unwrap_or_else(|| default_pin_weight(idx)),
                                effort: e.effort,
                                prioritize: e.prioritize,
                                level: String::new(),
                            })
                            .collect();
                        (diff, converted)
                    })
                    .collect();
                (kind, map)
            })
            .collect();

        let swarm = match raw.swarm {
            Some(s) => SwarmConfig {
                weekly_share: s.weekly_share.unwrap_or(DEFAULT_SWARM_WEEKLY_SHARE),
                limits: s.limits.unwrap_or_default(),
                keywords: s.keywords.unwrap_or_default(),
            },
            None => SwarmConfig::default(),
        };

        let mut advisor_legacy_off = BTreeSet::new();
        let mut advisor_legacy_no_last_resort = false;
        let advisor_who_explicit = (raw.advisor.as_ref()).is_some_and(|ra| ra.who.is_some());
        let advisor = match raw.advisor {
            None => AdvisorConfig::default(),
            Some(ra) => {
                let explicit = ra.normal.is_some() || ra.last_resort.is_some();
                if explicit && (ra.premium.is_some() || ra.models.is_some()) {
                    errs.push(
                        "advisor: cannot combine normal/last_resort lists with legacy premium/models switches"
                            .to_string(),
                    );
                }
                if !explicit {
                    if ra.premium == Some(false) {
                        advisor_legacy_no_last_resort = true;
                    }
                    if let Some(map) = ra.models {
                        for (m_id, on) in map {
                            if !on {
                                advisor_legacy_off.insert(m_id);
                            }
                        }
                    }
                }
                AdvisorConfig {
                    enabled: ra.enabled.unwrap_or(true),
                    automatic: !explicit,
                    who: ra.who.unwrap_or_default(),
                    normal: entries_of(ra.normal),
                    last_resort: entries_of(ra.last_resort),
                }
            }
        };

        let mut cfg = Self {
            providers,
            models,
            levels,
            kinds: raw.kinds,
            cells,
            descriptions: raw.descriptions.unwrap_or_default(),
            chooser: raw.chooser.unwrap_or_default(),
            pending_estimates: raw.pending_estimates.unwrap_or_default(),
            pace_slack: raw.pace_slack,
            reset_advice: raw.reset_advice.unwrap_or_default(),
            swarm,
            advisor,
            usage: raw.usage.unwrap_or_default(),
            app: raw.app.unwrap_or_default(),
            advisor_legacy_off,
            advisor_legacy_no_last_resort,
            advisor_who_explicit,
            missing: BTreeSet::new(),
            think_less: false,
            prioritized: None,
            mode: None,
            ignored,
            #[cfg(test)]
            test_server: None,
        };

        cfg.apply_defaults();
        cfg.join_efforts(&one_per_effort);
        cfg.validate(label, &empty_models, errs, facts)?;
        Ok(cfg)
    }

    /// Settings in the file that have no effect: from a newer version, or misspelled.
    pub fn unknown_settings(&self) -> &[String] {
        &self.ignored.paths
    }

    /// What to say about them, if there are any. Never a reason to stop work.
    pub fn unknown_note(&self) -> Option<String> {
        let mut notes = Vec::new();
        for (name, models) in &self.ignored.unsupported {
            let mut note = format!("This version of Swarmyard does not support {name}.");
            if !models.is_empty() {
                note.push_str(&format!(" It skipped {}.", models.join(", ")));
            }
            notes.push(note);
        }
        if self.ignored.unknown_fields > 0 {
            let fields = self.ignored.paths[..self.ignored.unknown_fields].join(", ");
            let why = if is_outdated() {
                "Swarmyard was updated after this session started: restart the session, or reconnect the swarmyard MCP server in it"
            } else {
                "Check the spelling or run `swarmyard update` if the file came from a newer version"
            };
            notes.push(format!(
                "Swarmyard skipped these unknown settings: {fields}. {why}. Do not edit the file unless the user asks."
            ));
        }
        (!notes.is_empty()).then(|| notes.join(" "))
    }

    pub fn model_choice(&self, asked: &str) -> ModelChoice {
        let asked = asked.trim();
        let word = asked.to_ascii_lowercase();
        match word.as_str() {
            "" | "auto" | "best" => return ModelChoice::Best,
            "cheapest" => return ModelChoice::Cheapest,
            _ => {}
        }
        if let Some((id, _)) = self.model_called(asked)
            && !self.names_provider(id, &word)
        {
            return ModelChoice::Model(id.clone());
        }
        let provider = self
            .providers
            .keys()
            .find(|p| p.eq_ignore_ascii_case(asked));
        if let Some(provider) = provider {
            return ModelChoice::Provider(provider.clone());
        }
        let provider = match word.as_str() {
            "gemini" => Some("antigravity"),
            name if PROVIDER_ORDER.contains(&name) => Some(name),
            name => origin_provider(name),
        };
        match provider {
            Some(provider) => ModelChoice::Provider(provider.into()),
            None => ModelChoice::Model(asked.into()),
        }
    }

    /// Plans normally take model IDs. A backup can also be requested by provider.
    pub(crate) fn backup_called(&self, asked: &str) -> Option<String> {
        match self.model_choice(asked) {
            ModelChoice::Provider(name) if !providers::is_main(&name) => Some(name),
            _ => None,
        }
    }

    /// Why a provider gets no work at all, whatever its usage.
    pub(crate) fn out_of_use(&self, provider: &str) -> Option<Reason> {
        if !self.providers.contains_key(provider) {
            Some(Reason::NotInSettings)
        } else if !self.installed(provider) {
            Some(Reason::NotInstalled)
        } else if !self.enabled(provider) {
            Some(Reason::SwitchedOff)
        } else {
            None
        }
    }

    /// The same as a sentence.
    pub(crate) fn provider_problem(&self, provider: &str) -> Option<String> {
        let name = crate::provider::product_name(provider);
        Some(match self.out_of_use(provider)? {
            Reason::NotInSettings if provider == providers::GROK.name => format!(
                "{name} is not in the settings. The user must add it in setup, in the popup, with config_change or with `swarmyard provider add grok` before it can take work"
            ),
            Reason::NotInSettings => format!("{name} is not in the settings"),
            Reason::NotInstalled => format!("the CLI of {name} is not installed on this Mac"),
            _ => format!("{name} is switched off in the user's settings"),
        })
    }

    /// The models for a step. One the user named is the only one, also when it is
    /// `on_request` or ahead of pace.
    pub fn cell_for(
        &self,
        kind: &str,
        difficulty: &str,
        model: &str,
        effort: &str,
    ) -> Result<Cell, ConfigError> {
        let refuse = |why: String| Err(ConfigError::Message(why));
        if model.is_empty() {
            if !effort.is_empty() {
                return refuse("effort needs the model it is for".to_string());
            }
            return self.cell(kind, difficulty);
        }
        if let Some(provider) = self.backup_called(model) {
            if !effort.is_empty() {
                return refuse("effort needs the model it is for".into());
            }
            return self.provider_cell(kind, difficulty, &provider);
        }
        // For its checks of the kind and the difficulty.
        self.listed_cell(kind, difficulty)?;
        let Some((id, m)) = self.model_called(model) else {
            let known: Vec<&str> = self.models.keys().map(String::as_str).collect();
            return refuse(format!(
                "unknown model {model:?}; valid models: {}",
                known.join(", ")
            ));
        };
        if let Some(why) = self.provider_problem(&m.provider) {
            return refuse(format!("{id} cannot run: {why}"));
        }
        if kind == IMAGE_KIND && !providers::is_main(&m.provider) {
            return refuse(format!("{id} cannot make images"));
        }
        if !effort.is_empty() && !m.efforts.iter().any(|e| e == effort) {
            return refuse(format!(
                "{id} has no effort {effort:?}; valid: {}",
                m.efforts.join(", ")
            ));
        }
        if self.local_model(id) && !self.light_work(kind, difficulty) {
            return Err(local_level_error(kind, difficulty));
        }
        Ok(Cell {
            key: format!("asked/{id}"),
            entries: vec![Entry {
                model: id.clone(),
                weight: PRIORITY_WEIGHT,
                effort: m.resolve_effort_for(kind, effort, difficulty),
                prioritize: true,
                level: String::new(),
            }],
            source: CellSource::Named,
            stand_in: false,
        })
    }

    pub(crate) fn light_work(&self, kind: &str, difficulty: &str) -> bool {
        kind != IMAGE_KIND && self.minimum_level(kind, difficulty) == 0
    }

    pub(crate) fn local_model(&self, id: &str) -> bool {
        self.models
            .get(id)
            .is_some_and(|m| providers::is_local(&m.provider))
    }

    /// `exploration` also covers running tests and asking APIs, which a local worker
    /// cannot do. It gets such a step only by the user's choice or when nobody else is left.
    pub(crate) fn spare_local(&self, kind: &str, mut cell: Cell) -> Cell {
        let chosen = matches!(cell.source, CellSource::Named | CellSource::Pinned);
        if kind == EXPLORATION_KIND
            && !chosen
            && cell.entries.iter().any(|e| {
                !self.local_model(&e.model) && self.enabled(&self.models[&e.model].provider)
            })
        {
            cell.entries.retain(|e| !self.local_model(&e.model));
        }
        cell
    }

    /// Without an edit flag, `plan` and `agent_pick` require an explicit request
    /// for the read-only local worker.
    pub(crate) fn for_access(
        &self,
        mut cell: Cell,
        edits: Option<bool>,
    ) -> Result<Cell, ConfigError> {
        let local = providers::OPENCODE.name;
        if !self.enabled(local) {
            return Ok(cell);
        }
        let named = cell.source == CellSource::Named;
        let before = cell.entries.len();
        cell.entries.retain(|e| {
            let provider = &self.models[&e.model].provider;
            !providers::is_local(provider)
                || match edits {
                    Some(true) => eligibility::can_edit(provider),
                    Some(false) => true,
                    None => named,
                }
        });
        let removed = before != cell.entries.len();
        if !cell
            .entries
            .iter()
            .any(|e| self.enabled(&self.models[&e.model].provider))
        {
            if !removed {
                return Err(ConfigError::Message(format!(
                    "no enabled provider can run {}",
                    cell.key
                )));
            }
            let why = if edits == Some(true) {
                "OpenCode cannot edit files. Local models only take light, read-only steps"
            } else {
                "OpenCode is read-only. Name the local model for a light, read-only step"
            };
            return Err(ConfigError::Message(why.into()));
        }
        Ok(cell)
    }

    // A backup may have a single model whose family name is the provider's name.
    fn names_provider(&self, id: &str, word: &str) -> bool {
        word != id && word == self.models[id].provider && !providers::is_main(word)
    }

    pub(crate) fn request_label(&self, id: &str) -> Option<&str> {
        if let Some(model) = self.models.get(id) {
            return Some(&model.name);
        }
        let provider = providers::get(id)?;
        (provider.rank != Rank::Main && self.providers.contains_key(id)).then_some(provider.product)
    }

    /// The prompt hook records a provider separately from any particular model.
    pub(crate) fn requests_named_in(&self, message: &str) -> Vec<String> {
        let mut named = self.models_named_in(message);
        for p in PROVIDERS
            .iter()
            .filter(|p| p.rank != Rank::Main && self.providers.contains_key(p.name))
        {
            if !named
                .iter()
                .any(|id| self.models.get(id).is_some_and(|m| m.provider == p.name))
                && words(message)
                    .iter()
                    .any(|word| word == p.name || p.rank == Rank::Backup && word == p.origin)
            {
                named.push(p.name.into());
            }
        }
        named
    }

    /// The models that a message of the user names: by name, by ID, or by a word that
    /// only one model has, also with an ending.
    pub fn models_named_in(&self, message: &str) -> Vec<String> {
        let said = words(message);
        let all: Vec<(&String, [Vec<String>; 3])> = (self.models.iter())
            .map(|(id, m)| (id, [id, &m.name, &m.cli_model_id].map(|n| words(n))))
            .collect();
        let only_in = |id: &str, word: &str| {
            !(all.iter()).any(|(other, names)| {
                other.as_str() != id && names.iter().flatten().any(|w| w == word)
            })
        };
        let says = |id: &str, names: &[Vec<String>; 3]| {
            names.iter().any(|name| {
                !name.is_empty()
                    && !(name.len() == 1 && self.names_provider(id, &name[0]))
                    && said.windows(name.len()).any(|part| part == name.as_slice())
            }) || (names.iter().flatten())
                // A local model's ID is made of common words, such as "latest":
                // only the whole name counts.
                .filter(|_| !self.local_model(id))
                .filter(|w| {
                    w.len() >= 3
                        && w.chars().all(char::is_alphabetic)
                        && !self.names_provider(id, w)
                        && only_in(id, w)
                })
                .any(|w| {
                    said.iter().any(|s| {
                        s == w
                            || w.len() >= 4
                                && (s.strip_prefix(w.as_str()))
                                    .is_some_and(|rest| rest.chars().count() <= 3)
                    })
                })
        };
        (all.iter())
            .filter(|(id, names)| says(id, names))
            .map(|(id, _)| id.to_string())
            .collect()
    }

    /// The model a caller names: by its name here, its CLI ID, the name it had when
    /// each effort was a model of its own (`x-high`), or the full ID a Claude model
    /// knows itself by, where the CLI only needs its family.
    pub fn model_called(&self, asked: &str) -> Option<(&String, &ModelConfig)> {
        self.models
            .get_key_value(asked)
            .or_else(|| {
                self.models.iter().find(|(id, m)| {
                    m.matches_cli_model_id(asked)
                        || m.is_agy()
                            && m.efforts.iter().any(|e| {
                                asked
                                    .strip_suffix(e.as_str())
                                    .and_then(|s| s.strip_suffix('-'))
                                    == Some(id.as_str())
                            })
                        || m.provider == "claude" && is_full_claude_id(asked, &m.cli_model_id)
                })
            })
            .or_else(|| {
                // As people and our own tables write it: a name and a version, which is
                // not looked at, as in a full ID.
                let family = |name: &str| {
                    let mut words = words(name);
                    while words.len() > 1 && words.last().is_some_and(|w| w.parse::<u32>().is_ok())
                    {
                        words.pop();
                    }
                    words
                };
                let asked = family(asked);
                let mut found = (self.models.iter())
                    .filter(|(id, m)| asked == family(&m.name) || asked == family(id));
                found.next().filter(|_| found.next().is_none())
            })
    }

    /// Whether `runs`, the full ID a Claude session runs on, is an older version of
    /// `alias` than the one this version of Swarmyard knows.
    pub fn older_claude(&self, runs: &str, alias: &str) -> Option<OlderClaude> {
        let shipped = builtin_model("claude", alias)?.name.clone()?;
        let (family, newest) = shipped.rsplit_once(' ')?;
        let version = runs.strip_prefix("claude-")?.strip_prefix(alias)?;
        // A date may follow the version, and `[1m]` for the long context.
        let version: Vec<u32> = (version.strip_prefix('-')?.split(['-', '[']))
            .map_while(|part| part.parse().ok().filter(|n| *n < 1000))
            .collect();
        let known: Vec<u32> = newest.split('.').map_while(|p| p.parse().ok()).collect();
        if version.is_empty() || known.is_empty() || version >= known {
            return None;
        }
        let dotted: Vec<String> = version.iter().map(u32::to_string).collect();
        Some(OlderClaude {
            runs: format!("{family} {}", dotted.join(".")),
            alias: alias.to_string(),
            newest_id: format!("claude-{alias}-{}", newest.replace('.', "-")),
            newest: shipped,
        })
    }

    /// Older files list one Antigravity model per effort (`x-medium`, `x-high`).
    /// They are one model `x` with those efforts, so it can be shown and set like any other.
    fn join_efforts(&mut self, ids: &[String]) {
        let mut groups: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
        for id in ids {
            let Some(effort) = self.models[id].efforts.first() else {
                continue;
            };
            if let Some(stem) = id
                .strip_suffix(effort.as_str())
                .and_then(|s| s.strip_suffix('-'))
                .filter(|s| !s.is_empty())
            {
                groups
                    .entry(stem.to_string())
                    .or_default()
                    .push((id.clone(), effort.clone()));
            }
        }
        for (stem, members) in groups {
            let first = self.models[&members[0].0].clone();
            let member = |id: &str| members.iter().find(|(m, _)| m == id);
            let alike = members.iter().all(|(id, _)| {
                let m = &self.models[id];
                m.cli_model_id == first.cli_model_id
                    && m.provider == first.provider
                    && m.wrapper == default_wrapper(&m.provider)
                    && m.quotas == first.quotas
                    && m.model_use == first.model_use
                    && !self.advisor_legacy_off.contains(id)
            });
            // A cell names a model once, so one that pins two of them keeps them apart.
            let pinned_twice = self.cells.values().flat_map(BTreeMap::values).any(|es| {
                es.iter()
                    .filter(|e| e.model == stem || member(&e.model).is_some())
                    .count()
                    > 1
            });
            if !alike || pinned_twice || self.models.contains_key(&stem) {
                continue;
            }
            let entries = self
                .levels
                .values_mut()
                .flatten()
                .chain(&mut self.advisor.normal)
                .chain(&mut self.advisor.last_resort)
                .map(|e| (&mut e.model, &mut e.effort));
            let pins = self
                .cells
                .values_mut()
                .flat_map(BTreeMap::values_mut)
                .flatten()
                .map(|e| (&mut e.model, &mut e.effort));
            for (model, effort) in entries.chain(pins) {
                if let Some((_, fixed)) = member(model) {
                    model.clone_from(&stem);
                    if effort.is_empty() || effort == EFFORT_AUTO {
                        effort.clone_from(fixed);
                    }
                }
            }
            // What the model can do, where we know it; at least what the file used.
            let known = builtin_efforts(&first.provider, &first.cli_model_id);
            let efforts = KNOWN_EFFORTS
                .iter()
                .filter(|e| known.iter().any(|k| k == *e) || members.iter().any(|(_, m)| m == *e))
                .map(|e| (*e).to_string())
                .collect();
            for (id, _) in &members {
                self.models.remove(id);
            }
            let name = default_model_name(&stem);
            self.models.insert(
                stem,
                ModelConfig {
                    name,
                    efforts,
                    ..first
                },
            );
        }
    }

    fn apply_defaults(&mut self) {
        for t in TIERS {
            self.levels.entry((*t).to_string()).or_default();
        }
        for (name, p) in &mut self.providers {
            if p.enabled.is_none() {
                p.enabled = Some(true);
            }
            if p.reserve.is_none() {
                p.reserve = Some(providers::get(name).map_or(0.0, |p| p.reserve));
            }
            if p.stale_minutes == 0 {
                p.stale_minutes = DEFAULT_STALE_MINUTES;
            }
        }
        for (id, m) in &mut self.models {
            if m.name.trim().is_empty() {
                m.name = default_model_name(id);
            }
            if m.wrapper.is_empty() {
                m.wrapper = default_wrapper(&m.provider).to_string();
            }
            if providers::is_local(&m.provider) {
                m.quotas.clear();
            } else if m.quotas.is_empty() {
                m.quotas = default_quotas_for_provider(&m.provider);
            }
        }
        for (diff, default_val) in [("low", 0.2), ("medium", 0.5), ("ultrahard", 1.5)] {
            self.pending_estimates
                .entry(diff.to_string())
                .or_insert(default_val);
        }
        if self.chooser.provider.is_empty() {
            // A model without a provider is from before there was a choice.
            self.chooser.provider = match self.chooser.cli_model_id.is_empty() {
                true => AUTO_CHOOSER.to_string(),
                false => DEFAULT_CHOOSER_PROVIDER.to_string(),
            };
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

    fn validate(
        &self,
        label: &str,
        empty_models: &BTreeSet<String>,
        mut errs: Vec<String>,
        facts: &[Provider],
    ) -> Result<(), ConfigError> {
        for (name, p) in &self.providers {
            let reserve = p.reserve.unwrap_or(0.0);
            if reserve.is_nan() || !(0.0..100.0).contains(&reserve) {
                errs.push(format!(
                    "provider {name:?}: reserve {reserve} must be in [0, 100)"
                ));
            }
            if providers::is_local(name)
                && !p.server.is_empty()
                && LocalApp::from_token(&p.server).is_none()
            {
                errs.push(format!(
                    "provider {name:?}: unknown server {:?}; use {}",
                    p.server,
                    LocalApp::ALL.map(LocalApp::token).join(" or ")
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

        let mut sorted_wrappers: Vec<&str> = facts
            .iter()
            .filter(|p| p.supported)
            .map(|p| p.wrapper)
            .collect();
        sorted_wrappers.sort_unstable();
        let wrappers_list = sorted_wrappers.join(", ");

        for (id, m) in &self.models {
            if !self.providers.contains_key(&m.provider) {
                errs.push(format!(
                    "model {id:?}: provider {:?} is not defined under providers",
                    m.provider
                ));
            }
            if !sorted_wrappers.contains(&m.wrapper.as_str()) {
                errs.push(format!(
                    "model {id:?}: wrapper {:?} is not one of {wrappers_list}",
                    m.wrapper
                ));
            }
            if m.cli_model_id.is_empty()
                || m.cli_model_id
                    .chars()
                    .any(|c| c.is_whitespace() || c.is_control())
                || m.cli_model_id.starts_with('-')
            {
                errs.push(format!("model {id:?}: cli_model_id is required"));
            }
            if providers::is_local(&m.provider) {
                if let Some(why) = refuse_model(&m.cli_model_id) {
                    errs.push(format!("model {id:?}: {why}"));
                }
                if m.wrapper != default_wrapper(&m.provider) {
                    errs.push(format!(
                        "model {id:?}: local models require the OpenCode wrapper"
                    ));
                }
            }
            if m.is_agy() && !is_agy_model_id(&m.cli_model_id) {
                errs.push(format!(
                    "model {id:?}: Antigravity runs Gemini models only (cli_model_id {:?} must start with {AGY_MODEL_PREFIX:?})",
                    m.cli_model_id
                ));
            }
            let mut seen_efforts = BTreeSet::new();
            for eff in &m.efforts {
                if !KNOWN_EFFORTS.contains(&eff.as_str()) {
                    errs.push(format!(
                        "model {id:?}: effort {eff:?} must be one of {}",
                        KNOWN_EFFORTS.join(", ")
                    ));
                } else if !seen_efforts.insert(eff.as_str()) {
                    errs.push(format!("model {id:?}: effort {eff:?} is listed twice"));
                }
            }
            for q in &m.quotas {
                if q.trim().is_empty() {
                    errs.push(format!("model {id:?}: quota name cannot be empty"));
                }
            }
        }

        for (level, entries) in &self.levels {
            if !TIERS.contains(&level.as_str()) {
                errs.push(format!(
                    "level {level:?} must be one of {}",
                    TIERS.join(", ")
                ));
                continue;
            }
            let mut seen = BTreeSet::new();
            for e in entries {
                match self.models.get(&e.model) {
                    None if !empty_models.contains(&e.model) => {
                        errs.push(format!(
                            "level {level}: model {:?} is not defined under models",
                            e.model
                        ));
                    }
                    Some(m) => {
                        if m.model_use == ModelUse::OnRequest {
                            errs.push(format!(
                                "level {level}: model {:?} is on-request only and cannot be placed in a level",
                                e.model
                            ));
                        }
                        self.validate_entry_effort(
                            &format!("level {level}"),
                            &e.model,
                            m,
                            &e.effort,
                            &mut errs,
                        );
                    }
                    None => {}
                }
                if !seen.insert((e.model.as_str(), e.effort.as_str())) {
                    errs.push(format!(
                        "level {level}: model {:?} with effort {:?} is listed twice",
                        e.model, e.effort
                    ));
                }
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
        let known_kinds: BTreeSet<String> = self.kind_names().into_iter().collect();
        for (kind, desc) in &self.descriptions {
            if !known_kinds.contains(kind) {
                errs.push(format!(
                    "description {kind:?}: unknown task kind (must be under kinds or cells)"
                ));
            }
            let count = desc.chars().count();
            if count > MAX_DESCRIPTION_CHARS {
                errs.push(format!(
                    "description {kind:?}: at most {MAX_DESCRIPTION_CHARS} characters (got {count})"
                ));
            }
        }
        if self.chooser.provider == AUTO_CHOOSER {
            // Found when it is needed.
        } else if !CHOOSER_PROVIDERS.contains(&self.chooser.provider.as_str())
            && (!self.providers.contains_key(&self.chooser.provider)
                || !providers::is_main(&self.chooser.provider))
        {
            errs.push(format!(
                "chooser: provider {:?} must be auto or one of {}",
                self.chooser.provider,
                CHOOSER_PROVIDERS.join(", ")
            ));
        } else if self.chooser.enabled {
            if self.chooser.cli_model_id.trim().is_empty() {
                errs.push("chooser: cli_model_id is required when enabled".to_string());
            } else if self.chooser.provider == "antigravity"
                && !is_agy_model_id(&self.chooser.cli_model_id)
            {
                errs.push(format!(
                    "chooser: cli_model_id {:?} must be a Gemini model (it runs through agy)",
                    self.chooser.cli_model_id
                ));
            } else if self
                .is_on_request_cli_model(&self.chooser.provider, &self.chooser.cli_model_id)
            {
                errs.push(format!(
                    "chooser: {:?} is an on-request model and cannot be used as chooser",
                    self.chooser.cli_model_id
                ));
            }
        }

        for (kind, by_diff) in &self.cells {
            for (diff, entries) in by_diff {
                let key = cell_key(kind, diff);
                if diff != DEFAULT_DIFFICULTY && !is_difficulty(diff) {
                    errs.push(format!(
                        "cell {key}: difficulty {diff:?} must be one of {}, {DEFAULT_DIFFICULTY}",
                        DIFFICULTIES.join(", ")
                    ));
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
                        Some(m) => {
                            if m.model_use == ModelUse::OnRequest {
                                errs.push(format!(
                                    "cell {key}: model {:?} is on-request (advisor-only) and cannot be pinned to a step",
                                    e.model
                                ));
                            }
                            self.validate_entry_effort(
                                &format!("cell {key}"),
                                &e.model,
                                m,
                                &e.effort,
                                &mut errs,
                            );
                        }
                        None => {}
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
                }
            }
        }

        if !self.advisor.automatic {
            let mut seen = BTreeSet::new();
            for (which, list) in [
                ("advisor.normal", &self.advisor.normal),
                ("advisor.last_resort", &self.advisor.last_resort),
            ] {
                for e in list {
                    match self.models.get(&e.model) {
                        None if !empty_models.contains(&e.model) => {
                            errs.push(format!(
                                "{which}: model {:?} is not defined under models",
                                e.model
                            ));
                        }
                        Some(m) if !providers::is_main(&m.provider) => {
                            errs.push(format!("{which}: {:?} cannot advise", e.model));
                        }
                        Some(m) => {
                            self.validate_entry_effort(which, &e.model, m, &e.effort, &mut errs);
                        }
                        None => {}
                    }
                    if !seen.insert(e.model.as_str()) {
                        errs.push(format!(
                            "advisor: model {:?} is listed more than once across normal and last_resort",
                            e.model
                        ));
                    }
                }
            }
        }

        for (which, words) in [
            ("swarm.keywords.add", &self.swarm.keywords.add),
            ("swarm.keywords.off", &self.swarm.keywords.off),
        ] {
            for w in words {
                let trimmed = w.trim();
                if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
                    errs.push(format!("{which}: keyword cannot be empty"));
                } else if trimmed.chars().count() > MAX_KEYWORD_CHARS {
                    errs.push(format!(
                        "{which}: keyword {trimmed:?} must be at most {MAX_KEYWORD_CHARS} characters"
                    ));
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
        let limits = self.swarm.limits;
        if limits.at_once == 0 {
            errs.push("swarm.limits.at_once must be a positive whole number".to_string());
        }
        if !(1..=40).contains(&limits.agents) {
            errs.push("swarm.limits.agents must be from 1 to 40".to_string());
        }
        if !(0.5..=6.0).contains(&limits.hours) {
            errs.push("swarm.limits.hours must be from 0.5 to 6".to_string());
        }
        if !self.swarm.weekly_share.is_finite()
            || self.swarm.weekly_share <= 0.0
            || self.swarm.weekly_share > MAX_SWARM_WEEKLY_SHARE
        {
            errs.push(format!(
                "swarm.weekly_share {} must be above 0 and at most {MAX_SWARM_WEEKLY_SHARE}",
                self.swarm.weekly_share
            ));
        }

        if !errs.is_empty() {
            errs.sort();
            return Err(ConfigError::Invalid {
                path: label.to_string(),
                msg: format!("{}.", errs.join("; ")),
            });
        }
        Ok(())
    }

    fn validate_entry_effort(
        &self,
        where_label: &str,
        model_id: &str,
        m: &ModelConfig,
        effort: &str,
        errs: &mut Vec<String>,
    ) {
        if effort.is_empty() {
            errs.push(format!("{where_label}: model {model_id:?} needs an effort"));
            return;
        }
        if effort == EFFORT_AUTO {
            return;
        }
        if m.efforts.is_empty() {
            errs.push(format!(
                "{where_label}: model {model_id:?} does not take an effort (use {EFFORT_AUTO:?})"
            ));
        } else if !m.efforts.iter().any(|e| e == effort) {
            errs.push(format!(
                "{where_label}: effort {effort:?} is not supported by model {model_id:?} (supported: {}, {EFFORT_AUTO})",
                m.efforts.join(", ")
            ));
        }
    }

    pub fn model_level(&self, id: &str) -> Option<&'static str> {
        TIERS.iter().rev().copied().find(|&tier| {
            (tier == TIERS[0] || !self.local_model(id))
                && self
                    .levels
                    .get(tier)
                    .is_some_and(|es| es.iter().any(|e| e.model == id))
        })
    }

    pub fn model_level_for_effort(&self, id: &str, effort: &str) -> Option<&'static str> {
        if !self.local_model(id)
            && !effort.is_empty()
            && effort != EFFORT_AUTO
            && let Some(exact) = TIERS.iter().rev().copied().find(|&tier| {
                self.levels
                    .get(tier)
                    .is_some_and(|es| es.iter().any(|e| e.model == id && e.effort == effort))
            })
        {
            return Some(exact);
        }
        self.model_level(id)
    }

    pub(crate) fn think_less(&mut self, less: bool) {
        self.think_less = less;
    }

    /// The effort a step gets now: in a lower mode the next one down that the
    /// model has, but no lower than medium.
    fn effort_now(&self, model: &ModelConfig, usual: String) -> String {
        if !self.think_less {
            return usual;
        }
        let below = effort_rank("medium")..effort_rank(&usual);
        (model.efforts.iter())
            .filter(|e| below.contains(&effort_rank(e)))
            .max_by_key(|e| effort_rank(e))
            .cloned()
            .unwrap_or(usual)
    }

    fn task_model(&self, id: &str) -> Option<&ModelConfig> {
        self.models
            .get(id)
            .filter(|m| m.model_use == ModelUse::Tasks)
    }

    fn resolve_cell_entries(&self, kind: &str, entries: &[Entry], difficulty: &str) -> Vec<Entry> {
        entries
            .iter()
            .map(|e| {
                let (effort, level) = match self.models.get(&e.model) {
                    Some(m) => {
                        let usual = m.resolve_effort_for(kind, &e.effort, difficulty);
                        let lvl = if e.level.is_empty() {
                            self.model_level_for_effort(&e.model, &usual)
                                .unwrap_or_default()
                                .to_string()
                        } else {
                            e.level.clone()
                        };
                        (self.effort_now(m, usual), lvl)
                    }
                    None => (e.effort.clone(), e.level.clone()),
                };
                Entry {
                    model: e.model.clone(),
                    weight: if e.prioritize {
                        PRIORITY_WEIGHT
                    } else {
                        e.weight
                    },
                    effort,
                    prioritize: e.prioritize,
                    level,
                }
            })
            .collect()
    }

    /// The models for one kind of step, from the providers in use. When none of the
    /// chosen ones is, the closest level that has others steps in: the same or a
    /// higher one first, then the strongest below.
    pub fn cell(&self, kind: &str, difficulty: &str) -> Result<Cell, ConfigError> {
        self.cell_for_edits(kind, difficulty, false)
    }

    /// The same, and with `edits` only from providers that can change files.
    pub(crate) fn cell_for_edits(
        &self,
        kind: &str,
        difficulty: &str,
        edits: bool,
    ) -> Result<Cell, ConfigError> {
        let cell = eligibility::eligible_cell(self, kind, difficulty, edits)?;
        Ok(crate::priority::raise(self, cell))
    }

    pub(crate) fn minimum_level(&self, kind: &str, difficulty: &str) -> usize {
        let wanted = match self.kinds.get(kind) {
            Some(tier) if difficulty != "ultrahard" => tier.as_str(),
            _ => ULTRAHARD_TIER,
        };
        TIERS.iter().position(|&t| t == wanted).unwrap_or(0)
    }

    /// The models of the lightest level that has one in use.
    #[cfg(test)]
    pub(crate) fn light_cell(&self, kind: &str, difficulty: &str) -> Result<Cell, ConfigError> {
        self.light_cell_for_edits(kind, difficulty, false)
    }

    pub(crate) fn light_cell_for_edits(
        &self,
        kind: &str,
        difficulty: &str,
        edits: bool,
    ) -> Result<Cell, ConfigError> {
        let cell = eligibility::cheapest_cell(self, kind, difficulty, edits)?;
        Ok(crate::priority::raise(self, cell))
    }

    pub(crate) fn provider_cell(
        &self,
        kind: &str,
        difficulty: &str,
        provider: &str,
    ) -> Result<Cell, ConfigError> {
        eligibility::provider_cell(self, kind, difficulty, provider, false)
    }

    /// The user's own list for a kind, and the difficulty it is written under.
    fn custom_cell<'a>(&self, kind: &str, difficulty: &'a str) -> Option<(&'a str, &[Entry])> {
        let map = self.cells.get(kind)?;
        if let Some(entries) = map.get(difficulty) {
            return Some((difficulty, entries));
        }
        map.get(DEFAULT_DIFFICULTY)
            .map(|entries| (DEFAULT_DIFFICULTY, entries.as_slice()))
    }

    /// The models for one kind of step as the settings list them.
    pub(crate) fn listed_cell(&self, kind: &str, difficulty: &str) -> Result<Cell, ConfigError> {
        let mut cell = self.configured_cell(kind, difficulty)?;
        if !self.light_work(kind, difficulty) {
            cell.entries.retain(|e| !self.local_model(&e.model));
        }
        if kind == IMAGE_KIND {
            cell.entries
                .retain(|e| providers::is_main(&self.models[&e.model].provider));
        }
        Ok(cell)
    }

    fn configured_cell(&self, kind: &str, difficulty: &str) -> Result<Cell, ConfigError> {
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
        if let Some((key, entries)) = self.custom_cell(kind, difficulty) {
            return Ok(Cell {
                key: cell_key(kind, key),
                source: CellSource::Pinned,
                stand_in: false,
                entries: self.resolve_cell_entries(kind, entries, difficulty),
            });
        }
        if min_tier.is_none() {
            return Err(ConfigError::Message(format!(
                "kind {kind:?} has no cell for difficulty {difficulty:?} and no default"
            )));
        }
        Ok(Cell {
            key: cell_key(kind, difficulty),
            source: CellSource::Levels,
            stand_in: false,
            entries: self.level_entries(
                kind,
                &TIERS[self.minimum_level(kind, difficulty)..],
                difficulty,
            ),
        })
    }

    /// Effective `(normal, last_resort)` advisor lists, whether automatic or user-chosen.
    pub fn effective_advisors(&self) -> (Vec<ModelEntry>, Vec<ModelEntry>) {
        if !self.advisor.automatic {
            return (
                self.advisor.normal.clone(),
                self.advisor.last_resort.clone(),
            );
        }
        // Only the main providers advise unless the user lists others.
        let mut normal: Vec<ModelEntry> = self
            .levels
            .get(ULTRAHARD_TIER)
            .into_iter()
            .flatten()
            .filter(|e| {
                (self.task_model(&e.model)).is_some_and(|m| providers::is_main(&m.provider))
                    && !self.advisor_legacy_off.contains(&e.model)
            })
            .cloned()
            .collect();
        // Deduplicate by model ID in automatic mode so a model listed twice in Frontier
        // with different efforts advises once with its highest Frontier effort.
        let mut deduped: Vec<ModelEntry> = Vec::with_capacity(normal.len());
        for entry in normal.drain(..) {
            if let Some(existing) = deduped.iter_mut().find(|e| e.model == entry.model) {
                if effort_rank(&entry.effort) > effort_rank(&existing.effort) {
                    existing.effort = entry.effort;
                }
            } else {
                deduped.push(entry);
            }
        }
        let last_resort = if self.advisor_legacy_no_last_resort {
            Vec::new()
        } else {
            self.models
                .iter()
                .filter(|(_, m)| {
                    m.model_use == ModelUse::OnRequest && providers::is_main(&m.provider)
                })
                .map(|(id, m)| ModelEntry {
                    model: id.clone(),
                    effort: if m.efforts.len() == 1 {
                        m.efforts[0].clone()
                    } else {
                        EFFORT_AUTO.to_string()
                    },
                    prioritize: false,
                })
                .collect()
        };
        for entry in &mut deduped {
            entry.prioritize = false; // it is about tasks
        }
        (deduped, last_resort)
    }

    /// Whether an untouched legacy config switched off any automatic advisor.
    pub fn has_advisor_exclusions(&self) -> bool {
        !self.advisor.automatic
            || !self.advisor_legacy_off.is_empty()
            || self.advisor_legacy_no_last_resort
    }

    pub fn advisor_entries(&self, difficulty: &str) -> Vec<Entry> {
        let (normal, last_resort) = self.effective_advisors();
        let mut out = Vec::new();
        for e in normal {
            let Some(m) = self.models.get(&e.model) else {
                continue;
            };
            let effort = m.resolve_effort(&e.effort, difficulty);
            let level = if self.advisor.automatic {
                ULTRAHARD_TIER.to_string()
            } else {
                self.model_level_for_effort(&e.model, &effort)
                    .unwrap_or(ULTRAHARD_TIER)
                    .to_string()
            };
            out.push(Entry {
                model: e.model.clone(),
                weight: TIER_WEIGHTS[0],
                effort,
                prioritize: false,
                level,
            });
        }
        if difficulty == "ultrahard" {
            for e in last_resort {
                let Some(m) = self.models.get(&e.model) else {
                    continue;
                };
                let effort = m.resolve_effort(&e.effort, difficulty);
                out.push(Entry {
                    model: e.model.clone(),
                    weight: LAST_RESORT_WEIGHT,
                    effort: effort.clone(),
                    prioritize: false,
                    level: self
                        .model_level_for_effort(&e.model, &effort)
                        .unwrap_or(ULTRAHARD_TIER)
                        .to_string(),
                });
            }
        }
        out
    }

    pub fn tier_entries(&self, kind: &str, min_tier: &str, difficulty: &str) -> Vec<Entry> {
        let Some(lo) = TIERS.iter().position(|&t| t == min_tier) else {
            return Vec::new();
        };
        self.level_entries(kind, &TIERS[lo..], difficulty)
    }

    pub(crate) fn level_entries(
        &self,
        kind: &str,
        levels: &[&str],
        difficulty: &str,
    ) -> Vec<Entry> {
        let mut out = Vec::new();
        for (offset, &tier) in levels.iter().enumerate() {
            for le in self.levels.get(tier).into_iter().flatten() {
                let Some(m) = self.task_model(&le.model) else {
                    continue;
                };
                // Only in the level that was asked for: a stronger one that steps
                // in does so by pace.
                let prioritize = le.prioritize && offset == 0;
                let weight = match providers::rank(&m.provider) {
                    Rank::Main => TIER_WEIGHTS[offset],
                    Rank::Backup => BACKUP_WEIGHTS[offset],
                    Rank::Local if tier == TIERS[0] => LOCAL_WEIGHT,
                    Rank::Local => continue,
                };
                out.push(Entry {
                    model: le.model.clone(),
                    weight: if prioritize { PRIORITY_WEIGHT } else { weight },
                    prioritize,
                    effort: self.effort_now(m, m.resolve_effort_for(kind, &le.effort, difficulty)),
                    level: tier.to_string(),
                });
            }
        }
        let rank = |e: &Entry| providers::rank(&self.models[&e.model].provider);
        out.sort_by(|a, b| {
            (rank(a).cmp(&rank(b)))
                .then_with(|| a.model.cmp(&b.model))
                .then_with(|| b.weight.cmp(&a.weight))
                .then_with(|| effort_rank(&a.effort).cmp(&effort_rank(&b.effort)))
        });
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

    /// True when `cli_model_id` on `provider` names an `on_request` model and no `tasks` model.
    pub fn is_on_request_cli_model(&self, provider: &str, cli_model_id: &str) -> bool {
        if cli_model_id.is_empty() {
            return false;
        }
        if self.models.values().any(|m| {
            m.model_use == ModelUse::Tasks
                && m.provider == provider
                && m.matches_cli_model_id(cli_model_id)
        }) {
            return false;
        }
        let asked = cli_model_id.to_lowercase();
        let asked_parts: Vec<&str> = asked
            .split(['-', '_', '.'])
            .filter(|s| !s.is_empty())
            .collect();
        self.models.iter().any(|(id, m)| {
            if m.model_use != ModelUse::OnRequest || m.provider != provider {
                return false;
            }
            let cid = m.cli_model_id.to_lowercase();
            let mid = id.to_lowercase();
            m.matches_cli_model_id(cli_model_id)
                || asked == cid
                || asked == mid
                || asked_parts.contains(&cid.as_str())
                || asked_parts.contains(&mid.as_str())
        })
    }

    /// Whether a level, a task, the advisor's own lists or the chooser name it.
    pub fn uses_model(&self, model_id: &str) -> bool {
        let listed = |list: &[ModelEntry]| list.iter().any(|e| e.model == model_id);
        self.levels.values().any(|l| listed(l))
            || (self.cells.values().flat_map(BTreeMap::values).flatten())
                .any(|e| e.model == model_id)
            || !self.advisor.automatic
                && (listed(&self.advisor.normal) || listed(&self.advisor.last_resort))
            || self.chooser_uses_model(model_id)
    }

    /// Whether `chooser` points at `model_id`.
    pub fn chooser_uses_model(&self, model_id: &str) -> bool {
        let Some(m) = self.models.get(model_id) else {
            return false;
        };
        self.chooser.provider == m.provider && m.matches_cli_model_id(&self.chooser.cli_model_id)
    }

    pub fn target(&self, provider: &str) -> f64 {
        if let Some(p) = self.providers.get(provider) {
            return 100.0 - p.reserve.unwrap_or(0.0);
        }
        100.0
    }

    /// Whether a provider gets work: its CLI is installed and the user did not switch it off.
    pub fn enabled(&self, provider: &str) -> bool {
        self.installed(provider)
            && self
                .providers
                .get(provider)
                .is_some_and(|p| p.enabled.unwrap_or(false))
    }

    /// The optional usage switch applies only while Grok is here without work.
    pub fn grok_monitor(&self) -> Option<bool> {
        let name = providers::GROK.name;
        (self.installed(name) && !self.enabled(name)).then_some(self.app.monitor_grok)
    }

    pub fn prioritized(&self) -> Option<&str> {
        self.prioritized.as_deref().filter(|p| self.enabled(p))
    }

    /// Whether the provider's CLI is on this Mac. True for settings nobody looked it up for.
    pub fn installed(&self, provider: &str) -> bool {
        !self.missing.contains(provider)
    }

    /// The providers whose CLI was not found.
    pub fn missing(&self) -> &BTreeSet<String> {
        &self.missing
    }

    /// The same settings with a fresh answer to which CLIs are missing.
    pub fn with_missing(mut self, missing: BTreeSet<String>) -> Self {
        self.missing = missing;
        self
    }

    pub fn allows_paid_usage(&self, provider: &str) -> bool {
        self.providers
            .get(provider)
            .is_some_and(|p| p.allow_paid_usage)
    }

    /// The app that serves the user's local model.
    pub fn local_app(&self) -> Option<LocalApp> {
        let ours = self.providers.get(providers::OPENCODE.name)?;
        LocalApp::from_token(&ours.server)
    }

    pub(crate) fn local_server(&self) -> Option<LocalServer> {
        let app = self.local_app()?;
        #[cfg(test)]
        if let Some(server) = self.test_server.as_ref().filter(|s| s.app() == app) {
            return Some(server.clone());
        }
        Some(LocalServer::usual(app))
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
}

pub(crate) fn local_level_error(kind: &str, difficulty: &str) -> ConfigError {
    ConfigError::Message(format!(
        "no local model can do {kind} at {difficulty} difficulty. OpenCode only takes light, read-only steps"
    ))
}

/// Pinned models with the preferred one first; equal weights keep file order.
pub fn by_preference(entries: &[Entry]) -> Vec<&Entry> {
    let mut out: Vec<&Entry> = entries.iter().collect();
    out.sort_by_key(|e| std::cmp::Reverse(e.weight));
    out
}

/// Display order, with unknown names last.
pub fn provider_rank(name: &str) -> usize {
    PROVIDERS
        .iter()
        .position(|p| p.name == name)
        .unwrap_or(PROVIDERS.len())
}

pub fn is_agy_model_id(id: &str) -> bool {
    id.starts_with(AGY_MODEL_PREFIX) && id.len() > AGY_MODEL_PREFIX.len()
}

pub fn provider_origin(provider: &str) -> Option<&'static str> {
    providers::get(provider).map(|p| p.origin)
}

/// The provider whose models have IDs like this one, for a model no file lists.
pub fn provider_of_model_id(id: &str) -> Option<&'static str> {
    [
        ("claude-", "claude"),
        ("gpt-", "codex"),
        (AGY_MODEL_PREFIX, "antigravity"),
        ("grok-", "grok"),
    ]
    .into_iter()
    .find(|(prefix, _)| id.starts_with(prefix))
    .map(|(_, provider)| provider)
}

/// The other way round, for an origin that was stored.
pub fn origin_provider(origin: &str) -> Option<&'static str> {
    PROVIDERS
        .iter()
        .find(|p| p.origin == origin)
        .map(|p| p.name)
}

/// The routing config shipped with swarmyard (`config/default.yaml`), used when
/// the user has not written their own; `swarmyard config` prints it.
pub const DEFAULT_YAML: &str = include_str!("../config/default.yaml");

/// The models of the providers that a user can add (`config/more-providers.yaml`).
const MORE_PROVIDERS_YAML: &str = include_str!("../config/more-providers.yaml");

/// Read every catalog entry. The provider registry controls which ones can be added.
pub fn more_providers() -> &'static Config {
    static MORE: std::sync::LazyLock<Config> = std::sync::LazyLock::new(|| {
        let facts: Vec<Provider> = (PROVIDERS.iter())
            .map(|p| Provider {
                supported: true,
                ..*p
            })
            .collect();
        // A config needs a kind of task, and the catalog has none.
        let yaml = format!("{MORE_PROVIDERS_YAML}\nkinds: {{docs: standard}}\n");
        Config::from_yaml_with_providers(&yaml, "built-in providers to add", &facts)
            .expect("valid built-in providers to add")
    });
    &MORE
}

/// Whether a missing `path` falls back to `DEFAULT_YAML`: only for the default
/// location, however it was given (workers inherit it through SWARMYARD_CONFIG).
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

/// Resolves the config path strictly from `get_env` (`SWARMYARD_CONFIG` or `$HOME/.config/swarmyard/config.yaml`),
/// returning `None` when neither variable is set so hooks in isolated tests never touch the real home.
pub fn path_from_env<F>(get_env: &F) -> Option<PathBuf>
where
    F: Fn(&str) -> Option<OsString>,
{
    if let Some(p) = get_env(crate::CONFIG_ENV).filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(p));
    }
    get_env("HOME").filter(|v| !v.is_empty()).map(|h| {
        PathBuf::from(h)
            .join(".config")
            .join(crate::APP_NAME)
            .join("config.yaml")
    })
}

pub fn default_path() -> PathBuf {
    path_from_env(&|k| std::env::var_os(k)).unwrap_or_else(home_default_path)
}

/// Reloads the config file whenever its mtime, size or identity changes.
/// Identity (inode and change time) matters because an atomic save replaces the
/// file: a same-length edit that lands in the same timestamp tick is still seen.
pub struct ConfigReloader {
    path: PathBuf,
    load: Box<dyn Fn() -> Result<Config, ConfigError> + Send + Sync>,
    state: Mutex<Option<CachedConfig>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    modified: SystemTime,
    len: u64,
    /// (device, inode, ctime seconds, ctime nanoseconds); zeros off Unix.
    ident: (u64, u64, i64, i64),
}

impl FileStamp {
    fn of(meta: &std::fs::Metadata) -> std::io::Result<Self> {
        #[cfg(unix)]
        let ident = {
            use std::os::unix::fs::MetadataExt;
            (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec())
        };
        #[cfg(not(unix))]
        let ident = (0, 0, 0, 0);
        Ok(Self {
            modified: meta.modified()?,
            len: meta.len(),
            ident,
        })
    }
}

struct CachedConfig {
    cfg: Arc<Config>,
    stamp: FileStamp,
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
        let stamp = match std::fs::metadata(&self.path) {
            Ok(meta) => FileStamp::of(&meta)?,
            // No file at the default location: the built-in config, which never changes.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && builtin_applies(&self.path) => {
                FileStamp {
                    modified: SystemTime::UNIX_EPOCH,
                    len: u64::MAX,
                    ident: (0, 0, 0, 0),
                }
            }
            Err(e) => {
                return Err(ConfigError::Invalid {
                    path: self.path.display().to_string(),
                    msg: e.to_string(),
                });
            }
        };
        if let Some(cached) = guard.as_ref()
            && cached.stamp == stamp
        {
            return Ok(Arc::clone(&cached.cfg));
        }
        let cfg = Arc::new((self.load)()?);
        *guard = Some(CachedConfig {
            cfg: Arc::clone(&cfg),
            stamp,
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
pub(crate) mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    /// Verbatim pre-Part-I `config/default.yaml`, kept here permanently so Step 1's
    /// parity proof still tests the exact old default file after `config/default.yaml`
    /// moves to neutral Part I defaults.
    pub(crate) const PREVIOUS_DEFAULT_YAML: &str = r#"# Swarmyard routing table.
providers:
  claude:
    reserve: 10
    accounts: []
  codex: {}
  antigravity: {}

models:
  haiku:  {provider: claude, cli_model_id: haiku,  wrapper: claude-agent, tier: light}
  sonnet: {provider: claude, cli_model_id: sonnet, wrapper: claude-agent, tier: standard}
  opus:   {provider: claude, cli_model_id: opus,   wrapper: claude-agent, tier: frontier}
  luna:   {provider: codex, cli_model_id: gpt-6-luna,    wrapper: codex-wrapper, tier: light}
  sol:    {provider: codex, cli_model_id: gpt-6.2-sol,   wrapper: codex-wrapper, tier: standard}
  astra:  {provider: codex, cli_model_id: gpt-6.3-astra, wrapper: codex-wrapper, tier: frontier}
  neon-medium:    {provider: antigravity, quotas: [gemini], cli_model_id: gemini-4-neon-medium,    wrapper: agy-wrapper, tier: light,    effort: medium}
  neon-high:      {provider: antigravity, quotas: [gemini], cli_model_id: gemini-4-neon-high,      wrapper: agy-wrapper, tier: standard, effort: high}
  hydrogen-high:  {provider: antigravity, quotas: [gemini], cli_model_id: gemini-4-hydrogen-high,  wrapper: agy-wrapper, tier: standard, effort: high}
  hydrogen-xhigh: {provider: antigravity, quotas: [gemini], cli_model_id: gemini-4-hydrogen-xhigh, wrapper: agy-wrapper, tier: frontier, effort: xhigh}
  carbon-high:    {provider: antigravity, quotas: [gemini], cli_model_id: gemini-4-carbon-high,    wrapper: agy-wrapper, tier: frontier, effort: high}

advisors:
  fable:  {provider: claude, cli_model_id: fable,  wrapper: claude-agent, tier: frontier, quotas: [weekly, fable]}

kinds:
  mechanical: light
  triage: light
  exploration: light
  research: standard
  browser: standard
  implementation: standard
  docs: standard
  ui: standard
  review: frontier
  architecture: frontier
  scientific: frontier
  verification: frontier

cells:
  ui:
    medium:
      - {model: astra, weight: 50, effort: high}
      - {model: opus,  weight: 20, effort: high}
    ultrahard:
      - {model: astra, weight: 50, effort: xhigh}
      - {model: opus,  weight: 20, effort: xhigh}
  animation:
    default:
      - {model: astra, weight: 50, effort: high}
      - {model: opus,  weight: 20, effort: high}
  critique:
    default:
      - {model: astra, weight: 50, effort: high}
      - {model: opus,  weight: 20, effort: high}

descriptions:
  mechanical: edits, renames, formatting, file moves, boilerplate
  triage: summarizing, classifying, extracting, log/diff triage, lookups
  exploration: code search, test runs, collecting data from tools and APIs
  research: web/market research that judges and ranks what it finds
  browser: browser / computer-use steps
  implementation: features, fixes, tests
  docs: docs, specs, reports from established decisions
  ui: UI/UX design, layouts, visual polish (small tweaks at low, pinned at medium+)
  review: code review for bugs, regressions, and standards
  architecture: system design, complex refactors, hard debugging
  scientific: numerical computing, data analysis pipelines
  verification: high-consequence factual checks
  animation: animation, motion, and transitions
  critique: screenshot or visual design critique

chooser:
  enabled: true
  provider: antigravity
  cli_model_id: gemini-4-neon-low
  timeout_seconds: 45

pace_slack: 2

pending_estimates:
  low: 0.2
  medium: 0.5
  ultrahard: 1.5

reset_advice:
  usage_threshold: 95
  min_hours_to_reset: 12
  expiry_warning_hours: 48
"#;

    #[test]
    fn missing_default_config_falls_back_to_the_built_in_one() {
        let mut guard = crate::runner::test_support::ProcessGuard::acquire();
        let home = tempfile::tempdir().unwrap();
        guard.set_env("HOME", home.path());
        guard.remove_env(crate::CONFIG_ENV);

        let default = default_path();
        assert_eq!(default, home.path().join(".config/swarmyard/config.yaml"));
        let cfg = Config::load_or_builtin(&default).unwrap();
        assert!(!cfg.kind_names().is_empty());
        let reloader = ConfigReloader::new(default.clone(), {
            let p = default.clone();
            move || Config::load_or_builtin(&p)
        });
        assert!(reloader.get().is_ok());

        let other = home.path().join("typo.yaml");
        assert!(Config::load_or_builtin(&other).is_err());
        guard.set_env(crate::CONFIG_ENV, &default);
        assert!(Config::load_or_builtin(&default).is_ok());
        guard.set_env(crate::CONFIG_ENV, &other);
        assert!(
            Config::load_or_builtin(&default_path()).is_err(),
            "a path set through SWARMYARD_CONFIG must exist"
        );
    }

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

    /// The default config of every release; those that changed nothing are left out.
    fn released_configs() -> Vec<(String, String)> {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/configs");
        let mut all: Vec<(String, String)> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .map(|p| {
                let name = p.file_stem().unwrap().to_string_lossy().into_owned();
                (name, std::fs::read_to_string(&p).unwrap())
            })
            .collect();
        all.sort();
        assert!(all.len() >= 4, "fixtures are missing");
        all
    }

    #[test]
    fn the_config_of_every_release_still_loads() {
        for (name, yaml) in released_configs() {
            let cfg = Config::from_yaml(&yaml, &name).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(cfg.unknown_settings(), &[] as &[String], "{name}");
            for kind in cfg.kind_names() {
                for diff in DIFFICULTIES {
                    let cell = cfg.cell(&kind, diff).unwrap();
                    assert!(!cell.entries.is_empty(), "{name}: {kind}/{diff}");
                }
            }
        }
    }

    /// Fails when the default changed: add it to the fixtures under the version that
    /// will have it, and keep the others.
    #[test]
    fn the_current_default_is_among_the_fixtures() {
        assert!(
            released_configs()
                .iter()
                .any(|(_, yaml)| yaml == DEFAULT_YAML),
            "copy config/default.yaml to tests/fixtures/configs/v<next version>.yaml"
        );
    }

    #[test]
    fn live_names_use_the_matching_catalog_entry_without_overwriting_custom_names() {
        let cfg = Config::from_yaml(DEFAULT_YAML, "default").unwrap();
        for id in ["astra", "opus"] {
            let model = &cfg.models[id];
            let display = |name| live_model_name(id, &model.provider, &model.cli_model_id, name);
            let fallback = default_model_name(id);
            assert_eq!(display(&fallback), model.name);
            assert_eq!(display("My model"), "My model");
        }
        assert_eq!(live_model_name("test", "codex", "other", "Test"), "Test");
    }

    #[test]
    fn a_file_from_a_newer_version_loads_without_its_new_settings() {
        let mut v: serde_yaml_ng::Value = serde_yaml_ng::from_str(DEFAULT_YAML).unwrap();
        let new = || serde_yaml_ng::Value::from("new");
        v["shiny"] = new();
        v["models"]["opus"]["shiny"] = new();
        v["levels"]["frontier"][0]["shiny"] = new();
        v["providers"]["claude"]["shiny"] = new();
        v["swarm"]["shiny"] = new();
        v["cells"]["image"]["default"][0]["shiny"] = new();
        let cfg = Config::from_yaml(&serde_yaml_ng::to_string(&v).unwrap(), "new").unwrap();
        let mut got = cfg.unknown_settings().to_vec();
        got.sort();
        assert_eq!(
            got,
            [
                "cells.image.default.0.shiny",
                "levels.frontier.0.shiny",
                "models.opus.shiny",
                "providers.claude.shiny",
                "shiny",
                "swarm.shiny"
            ]
        );
        let note = cfg.unknown_note().unwrap();
        assert!(note.contains("models.opus.shiny") && note.contains("swarmyard update"));
        let plain = Config::from_yaml(DEFAULT_YAML, "default").unwrap();
        assert_eq!((&cfg.models, &cfg.cells), (&plain.models, &plain.cells));
        assert!(plain.unknown_note().is_none());
    }

    #[test]
    fn a_saved_name_follows_the_model_its_id_moved_to() {
        let named = |name: &str, id: &str| {
            let yaml = DEFAULT_YAML
                .replace("name: Opus 5.6,", &format!("name: {name},"))
                .replace("cli_model_id: opus,", &format!("cli_model_id: {id},"));
            assert!(yaml.contains(&format!("name: {name},")));
            let cfg = Config::from_yaml(&yaml, "saved").unwrap();
            cfg.models["opus"].name.clone()
        };
        assert_eq!(named("Opus 5.5", "opus"), "Opus 5.6");
        // Newer than this version knows, a name of their own, or a fixed model.
        for own in ["Opus 5.10", "Opus", "My Opus 5.5", "Opus 5.5 fast"] {
            assert_eq!(named(own, "opus"), own);
        }
        assert_eq!(named("Opus 5.5", "claude-opus-5-5"), "Opus 5.5");
    }

    #[test]
    fn a_claude_model_is_found_by_its_full_id() {
        let cfg = Config::from_yaml(DEFAULT_YAML, "default").unwrap();
        let found = |asked: &str| cfg.model_called(asked).map(|(id, _)| id.as_str());
        assert_eq!(found("claude-opus-5-5"), Some("opus"));
        assert_eq!(found("claude-sonnet-5-5[1m]"), Some("sonnet"));
        assert_eq!(found("claude-fable-5-2"), Some("fable"));
        assert_eq!(found("claude-opusculum-1"), None);
        assert_eq!(found("gpt-opus-5"), None);
        // As the tables in the instructions and the user write them.
        assert_eq!(found("Sonnet 5.6"), Some("sonnet"));
        assert_eq!(found("opus 5.5"), Some("opus"));
        assert_eq!(found("GPT-6.3 Astra"), Some("astra"));
        assert_eq!(found("Gemini 4 Neon"), Some("neon"));
        assert_eq!(found("Gemini"), None);
        assert_eq!(found("5.6"), None);
        assert_eq!(found(""), None);
    }

    #[test]
    fn a_session_on_an_older_claude_is_noticed() {
        let cfg = Config::from_yaml(DEFAULT_YAML, "default").unwrap();
        for old in [
            "claude-opus-5-5",
            "claude-opus-5-5[1m]",
            "claude-opus-5-20260101",
        ] {
            let found = cfg.older_claude(old, "opus").unwrap();
            assert_eq!(
                (&*found.alias, &*found.newest_id),
                ("opus", "claude-opus-5-6")
            );
            assert_eq!(found.newest, "Opus 5.6");
        }
        assert_eq!(
            cfg.older_claude("claude-opus-5-5", "opus").unwrap().runs,
            "Opus 5.5"
        );
        for (runs, alias) in [
            ("claude-opus-5-6", "opus"),
            ("claude-opus-5-6-20261201", "opus"),
            ("claude-opus-6", "opus"),
            ("claude-sonnet-5-5", "opus"),
            ("claude-opus", "opus"),
            ("claude-opus-5-5", "claude-opus-5-5"),
        ] {
            assert_eq!(cfg.older_claude(runs, alias), None, "{runs} {alias}");
        }
    }

    #[test]
    fn a_message_names_a_model_by_any_of_its_names() {
        let cfg = Config::from_yaml(DEFAULT_YAML, "default").unwrap();
        for (message, want) in [
            ("Use Opus for this", vec!["opus"]),
            (
                "please take GPT-6.3 Astra, not sonnet",
                vec!["astra", "sonnet"],
            ),
            ("urob to opusom", vec!["opus"]),
            ("run it on claude-fable-5-2", vec!["fable"]),
            ("use claude, or gpt, or gemini", vec![]),
            ("solve the opposite problem", vec![]),
            ("", vec![]),
        ] {
            assert_eq!(cfg.models_named_in(message), want, "{message}");
        }
    }

    #[test]
    fn a_model_the_user_named_is_the_only_one_for_the_step() {
        let cfg = Config::from_yaml(DEFAULT_YAML, "default").unwrap();
        let asked = |model: &str, effort: &str| cfg.cell_for("docs", "low", model, effort);
        let cell = asked("claude-opus-5-5", "high").unwrap();
        assert_eq!(cell.entries.len(), 1);
        assert_eq!(
            (&*cell.entries[0].model, &*cell.entries[0].effort),
            ("opus", "high")
        );
        assert!(cell.entries[0].prioritize);
        // Kept for such requests.
        assert_eq!(asked("fable", "").unwrap().entries[0].model, "fable");
        assert_eq!(asked("", "").unwrap(), cfg.cell("docs", "low").unwrap());
        for (model, effort, why) in [
            ("grok", "", "must add"),
            ("gork", "", "unknown model"),
            ("opus", "huge", "no effort"),
            ("", "high", "effort needs the model"),
        ] {
            let err = asked(model, effort).unwrap_err().to_string();
            assert!(err.contains(why), "{err}");
        }
        assert!(cfg.cell_for("nonsense", "low", "opus", "").is_err());
        let gone = cfg.clone().with_missing(BTreeSet::from(["claude".into()]));
        let err = gone.cell_for("docs", "low", "opus", "").unwrap_err();
        assert!(err.to_string().contains("not installed"), "{err}");
        let mut off = cfg;
        off.providers.get_mut("claude").unwrap().enabled = Some(false);
        let err = off.cell_for("docs", "low", "opus", "").unwrap_err();
        assert!(err.to_string().contains("switched off"), "{err}");
    }

    #[test]
    fn agent_choice_recognizes_provider_words_but_a_model_name_wins() {
        let mut cfg = Config::from_yaml(DEFAULT_YAML, "default").unwrap();
        for word in ["", "auto", "Auto ", "best", "  BEST "] {
            assert_eq!(cfg.model_choice(word), ModelChoice::Best);
        }
        assert_eq!(cfg.model_choice("cheapest"), ModelChoice::Cheapest);
        for (provider, words) in [
            ("claude", &["Claude", "ANTHROPIC"][..]),
            ("codex", &["CODEX", "OpenAI"]),
            ("antigravity", &["Antigravity", "gEmInI", "google"]),
        ] {
            for word in words {
                let choice = cfg.model_choice(word);
                assert_eq!(choice, ModelChoice::Provider(provider.into()));
                assert_eq!(choice.named(), None);
            }
        }
        cfg.providers
            .insert("Local".into(), ProviderConfig::default());
        assert_eq!(
            cfg.model_choice("LOCAL"),
            ModelChoice::Provider("Local".into())
        );
        assert_eq!(cfg.model_choice("GPT-6.3 Astra").named(), Some("astra"));
        cfg.models.get_mut("opus").unwrap().name = "Google".into();
        assert_eq!(cfg.model_choice("Google").named(), Some("opus"));
    }

    #[test]
    fn agent_choices_obey_pins_and_only_fall_back_to_the_first_matching_level() {
        let mut cfg = Config::from_yaml(DEFAULT_YAML, "default").unwrap();
        let light = cfg.light_cell("review", "ultrahard").unwrap();
        assert_eq!(light.entries.len(), cfg.levels["light"].len());
        assert!(light.entries.iter().all(|e| e.level == "light"));
        let shared = light.entries.iter().find(|e| e.model == "helium").unwrap();
        assert_eq!(shared.effort, "medium");
        let ui = |cfg: &Config, difficulty, provider| {
            cfg.provider_cell("ui", difficulty, provider).unwrap()
        };
        // As in a list that leaves Antigravity out.
        let list = cfg.cells.get_mut("ui").unwrap().get_mut("default").unwrap();
        list.retain(|e| ["astra", "opus"].contains(&&*e.model));
        let pinned = ui(&cfg, "low", "codex");
        assert_eq!(pinned.entries.len(), 1);
        assert_eq!(pinned.entries[0].model, "astra");
        let unpinned = cfg.provider_cell("docs", "medium", "codex").unwrap();
        assert_eq!(
            unpinned
                .entries
                .iter()
                .map(|e| e.model.as_str())
                .collect::<Vec<_>>(),
            ["astra", "sol"]
        );
        for (difficulty, level, models) in [("low", "standard", 2), ("ultrahard", "frontier", 1)] {
            let fallback = ui(&cfg, difficulty, "antigravity");
            assert_eq!(fallback.entries.len(), models);
            assert!(
                fallback
                    .entries
                    .iter()
                    .all(|e| e.level == level && cfg.models[&e.model].provider == "antigravity")
            );
        }
        cfg.levels.get_mut("standard").unwrap().clear();
        assert!(
            ui(&cfg, "low", "antigravity")
                .entries
                .iter()
                .all(|e| e.level == "frontier")
        );
        cfg.levels.get_mut("frontier").unwrap().clear();
        assert!(cfg.provider_cell("ui", "low", "antigravity").is_err());
        cfg.levels.get_mut("light").unwrap().clear();
        assert!(cfg.light_cell("docs", "medium").is_err());
    }

    #[test]
    fn image_agents_only_use_models_listed_for_images() {
        let cfg = Config::from_yaml(DEFAULT_YAML, "default").unwrap();
        assert!(cfg.provider_cell(IMAGE_KIND, "medium", "claude").is_err());
        let pinned = cfg.provider_cell(IMAGE_KIND, "medium", "codex").unwrap();
        assert_eq!(pinned.entries.len(), 1);
        assert_eq!(pinned.entries[0].model, "sol");
        let cheap = cfg.light_cell(IMAGE_KIND, "low").unwrap();
        assert_eq!(cheap.entries.len(), 1);
        let entry = &cheap.entries[0];
        assert_eq!((&*entry.model, &*entry.effort), ("helium", "medium"));
        let cfg = cfg.with_missing(BTreeSet::from(["antigravity".into()]));
        let cheap = cfg.light_cell(IMAGE_KIND, "low").unwrap();
        assert_eq!(cheap.entries.len(), 1);
        assert_eq!(cheap.entries[0].model, "sol");
        assert!(cheap.stand_in);
        let cfg = cfg.with_missing(["antigravity", "codex"].map(String::from).into());
        let err = cfg.light_cell(IMAGE_KIND, "low").unwrap_err().to_string();
        assert!(err.contains("enable Codex or Antigravity"), "{err}");
    }

    #[test]
    fn agent_choices_never_find_an_on_request_model_by_accident() {
        let mut cfg = Config::from_yaml(DEFAULT_YAML, "default").unwrap();
        // Even a level left over from before the change must not pick it.
        for id in ["astra", "haiku"] {
            cfg.models.get_mut(id).unwrap().model_use = ModelUse::OnRequest;
        }
        let cell = |asked, effort| {
            crate::swarm::PlanStepSpec::agent(
                "docs".into(),
                "low".into(),
                cfg.model_choice(asked),
                String::from(effort),
            )
            .cell(&cfg)
        };
        let mut keys = BTreeSet::new();
        for asked in ["best", "cheapest", "codex", "claude", "gemini"] {
            let found = cell(asked, "").unwrap();
            assert!(keys.insert(found.key));
            assert!(!found.entries.is_empty());
            assert!(
                found
                    .entries
                    .iter()
                    .all(|e| cfg.models[&e.model].model_use == ModelUse::Tasks)
            );
            let err = cell(asked, "medium").unwrap_err();
            assert!(err.to_string().contains("effort needs the model"), "{err}");
        }
        assert_eq!(cell("", "").unwrap(), cfg.cell("docs", "low").unwrap());
        let named = cell("astra", "medium").unwrap();
        assert!(keys.insert(named.key));
        assert_eq!(named.entries[0].model, "astra");
        assert_eq!(named.entries[0].effort, "medium");
        assert!(
            cell("unknown", "")
                .unwrap_err()
                .to_string()
                .contains("unknown model")
        );
        assert!(
            cell("astra", "max")
                .unwrap_err()
                .to_string()
                .contains("no effort")
        );
        for invalid in [("unknown", "low"), ("ui", "high")] {
            assert!(cfg.light_cell(invalid.0, invalid.1).is_err());
            assert!(cfg.provider_cell(invalid.0, invalid.1, "codex").is_err());
        }
    }

    #[test]
    fn agent_provider_must_be_installed_and_enabled() {
        let mut cfg = Config::from_yaml(DEFAULT_YAML, "default").unwrap();
        cfg.providers.get_mut("claude").unwrap().enabled = Some(false);
        let cfg = cfg.with_missing(BTreeSet::from(["codex".into()]));
        for (name, reason) in [("codex", "not installed"), ("claude", "switched off")] {
            let err = cfg.provider_cell("docs", "medium", name).unwrap_err();
            assert!(err.to_string().contains(reason), "{err}");
        }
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
                VALID_YAML.replacen("wrapper: codex-wrapper, tier: standard", "wrapper: shell, tier: standard", 1),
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
            "data",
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
        assert!(reloader.get().is_err());
    }

    #[test]
    fn listed_provider_without_a_runner_does_not_stop_loading() {
        let dir = TempDir::new().unwrap();
        let yaml = VALID_YAML.replace("providers:", "providers:\n  copilot: {}");
        let cfg = Config::load(&write_cfg(&dir, &yaml)).unwrap();
        assert!(!cfg.enabled("copilot"));
        assert!(cfg.unknown_note().unwrap().contains("copilot"));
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

    /// What a usual effort of `medium` gives, as Opus and Astra have it.
    fn usual_medium(difficulty: &str) -> String {
        let high = difficulty == "ultrahard";
        if high { "high" } else { "medium" }.to_string()
    }

    #[test]
    fn a_usual_effort_rises_only_for_the_hardest_steps() {
        let cfg = Config::from_yaml(DEFAULT_YAML, "default").unwrap();
        for diff in DIFFICULTIES {
            let opus = &cfg.models["opus"];
            assert_eq!(opus.resolve_effort("auto", diff), usual_medium(diff));
            // What the user fixed stays.
            assert_eq!(opus.resolve_effort("xhigh", diff), "xhigh");
            let sonnet = &cfg.models["sonnet"];
            assert_eq!(sonnet.resolve_effort("auto", diff), difficulty_effort(diff));
        }
        let with = |usual: &str| {
            let yaml = DEFAULT_YAML.replacen("usual_effort: medium", usual, 1);
            Config::from_yaml(&yaml, "test")
        };
        let high = with("usual_effort: high").unwrap();
        assert_eq!(high.models["opus"].resolve_effort("auto", "medium"), "high");
        assert_eq!(
            high.models["opus"].resolve_effort("auto", "ultrahard"),
            "xhigh"
        );
        let off = with("usual_effort: ''").unwrap();
        assert_eq!(off.models["opus"].resolve_effort("auto", "medium"), "high");
        assert!(with("usual_effort: huge").is_err());
    }

    #[test]
    fn astra_thinks_longer_only_for_hard_steps_and_design() {
        let efforts = |yaml: &str, kind: &str| {
            let cfg = Config::from_yaml(yaml, "test").unwrap();
            ["low", "medium", "ultrahard"].map(|diff| {
                let cell = cfg.cell_for(kind, diff, "astra", "").unwrap();
                let listed = cfg.cell(kind, diff).unwrap();
                for e in listed.entries.iter().filter(|e| e.model == "astra") {
                    assert_eq!(e.effort, cell.entries[0].effort, "{kind}/{diff}");
                }
                cell.entries[0].effort.clone()
            })
        };
        let setting = "usual_effort: medium, raise_for: [ui, animation, critique], ";
        let saved = DEFAULT_YAML.replace(setting, "");
        assert_ne!(saved, DEFAULT_YAML);
        // A file saved before the setting follows the shipped one.
        for yaml in [DEFAULT_YAML, &saved] {
            for kind in ["review", "architecture", "implementation"] {
                assert_eq!(efforts(yaml, kind), ["medium", "medium", "high"], "{kind}");
            }
            for kind in ["ui", "animation", "critique"] {
                assert_eq!(efforts(yaml, kind), ["medium", "high", "high"], "{kind}");
            }
        }
        // The user's own usual effort counts for every kind.
        let own = DEFAULT_YAML.replace(setting, "usual_effort: high, ");
        assert_eq!(efforts(&own, "ui"), ["high", "high", "xhigh"]);
        let off = DEFAULT_YAML.replace(setting, "usual_effort: '', ");
        assert_eq!(efforts(&off, "review"), ["medium", "high", "xhigh"]);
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
                "exploration/ultrahard astra:50:high carbon:50:high opus:50:high",
            ),
            (
                ("review", "medium"),
                "review/medium astra:50:medium carbon:50:high opus:50:medium",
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
        assert!(err.to_string().contains("on-request"), "got {err}");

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

    #[test]
    fn old_config_without_descriptions_or_chooser_provider_loads() {
        let legacy = r#"
providers: {claude: {}, codex: {}, antigravity: {}}
models:
  opus: {provider: claude, cli_model_id: opus, wrapper: claude-agent, tier: frontier}
kinds: {review: frontier}
chooser:
  enabled: true
  cli_model_id: gemini-4-neon-low
  timeout_seconds: 45
"#;
        let cfg = Config::from_yaml(legacy, "legacy").unwrap();
        assert!(cfg.descriptions.is_empty());
        assert_eq!(cfg.chooser.provider, "antigravity");
        assert_eq!(cfg.chooser.cli_model_id, "gemini-4-neon-low");
    }

    #[test]
    fn descriptions_and_chooser_providers_are_validated() {
        let shipped = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("config")
            .join("default.yaml");
        let cfg = Config::load(&shipped).unwrap();
        for kind in cfg.kind_names() {
            assert!(
                cfg.descriptions
                    .get(&kind)
                    .is_some_and(|d| !d.trim().is_empty()),
                "default config missing description for {kind}"
            );
        }

        let five_hundred = "🚀".repeat(500);
        let ok_500 = format!("{TIERED_YAML}descriptions:\n  review: \"{five_hundred}\"\n");
        let parsed = Config::from_yaml(&ok_500, "ok500").unwrap();
        assert_eq!(parsed.descriptions["review"].chars().count(), 500);

        let five_zero_one = "🚀".repeat(501);
        let bad_501 = format!("{TIERED_YAML}descriptions:\n  review: \"{five_zero_one}\"\n");
        assert!(
            Config::from_yaml(&bad_501, "bad501")
                .unwrap_err()
                .to_string()
                .contains("500")
        );

        let unknown_desc = format!("{TIERED_YAML}descriptions:\n  ghost: nope\n");
        assert!(
            Config::from_yaml(&unknown_desc, "unknown_desc")
                .unwrap_err()
                .to_string()
                .contains("ghost")
        );

        for (provider, model_id) in [("claude", "haiku"), ("codex", "gpt-6-luna")] {
            let y = format!(
                "{TIERED_YAML}chooser: {{enabled: true, provider: {provider}, cli_model_id: {model_id}}}\n"
            );
            let c = Config::from_yaml(&y, provider).unwrap();
            assert_eq!(c.chooser.provider, provider);
            assert_eq!(c.chooser.cli_model_id, model_id);
        }

        let adv = format!(
            "{TIERED_YAML}advisors:\n  fable: {{provider: claude, cli_model_id: fable, wrapper: claude-agent, tier: frontier}}\nchooser: {{enabled: true, provider: claude, cli_model_id: fable}}\n"
        );
        assert!(
            Config::from_yaml(&adv, "on_request_chooser")
                .unwrap_err()
                .to_string()
                .contains("on-request")
        );

        let bad_prov =
            format!("{TIERED_YAML}chooser: {{enabled: true, provider: grok, cli_model_id: x}}\n");
        assert!(
            Config::from_yaml(&bad_prov, "bad_prov")
                .unwrap_err()
                .to_string()
                .contains("provider")
        );

        let agy_gpt = format!(
            "{TIERED_YAML}chooser: {{enabled: true, provider: antigravity, cli_model_id: gpt-6-luna}}\n"
        );
        assert!(
            Config::from_yaml(&agy_gpt, "agy_gpt")
                .unwrap_err()
                .to_string()
                .contains("Gemini")
        );
    }

    #[test]
    fn a_config_without_the_new_blocks_behaves_as_before() {
        let cfg = Config::from_yaml(TIERED_YAML, "old").unwrap();
        assert_eq!(cfg.advisor, AdvisorConfig::default());
        assert!(cfg.advisor.enabled && cfg.advisor.automatic);
        assert!(cfg.usage.enabled);
        let (normal, last_resort) = cfg.effective_advisors();
        let normal_ids: Vec<&str> = normal.iter().map(|e| e.model.as_str()).collect();
        assert_eq!(normal_ids, ["astra", "carbon", "opus"]);
        assert!(last_resort.is_empty());
    }

    #[test]
    fn legacy_advisor_block_switches_models_and_the_last_resort() {
        let yaml = format!(
            "{TIERED_YAML}advisors:\n  fable: {{provider: claude, cli_model_id: fable, wrapper: claude-agent, tier: frontier}}\nadvisor:\n  premium: false\n  models:\n    astra: false\n    opus: true\n    gone-model: false\nusage:\n  enabled: false\n"
        );
        let cfg = Config::from_yaml(&yaml, "block").unwrap();
        assert!(cfg.advisor.enabled && cfg.advisor.automatic && !cfg.usage.enabled);
        let (normal, last_resort) = cfg.effective_advisors();
        let normal_ids: Vec<&str> = normal.iter().map(|e| e.model.as_str()).collect();
        assert_eq!(normal_ids, ["carbon", "opus"]);
        assert!(last_resort.is_empty(), "the last-resort switch is off");
    }

    #[test]
    fn a_written_advisor_rule_is_told_from_the_default() {
        for (block, who, explicit) in [
            ("", AdvisorWho::OtherCompany, false),
            ("{enabled: true}", AdvisorWho::OtherCompany, false),
            ("{who: other_company}", AdvisorWho::OtherCompany, true),
            ("{who: any_other_model}", AdvisorWho::AnyOtherModel, true),
        ] {
            let yaml = format!("{DEFAULT_YAML}\nadvisor: {block}\n");
            let cfg = Config::from_yaml(&yaml, "t").unwrap();
            assert_eq!(cfg.advisor.who, who, "{block}");
            assert_eq!(cfg.advisor_who_explicit, explicit, "{block}");
        }
    }

    #[test]
    fn a_misspelled_advisor_or_usage_key_is_an_error_not_silence() {
        for bad in [
            "advisor:\n  enable: false\n",
            "usage:\n  enabeld: false\n",
            "app:\n  autoupdate: false\n",
            "app:\n  livecard: false\n",
            "app:\n  dockhover: true\n",
            "usage:\n  enabled: maybe\n",
            "advisor:\n  models:\n    astra: perhaps\n",
        ] {
            let yaml = format!("{TIERED_YAML}{bad}");
            assert!(Config::from_yaml(&yaml, "bad").is_err(), "{bad}");
        }
    }

    #[test]
    fn swarm_weekly_share_defaults_and_validates() {
        let cfg = Config::from_yaml(TIERED_YAML, "default_share").unwrap();
        assert_eq!(cfg.swarm.weekly_share, DEFAULT_SWARM_WEEKLY_SHARE);

        let custom = format!("{TIERED_YAML}swarm:\n  weekly_share: 25\n");
        let parsed = Config::from_yaml(&custom, "custom_share").unwrap();
        assert_eq!(parsed.swarm.weekly_share, 25.0);

        for bad in ["0", "-5", "100.1"] {
            let y = format!("{TIERED_YAML}swarm:\n  weekly_share: {bad}\n");
            assert!(Config::from_yaml(&y, "bad_share").is_err(), "{bad}");
        }
    }

    #[test]
    fn swarm_limits_default_partial_and_validate() {
        let parse = |limits: &str| {
            Config::from_yaml(
                &format!("{TIERED_YAML}swarm:\n  limits: {limits}\n"),
                "limits",
            )
        };
        assert_eq!(
            parse("{}").unwrap().swarm.limits,
            SwarmLimitConfig::default()
        );
        let custom = parse("{at_once: 16, hours: 0.5}").unwrap().swarm.limits;
        assert_eq!(
            custom,
            SwarmLimitConfig {
                at_once: 16,
                agents: 20,
                hours: 0.5
            }
        );
        for invalid in [
            "{at_once: 0}",
            "{at_once: 1.5}",
            "{at_once: -1}",
            "{agents: 0}",
            "{agents: 41}",
            "{hours: 0.49}",
            "{hours: 6.1}",
            "{hours: .nan}",
            "{hours: .inf}",
        ] {
            assert!(parse(invalid).is_err(), "{invalid}");
        }
        assert!(parse("{at_once: 1, agents: 40, hours: 6}").is_ok());
    }

    #[test]
    fn zero_models_and_empty_levels_load_cleanly() {
        let empty = r#"
providers:
  claude: {}
models: {}
levels:
  light: []
  standard: []
  frontier: []
kinds:
  docs: standard
"#;
        let cfg = Config::from_yaml(empty, "empty").unwrap();
        assert!(cfg.models.is_empty());
        assert_eq!(cfg.levels.len(), 3);
        assert!(cfg.cell("docs", "medium").unwrap().entries.is_empty());
    }

    /// Step 1 proof: loads both the previous `default.yaml` and a rich legacy file
    /// with tiers, fixed efforts, suffix IDs, pins and `advisors:`, and verifies
    /// identical `plan` and `advise` candidates as before for every kind and difficulty.
    #[test]
    fn legacy_default_and_custom_files_preserve_plan_and_advise_candidates() {
        use crate::advisor::request::{RealConfigOps, candidate_cell_with};

        // 1. Previous default.yaml: check every (kind, difficulty) plan cell and every
        //    (caller, difficulty) advise cell against exact pre-Part-I expectations.
        let prev = Config::from_yaml(PREVIOUS_DEFAULT_YAML, "previous_default").unwrap();
        assert_eq!(prev.models["fable"].model_use, ModelUse::OnRequest);
        // One model per effort became one model, and the full IDs come out identical.
        assert_eq!(prev.models["neon"].cli_model_id, "gemini-4-neon");
        assert_eq!(
            prev.models["neon"].resolved_cli_model_id("medium"),
            "gemini-4-neon-medium"
        );
        assert_eq!(
            prev.models["hydrogen"].resolved_cli_model_id("xhigh"),
            "gemini-4-hydrogen-xhigh"
        );

        let resolve_tuple = |cfg: &Config, e: &Entry| {
            let m = &cfg.models[&e.model];
            (
                e.model.clone(),
                m.resolved_cli_model_id(&e.effort),
                m.wrapper.clone(),
                m.provider.clone(),
                e.weight,
                e.effort.clone(),
            )
        };

        let expected_tier_cell = |min_tier: &str, diff: &str| {
            let auto_eff = difficulty_effort(diff).to_string();
            let lo = TIERS.iter().position(|&t| t == min_tier).unwrap();
            let legacy_models: &[(&str, &str, &str, &str, &str, &str)] = &[
                (
                    "astra",
                    "gpt-6.3-astra",
                    "codex-wrapper",
                    "codex",
                    "frontier",
                    "",
                ),
                (
                    "carbon",
                    "gemini-4-carbon-high",
                    "agy-wrapper",
                    "antigravity",
                    "frontier",
                    "high",
                ),
                ("haiku", "haiku", "claude-agent", "claude", "light", ""),
                (
                    "hydrogen",
                    "gemini-4-hydrogen-high",
                    "agy-wrapper",
                    "antigravity",
                    "standard",
                    "high",
                ),
                (
                    "hydrogen",
                    "gemini-4-hydrogen-xhigh",
                    "agy-wrapper",
                    "antigravity",
                    "frontier",
                    "xhigh",
                ),
                ("luna", "gpt-6-luna", "codex-wrapper", "codex", "light", ""),
                (
                    "neon",
                    "gemini-4-neon-medium",
                    "agy-wrapper",
                    "antigravity",
                    "light",
                    "medium",
                ),
                (
                    "neon",
                    "gemini-4-neon-high",
                    "agy-wrapper",
                    "antigravity",
                    "standard",
                    "high",
                ),
                ("opus", "opus", "claude-agent", "claude", "frontier", ""),
                (
                    "sol",
                    "gpt-6.2-sol",
                    "codex-wrapper",
                    "codex",
                    "standard",
                    "",
                ),
                ("sonnet", "sonnet", "claude-agent", "claude", "standard", ""),
            ];
            let weights = [50, 30, 10];
            let mut want = Vec::new();
            for &(id, full_cid, wrap, prov, tier, fixed) in legacy_models {
                let pos = TIERS.iter().position(|&t| t == tier).unwrap();
                if pos < lo {
                    continue;
                }
                let eff = if matches!(id, "opus" | "astra") {
                    usual_medium(diff)
                } else if fixed.is_empty() {
                    auto_eff.clone()
                } else {
                    fixed.to_string()
                };
                want.push((
                    id.to_string(),
                    full_cid.to_string(),
                    wrap.to_string(),
                    prov.to_string(),
                    weights[pos - lo],
                    eff,
                ));
            }
            want
        };

        for kind in prev.kind_names() {
            for &diff in DIFFICULTIES {
                let cell = prev.cell(&kind, diff).unwrap();
                let got: Vec<_> = cell
                    .entries
                    .iter()
                    .map(|e| resolve_tuple(&prev, e))
                    .collect();
                let want = match (kind.as_str(), diff) {
                    ("ui", "medium") => vec![
                        (
                            "astra".into(),
                            "gpt-6.3-astra".into(),
                            "codex-wrapper".into(),
                            "codex".into(),
                            50,
                            "high".into(),
                        ),
                        (
                            "opus".into(),
                            "opus".into(),
                            "claude-agent".into(),
                            "claude".into(),
                            20,
                            "high".into(),
                        ),
                    ],
                    ("ui", "ultrahard") => vec![
                        (
                            "astra".into(),
                            "gpt-6.3-astra".into(),
                            "codex-wrapper".into(),
                            "codex".into(),
                            50,
                            "xhigh".into(),
                        ),
                        (
                            "opus".into(),
                            "opus".into(),
                            "claude-agent".into(),
                            "claude".into(),
                            20,
                            "xhigh".into(),
                        ),
                    ],
                    ("animation" | "critique", _) => vec![
                        (
                            "astra".into(),
                            "gpt-6.3-astra".into(),
                            "codex-wrapper".into(),
                            "codex".into(),
                            50,
                            "high".into(),
                        ),
                        (
                            "opus".into(),
                            "opus".into(),
                            "claude-agent".into(),
                            "claude".into(),
                            20,
                            "high".into(),
                        ),
                    ],
                    (_, "ultrahard") => expected_tier_cell("frontier", diff),
                    (k, d) => expected_tier_cell(&prev.kinds[k], d),
                };
                assert_eq!(got, want, "previous default.yaml {kind}/{diff}");
            }
        }

        // Check `advise` candidates on previous default.yaml for callers across all 3 providers
        // (both by config ID and by full CLI model ID including suffix IDs) and all difficulties.
        for caller in [
            "haiku",
            "opus",
            "gpt-6.3-astra",
            "neon-medium",
            "gemini-4-neon-medium",
            "carbon-high",
        ] {
            let caller_origin = if matches!(caller, "haiku" | "opus") {
                "anthropic"
            } else if caller == "gpt-6.3-astra" {
                "openai"
            } else {
                "google"
            };
            for &diff in DIFFICULTIES {
                let cell = candidate_cell_with(&prev, caller, "", diff, &RealConfigOps).unwrap();
                assert_eq!(cell.key, format!("advise/{caller_origin}/{diff}"));
                let got: Vec<_> = cell
                    .entries
                    .iter()
                    .map(|e| {
                        let m = &prev.models[&e.model];
                        (
                            e.model.clone(),
                            m.resolved_cli_model_id(&e.effort),
                            e.weight,
                            e.effort.clone(),
                        )
                    })
                    .collect();
                let mut want = Vec::new();
                if caller_origin != "openai" {
                    want.push((
                        "astra".into(),
                        "gpt-6.3-astra".into(),
                        50,
                        usual_medium(diff),
                    ));
                }
                if caller_origin != "google" {
                    want.push((
                        "carbon".into(),
                        "gemini-4-carbon-high".into(),
                        50,
                        "high".into(),
                    ));
                    want.push((
                        "hydrogen".into(),
                        "gemini-4-hydrogen-xhigh".into(),
                        50,
                        "xhigh".into(),
                    ));
                }
                if caller_origin != "anthropic" {
                    want.push(("opus".into(), "opus".into(), 50, usual_medium(diff)));
                    if diff == "ultrahard" {
                        want.push(("fable".into(), "fable".into(), 1, "xhigh".into()));
                    }
                }
                assert_eq!(
                    got, want,
                    "previous default.yaml advise caller={caller} diff={diff}"
                );
            }
        }

        // 2. A custom legacy file with tiers, fixed efforts (both suffix and non-agy),
        //    pins, `advisors:`, and legacy `advisor:` switches vs its new-format twin.
        let legacy_custom = r#"
providers:
  claude: {reserve: 15}
  codex: {}
  antigravity: {}
models:
  c-fast:   {provider: claude, cli_model_id: c-fast-id, wrapper: claude-agent, tier: light}
  c-fixed:  {provider: claude, cli_model_id: c-fixed-id, wrapper: claude-agent, tier: standard, effort: medium}
  c-top:    {provider: claude, cli_model_id: c-top-id, wrapper: claude-agent, tier: frontier}
  x-mid:    {provider: codex, cli_model_id: x-mid-id, wrapper: codex-wrapper, tier: standard}
  x-top:    {provider: codex, cli_model_id: x-top-id, wrapper: codex-wrapper, tier: frontier}
  g-med:    {provider: antigravity, quotas: [gemini], cli_model_id: gemini-custom-medium, wrapper: agy-wrapper, tier: light, effort: medium}
  g-top:    {provider: antigravity, quotas: [gemini], cli_model_id: gemini-custom-xhigh, wrapper: agy-wrapper, tier: frontier, effort: xhigh}
advisors:
  c-reserve: {provider: claude, cli_model_id: c-reserve-id, wrapper: claude-agent, tier: frontier, quotas: [weekly, reserve_q]}
  x-reserve: {provider: codex, cli_model_id: x-reserve-id, wrapper: codex-wrapper, tier: frontier, effort: high}
kinds:
  triage: light
  docs: standard
  review: frontier
cells:
  docs:
    ultrahard:
      - {model: x-top, weight: 50, effort: xhigh}
      - {model: c-top, weight: 20, effort: high}
  pinned:
    default:
      - {model: g-med, weight: 50, effort: medium}
"#;

        let new_twin = r#"
providers:
  claude: {reserve: 15}
  codex: {}
  antigravity: {}
models:
  c-fast:    {name: C Fast, provider: claude, cli_model_id: c-fast-id, efforts: [low, medium, high, xhigh, max]}
  c-fixed:   {name: C Fixed, provider: claude, cli_model_id: c-fixed-id, efforts: [medium]}
  c-top:     {name: C Top, provider: claude, cli_model_id: c-top-id, efforts: [low, medium, high, xhigh, max]}
  x-mid:     {name: X Mid, provider: codex, cli_model_id: x-mid-id, efforts: [low, medium, high, xhigh, max]}
  x-top:     {name: X Top, provider: codex, cli_model_id: x-top-id, efforts: [low, medium, high, xhigh, max]}
  g-med:     {name: G Med, provider: antigravity, quotas: [gemini], cli_model_id: gemini-custom, efforts: [medium]}
  g-top:     {name: G Top, provider: antigravity, quotas: [gemini], cli_model_id: gemini-custom, efforts: [xhigh]}
  c-reserve: {name: C Reserve, provider: claude, cli_model_id: c-reserve-id, efforts: [low, medium, high, xhigh, max], quotas: [weekly, reserve_q], use: on_request}
  x-reserve: {name: X Reserve, provider: codex, cli_model_id: x-reserve-id, efforts: [high], use: on_request}
levels:
  light:
    - {model: c-fast, effort: auto}
    - {model: g-med, effort: medium}
  standard:
    - {model: c-fixed, effort: medium}
    - {model: x-mid, effort: auto}
  frontier:
    - {model: c-top, effort: auto}
    - {model: g-top, effort: xhigh}
    - {model: x-top, effort: auto}
kinds:
  triage: light
  docs: standard
  review: frontier
cells:
  docs:
    ultrahard:
      - {model: x-top, weight: 50, effort: xhigh}
      - {model: c-top, weight: 20, effort: high}
  pinned:
    default:
      - {model: g-med, weight: 50, effort: medium}
"#;

        let old_cfg = Config::from_yaml(legacy_custom, "legacy_custom").unwrap();
        let new_cfg = Config::from_yaml(new_twin, "new_twin").unwrap();
        assert_eq!(old_cfg.kind_names(), new_cfg.kind_names());
        for kind in old_cfg.kind_names() {
            for &diff in DIFFICULTIES {
                let oc = old_cfg.cell(&kind, diff).unwrap();
                let nc = new_cfg.cell(&kind, diff).unwrap();
                assert_eq!(oc.key, nc.key);
                let og: Vec<_> = oc
                    .entries
                    .iter()
                    .map(|e| resolve_tuple(&old_cfg, e))
                    .collect();
                let ng: Vec<_> = nc
                    .entries
                    .iter()
                    .map(|e| resolve_tuple(&new_cfg, e))
                    .collect();
                assert_eq!(og, ng, "plan cell mismatch for {kind}/{diff}");
            }
        }
        for caller in ["c-fast", "x-mid", "gemini-custom-medium"] {
            for &diff in DIFFICULTIES {
                let oc = candidate_cell_with(&old_cfg, caller, "", diff, &RealConfigOps).unwrap();
                let nc = candidate_cell_with(&new_cfg, caller, "", diff, &RealConfigOps).unwrap();
                assert_eq!(oc.key, nc.key);
                let og: Vec<_> = oc
                    .entries
                    .iter()
                    .map(|e| resolve_tuple(&old_cfg, e))
                    .collect();
                let ng: Vec<_> = nc
                    .entries
                    .iter()
                    .map(|e| resolve_tuple(&new_cfg, e))
                    .collect();
                assert_eq!(
                    og, ng,
                    "advise cell mismatch for caller={caller} diff={diff}"
                );
            }
        }
    }

    const ONE_PER_EFFORT: &str = r#"
providers: {antigravity: {}}
models:
  g-medium: {provider: antigravity, quotas: [gemini], cli_model_id: gemini-x-medium, tier: light}
  g-high:   {provider: antigravity, quotas: [gemini], cli_model_id: gemini-x-high, tier: standard}
kinds: {docs: light}
"#;

    #[test]
    fn one_model_per_effort_becomes_one_model() {
        let cfg = Config::from_yaml(ONE_PER_EFFORT, "t").unwrap();
        assert_eq!(cfg.models.keys().collect::<Vec<_>>(), ["g"]);
        assert_eq!(cfg.models["g"].name, "G");
        assert_eq!(cfg.models["g"].efforts, ["medium", "high"]);
        assert_eq!(cfg.levels["light"][0].effort, "medium");
        assert_eq!(cfg.levels["standard"][0].effort, "high");
    }

    #[test]
    fn models_that_differ_or_share_a_cell_stay_apart() {
        for (from, to) in [
            ("cli_model_id: gemini-x-high", "cli_model_id: gemini-y-high"),
            ("gemini-x-high,", "gemini-x-high, name: Mine,"),
            (
                "kinds:",
                "cells: {docs: {low: [{model: g-medium, effort: medium}, {model: g-high, effort: high}]}}\nkinds:",
            ),
            ("kinds:", "advisor: {models: {g-high: false}}\nkinds:"),
        ] {
            let yaml = ONE_PER_EFFORT.replace(from, to);
            let cfg = Config::from_yaml(&yaml, "t").unwrap();
            assert!(cfg.models.contains_key("g-high"), "{to}");
        }
    }

    #[test]
    fn steps_go_only_to_installed_clis() {
        let gone = |names: &[&str]| {
            Config::from_yaml(DEFAULT_YAML, "default")
                .unwrap()
                .with_missing(names.iter().map(|n| (*n).to_string()).collect())
        };
        let all = gone(&[]);
        for names in [
            &["codex"][..],
            &["claude"],
            &["antigravity"],
            &["claude", "codex"],
            &["claude", "antigravity"],
            &["codex", "antigravity"],
        ] {
            let cfg = gone(names);
            for kind in cfg.kind_names() {
                for difficulty in DIFFICULTIES {
                    if kind == IMAGE_KIND && names.len() == 2 && !names.contains(&"claude") {
                        let err = cfg.cell(&kind, difficulty).unwrap_err().to_string();
                        assert!(err.contains("Codex or Antigravity"), "{err}");
                        continue;
                    }
                    let cell = cfg.cell(&kind, difficulty).unwrap();
                    assert!(!cell.entries.is_empty(), "{kind}/{difficulty}");
                    assert!(
                        (cell.entries.iter())
                            .all(|e| cfg.installed(&cfg.models[&e.model].provider)),
                        "{kind}/{difficulty} without {names:?}: {cell:?}"
                    );
                    if !cell.stand_in {
                        let mut listed = all.cell(&kind, difficulty).unwrap().entries;
                        listed.retain(|e| cell.entries.contains(e));
                        assert_eq!(listed, cell.entries);
                    }
                }
            }
        }
        let err = gone(&["claude", "codex", "antigravity"])
            .cell("review", "medium")
            .unwrap_err();
        assert!(
            (err.to_string()).contains("every configured provider is missing or switched off"),
            "{err}"
        );

        // An own list whose only model is gone: the strongest level steps in.
        let mut cfg = gone(&["codex"]);
        let codex = (cfg.models.iter())
            .find(|(_, m)| m.provider == "codex")
            .map(|(id, _)| id.clone())
            .unwrap();
        let only = Entry {
            prioritize: false,
            model: codex,
            weight: 50,
            effort: "high".to_string(),
            level: String::new(),
        };
        cfg.cells.insert(
            "review".to_string(),
            BTreeMap::from([(DEFAULT_DIFFICULTY.to_string(), vec![only])]),
        );
        let cell = cfg.cell("review", "medium").unwrap();
        assert!(cell.stand_in);
        assert!(cell.entries.iter().all(|e| e.level == ULTRAHARD_TIER));
    }

    #[test]
    fn an_added_provider_neither_advises_nor_picks_by_itself() {
        let shipped = Config::from_yaml(DEFAULT_YAML, "default").unwrap();
        let mut cfg = crate::providers::test_support::added(DEFAULT_YAML, "grok");
        assert!(cfg.levels["frontier"].iter().any(|e| e.model == "grok-4-7"));
        assert_eq!(cfg.effective_advisors(), shipped.effective_advisors());
        for difficulty in DIFFICULTIES {
            assert_eq!(
                cfg.advisor_entries(difficulty),
                shipped.advisor_entries(difficulty)
            );
        }
        for provider in cfg.providers.values_mut() {
            provider.allow_paid_usage = true;
        }
        assert!(cfg.allows_paid_usage("grok") && !shipped.allows_paid_usage("grok"));
        assert_eq!(provider_of_model_id("grok-4.7"), Some("grok"));
        cfg.models.get_mut("grok-4-7").unwrap().model_use = ModelUse::OnRequest;
        assert_eq!(cfg.effective_advisors(), shipped.effective_advisors());

        let picks = |cfg: &Config| crate::chooser::resolved(cfg, &Default::default(), |_| true);
        assert_eq!(picks(&cfg), picks(&shipped));
        let main = ["claude", "codex", "antigravity"].map(String::from);
        assert!(!picks(&cfg.with_missing(main.into())).enabled);
    }

    #[test]
    fn backup_models_cannot_be_manual_advisors() {
        for list in ["normal", "last_resort"] {
            let yaml = format!(
                "{}\nadvisor:\n  {list}: [{{model: grok-4-7}}]\n",
                include_str!("../config/more-providers.yaml")
            );
            let err = Config::from_yaml(&yaml, "manual").unwrap_err().to_string();
            assert!(
                err.contains(&format!("advisor.{list}")) && err.contains("cannot advise"),
                "{err}"
            );
        }
    }

    #[test]
    fn grok_cannot_make_images_even_if_named_or_pinned() {
        let mut cfg = crate::providers::test_support::added(DEFAULT_YAML, "grok");
        for name in ["Grok", "grok-4-7", "xAI"] {
            assert!(cfg.cell_for(IMAGE_KIND, "medium", name, "").is_err());
        }
        cfg.cells
            .get_mut(IMAGE_KIND)
            .unwrap()
            .get_mut("default")
            .unwrap()[0]
            .model = "grok-4-7".into();
        let cell = cfg.cell(IMAGE_KIND, "medium").unwrap();
        assert!(
            cell.entries
                .iter()
                .all(|e| cfg.models[&e.model].provider != "grok")
        );
        assert!(cfg.provider_cell(IMAGE_KIND, "medium", "grok").is_err());
    }

    #[test]
    fn the_name_of_an_added_provider_means_the_provider() {
        let cfg = crate::providers::test_support::added(DEFAULT_YAML, "grok");
        for name in ["grok", "Grok", "xai"] {
            assert!(
                cfg.models_named_in(&format!("Ask {name} to review this"))
                    .is_empty()
            );
            assert_eq!(
                cfg.model_choice(name),
                ModelChoice::Provider("grok".into()),
                "{name}"
            );
        }
        for name in ["grok-4-7", "grok-4.7", "Grok 4.7"] {
            assert_eq!(cfg.models_named_in(&format!("Use {name}")), ["grok-4-7"]);
            assert_eq!(
                cfg.model_choice(name),
                ModelChoice::Model("grok-4-7".into())
            );
        }
    }

    #[test]
    fn the_providers_to_add_are_no_main_ones_and_not_in_the_default() {
        let shipped = Config::from_yaml(DEFAULT_YAML, "default").unwrap();
        let more = more_providers();
        for name in more.providers.keys() {
            assert!(!providers::is_main(name), "{name}");
            assert!(!shipped.providers.contains_key(name), "{name}");
            assert!(more.models.values().any(|m| m.provider == *name), "{name}");
        }
        for id in more.models.keys() {
            assert!(!shipped.models.contains_key(id), "{id}");
            assert!(more.uses_model(id), "{id} is in no level");
        }
    }

    #[test]
    fn each_rank_has_its_place_between_the_levels() {
        let yaml = r#"
providers: {claude: {}, grok: {}}
models:
  main: {name: Main, provider: claude, cli_model_id: haiku}
  spare: {name: Spare, provider: grok, cli_model_id: spare}
levels:
  light: [{model: main}, {model: spare}]
  standard: [{model: main}, {model: spare}]
  frontier: [{model: main}, {model: spare}]
kinds: {triage: light, docs: standard}
"#;
        let weights = |yaml: &str, kind: &str| {
            let cfg = Config::from_yaml(yaml, "ranks").unwrap();
            let entries = cfg.cell(kind, "low").unwrap().entries;
            (entries.iter())
                .map(|e| (e.model.clone(), e.weight))
                .collect::<Vec<_>>()
        };
        let main = |weights: &[i32]| {
            weights
                .iter()
                .map(|w| ("main".to_string(), *w))
                .collect::<Vec<_>>()
        };
        let all = |m: &[i32], s: &[i32]| {
            let spare = s.iter().map(|w| ("spare".to_string(), *w));
            main(m).into_iter().chain(spare).collect::<Vec<_>>()
        };
        assert_eq!(weights(yaml, "triage"), all(&[50, 30, 10], &[40, 20, 5]));
        assert_eq!(weights(yaml, "docs"), all(&[50, 30], &[40, 20]));

        let local = yaml.replace("grok", "opencode");
        assert_eq!(weights(&local, "triage"), all(&[50, 30, 10], &[35]));
        assert_eq!(weights(&local, "docs"), all(&[50, 30], &[]));

        let load = |settings: &str| {
            let yaml = local.replace("opencode: {}", &format!("opencode: {settings}"));
            assert!(settings == "{}" || yaml != local);
            Config::from_yaml(&yaml, "server")
        };
        assert_eq!(load("{}").unwrap().local_app(), None);
        for app in LocalApp::ALL {
            let cfg = load(&format!("{{server: {}}}", app.token())).unwrap();
            assert_eq!(cfg.local_app(), Some(app));
        }
        let err = load("{server: olama}").unwrap_err().to_string();
        assert!(err.contains("use ollama or lmstudio"), "{err}");
    }

    #[test]
    fn a_local_model_explores_only_by_choice_or_when_nobody_else_can() {
        let yaml = "providers: {claude: {}, opencode: {server: ollama}}
models:
  main: {provider: claude, cli_model_id: haiku}
  toy: {provider: opencode, cli_model_id: toy:7b}
levels: {light: [{model: main}, {model: toy}]}
kinds: {triage: light, exploration: light}
";
        let cfg = Config::from_yaml(yaml, "local").unwrap();
        let has_local = |cell: Cell| cell.entries.iter().any(|e| cfg.local_model(&e.model));
        let listed = |kind| cfg.cell(kind, "low").unwrap();
        assert!(has_local(listed("triage")) && has_local(listed("exploration")));
        assert!(has_local(cfg.spare_local("triage", listed("triage"))));
        assert!(!has_local(
            cfg.spare_local("exploration", listed("exploration"))
        ));
        let named = cfg.provider_cell("exploration", "low", "opencode").unwrap();
        assert!(has_local(cfg.spare_local("exploration", named)));
        let mut alone = listed("exploration");
        alone.entries.retain(|e| cfg.local_model(&e.model));
        assert!(has_local(cfg.spare_local("exploration", alone)));
    }

    #[test]
    fn a_switched_off_local_model_refuses_nothing_and_leaves_no_empty_list() {
        use crate::providers::test_support::LOCAL;
        let off = LOCAL.replace("{server: ollama}", "{server: ollama, enabled: false}");
        assert_ne!(off, LOCAL);
        let cfg = Config::from_yaml(&off, "off").unwrap();
        let err = cfg.cell("mechanical", "low").unwrap_err().to_string();
        assert!(err.contains("missing or switched off"), "{err}");
        // Beside another provider it stays out of the way.
        let beside = format!(
            "{}\n",
            DEFAULT_YAML
                .replacen(
                    "providers:\n",
                    "providers:\n  opencode: {server: ollama, enabled: false}\n",
                    1
                )
                .replacen(
                    "models:\n",
                    "models:\n  toy: {provider: opencode, cli_model_id: toy:7b}\n",
                    1
                )
                .replacen("  light:\n", "  light:\n    - {model: toy}\n", 1)
        );
        let beside = Config::from_yaml(&beside, "beside").unwrap();
        assert!(beside.levels["light"].iter().any(|e| e.model == "toy"));
        let cell = beside.cell("mechanical", "low").unwrap();
        assert!(!cell.entries.iter().any(|e| beside.local_model(&e.model)));
        for edits in [None, Some(true)] {
            assert!(beside.for_access(cell.clone(), edits).is_ok(), "{edits:?}");
        }
        let pinned =
            format!("{off}\ncells: {{research: {{default: [{{model: toy, effort: auto}}]}}}}");
        let cfg = Config::from_yaml(&pinned, "pin").unwrap();
        assert!(cfg.cell("research", "medium").is_err());
    }

    #[test]
    fn common_words_of_a_local_model_id_do_not_name_it() {
        use crate::providers::test_support::LOCAL;
        let yaml = LOCAL.replace("toy:7b", "coder:latest");
        let cfg = Config::from_yaml(&yaml, "local").unwrap();
        assert!(
            cfg.models_named_in("Run the latest coder locally")
                .is_empty()
        );
        assert_eq!(cfg.models_named_in("Ask coder:latest"), ["toy"]);
    }

    #[test]
    fn local_models_cannot_be_promoted_by_a_pin_a_star_or_a_missing_cli() {
        use crate::providers::test_support::LOCAL;
        let yaml = LOCAL
            .replace("providers: {", "providers: {claude: {}, ")
            .replace(
                "models:\n",
                "models:\n  other: {provider: claude, cli_model_id: other}\n",
            )
            .replace("levels:\n", "levels:\n  standard: [{model: other}]\n");
        let cfg = Config::from_yaml(&yaml, "local").unwrap();
        let cfg = crate::priority::applied(&cfg, "opencode");
        assert!(
            cfg.cell("triage", "low")
                .unwrap()
                .entries
                .iter()
                .any(crate::priority::raised)
        );
        let cfg = cfg.with_missing(["claude".into()].into());
        assert!(cfg.cell("research", "medium").is_err());
        assert!(cfg.cell("triage", "ultrahard").is_err());
        assert!(cfg.light_cell("research", "medium").is_err());
        assert!(cfg.cell("mechanical", "low").is_ok());
        for name in ["toy", "toy:7b", "opencode"] {
            for (kind, difficulty) in [
                ("research", "low"),
                ("triage", "ultrahard"),
                ("image", "low"),
            ] {
                assert!(
                    cfg.cell_for(kind, difficulty, name, "").is_err(),
                    "{kind} {name}"
                );
            }
        }
        let pinned = format!(
            "{yaml}\ncells: {{research: {{default: [{{model: toy, effort: auto}}, {{model: other, effort: auto}}]}}}}"
        );
        let cfg = Config::from_yaml(&pinned, "pin").unwrap();
        let cell = cfg.cell("research", "low").unwrap();
        assert_eq!(cell.entries.len(), 1);
        assert_eq!(cell.entries[0].model, "other");
        assert!(cfg.advisor_entries("ultrahard").is_empty());
        for setting in [
            "advisor: {normal: [{model: toy}]}",
            "advisor: {last_resort: [{model: toy}]}",
            "chooser: {enabled: true, provider: opencode, cli_model_id: toy:7b}",
        ] {
            assert!(
                Config::from_yaml(&format!("{LOCAL}\n{setting}"), "local").is_err(),
                "{setting}"
            );
        }
    }
}

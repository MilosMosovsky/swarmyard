//! MCP `config_show`, `config_change`, `config_undo` and `usage`: the user's
//! own session reads and changes the settings by talking. All of them go
//! through the code the app uses (`config_edit`), so there is one writer.

use crate::config::{Config, ConfigError, ModelUse};
use crate::config_edit::{self, ConfigEdit};
use crate::server::ServerError;
use crate::settings::{self, CHANGES, Difference, Setting, ValidValues};
use crate::usage::{self, Summary};
use jiff::Timestamp;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::path::Path;

/// Tools the user approves one call at a time, in every CLI: nothing pre-approves
/// them. An agent can be talked into a change; the user sees this one coming.
pub const ASKS_USER: &[&str] = &["config_change", "config_undo"];

pub const SETTINGS_TOOL_NAMES: &[&str] = &["config_show", "config_change", "config_undo", "usage"];

#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema)]
pub struct ConfigShowInput {}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ChangeKindOut {
    pub op: String,
    pub does: String,
    /// A complete `edit` for `config_change`.
    pub example: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ConfigShowResult {
    pub config_file: String,
    /// Every setting in plain words.
    pub settings: Vec<Setting>,
    /// The names a change may use.
    pub valid_values: ValidValues,
    /// Everything `config_change` can do.
    pub changes: Vec<ChangeKindOut>,
    pub can_undo: bool,
    /// What cannot be changed with these tools, and where to do it.
    pub not_possible_here: String,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct ConfigChangeInput {
    #[schemars(
        description = "One change: an object with `op` and its fields, as listed by config_show."
    )]
    pub edit: ConfigEdit,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ConfigChangeResult {
    pub applied: bool,
    /// Each setting that changed, with its old and new value.
    pub changes: Vec<Difference>,
    pub message: String,
    pub can_undo: bool,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema)]
pub struct ConfigUndoInput {}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct UsageInput {
    #[serde(default)]
    #[schemars(description = "How many days back to count, 1 to 90 (default 7).")]
    pub days: Option<u32>,
}

fn load(path: &Path) -> Result<Config, ServerError> {
    Config::load_or_builtin(path).map_err(|e: ConfigError| {
        ServerError::Message(format!(
            "The config file has a problem, so nothing was changed: {e}"
        ))
    })
}

pub(crate) fn show(path: &Path) -> Result<ConfigShowResult, ServerError> {
    let cfg = load(path)?.with_missing(crate::installed::missing());
    Ok(ConfigShowResult {
        config_file: path.display().to_string(),
        settings: settings::describe(&cfg),
        valid_values: settings::valid_values(&cfg),
        changes: CHANGES
            .iter()
            .map(|c| ChangeKindOut {
                op: c.op.to_string(),
                does: c.does.to_string(),
                example: serde_json::from_str(c.example).unwrap_or(Value::Null),
            })
            .collect(),
        can_undo: config_edit::can_undo(path),
        not_possible_here: settings::not_possible_here(&path.display().to_string()),
    })
}

/// A sentence in place of the decoder's complaint, because the decoder knows
/// nothing of paid usage or the file: it names the valid operations.
fn decode_edit(args: Option<Map<String, Value>>, path: &Path) -> Result<ConfigEdit, ServerError> {
    let args = Value::Object(args.unwrap_or_default());
    let raw = args.get("edit").cloned().unwrap_or(Value::Null);
    serde_json::from_value::<ConfigEdit>(raw).map_err(|e| {
        let ops: Vec<&str> = CHANGES.iter().map(|c| c.op).collect();
        ServerError::Message(format!(
            "That is not a change these tools can make ({e}). The changes are {}. {}",
            ops.join(", "),
            settings::not_possible_here(&path.display().to_string())
        ))
    })
}

fn sentence(changes: &[Difference]) -> String {
    changes
        .iter()
        .map(|c| format!("{} was {}, now {}.", c.what, c.old, c.new))
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) fn change(
    path: &Path,
    arguments: Option<Map<String, Value>>,
) -> Result<ConfigChangeResult, ServerError> {
    let edit = decode_edit(arguments, path)?;
    let before = load(path)?;
    if let ConfigEdit::EditModel {
        model,
        model_use: Some(next_use),
        ..
    } = &edit
        && ModelUse::parse(next_use) == Some(ModelUse::Tasks)
        && before
            .models
            .get(model)
            .is_some_and(|m| m.model_use == ModelUse::OnRequest)
    {
        return Err(ServerError::Message(format!(
            "Turning on-request model {model:?} into a tasks model cannot be done with chat tools; change it in the app's Config tab or in {}.",
            path.display()
        )));
    }
    if let ConfigEdit::SetSwarmWeeklyShare { weekly_share } = &edit
        && *weekly_share > before.swarm.weekly_share
    {
        return Err(ServerError::Message(format!(
            "Raising what a swarm may use cannot be done with chat tools; change it in the app's Swarm tab or in {}.",
            path.display()
        )));
    }
    config_edit::apply(path, &edit).map_err(ServerError::Message)?;
    let after = load(path)?;
    let changes = settings::differences(&before, &after);
    let can_undo = config_edit::can_undo(path);
    let message = if changes.is_empty() {
        "Nothing changed: it was already set that way.".to_string()
    } else {
        format!(
            "{} You can undo this: ask for the last change to be undone, or use Undo in the app.",
            sentence(&changes)
        )
    };
    Ok(ConfigChangeResult {
        applied: !changes.is_empty(),
        changes,
        message,
        can_undo,
    })
}

pub(crate) fn undo(path: &Path) -> Result<ConfigChangeResult, ServerError> {
    let before = load(path)?;
    config_edit::undo(path).map_err(ServerError::Message)?;
    let after = load(path)?;
    let changes = settings::differences(&before, &after);
    Ok(ConfigChangeResult {
        applied: true,
        message: format!("Undid the last change. {}", sentence(&changes))
            .trim_end()
            .to_string(),
        changes,
        can_undo: config_edit::can_undo(path),
    })
}

pub(crate) fn usage(
    log: &usage::UsageLog,
    enabled: bool,
    input: UsageInput,
    now: Timestamp,
) -> Summary {
    let days = input
        .days
        .unwrap_or(usage::DEFAULT_DAYS)
        .clamp(1, u32::try_from(usage::KEEP_DAYS).unwrap_or(90));
    log.summary(enabled, days, now)
}

#[cfg(test)]
mod tests;

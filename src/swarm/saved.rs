//! Plans the user keeps under a name, to start them again later, also in
//! another project. Each is one JSON file that people may read, edit and share.

use crate::swarm::SwarmError;
use crate::swarm::plan::StartRequest;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::fs::File;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// What belongs to one start and not to the plan. Giving workers files that are
/// not in git needs the user's word each time.
const OF_ONE_START: [&str; 4] = [
    "workspace",
    "dry_run",
    "ignore_uncommitted",
    "include_untracked",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SavedSwarm {
    pub name: String,
    pub goal: String,
    pub steps: Vec<String>,
    pub path: String,
}

fn wrong(why: String) -> SwarmError {
    SwarmError::Invalid(why)
}

fn check_swarm(plan: &Map<String, Value>) -> Result<(), SwarmError> {
    let steps = plan.get("steps").and_then(Value::as_array);
    if plan.contains_key("one_shot")
        || steps.is_some_and(|steps| steps.iter().any(|s| s.get("choice").is_some()))
    {
        return Err(wrong(
            "a one-shot agent cannot be saved or started as a saved swarm".into(),
        ));
    }
    Ok(())
}

/// Saved swarms are next to the config file.
pub fn folder(config_file: &Path) -> PathBuf {
    config_file.with_file_name("swarms")
}

fn file(folder: &Path, name: &str) -> Result<PathBuf, SwarmError> {
    let name = name.trim();
    let plain = |c: char| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_');
    if name.is_empty() || name.chars().count() > 60 || !name.chars().all(plain) {
        return Err(wrong(
            "a saved swarm needs a name of at most 60 letters, digits, spaces, - and _".into(),
        ));
    }
    let words: Vec<&str> = name.split_whitespace().collect();
    Ok(folder.join(format!("{}.json", words.join("-").to_lowercase())))
}

/// Keeps the plan of a swarm. `plan_json` is what the swarm was started with.
pub(super) fn save(
    folder: &Path,
    name: &str,
    plan_json: &str,
    replace: bool,
) -> Result<SavedSwarm, SwarmError> {
    let path = file(folder, name)?;
    let mut plan: Map<String, Value> =
        serde_json::from_str(plan_json).map_err(|e| wrong(format!("read the plan: {e}")))?;
    check_swarm(&plan)?;
    OF_ONE_START.iter().for_each(|key| drop(plan.remove(*key)));
    plan.insert("name".into(), name.trim().into());
    let text = serde_json::to_string_pretty(&plan).map_err(|e| wrong(e.to_string()))?;
    std::fs::create_dir_all(folder)?;
    if !replace && path.exists() {
        return Err(wrong(format!(
            "there is a saved swarm {name:?} already; save it with replace to overwrite it"
        )));
    }
    let new = path.with_extension(format!("{}.new", std::process::id()));
    let mut out = File::options()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(&new)?;
    out.write_all(text.as_bytes())?;
    std::fs::rename(&new, &path)?;
    describe(&path, &plan)
}

fn read(path: &Path) -> Result<Map<String, Value>, SwarmError> {
    let text = std::fs::read_to_string(path)?;
    let plan = serde_json::from_str(&text)
        .map_err(|e| wrong(format!("{} is not valid: {e}", path.display())))?;
    check_swarm(&plan)?;
    Ok(plan)
}

fn describe(path: &Path, plan: &Map<String, Value>) -> Result<SavedSwarm, SwarmError> {
    let text = |v: &Value, key: &str| v[key].as_str().unwrap_or_default().to_string();
    let whole = Value::Object(plan.clone());
    let steps = whole["steps"].as_array().cloned().unwrap_or_default();
    Ok(SavedSwarm {
        name: text(&whole, "name"),
        goal: text(&whole, "goal"),
        steps: steps.iter().map(|s| text(s, "id")).collect(),
        path: path.to_string_lossy().into_owned(),
    })
}

/// By name. A file that cannot be read is left out.
pub fn list(folder: &Path) -> Vec<SavedSwarm> {
    let files = std::fs::read_dir(folder).into_iter().flatten().flatten();
    let mut all: Vec<SavedSwarm> = files
        .map(|f| f.path())
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
        .filter_map(|p| describe(&p, &read(&p).ok()?).ok())
        .collect();
    all.sort_by(|a, b| a.name.cmp(&b.name));
    all
}

/// The plan for one start in `workspace`.
pub fn load(folder: &Path, name: &str, workspace: &Path) -> Result<StartRequest, SwarmError> {
    let path = file(folder, name)?;
    if !path.exists() {
        return Err(wrong(format!("there is no saved swarm {name:?}")));
    }
    let mut plan = read(&path)?;
    OF_ONE_START.iter().for_each(|key| drop(plan.remove(*key)));
    plan.insert("workspace".into(), workspace.to_string_lossy().into());
    serde_json::from_value(Value::Object(plan))
        .map_err(|e| wrong(format!("{} is not valid: {e}", path.display())))
}

pub fn remove(folder: &Path, name: &str) -> Result<(), SwarmError> {
    let path = file(folder, name)?;
    if !path.exists() {
        return Err(wrong(format!("there is no saved swarm {name:?}")));
    }
    Ok(std::fs::remove_file(path)?)
}

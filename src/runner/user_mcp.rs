//! What a worker started by Swarmyard has to be told of the user's own setup:
//! the agy permission rules, which the worker's own settings would otherwise
//! replace.

use crate::runner::RunnerError;
use serde_json::Value;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

fn read_json(path: &Path) -> Result<Value, RunnerError> {
    let fail = |why: String| {
        RunnerError::Invalid(format!("read your settings from {}: {why}", path.display()))
    };
    match fs::read(path) {
        Ok(raw) if raw.trim_ascii().is_empty() => Ok(Value::Null),
        Ok(raw) => serde_json::from_slice(&raw).map_err(|e| fail(e.to_string())),
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            Ok(Value::Null)
        }
        Err(e) => Err(fail(e.to_string())),
    }
}

fn strings(value: &Value) -> impl Iterator<Item = &str> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

/// The user's agy permission rules, except those for our own server, which the
/// launch sets. A worker gets settings of its own, so these have to be handed over.
#[derive(Default)]
pub(crate) struct AgyRules {
    pub(crate) allow: Vec<String>,
    /// Nobody is there to answer, so agy refuses these.
    pub(crate) ask: Vec<String>,
    pub(crate) deny: Vec<String>,
}

fn is_ours(rule: &str) -> bool {
    ["mcp(swarmyard/", "mcp(swarmyard_swarmyard/"]
        .iter()
        .any(|ours| rule.starts_with(ours))
}

impl AgyRules {
    pub(crate) fn of_user(home: &Path) -> Result<Self, RunnerError> {
        let settings = read_json(&home.join(crate::install::AGY_SETTINGS))?;
        let rules = |list: &str| {
            strings(&settings["permissions"][list])
                .filter(|rule| !is_ours(rule))
                .map(String::from)
                .collect()
        };
        Ok(Self {
            allow: rules("allow"),
            ask: rules("ask"),
            deny: rules("deny"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;

    fn write(path: PathBuf, value: Value) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, value.to_string()).unwrap();
    }

    #[test]
    fn agy_keeps_the_users_rules() {
        let home = tempfile::tempdir().unwrap();
        assert!(AgyRules::of_user(home.path()).unwrap().allow.is_empty());
        write(
            home.path().join(crate::install::AGY_SETTINGS),
            json!({ "permissions": {
                "allow": [
                    "mcp(mail/read)", "mcp(docs/*)", "read_file(/data)", "mcp(swarmyard/plan)",
                    "command(ls)", "write_file(/notes)",
                ],
                "ask": ["read_file(/private)", "command(git push)"],
                "deny": ["mcp(docs/wipe)", "command(rm)"],
            }}),
        );
        let rules = AgyRules::of_user(home.path()).unwrap();
        assert_eq!(
            rules.allow,
            [
                "mcp(mail/read)",
                "mcp(docs/*)",
                "read_file(/data)",
                "command(ls)",
                "write_file(/notes)"
            ]
        );
        assert_eq!(rules.ask, ["read_file(/private)", "command(git push)"]);
        assert_eq!(rules.deny, ["mcp(docs/wipe)", "command(rm)"]);
    }
}

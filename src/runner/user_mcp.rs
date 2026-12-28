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
/// What the user allowed for a command or for writing a file stays behind: agy then
/// runs that command without its sandbox, and nobody watches a worker.
#[derive(Default)]
pub(crate) struct AgyRules {
    pub(crate) allow: Vec<String>,
    pub(crate) deny: Vec<String>,
}

/// Everything else could widen what a worker writes to.
fn is_safe_to_allow(rule: &str) -> bool {
    ["mcp(", "read_file(", "read_url("]
        .iter()
        .any(|kind| rule.starts_with(kind))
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
        let mut allow: Vec<String> = rules("allow");
        allow.retain(|rule| is_safe_to_allow(rule));
        Ok(Self {
            allow,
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
    fn agy_keeps_the_users_rules_for_servers() {
        let home = tempfile::tempdir().unwrap();
        assert!(AgyRules::of_user(home.path()).unwrap().allow.is_empty());
        write(
            home.path().join(crate::install::AGY_SETTINGS),
            json!({ "permissions": {
                "allow": [
                    "mcp(mail/read)", "mcp(docs/*)", "read_file(/data)", "mcp(swarmyard/plan)",
                    // These would lead out of the sandbox.
                    "command(ls)", "write_file(*)", "unsandboxed(git push)", "*",
                ],
                "deny": ["mcp(docs/wipe)", "command(rm)"],
            }}),
        );
        let rules = AgyRules::of_user(home.path()).unwrap();
        assert_eq!(
            rules.allow,
            ["mcp(mail/read)", "mcp(docs/*)", "read_file(/data)"]
        );
        assert_eq!(rules.deny, ["mcp(docs/wipe)", "command(rm)"]);
    }
}

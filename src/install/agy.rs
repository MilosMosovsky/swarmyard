//! Merges Antigravity (`~/.gemini`) MCP server config and tool permissions.

use crate::install::InstallError;
use crate::install::json::{marshal_plain, parse_object};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::path::Path;

pub(crate) const FOREIGN_SERVER_ERR: &str = "a tools entry named swarmyard already exists and does not run `swarmyard serve`; rename or remove it and retry";

/// Whether `command` is a program named `swarmyard`: the one test of "is this ours".
pub(crate) fn runs_swarmyard(command: &str) -> bool {
    Path::new(command).file_name().and_then(|s| s.to_str()) == Some("swarmyard")
}

pub(crate) fn is_swarmyard(command: &str, binary: &str) -> bool {
    command == binary || runs_swarmyard(command)
}

#[derive(Debug, Serialize, Deserialize)]
struct AgyServer {
    #[serde(default)]
    command: String,
    #[serde(default)]
    args: Vec<String>,
}

pub(crate) fn merge_agy_server(before: &[u8], binary: &str) -> Result<Vec<u8>, InstallError> {
    let mut config = parse_object(before)?;
    let mut servers = config.child("mcpServers")?;
    if let Some(raw) = servers.get("swarmyard") {
        // Its tools are about to be approved, so it must really be the pacer.
        let Ok(server) = serde_json::from_str::<AgyServer>(raw.get()) else {
            return Err(InstallError::Message(FOREIGN_SERVER_ERR.to_string()));
        };
        if !is_swarmyard(&server.command, binary) || server.args != ["serve"] {
            return Err(InstallError::Message(FOREIGN_SERVER_ERR.to_string()));
        }
        return Ok(before.to_vec());
    }
    let server = marshal_plain(&AgyServer {
        command: binary.to_string(),
        args: vec!["serve".to_string()],
    })?;
    servers.set("swarmyard", server);
    let servers_raw = servers.to_raw_value()?;
    config.set("mcpServers", servers_raw);
    config.render()
}

/// What earlier versions wrote. It also covers the tools that must ask the user.
const EVERY_TOOL: &str = "mcp(swarmyard/*)";

fn allowed_rules() -> Vec<String> {
    crate::server::preapproved_tools()
        .iter()
        .map(|t| format!("mcp(swarmyard/{t})"))
        .collect()
}

pub(crate) fn merge_agy_permissions(before: &[u8]) -> Result<Vec<u8>, InstallError> {
    let mut settings = parse_object(before)?;
    let mut permissions = settings.child("permissions")?;
    let mut allow = permissions.array("allow")?;
    let mut have = Vec::with_capacity(allow.len());
    for raw in &allow {
        have.push(serde_json::from_str::<String>(raw.get()).map_err(|_| {
            InstallError::Message("permissions.allow must contain strings".to_string())
        })?);
    }
    let missing: Vec<String> = allowed_rules()
        .into_iter()
        .filter(|r| !have.contains(r))
        .collect();
    if missing.is_empty() && !have.iter().any(|r| r == EVERY_TOOL) {
        return Ok(before.to_vec());
    }
    let mut keep = have.iter().map(|r| r != EVERY_TOOL);
    allow.retain(|_| keep.next().unwrap_or(true));
    for rule in missing {
        let json =
            serde_json::to_string(&rule).map_err(|e| InstallError::Message(e.to_string()))?;
        allow.push(RawValue::from_string(json).map_err(|e| InstallError::Message(e.to_string()))?);
    }
    let list_raw = marshal_plain(&allow)?;
    permissions.set("allow", list_raw);
    let perm_raw = permissions.to_raw_value()?;
    settings.set("permissions", perm_raw);
    settings.render()
}

/// Takes our `mcpServers.swarmyard` entry out, only when it is exactly what install writes.
pub(crate) fn remove_agy_server(before: &[u8]) -> Result<Option<Vec<u8>>, InstallError> {
    let mut config = parse_object(before)?;
    let mut servers = config.child("mcpServers")?;
    let Some(raw) = servers.get("swarmyard") else {
        return Ok(None);
    };
    let ours = serde_json::from_str::<AgyServer>(raw.get())
        .is_ok_and(|s| runs_swarmyard(&s.command) && s.args == ["serve"])
        && serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(raw.get())
            .is_ok_and(|m| m.keys().all(|k| k == "command" || k == "args"));
    if !ours {
        return Ok(None);
    }
    servers.remove("swarmyard");
    if servers.is_empty() {
        config.remove("mcpServers");
    } else {
        config.set("mcpServers", servers.to_raw_value()?);
    }
    Ok(Some(config.render()?))
}

/// Takes our rules out of `permissions.allow`.
pub(crate) fn remove_agy_permission(before: &[u8]) -> Result<Option<Vec<u8>>, InstallError> {
    let ours = allowed_rules();
    let mut settings = parse_object(before)?;
    let mut permissions = settings.child("permissions")?;
    let allow = permissions.array("allow")?;
    let kept: Vec<_> = allow
        .iter()
        .filter(|raw| {
            !serde_json::from_str::<String>(raw.get())
                .is_ok_and(|rule| rule == EVERY_TOOL || ours.contains(&rule))
        })
        .cloned()
        .collect();
    if kept.len() == allow.len() {
        return Ok(None);
    }
    if kept.is_empty() {
        permissions.remove("allow");
    } else {
        permissions.set("allow", marshal_plain(&kept)?);
    }
    if permissions.is_empty() {
        settings.remove("permissions");
    } else {
        settings.set("permissions", permissions.to_raw_value()?);
    }
    Ok(Some(settings.render()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_old_rule_for_every_tool_makes_way_for_single_ones() {
        let before = br#"{"permissions":{"allow":["command(ls)","mcp(swarmyard/*)"]}}"#;
        let after = merge_agy_permissions(before).unwrap();
        let text = String::from_utf8(after.clone()).unwrap();
        assert!(text.contains("command(ls)") && text.contains("mcp(swarmyard/plan)"));
        assert!(!text.contains("swarmyard/*") && !text.contains("config_change"));
        assert_eq!(merge_agy_permissions(&after).unwrap(), after);
        for installed in [before.to_vec(), after] {
            let left = remove_agy_permission(&installed).unwrap().unwrap();
            let left = String::from_utf8(left).unwrap();
            assert!(
                left.contains("command(ls)") && !left.contains("swarmyard"),
                "{left}"
            );
        }
    }
}

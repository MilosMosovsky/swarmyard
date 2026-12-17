//! Merges Antigravity (`~/.gemini`) MCP server config and tool permissions.

use crate::install::InstallError;
use crate::install::json::{marshal_plain, parse_object};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::path::Path;

pub(crate) const FOREIGN_SERVER_ERR: &str = "an MCP server named paceyard already exists and does not run `paceyard serve`; rename or remove it and retry";

pub(crate) fn is_paceyard(command: &str, binary: &str) -> bool {
    command == binary || Path::new(command).file_name().and_then(|s| s.to_str()) == Some("paceyard")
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
    if let Some(raw) = servers.get("paceyard") {
        // Its tools are about to be approved, so it must really be the pacer.
        let Ok(server) = serde_json::from_str::<AgyServer>(raw.get()) else {
            return Err(InstallError::Message(FOREIGN_SERVER_ERR.to_string()));
        };
        if !is_paceyard(&server.command, binary) || server.args != ["serve"] {
            return Err(InstallError::Message(FOREIGN_SERVER_ERR.to_string()));
        }
        return Ok(before.to_vec());
    }
    let server = marshal_plain(&AgyServer {
        command: binary.to_string(),
        args: vec!["serve".to_string()],
    })?;
    servers.set("paceyard", server);
    let servers_raw = servers.to_raw_value()?;
    config.set("mcpServers", servers_raw);
    config.render()
}

pub(crate) fn merge_agy_permissions(before: &[u8]) -> Result<Vec<u8>, InstallError> {
    const RULE: &str = "mcp(paceyard/*)";
    let mut settings = parse_object(before)?;
    let mut permissions = settings.child("permissions")?;
    let mut allow = permissions.array("allow")?;
    for raw in &allow {
        let Ok(value) = serde_json::from_str::<String>(raw.get()) else {
            return Err(InstallError::Message(
                "permissions.allow must contain strings".to_string(),
            ));
        };
        if value == RULE {
            return Ok(before.to_vec());
        }
    }
    let rule_json =
        serde_json::to_string(RULE).map_err(|e| InstallError::Message(e.to_string()))?;
    let rule_raw =
        RawValue::from_string(rule_json).map_err(|e| InstallError::Message(e.to_string()))?;
    allow.push(rule_raw);
    let list_raw = marshal_plain(&allow)?;
    permissions.set("allow", list_raw);
    let perm_raw = permissions.to_raw_value()?;
    settings.set("permissions", perm_raw);
    settings.render()
}

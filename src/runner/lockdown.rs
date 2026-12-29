//! Worker settings shared by `swarmyard exec` and swarms.

use crate::runner::user_mcp::AgyRules;
use crate::runner::{RunnerError, hook_command};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// Claude's tools that a worker never gets: agents, since it is one already, and
/// what outlives its step or leaves its folder, such as a schedule, a message to
/// another session or another worktree.
pub(crate) const CLAUDE_AGENT_TOOLS: &[&str] = &[
    "Task",
    "Agent",
    "Workflow",
    "CronCreate",
    "CronDelete",
    "RemoteTrigger",
    "ScheduleWakeup",
    "SendMessage",
    "PushNotification",
    "EnterWorktree",
    "ExitWorktree",
];

/// Our server and hook for a Claude worker. The user's own servers and settings
/// stay.
pub(crate) fn claude_lock(binary: &Path) -> Vec<String> {
    let servers = json!({
        "mcpServers": {
            "swarmyard": { "command": binary.to_string_lossy(), "args": ["serve"] }
        }
    });
    let settings = json!({
        "hooks": {
            "PostToolUse": [{
                "matcher": "*",
                "hooks": [{
                    "type": "command",
                    "command": hook_command(&binary.to_string_lossy(), "claude"),
                }]
            }]
        }
    });
    vec![
        "--mcp-config".into(),
        servers.to_string(),
        "--settings".into(),
        settings.to_string(),
    ]
}

/// Keeps a Claude worker to our server alone, for `swarmyard exec --no-mcp`.
pub(crate) const CLAUDE_ONLY_OURS: &str = "--strict-mcp-config";

/// Keeps a Codex worker from the user's MCP servers, for `swarmyard exec --no-mcp`.
pub(crate) const CODEX_NO_CONFIG: &str = "--ignore-user-config";

/// Agents are switched off; the rest is the user's config.
pub(crate) const CODEX_LOCK: &[&str] = &[
    "-c",
    "agents.enabled=false",
    // This feature would win over the setting above.
    "--disable",
    "multi_agent_v2",
    // The prompt already contains the project's instructions.
    "-c",
    "project_doc_max_bytes=0",
];

/// Its own language server for each worker, not one that others share.
pub(crate) const AGY_LOCK: &[&str] = &["--no-server"];

/// Disable imported hooks and servers and managed MCP discovery.
pub(super) const GROK_OFF: &[&str] = &[
    "GROK_CLAUDE_HOOKS_ENABLED",
    "GROK_CLAUDE_MCPS_ENABLED",
    "GROK_CURSOR_HOOKS_ENABLED",
    "GROK_CURSOR_MCPS_ENABLED",
    "GROK_MANAGED_MCPS_ENABLED",
    "GROK_MANAGED_MCP_GATEWAY_TOOLS_ENABLED",
];

/// agy has no list of allowed tools. A hook refuses these.
pub(crate) const AGY_AGENT_TOOLS: &str = "^(invoke_subagent|define_subagent|manage_subagents|browser_subagent|run_workflow|schedule|swarm)$";

/// Any file and any website. agy usually asks before it opens a website, also
/// for a command in its sandbox, and nobody is there to answer. The user's own rules
/// to deny or ask win over these.
const AGY_READS: [&str; 2] = ["read_file(*)", "read_url(*)"];

/// agy's settings for one worker: only rules. The mode, the sandbox and access to
/// other folders stay as the user has them. One refused call ends the whole worker,
/// so a fence of ours would cost its work.
pub(crate) fn agy_settings(rules: &AgyRules) -> Value {
    let AgyRules { allow, ask, deny } = rules;
    let allow: Vec<&str> = (AGY_READS.into_iter())
        .chain(allow.iter().map(String::as_str))
        .collect();
    json!({
        "permissions": { "allow": allow, "ask": ask, "deny": deny },
    })
}

/// The folders of a project from which agy takes hooks, plugins and servers.
pub(crate) const AGY_PROJECT_DIRS: &[&str] = &[".agents", "_agents", ".agent", "_agent"];

/// agy's rules that refuse every MCP server except ours. It knows no "all
/// others", so each one is named, with and without the name of its plugin.
/// `folders` are all that agy opens.
pub(crate) fn agy_other_servers(
    home: &Path,
    folders: &[&Path],
) -> Result<Vec<String>, RunnerError> {
    let mut roots = vec![home.join(".gemini/config")];
    for folder in folders {
        roots.extend(AGY_PROJECT_DIRS.iter().map(|dir| folder.join(dir)));
    }
    let mut servers = BTreeSet::new();
    for root in roots {
        servers.extend(agy_servers(&root.join("mcp_config.json"))?);
        let Ok(plugins) = fs::read_dir(root.join("plugins")) else {
            continue;
        };
        for plugin in plugins.flatten() {
            let name = plugin.file_name().to_string_lossy().into_owned();
            for server in agy_servers(&plugin.path().join("mcp_config.json"))? {
                servers.insert(format!("{name}_{server}"));
                servers.insert(server);
            }
        }
    }
    for ours in ["swarmyard", "swarmyard_swarmyard"] {
        servers.remove(ours);
    }
    Ok(servers.iter().map(|s| format!("mcp({s}/*)")).collect())
}

fn agy_servers(path: &Path) -> Result<Vec<String>, RunnerError> {
    let raw = match fs::read(path) {
        Ok(raw) => raw,
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(Vec::new());
        }
        Err(e) => return Err(unreadable(path, &e.to_string())),
    };
    // agy itself creates it empty.
    if raw.trim_ascii().is_empty() {
        return Ok(Vec::new());
    }
    let config: Value =
        serde_json::from_slice(&raw).map_err(|e| unreadable(path, &e.to_string()))?;
    Ok(config["mcpServers"]
        .as_object()
        .map(|servers| servers.keys().cloned().collect())
        .unwrap_or_default())
}

fn unreadable(path: &Path, why: &str) -> RunnerError {
    RunnerError::Invalid(format!(
        "cannot switch off agy's other MCP servers: read {}: {why}",
        path.display()
    ))
}

pub(crate) fn home_dir() -> Result<PathBuf, RunnerError> {
    std::env::home_dir()
        .filter(|home| home.is_absolute())
        .ok_or_else(|| RunnerError::Invalid("no home folder".into()))
}

const CLAUDE_SESSION: &[&str] = &[
    "CLAUDECODE",
    "CLAUDE_PID",
    "CLAUDE_EFFORT",
    "CLAUDE_ENV_FILE",
    "CLAUDE_PROJECT_DIR",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_EXECPATH",
    "CLAUDE_CODE_SSE_PORT",
    "CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS",
    "CLAUDE_CODE_STARTER_READS_FOLDER_SETTINGS",
];

/// What `swarmyard exec` takes away from the user's own environment: variables
/// that bill an API account, that point git somewhere else, and that connect a
/// program to the Claude session it was started from, one of which is a token.
/// Workers, swarm workers and checks keep the rest.
pub(crate) fn exec_env_removals() -> Vec<String> {
    const PREFIXES: &[&str] = &[
        "GIT_",
        "CLAUDE_CODE_MESSAGING_",
        "CLAUDE_CODE_SESSION_",
        "CLAUDE_CODE_CHILD_",
    ];
    let mut out = super::paid_api_env();
    out.extend(CLAUDE_SESSION.iter().map(|k| (*k).to_string()));
    out.extend(
        std::env::vars_os()
            .filter_map(|(key, _)| key.into_string().ok())
            .filter(|key| PREFIXES.iter().any(|prefix| key.starts_with(prefix))),
    );
    out.sort();
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_claude_worker_gets_our_server_and_hook_and_keeps_the_users() {
        let lock = claude_lock(Path::new("/opt/pace yard"));
        assert!(
            !lock
                .iter()
                .any(|a| a == "--restricted" || a == CLAUDE_ONLY_OURS)
        );
        let servers: Value = serde_json::from_str(&lock[1]).unwrap();
        assert_eq!(servers["mcpServers"].as_object().unwrap().len(), 1);
        let settings: Value = serde_json::from_str(&lock[3]).unwrap();
        assert!(settings.get("sandbox").is_none() && settings.get("permissions").is_none());
        assert_eq!(
            settings["hooks"]["PostToolUse"][0]["hooks"][0]["command"],
            "'/opt/pace yard' hook claude"
        );
    }

    #[test]
    fn agy_loses_every_other_server_wherever_it_is_configured() {
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let write = |path: PathBuf, text: &str| {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        };
        let added = tempfile::tempdir().unwrap();
        let deny = || agy_other_servers(home.path(), &[project.path(), added.path()]);
        assert!(deny().unwrap().is_empty());

        let config = home.path().join(".gemini/config");
        write(
            config.join("mcp_config.json"),
            r#"{"mcpServers":{"swarmyard":{},"mail":{}}}"#,
        );
        write(
            config.join("plugins/shop/mcp_config.json"),
            r#"{"mcpServers":{"pay":{}}}"#,
        );
        write(config.join("plugins/notes.txt"), "not a plugin");
        write(
            added.path().join("_agents/mcp_config.json"),
            r#"{"mcpServers":{"local":{}}}"#,
        );
        write(
            project
                .path()
                .join(".agents/plugins/swarmyard/mcp_config.json"),
            r#"{"mcpServers":{"swarmyard":{}}}"#,
        );
        assert_eq!(
            deny().unwrap(),
            [
                "mcp(local/*)",
                "mcp(mail/*)",
                "mcp(pay/*)",
                "mcp(shop_pay/*)"
            ]
        );

        write(config.join("mcp_config.json"), "");
        assert!(!deny().unwrap().contains(&"mcp(mail/*)".to_string()));
        write(config.join("mcp_config.json"), "{ not json");
        assert!(deny().unwrap_err().to_string().contains("mcp_config.json"));
    }
}

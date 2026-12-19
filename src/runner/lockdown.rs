//! What a worker never gets, for `swarmyard exec` and for swarms alike: agents of
//! its own, the user's hooks and settings, and commands outside the CLI's sandbox.
//! A swarm's worker does not get the user's other MCP servers either; for `exec`,
//! [`user_mcp`](super::user_mcp) adds those the user has allowed.
//!
//! Started plainly, each CLI hands a worker everything the user has set up,
//! such as sending mail or placing orders. So nothing here relies on defaults.

use crate::runner::reach::CLAUDE_SIGN_IN;
use crate::runner::user_mcp::ClaudeServers;
use crate::runner::{RunnerError, hook_command};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

pub(crate) const CLAUDE_READ_TOOLS: &[&str] = &["Read", "Grep", "Glob"];
pub(crate) const CLAUDE_EDIT_TOOLS: &[&str] = &["Edit", "Write", "NotebookEdit"];
pub(crate) const CLAUDE_WEB_TOOLS: &[&str] = &["WebFetch", "WebSearch"];

pub(crate) fn is_claude_worker_tool(name: &str) -> bool {
    // These last ones only for a worker whose caller names them.
    [
        CLAUDE_READ_TOOLS,
        CLAUDE_EDIT_TOOLS,
        CLAUDE_WEB_TOOLS,
        &["Bash"],
    ]
    .iter()
    .any(|list| list.contains(&name))
}

/// `--restricted` drops the user's settings, hooks and plugins, but keeps
/// agents unless `--tools` leaves them out. The caller adds that list.
/// `commands` is for a worker that runs some: the files they can reach, when
/// that is not left to Claude.
pub(crate) fn claude_lock(
    binary: &Path,
    commands: Option<Option<Value>>,
    user: Option<&ClaudeServers>,
) -> Vec<String> {
    let servers = json!({
        "mcpServers": {
            "swarmyard": { "command": binary.to_string_lossy(), "args": ["serve"] }
        }
    });
    let mut settings = json!({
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
    if let Some(files) = commands {
        settings["sandbox"] = json!({
            "enabled": true,
            // Without these, Claude runs a command unprotected when the
            // sandbox is missing or when the model asks for it.
            "failIfUnavailable": true,
            "allowUnsandboxedCommands": false,
            // The list of allowed commands still counts.
            "autoAllowBashIfSandboxed": false,
            "credentials": { "envVars": [{ "name": CLAUDE_SIGN_IN, "mode": "deny" }] },
        });
        if let Some(files) = files {
            settings["sandbox"]["filesystem"] = files;
        }
    }
    let mut lock = vec![
        "--restricted".into(),
        "--strict-mcp-config".into(),
        "--mcp-config".into(),
        servers.to_string(),
    ];
    if let Some(user) = user {
        settings["permissions"] = user.permissions.clone();
        lock.push(user.file().to_string_lossy().into());
    }
    lock.extend(["--settings".into(), settings.to_string()]);
    lock
}

/// Also keeps a trusted project's own MCP servers from starting.
pub(crate) const CODEX_NO_CONFIG: &str = "--ignore-user-config";

/// What commands can reach is not here, nor whether the user's config is read:
/// each caller must choose it.
pub(crate) const CODEX_LOCK: &[&str] = &[
    // Saved rules may allow commands outside the sandbox.
    "--ignore-rules",
    "-c",
    "agents.enabled=false",
    // This feature would win over the setting above.
    "--disable",
    "multi_agent_v2",
    "-c",
    "features.apps=false",
    "-c",
    "features.plugins=false",
    "-c",
    r#"approval_policy="never""#,
    // The prompt already contains the project's instructions.
    "-c",
    "project_doc_max_bytes=0",
];

pub(crate) const AGY_LOCK: &[&str] = &["--sandbox", "--no-server"];

/// agy has no list of allowed tools. A hook refuses these.
pub(crate) const AGY_AGENT_TOOLS: &str = "^(invoke_subagent|define_subagent|manage_subagents|browser_subagent|run_workflow|schedule|swarm)$";

/// What the same hook refuses to a swarm worker as well. A browser has the
/// user's logins. For searching, agy has no permission that a rule could name.
pub(crate) fn agy_refused_tools(web: bool) -> String {
    let no_web = if web {
        ""
    } else {
        "|^(search_web|read_url_content)$"
    };
    format!("{AGY_AGENT_TOOLS}|browser|^search_marketplace${no_web}")
}

/// What agy calls it when it asks before it leaves its folder. Nobody is there to
/// answer, so it does not leave.
pub(crate) const AGY_PERMISSION_MODE: &str = "request-review";

/// agy's settings for one worker. Without the first one, or with the user's own
/// value, its file tool writes anywhere in the home folder, sandbox or not.
/// Commands can still write to temporary folders.
pub(crate) fn agy_settings(allow: &[String], deny: &[String]) -> Value {
    json!({
        "allowNonWorkspaceAccess": false,
        "permissions": { "allow": allow, "deny": deny },
    })
}

/// The same for a worker that must stay in its folder. With the user's own
/// `always-proceed`, or in its automatic mode, agy reads the whole home folder.
pub(crate) fn agy_confined_settings(allow: &[String], deny: &[String]) -> Value {
    let mut settings = agy_settings(allow, deny);
    settings["toolPermission"] = AGY_PERMISSION_MODE.into();
    settings["agentMode"] = "".into();
    settings
}

/// The folders of a project from which agy takes hooks, plugins and servers.
pub(crate) const AGY_PROJECT_DIRS: &[&str] = &[".agents", "_agents", ".agent", "_agent"];
/// The files it reads as instructions. No setting keeps it from that.
pub(crate) const AGY_INSTRUCTIONS: &[&str] = &["AGENTS.md", "GEMINI.md"];

/// agy's rules that refuse every MCP server except ours and the `allowed` ones. It
/// knows no "all others", so each one is named, with and without the name of its
/// plugin.
pub(crate) fn agy_other_servers(
    home: &Path,
    project: &Path,
    allowed: &[String],
) -> Result<Vec<String>, RunnerError> {
    let is_allowed = |name: &String| allowed.contains(name);
    let mut roots = vec![home.join(".gemini/config")];
    roots.extend(AGY_PROJECT_DIRS.iter().map(|dir| project.join(dir)));
    let mut servers = BTreeSet::new();
    for root in roots {
        let named = agy_servers(&root.join("mcp_config.json"))?;
        servers.extend(named.into_iter().filter(|name| !is_allowed(name)));
        let Ok(plugins) = fs::read_dir(root.join("plugins")) else {
            continue;
        };
        for plugin in plugins.flatten() {
            let name = plugin.file_name().to_string_lossy().into_owned();
            for server in agy_servers(&plugin.path().join("mcp_config.json"))? {
                let names = [format!("{name}_{server}"), server];
                if !names.iter().any(is_allowed) {
                    servers.extend(names);
                }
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
/// Such a worker runs in the user's folder and may need the rest. A swarm's
/// workers get a list of their own: [`environment`](super::reach::environment).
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
    fn claude_commands_run_only_in_the_sandbox() {
        let settings = |commands| -> Value {
            let lock = claude_lock(Path::new("/opt/pace yard"), commands, None);
            assert_eq!(lock[..2], ["--restricted", "--strict-mcp-config"]);
            let servers: Value = serde_json::from_str(&lock[3]).unwrap();
            assert_eq!(servers["mcpServers"].as_object().unwrap().len(), 1);
            serde_json::from_str(&lock[5]).unwrap()
        };
        let plain = settings(None);
        assert!(plain.get("sandbox").is_none());
        assert_eq!(
            plain["hooks"]["PostToolUse"][0]["hooks"][0]["command"],
            "'/opt/pace yard' hook claude"
        );
        let locked = settings(Some(Some(json!({ "denyRead": ["/Users"] }))));
        assert_eq!(
            locked["sandbox"],
            json!({
                "enabled": true,
                "failIfUnavailable": true,
                "allowUnsandboxedCommands": false,
                "autoAllowBashIfSandboxed": false,
                "credentials": {
                    "envVars": [{ "name": "CLAUDE_CODE_OAUTH_TOKEN", "mode": "deny" }]
                },
                "filesystem": { "denyRead": ["/Users"] },
            })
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
        let deny = || agy_other_servers(home.path(), project.path(), &[]);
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
            project.path().join("_agents/mcp_config.json"),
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

        let some = ["mail", "shop_pay"].map(String::from);
        assert_eq!(
            agy_other_servers(home.path(), project.path(), &some).unwrap(),
            ["mcp(local/*)"]
        );

        write(config.join("mcp_config.json"), "");
        assert!(!deny().unwrap().contains(&"mcp(mail/*)".to_string()));
        write(config.join("mcp_config.json"), "{ not json");
        assert!(deny().unwrap_err().to_string().contains("mcp_config.json"));
    }
}

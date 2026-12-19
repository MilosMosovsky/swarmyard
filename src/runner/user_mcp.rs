//! The user's own MCP servers for a worker started with `swarmyard exec`.
//!
//! Nobody is there to approve a call, so the rules the user has set in each CLI
//! decide. Claude and agy get only servers that such a rule allows, in whole or
//! in part. Codex decides by itself: it refuses what it would have to ask for.

use crate::git::Git;
use crate::runner::{RunnerError, TempDir};
use serde_json::{Map, Value, json};
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

/// Takes the place of `--ignore-user-config`: the config is read for its servers,
/// but must not give a worker more than it had without it.
pub(crate) const CODEX_USER_CONFIG: &[&str] = &[
    "-c",
    "notify=[]",
    "-c",
    "sandbox_workspace_write.network_access=false",
    "-c",
    "sandbox_workspace_write.writable_roots=[]",
];

/// The hooks the user has trusted in Codex, for a launch that takes it back.
pub(crate) fn codex_hooks(codex_home: &Path) -> Result<Vec<String>, RunnerError> {
    let path = codex_home.join("config.toml");
    let fail = |why: String| {
        RunnerError::Invalid(format!(
            "read {}: {why} (--no-mcp runs without it)",
            path.display()
        ))
    };
    let raw = match fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(fail(e.to_string())),
    };
    let config: toml::Table = raw
        .parse()
        .map_err(|e: toml::de::Error| fail(e.message().into()))?;
    let state = config.get("hooks").and_then(|hooks| hooks.get("state"));
    let state = state.and_then(|state| state.as_table());
    Ok(state
        .map(|s| s.keys().cloned().collect())
        .unwrap_or_default())
}

const FILES: &str = "mcp-";

/// What Claude gets besides our own server. The file can hold keys, so it is
/// private, not part of the command line, and gone when this is dropped.
pub(crate) struct ClaudeServers {
    dir: TempDir,
    pub(crate) permissions: Value,
}

impl ClaudeServers {
    pub(crate) fn file(&self) -> PathBuf {
        self.dir.path().join("servers.json")
    }
}

/// Where Claude keeps its settings and its list of servers.
pub(crate) struct ClaudeHome {
    settings: PathBuf,
    state: PathBuf,
}

impl ClaudeHome {
    pub(crate) fn new(home: &Path, config_dir: Option<PathBuf>) -> Self {
        match config_dir.filter(|dir| !dir.as_os_str().is_empty()) {
            Some(dir) => Self {
                settings: dir.join("settings.json"),
                state: dir.join(".claude.json"),
            },
            None => Self {
                settings: home.join(".claude/settings.json"),
                state: home.join(".claude.json"),
            },
        }
    }
}

fn read_json(path: &Path) -> Result<Value, RunnerError> {
    let fail = |why: String| {
        RunnerError::Invalid(format!(
            "read your MCP setup from {}: {why} (--no-mcp runs without it)",
            path.display()
        ))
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

/// The rules for servers other than ours, whose rules the launch itself sets.
fn mcp_rules<'a>(settings: &'a Value, list: &str) -> impl Iterator<Item = &'a str> {
    strings(&settings["permissions"][list]).filter(|rule| {
        rule.starts_with("mcp__")
            && *rule != "mcp__swarmyard"
            && !rule.starts_with("mcp__swarmyard__")
    })
}

/// Claude's name for a server in a rule.
fn rule_name(server: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    let name: String = server
        .chars()
        .map(|c| if plain(c) { c } else { '_' })
        .collect();
    format!("mcp__{name}")
}

fn add_servers(into: &mut Map<String, Value>, from: &Value, wanted: impl Fn(&str) -> bool) {
    for (name, server) in from.as_object().into_iter().flatten() {
        if wanted(name) {
            into.insert(name.clone(), server.clone());
        }
    }
}

/// The servers and rules of the user for a worker in `dir`, or nothing when no
/// server is allowed.
pub(crate) fn claude_servers(
    home: &ClaudeHome,
    dir: &Path,
    state_dir: &Path,
) -> Result<Option<ClaudeServers>, RunnerError> {
    let dir = fs::canonicalize(dir)?;
    let top = Git::discover(&dir)
        .ok()
        .and_then(|repo| fs::canonicalize(repo.work_tree()).ok())
        .unwrap_or_else(|| dir.clone());
    let state = read_json(&home.state)?;
    let project = dir
        .ancestors()
        .take_while(|folder| folder.starts_with(&top))
        .find_map(|folder| state["projects"].get(folder.to_string_lossy().as_ref()))
        .unwrap_or(&Value::Null);

    let user = read_json(&home.settings)?;
    let shared = read_json(&top.join(".claude/settings.json"))?;
    let local = read_json(&top.join(".claude/settings.local.json"))?;
    // A project may forbid, but it may allow only once the user trusts it.
    let trusted = project["hasTrustDialogAccepted"] == true;
    let all = [&user, &shared, &local];
    let allowing = if trusted { &all[..] } else { &all[..1] };

    let rules = |from: &[&Value], list: &str| -> Vec<String> {
        from.iter()
            .flat_map(|settings| mcp_rules(settings, list))
            .map(String::from)
            .collect()
    };
    let allow = rules(allowing, "allow");

    let mut found = Map::new();
    add_servers(&mut found, &state["mcpServers"], |_| true);
    if trusted {
        // The project's own servers each need the user's yes as well.
        let every = [&user, &local]
            .iter()
            .any(|s| s["enableAllProjectMcpServers"] == true);
        let named = |name: &str, list: &str| {
            [project, &user, &local]
                .iter()
                .any(|from| strings(&from[list]).any(|n| n == name))
        };
        let file = read_json(&top.join(".mcp.json"))?;
        add_servers(&mut found, &file["mcpServers"], |name| {
            (every || named(name, "enabledMcpjsonServers"))
                && !named(name, "disabledMcpjsonServers")
        });
    }
    add_servers(&mut found, &project["mcpServers"], |_| true);

    found.retain(|name, _| {
        let rule = rule_name(name);
        let tools = format!("{rule}__");
        name != "swarmyard"
            && !strings(&project["disabledMcpServers"]).any(|n| n == name)
            && allow.iter().any(|r| *r == rule || r.starts_with(&tools))
    });
    if found.is_empty() {
        return Ok(None);
    }

    remove_leftovers(state_dir);
    let servers = ClaudeServers {
        dir: TempDir::new_in(state_dir, FILES)?,
        permissions: json!({
            "allow": allow,
            "ask": rules(&all, "ask"),
            "deny": rules(&all, "deny"),
        }),
    };
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(servers.file())?
        .write_all(json!({ "mcpServers": found }).to_string().as_bytes())?;
    Ok(Some(servers))
}

/// A launch that was killed could not remove its file. Claude reads it only when
/// it starts.
fn remove_leftovers(state_dir: &Path) {
    let old = |entry: &fs::DirEntry| {
        let modified = entry.metadata().and_then(|m| m.modified()).ok()?;
        let age = SystemTime::now().duration_since(modified).ok()?;
        Some(age > Duration::from_secs(3600))
    };
    for entry in fs::read_dir(state_dir).into_iter().flatten().flatten() {
        if entry.file_name().to_string_lossy().starts_with(FILES) && old(&entry) == Some(true) {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

/// The user's agy rules for MCP servers other than ours. A worker gets settings
/// of its own, so these have to be handed over.
#[derive(Default)]
pub(crate) struct AgyRules {
    pub(crate) allow: Vec<String>,
    pub(crate) deny: Vec<String>,
}

fn agy_rule_server(rule: &str) -> Option<&str> {
    static RULE: OnceLock<regex::Regex> = OnceLock::new();
    let pattern =
        RULE.get_or_init(|| regex::Regex::new(r"^mcp\(([^/)]+)/[^)]+\)$").expect("valid rule"));
    let server = pattern.captures(rule)?.get(1)?.as_str();
    (!matches!(server, "swarmyard" | "swarmyard_swarmyard")).then_some(server)
}

impl AgyRules {
    pub(crate) fn of_user(home: &Path) -> Result<Self, RunnerError> {
        let settings = read_json(&home.join(crate::install::AGY_SETTINGS))?;
        let rules = |list: &str| {
            strings(&settings["permissions"][list])
                .filter(|rule| agy_rule_server(rule).is_some())
                .map(String::from)
                .collect()
        };
        Ok(Self {
            allow: rules("allow"),
            deny: rules("deny"),
        })
    }

    /// The servers allowed in whole or in part.
    pub(crate) fn servers(&self) -> Vec<String> {
        let servers = self.allow.iter().filter_map(|rule| agy_rule_server(rule));
        servers.map(String::from).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: PathBuf, value: Value) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, value.to_string()).unwrap();
    }

    struct Setup {
        home: tempfile::TempDir,
        project: tempfile::TempDir,
        state: tempfile::TempDir,
    }

    impl Setup {
        fn new(trusted: bool) -> Self {
            let new = || tempfile::tempdir().unwrap();
            let setup = Self {
                home: new(),
                project: new(),
                state: new(),
            };
            let project = fs::canonicalize(setup.project.path()).unwrap();
            write(
                setup.home.path().join(".claude.json"),
                json!({
                    "mcpServers": {
                        "swarmyard": {}, "docs": { "env": { "KEY": "secret" } },
                        "my mail": {}, "trade": {}, "docs2": {}
                    },
                    "projects": { project.to_string_lossy(): {
                        "hasTrustDialogAccepted": trusted,
                        "mcpServers": { "own": {} },
                        "enabledMcpjsonServers": ["shared"],
                    }}
                }),
            );
            write(
                setup.project.path().join(".mcp.json"),
                json!({ "mcpServers": { "shared": {}, "unasked": {} } }),
            );
            setup
        }

        fn user(&self, permissions: Value) {
            let path = self.home.path().join(".claude/settings.json");
            write(path, json!({ "permissions": permissions }));
        }

        fn local(&self, permissions: Value) {
            let path = self.project.path().join(".claude/settings.local.json");
            write(path, json!({ "permissions": permissions }));
        }

        fn get(&self) -> Option<ClaudeServers> {
            let home = ClaudeHome::new(self.home.path(), None);
            claude_servers(&home, self.project.path(), self.state.path()).unwrap()
        }

        fn names(&self) -> Vec<String> {
            let Some(got) = self.get() else { return vec![] };
            let file: Value = serde_json::from_slice(&fs::read(got.file()).unwrap()).unwrap();
            let mut names: Vec<_> = file["mcpServers"]
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect();
            names.sort();
            names
        }
    }

    #[test]
    fn claude_gets_only_the_servers_a_rule_allows() {
        let setup = Setup::new(true);
        assert!(setup.get().is_none(), "no rule, no server");
        setup.user(json!({ "allow": ["Bash(ls)", "mcp__swarmyard__plan"] }));
        assert!(setup.get().is_none());
        setup.user(json!({
            "allow": ["mcp__docs", "mcp__my_mail__read", "Read"],
            "ask": ["mcp__docs__write", "Bash"],
            "deny": ["mcp__docs__wipe", "mcp__swarmyard__join"],
        }));
        assert_eq!(setup.names(), ["docs", "my mail"]);
        assert_eq!(
            setup.get().unwrap().permissions,
            json!({
                "allow": ["mcp__docs", "mcp__my_mail__read"],
                "ask": ["mcp__docs__write"],
                "deny": ["mcp__docs__wipe"],
            })
        );
    }

    #[test]
    fn a_project_allows_servers_only_once_it_is_trusted() {
        let rules = json!({
            "allow": ["mcp__trade", "mcp__own", "mcp__shared", "mcp__unasked"],
            "deny": ["mcp__docs__wipe"],
        });
        let setup = Setup::new(false);
        setup.local(rules.clone());
        assert!(setup.get().is_none());
        setup.user(json!({ "allow": ["mcp__docs", "mcp__shared"] }));
        assert_eq!(setup.names(), ["docs"]);
        assert_eq!(
            setup.get().unwrap().permissions["deny"],
            json!(["mcp__docs__wipe"])
        );

        let setup = Setup::new(true);
        setup.local(rules);
        assert_eq!(setup.names(), ["own", "shared", "trade"]);
    }

    #[test]
    fn the_file_with_keys_is_private_and_does_not_stay() {
        let setup = Setup::new(false);
        setup.user(json!({ "allow": ["mcp__docs"] }));
        let got = setup.get().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(got.file()).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert!(!got.permissions.to_string().contains("secret"));
        drop(got);
        assert_eq!(fs::read_dir(setup.state.path()).unwrap().count(), 0);

        // One of a launch that was killed.
        let left = setup.state.path().join("mcp-left");
        fs::create_dir(&left).unwrap();
        let long_ago = SystemTime::now() - Duration::from_secs(7200);
        fs::File::open(&left)
            .unwrap()
            .set_modified(long_ago)
            .unwrap();
        let _now = setup.get().unwrap();
        assert!(!left.exists());
    }

    #[test]
    fn unreadable_rules_stop_the_launch() {
        let setup = Setup::new(false);
        fs::create_dir(setup.home.path().join(".claude")).unwrap();
        fs::write(setup.home.path().join(".claude/settings.json"), "{ no").unwrap();
        let home = ClaudeHome::new(setup.home.path(), None);
        let err = claude_servers(&home, setup.project.path(), setup.state.path());
        assert!(err.err().unwrap().to_string().contains("--no-mcp"));
    }

    #[test]
    fn agy_allows_the_servers_its_rules_name() {
        let home = tempfile::tempdir().unwrap();
        assert!(AgyRules::of_user(home.path()).unwrap().allow.is_empty());
        write(
            home.path().join(crate::install::AGY_SETTINGS),
            json!({ "permissions": {
                "allow": ["mcp(mail/read)", "mcp(docs/*)", "command(ls)", "mcp(swarmyard/plan)"],
                "deny": ["mcp(docs/wipe)", "command(rm)"],
            }}),
        );
        let rules = AgyRules::of_user(home.path()).unwrap();
        assert_eq!(rules.allow, ["mcp(mail/read)", "mcp(docs/*)"]);
        assert_eq!(rules.deny, ["mcp(docs/wipe)"]);
        assert_eq!(rules.servers(), ["mail", "docs"]);
    }
}

//! The user's own MCP servers for a worker started with `swarmyard exec`.
//!
//! It gets all of them, and the user's own settings in each CLI decide what it may
//! call, as in a session without anybody to ask. Nothing here allows or forbids a
//! server by itself.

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

/// What a launch needs to know from the user's Codex config.
#[derive(Default)]
pub(crate) struct CodexUser {
    /// The hooks the user has trusted, for a launch that takes it back.
    pub(crate) hooks: Vec<String>,
    /// Servers whose tools run without asking. With "never ask" and full access
    /// Codex approves every tool, but a worker has a sandbox, and then Codex would
    /// refuse them.
    approved: Vec<String>,
}

impl CodexUser {
    pub(crate) fn read(codex_home: &Path) -> Result<Self, RunnerError> {
        let path = codex_home.join("config.toml");
        let fail = |why: String| {
            RunnerError::Invalid(format!(
                "read {}: {why} (--no-mcp runs without it)",
                path.display()
            ))
        };
        let raw = match fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(fail(e.to_string())),
        };
        let config: toml::Table = raw
            .parse()
            .map_err(|e: toml::de::Error| fail(e.message().into()))?;
        let is = |key: &str, want: &str| config.get(key).and_then(|v| v.as_str()) == Some(want);
        let never_asks = is("approval_policy", "never") && is("sandbox_mode", "danger-full-access");
        let state = config.get("hooks").and_then(|hooks| hooks.get("state"));
        let servers = config.get("mcp_servers");
        let keys = |table: Option<&toml::Value>, wanted: &dyn Fn(&str, &toml::Value) -> bool| {
            let table = table.and_then(|t| t.as_table()).into_iter().flatten();
            table
                .filter(|(name, value)| wanted(name, value))
                .map(|(name, _)| name.clone())
                .collect::<Vec<_>>()
        };
        Ok(Self {
            hooks: keys(state, &|_, _| true),
            approved: keys(servers, &|name, server| {
                never_asks
                    && name != "swarmyard"
                    && server.get("default_tools_approval_mode").is_none()
            }),
        })
    }

    pub(crate) fn args(&self) -> Vec<String> {
        let mut args: Vec<String> = CODEX_USER_CONFIG.iter().map(|s| (*s).into()).collect();
        if !self.approved.is_empty() {
            let approve = |name: &String| {
                format!(
                    "{}={{default_tools_approval_mode=\"approve\"}}",
                    json!(name)
                )
            };
            let servers: Vec<String> = self.approved.iter().map(approve).collect();
            args.extend([
                "-c".into(),
                format!("mcp_servers={{{}}}", servers.join(",")),
            ]);
        }
        args
    }
}

const FILES: &str = "mcp-";

/// What Claude gets besides our own server. The file can hold keys, so it is
/// private, not part of the command line, and gone when this is dropped.
pub(crate) struct ClaudeServers {
    dir: TempDir,
    /// The user's permission settings, as far as they are about servers.
    pub(crate) settings: Map<String, Value>,
    /// Whether the user's Claude decides by itself instead of asking.
    pub(crate) auto: bool,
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

/// The servers and rules of the user for a worker in `dir`, or nothing when there
/// is no server.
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
    let mut allow = rules(allowing, "allow");
    let mode = allowing
        .iter()
        .rev()
        .find_map(|settings| settings["permissions"]["defaultMode"].as_str());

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
        name != "swarmyard" && !strings(&project["disabledMcpServers"]).any(|n| n == name)
    });
    if found.is_empty() {
        return Ok(None);
    }

    // A worker must not bypass its other permissions, so this says it for servers.
    if mode == Some("bypassPermissions") {
        allow.extend(found.keys().map(|name| rule_name(name)));
    }
    let permissions = json!({
        "allow": allow,
        "ask": rules(&all, "ask"),
        "deny": rules(&all, "deny"),
    });
    let mut settings = Map::from_iter([("permissions".to_string(), permissions)]);
    if let Some(rules) = user.get("autoMode") {
        settings.insert("autoMode".into(), rules.clone());
    }

    remove_leftovers(state_dir);
    let servers = ClaudeServers {
        dir: TempDir::new_in(state_dir, FILES)?,
        settings,
        auto: mode == Some("auto"),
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
    fn claude_gets_every_server_and_the_users_own_rules() {
        let setup = Setup::new(false);
        assert_eq!(setup.names(), ["docs", "docs2", "my mail", "own", "trade"]);
        let got = setup.get().unwrap();
        assert!(!got.auto);
        assert_eq!(
            got.settings["permissions"],
            json!({ "allow": [], "ask": [], "deny": [] })
        );
        setup.user(json!({
            "defaultMode": "auto",
            "allow": ["mcp__docs", "mcp__my_mail__read", "Read"],
            "ask": ["mcp__docs__write", "Bash"],
            "deny": ["mcp__docs__wipe", "mcp__swarmyard__join"],
        }));
        let got = setup.get().unwrap();
        assert!(got.auto);
        assert_eq!(
            got.settings["permissions"],
            json!({
                "allow": ["mcp__docs", "mcp__my_mail__read"],
                "ask": ["mcp__docs__write"],
                "deny": ["mcp__docs__wipe"],
            })
        );

        setup.user(json!({ "defaultMode": "bypassPermissions" }));
        let got = setup.get().unwrap();
        assert!(!got.auto);
        let allow = got.settings["permissions"]["allow"].clone();
        assert!(strings(&allow).any(|rule| rule == "mcp__my_mail"));
    }

    #[test]
    fn a_project_adds_servers_and_permissions_only_once_it_is_trusted() {
        let rules = json!({
            "defaultMode": "auto",
            "allow": ["mcp__trade"],
            "deny": ["mcp__docs__wipe"],
        });
        for trusted in [false, true] {
            let setup = Setup::new(trusted);
            setup.local(rules.clone());
            let got = setup.get().unwrap();
            assert_eq!(got.auto, trusted);
            let permissions = &got.settings["permissions"];
            assert_eq!(strings(&permissions["allow"]).count(), usize::from(trusted));
            assert_eq!(permissions["deny"], json!(["mcp__docs__wipe"]));
            let names = setup.names();
            assert_eq!(names.contains(&"shared".to_string()), trusted);
            assert!(!names.contains(&"unasked".to_string()));
        }
    }

    #[test]
    fn codex_approves_servers_only_when_the_user_is_never_asked() {
        let home = tempfile::tempdir().unwrap();
        let args = |top: &str| {
            let servers = "[mcp_servers.\"a b\"]\nurl=\"x\"\n[mcp_servers.own]\n\
                           default_tools_approval_mode=\"prompt\"\n[mcp_servers.swarmyard]\n";
            fs::write(home.path().join("config.toml"), format!("{top}\n{servers}")).unwrap();
            CodexUser::read(home.path()).unwrap().args()
        };
        let never = "approval_policy=\"never\"";
        let full = format!("{never}\nsandbox_mode=\"danger-full-access\"");
        let want = r#"mcp_servers={"a b"={default_tools_approval_mode="approve"}}"#;
        assert_eq!(args(&full).last().unwrap(), want);
        for top in [never, ""] {
            assert_eq!(args(top), CODEX_USER_CONFIG, "{top}");
        }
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
        assert!(!json!(got.settings).to_string().contains("secret"));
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
    fn agy_keeps_the_users_rules_for_servers() {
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
    }
}

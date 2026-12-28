//! Run one Grok or OpenCode turn over ACP. Write on a separate thread so a
//! full pipe cannot delay the worker deadline.

use super::RunnerError;
use super::opencode;
use super::worker::{Access, Cli, CliWorkers, LONGEST_EVENT, MAILBOX, WorkerSpec, check_command};
use crate::provider::grok::{AUTH_INFO, check_worker_account, initialize_params};
use serde_json::{Value, json};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command};
use std::sync::mpsc::{self, SyncSender};
use std::thread;
use std::time::Duration;

// Grok silently skips the server when it is called "swarmyard".
pub(super) const SERVER: &str = "swarmyard_worker";
// Limit retries when Grok ends a turn after a refused tool call.
const LONGEST_REFUSALS: u64 = 8;
const MALFORMED: &str = "unreadable ACP message";

pub(super) fn args(access: Access, refused: Vec<String>) -> Vec<String> {
    let sandbox = match access {
        Access::Read => "read-only",
        Access::Edit => "workspace",
    };
    let mut args = [
        "--no-auto-update",
        "--no-subagents",
        "--sandbox",
        sandbox,
        "--permission-mode",
        "default",
    ]
    .map(String::from)
    .to_vec();
    if access == Access::Read {
        args.extend(["--deny", "Edit", "--deny", "Write"].map(String::from));
    }
    args.extend(["--deny", "MCPTool(swarmyard__*)"].map(String::from));
    for tool in refused {
        args.extend(["--deny".into(), format!("MCPTool({SERVER}__{tool})")]);
    }
    args.extend(["agent", "--no-leader", "stdio"].map(String::from));
    args
}

// Grok discovers plugins in HOME even with compatibility servers off.
// Keep its own login in place. Native and project servers have no off
// switch in the environment overlay, so check discovery before starting ACP.
pub(super) fn command(
    base: impl Fn() -> Command,
    scratch: &Path,
    spec: &WorkerSpec,
) -> Result<Command, RunnerError> {
    let home = super::lockdown::home_dir()?.join(".grok");
    let grok = std::env::var_os("GROK_HOME")
        .filter(|s| !s.is_empty())
        .map_or_else(|| home.clone(), |path| spec.dir.join(path));
    // Fixture workers run in temporary directories, without a real sandbox.
    if !cfg!(test) {
        check_directory(&spec.dir.canonicalize()?, &home, &grok)?;
    }
    let isolated = || {
        let mut cmd = base();
        cmd.env("HOME", scratch)
            .env("TMPDIR", scratch)
            .env("GROK_HOME", &grok)
            .envs(super::lockdown::GROK_OFF.iter().map(|key| (key, "false")))
            .env_remove(crate::TOKEN_ENV)
            .env_remove(crate::DB_ENV)
            .env_remove(crate::CONFIG_ENV);
        cmd
    };
    let mut inspect = isolated();
    inspect.args(["--no-auto-update", "inspect", "--json"]);
    let report = crate::git::output_within(inspect, &[], Duration::from_secs(5))?
        .filter(|out| out.status.success())
        .and_then(|out| serde_json::from_slice::<Value>(&out.stdout).ok());
    match report.as_ref().and_then(|r| r["mcpServers"].as_array()) {
        Some(servers) if servers.is_empty() => Ok(isolated()),
        Some(_) => Err(RunnerError::Invalid(
            "Grok: disable extra MCP servers in Grok or the project before running a worker".into(),
        )),
        None => Err(RunnerError::Invalid(
            "Grok: could not check MCP servers with grok inspect".into(),
        )),
    }
}

fn check_directory(dir: &Path, home: &Path, grok: &Path) -> Result<(), RunnerError> {
    for root in [
        Path::new("/tmp"),
        Path::new("/private/tmp"),
        Path::new("/var/tmp"),
        Path::new("/private/var/tmp"),
        &std::env::temp_dir(),
        home,
        grok,
    ] {
        if dir.starts_with(root) || root.canonicalize().is_ok_and(|path| dir.starts_with(path)) {
            return Err(RunnerError::Invalid(format!(
                "Grok: choose a worktree outside {}. The sandbox allows writes there",
                root.display()
            )));
        }
    }
    Ok(())
}

enum Agent {
    Grok {
        effort: String,
        permissions: Permissions,
    },
    /// Its settings already allow all it may use, so every request is refused.
    OpenCode,
}

impl Agent {
    fn cli(&self) -> Cli {
        match self {
            Self::Grok { .. } => Cli::Grok,
            Self::OpenCode => Cli::OpenCode,
        }
    }

    /// The name under which the agent shows a mailbox tool to its model.
    fn tool(&self, tool: &str) -> String {
        match self {
            Self::Grok { .. } => format!("{SERVER}__{tool}"),
            Self::OpenCode => opencode::tool(tool),
        }
    }

    fn allows(&self, call: &Value) -> bool {
        match self {
            Self::Grok { permissions, .. } => permissions.allows(call),
            Self::OpenCode => false,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Request {
    Initialize,
    Account,
    New,
    Effort,
    Model,
    Prompt,
    Done,
}

pub(super) struct Session {
    agent: Agent,
    writer: Option<SyncSender<Value>>,
    pending: Request,
    /// The JSON-RPC id of `pending`.
    last_id: u64,
    open: Value,
    id: String,
    model: String,
    prompt: String,
    /// How often the turn went on after a refusal.
    resumed: u64,
    refused: bool,
    remaining: usize,
    text: String,
    before_tool: String,
}

impl Session {
    pub(super) fn grok(
        workers: &CliWorkers,
        spec: &WorkerSpec,
        input: &[u8],
    ) -> Result<Self, RunnerError> {
        let agent = Agent::Grok {
            effort: spec.effort.clone(),
            permissions: Permissions {
                dir: spec.dir.canonicalize()?,
                access: spec.access,
                checks: spec.checks.clone(),
            },
        };
        Self::new(agent, workers, spec, input, &allowed_commands(&spec.checks))
    }

    pub(super) fn opencode(
        workers: &CliWorkers,
        spec: &WorkerSpec,
        input: &[u8],
    ) -> Result<Self, RunnerError> {
        let mut session = Self::new(Agent::OpenCode, workers, spec, input, opencode::RULES)?;
        // The mailbox belongs to the user's Swarmyard, not to the worker's empty home.
        if let Some(env) = session.open["mcpServers"][0]["env"].as_array_mut() {
            let folders = [
                ("HOME", super::lockdown::home_dir()?),
                ("TMPDIR", std::env::temp_dir()),
            ];
            for (name, value) in folders {
                if let Some(value) = value.to_str() {
                    env.push(json!({"name": name, "value": value}));
                }
            }
        }
        Ok(session)
    }

    fn new(
        agent: Agent,
        workers: &CliWorkers,
        spec: &WorkerSpec,
        input: &[u8],
        rules: &str,
    ) -> Result<Self, RunnerError> {
        let product = agent.cli().product();
        let dir = spec.dir.canonicalize()?;
        if !dir.starts_with(spec.top.canonicalize()?) {
            return Err(RunnerError::Invalid(format!(
                "{product}: the folder is outside the worktree"
            )));
        }
        let path = |p: &Path| {
            p.to_str()
                .map(String::from)
                .ok_or_else(|| RunnerError::Invalid(format!("{product}: ACP needs UTF-8 paths")))
        };
        let server = json!({
            "name": SERVER,
            "command": path(&workers.binary)?,
            "args": ["serve"],
            "env": [
                {"name": crate::TOKEN_ENV, "value": spec.token},
                {"name": crate::DB_ENV, "value": path(&workers.db_path)?},
                {"name": crate::CONFIG_ENV, "value": path(&workers.config_path)?}
            ]
        });
        // A dispatched prompt may include a join header or name another CLI's tools.
        let names: &[&str] = match agent {
            Agent::OpenCode => &opencode::MAILBOX,
            _ => &MAILBOX,
        };
        let tools: Vec<String> = names.iter().map(|tool| agent.tool(tool)).collect();
        let tools = tools.join(", ");
        let mut prompt = String::from_utf8_lossy(input).replace(&spec.token, "self");
        prompt.push_str(&format!(
            "\nIn {product} the Swarmyard mailbox tools are {tools}. Use these names wherever \
             the task or instructions mention the mailbox. Give them `self` as the token.\n{rules}\n"
        ));
        Ok(Self {
            agent,
            writer: None,
            pending: Request::Initialize,
            last_id: 1,
            open: json!({"cwd": path(&dir)?, "mcpServers": [server]}),
            id: String::new(),
            model: spec.cli_model_id.clone(),
            prompt,
            resumed: 0,
            refused: false,
            remaining: LONGEST_EVENT,
            text: String::new(),
            before_tool: String::new(),
        })
    }

    pub(super) fn cli(&self) -> Cli {
        self.agent.cli()
    }

    fn says(&self, why: &str) -> String {
        format!("{}: {why}", self.cli().product())
    }

    pub(super) fn malformed(&self) -> String {
        self.says(MALFORMED)
    }

    pub(super) fn start(&mut self, mut stdin: ChildStdin) {
        let (tx, rx) = mpsc::sync_channel(16);
        self.writer = Some(tx);
        let init = json!({
            "jsonrpc": "2.0",
            "id": self.last_id,
            "method": "initialize",
            "params": initialize_params()
        });
        thread::spawn(move || {
            for message in std::iter::once(init).chain(rx) {
                if writeln!(stdin, "{message}").is_err() {
                    break;
                }
            }
        });
    }

    fn send(&self, message: Value) -> Result<(), String> {
        self.writer
            .as_ref()
            .expect("started before reading")
            .try_send(message)
            .map_err(|_| self.says("stopped accepting messages"))
    }

    fn request(&mut self, next: Request, method: &str, params: Value) -> Result<(), String> {
        self.pending = next;
        self.last_id += 1;
        self.send(json!({"jsonrpc":"2.0","id":self.last_id,"method":method,"params":params}))
    }

    fn prompt(&mut self, text: &str) -> Result<(), String> {
        let params = json!({"sessionId":self.id,"prompt":[{"type":"text","text":text}]});
        self.request(Request::Prompt, "session/prompt", params)
    }

    fn set_option(&mut self, next: Request, option: &str, value: &str) -> Result<(), String> {
        let params = json!({"sessionId":self.id,"configId":option,"value":value});
        self.request(next, "session/set_config_option", params)
    }

    fn open(&mut self) -> Result<(), String> {
        let params = self.open.take();
        self.request(Request::New, "session/new", params)
    }

    pub(super) fn cancel(&mut self) {
        if !self.id.is_empty() {
            let _ = self.send(json!({
                "jsonrpc": "2.0",
                "method": "session/cancel",
                "params": {"sessionId": self.id}
            }));
            // Give the agent a chance to read cancel before Watch signals its group.
            self.writer.take();
            thread::sleep(Duration::from_millis(100));
        }
    }

    pub(super) fn finished(&self) -> bool {
        self.pending == Request::Done
    }

    // Bound a stream of small chunks and notifications as well as a single long line.
    pub(super) fn count_output(&mut self, bytes: usize) -> Result<(), String> {
        self.remaining = self
            .remaining
            .checked_sub(bytes)
            .ok_or_else(|| self.says("its output is too long"))?;
        Ok(())
    }

    pub(super) fn event(&mut self, message: Value) -> Result<(), String> {
        if message["jsonrpc"] != "2.0" {
            return Err(self.malformed());
        }
        // The agent's requests have their own id space, independent of ours.
        if let Some(method) = message.get("method") {
            let params = &message["params"];
            let method = method.as_str().ok_or_else(|| self.malformed())?;
            if let Some(id) = message.get("id") {
                let reply = if method == "session/request_permission" {
                    let ours = self.pending == Request::Prompt && params["sessionId"] == self.id;
                    let allowed = ours && self.agent.allows(&params["toolCall"]);
                    self.refused |= ours && !allowed;
                    let decision = outcome(params, allowed);
                    json!({"jsonrpc":"2.0", "id":id, "result":{"outcome":decision}})
                } else {
                    json!({"jsonrpc":"2.0", "id":id, "error":{"code":-32601, "message":"Method not found"}})
                };
                return self.send(reply);
            }
            if method == "session/update"
                && self.pending == Request::Prompt
                && (params["sessionId"].as_str()).ok_or_else(|| self.malformed())? == self.id
            {
                return self
                    .update(&params["update"])
                    .ok_or_else(|| self.malformed());
            }
            return Ok(());
        }
        if let Some(error) = message.get("error") {
            let code = error["code"].as_i64().ok_or_else(|| self.malformed())?;
            let why = (error["message"].as_str()).ok_or_else(|| self.malformed())?;
            let detail = error["data"]
                .as_str()
                .or_else(|| error["data"]["message"].as_str());
            return Err(match detail {
                Some(detail) => self.says(&format!("{why} ({code}) {detail}")),
                None => self.says(&format!("{why} ({code})")),
            });
        }
        if message["id"] != self.last_id || !message["result"].is_object() {
            return Err(self.malformed());
        }
        let result = &message["result"];
        match self.pending {
            Request::Initialize => {
                if result["protocolVersion"] != 1 {
                    return Err(self.says("expected ACP protocol version 1"));
                }
                match self.agent {
                    Agent::Grok { .. } => self.request(Request::Account, AUTH_INFO, json!({})),
                    Agent::OpenCode => self.open(),
                }
            }
            Request::Account => {
                check_worker_account(result)?;
                self.open()
            }
            Request::New => {
                self.id = result["sessionId"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| self.malformed())?
                    .to_string();
                match &self.agent {
                    Agent::Grok { effort, .. } => {
                        let effort = effort.clone();
                        self.set_option(Request::Effort, "reasoning_effort", &effort)
                    }
                    Agent::OpenCode => {
                        opencode::check_model(result, &self.model).map_err(|why| self.says(why))?;
                        self.first_prompt()
                    }
                }
            }
            Request::Effort => {
                let model = self.model.clone();
                self.set_option(Request::Model, "model", &model)
            }
            Request::Model => self.first_prompt(),
            Request::Prompt => {
                let why = (result["stopReason"].as_str()).ok_or_else(|| self.malformed())?;
                if why == "cancelled"
                    && self.refused
                    && self.resumed < LONGEST_REFUSALS
                    && let Agent::Grok { permissions, .. } = &self.agent
                {
                    let edits = match permissions.access {
                        Access::Read => "",
                        Access::Edit => " You may still edit files in your folder.",
                    };
                    let text = format!(
                        "Swarmyard refused one tool call, and Grok dropped the others you sent \
                         with it. {}{edits} Repeat the dropped calls you need, go on with the \
                         task without the refused one, and say in your answer what you could not do.",
                        allowed_commands(&permissions.checks)
                    );
                    self.refused = false;
                    self.resumed += 1;
                    return self.prompt(&text);
                }
                if why != "end_turn" {
                    return Err(self.says(&format!("the turn stopped early ({why})")));
                }
                self.pending = Request::Done;
                Ok(())
            }
            Request::Done => Ok(()),
        }
    }

    fn first_prompt(&mut self) -> Result<(), String> {
        let text = std::mem::take(&mut self.prompt);
        self.prompt(&text)
    }

    /// `None` when the update is not in the form ACP has for it.
    fn update(&mut self, update: &Value) -> Option<()> {
        match update["sessionUpdate"].as_str()? {
            "agent_message_chunk" => {
                let content = &update["content"];
                if content["type"].as_str()? == "text" {
                    self.text.push_str(content["text"].as_str()?);
                }
            }
            "tool_call" => {
                let previous = std::mem::take(&mut self.text);
                if !previous.trim().is_empty() {
                    self.before_tool = previous;
                }
            }
            _ => {}
        }
        Some(())
    }

    pub(super) fn answer(&mut self, schema: bool) -> (String, Option<Value>) {
        let text = if self.text.trim().is_empty() {
            std::mem::take(&mut self.before_tool)
        } else {
            std::mem::take(&mut self.text)
        };
        let structured = if schema {
            let raw = text.trim();
            let body = raw
                .strip_prefix("```")
                .and_then(|s| s.strip_suffix("```"))
                .map(|s| s.strip_prefix("json").unwrap_or(s))
                .unwrap_or(raw);
            serde_json::from_str(body).ok()
        } else {
            None
        };
        (text, structured)
    }
}

fn allowed_commands(checks: &[String]) -> String {
    let only = "Commands that only read are allowed.";
    if checks.is_empty() {
        return format!("{only} All other commands are refused.");
    }
    let checks = checks.join("`, `");
    format!("{only} Of the other commands, only these exact ones are: `{checks}`.")
}

fn outcome(params: &Value, allowed: bool) -> Value {
    let kind = if allowed { "allow_once" } else { "reject_once" };
    let option = params["options"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|option| option["kind"] == kind)
        .and_then(|option| option["optionId"].as_str());
    match option {
        Some(id) => json!({"outcome":"selected","optionId":id}),
        None => json!({"outcome":"cancelled"}),
    }
}

struct Permissions {
    dir: PathBuf,
    access: Access,
    checks: Vec<String>,
}

impl Permissions {
    fn allows(&self, call: &Value) -> bool {
        let input = &call["rawInput"];
        match call["kind"].as_str() {
            Some("execute") => {
                let Some(command) = input["command"].as_str() else {
                    return false;
                };
                check_command(command).is_ok()
                    && self.checks.iter().any(|check| check == command)
                    && input.as_object().is_some_and(|fields| {
                        fields.keys().all(|key| {
                            matches!(
                                key.as_str(),
                                "command" | "description" | "variant" | "timeout"
                            ) || (key == "is_background" && input[key] == false)
                        })
                    })
            }
            Some("other") if input["variant"] == "UseTool" => input["tool_name"]
                .as_str()
                .and_then(|name| name.strip_prefix(SERVER)?.strip_prefix("__"))
                .is_some_and(|tool| MAILBOX.contains(&tool)),
            Some("edit") if self.access == Access::Edit => self.edit_inside(call),
            _ => false,
        }
    }

    // The title is display text. Check every target supplied with the request,
    // including the file Grok passes to the tool and any paths in the diff.
    fn edit_inside(&self, call: &Value) -> bool {
        let mut found = false;
        let mut target = |value: &Value| {
            found = true;
            value.as_str().is_some_and(|s| self.inside(s))
        };
        if let Some(raw) = call.get("rawInput").filter(|v| !v.is_null()) {
            let Some(fields) = raw.as_object() else {
                return false;
            };
            for (key, value) in fields {
                match key.as_str() {
                    "path" | "file_path" | "target_file" => {
                        if !target(value) {
                            return false;
                        }
                    }
                    "variant" | "content" | "old_string" | "new_string" | "replace_all" => {}
                    _ => return false,
                }
            }
        }
        for field in ["locations", "content"] {
            if let Some(values) = call.get(field).filter(|v| !v.is_null()) {
                let Some(values) = values.as_array() else {
                    return false;
                };
                for value in values {
                    if field == "content" && value["type"] != "diff" {
                        continue;
                    }
                    if !target(&value["path"]) {
                        return false;
                    }
                }
            }
        }
        found
    }

    fn inside(&self, name: &str) -> bool {
        if Path::new(name).file_name().is_none() || name.starts_with('~') || name.contains("://") {
            return false;
        }
        // Strip a trailing slash or dot so symlink_metadata checks the link itself.
        let path: PathBuf = self.dir.join(name).components().collect();
        // A new file has no canonical path yet. Walk back only over missing
        // components. A dangling symlink exists and must fail canonicalization.
        let mut ancestor = path.as_path();
        loop {
            match ancestor.symlink_metadata() {
                Ok(_) => {
                    return ancestor
                        .canonicalize()
                        .is_ok_and(|p| p.starts_with(&self.dir));
                }
                Err(e) if e.kind() == ErrorKind::NotFound && ancestor.file_name().is_some() => {
                    let Some(parent) = ancestor.parent() else {
                        return false;
                    };
                    ancestor = parent;
                }
                Err(_) => return false,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    #[test]
    fn only_a_planned_command_can_get_one_approval() {
        let mut policy = Permissions {
            dir: "/work".into(),
            access: Access::Read,
            checks: vec!["cargo test".into()],
        };
        let request = |command: &str| {
            json!({
                "toolCall":{"kind":"execute","title":"cargo test","rawInput":{"command":command}},
                "options":[
                    {"optionId":"forever","kind":"allow_always"},
                    {"optionId":"once","kind":"allow_once"},
                    {"optionId":"no","kind":"reject_once"}
                ]
            })
        };
        let answer = |policy: &Permissions, params: &Value| {
            outcome(params, policy.allows(&params["toolCall"]))
        };
        let mut planned = request("cargo test");
        // Grok adds this to every command.
        planned["toolCall"]["rawInput"]["is_background"] = json!(false);
        assert_eq!(answer(&policy, &planned)["optionId"], "once");
        let mut background = planned.clone();
        background["toolCall"]["rawInput"]["is_background"] = json!(true);
        assert_eq!(answer(&policy, &background)["optionId"], "no");
        for other in [
            "cargo test --all",
            "cargo test; echo surprise",
            "git status",
        ] {
            assert_eq!(answer(&policy, &request(other))["optionId"], "no");
        }
        let mut changed = planned.clone();
        changed["toolCall"]["rawInput"]["cwd"] = json!("/other");
        assert_eq!(answer(&policy, &changed)["optionId"], "no");
        changed["toolCall"] = json!({"title":"cargo test","kind":"execute"});
        assert_eq!(answer(&policy, &changed)["optionId"], "no");
        planned["options"] = json!([{"optionId":"forever","kind":"allow_always"}]);
        assert_eq!(answer(&policy, &planned)["outcome"], "cancelled");
        policy.checks.clear();
        assert_eq!(answer(&policy, &request("cargo test"))["optionId"], "no");
    }

    #[test]
    fn a_worker_may_use_its_mailbox_and_no_other_tool() {
        for access in [Access::Read, Access::Edit] {
            let policy = Permissions {
                dir: "/work".into(),
                access,
                checks: vec![],
            };
            let call = |name: &str| {
                policy.allows(&json!({"kind":"other","title":"swarmyard_worker__inbox",
                    "rawInput":{"variant":"UseTool","tool_name":name,"tool_input":{"token":"self"}}}))
            };
            assert!(call("swarmyard_worker__inbox") && call("swarmyard_worker__advise"));
            for other in [
                "swarmyard_worker__agent_run",
                "swarmyard_worker__inbox2",
                "swarmyard__inbox",
                "github__inbox",
                "inbox",
            ] {
                assert!(!call(other), "{other}");
            }
        }
    }

    #[test]
    fn every_edit_target_must_resolve_inside_the_editing_steps_folder() {
        let temp = tempfile::tempdir().unwrap();
        let top = temp.path().canonicalize().unwrap();
        let dir = top.join("project");
        fs::create_dir(&dir).unwrap();
        fs::write(top.join("outside"), "outside").unwrap();
        fs::write(dir.join("inside"), "inside").unwrap();
        symlink("..", dir.join("up")).unwrap();
        symlink("../outside", dir.join("link")).unwrap();
        symlink("../missing", dir.join("dangling")).unwrap();
        let mut policy = Permissions {
            dir: dir.clone(),
            access: Access::Edit,
            checks: vec![],
        };
        let edit = |path: &Path| json!({"kind":"edit", "rawInput":{"variant":"Write","file_path":path,"content":"abc"}});
        assert!(policy.allows(&edit(&dir.join("inside"))));
        assert!(policy.allows(&edit(Path::new("new/sub/file"))));
        for path in [
            top.join("outside"),
            dir.join("../new"),
            "up/new".into(),
            "link".into(),
            "dangling".into(),
            "dangling/.".into(),
            "".into(),
            "~/file".into(),
        ] {
            assert!(!policy.allows(&edit(&path)), "{}", path.display());
        }
        let mut call = edit(Path::new("inside"));
        call["locations"] = json!([{"path":"inside"},{"path":"../outside"}]);
        assert!(!policy.allows(&call));
        call["locations"] = json!([{"path":"inside"}]);
        call["content"] = json!([{"type":"diff","path":"up/bad"}]);
        assert!(!policy.allows(&call));
        call["content"][0]["path"] = json!("inside");
        assert!(policy.allows(&call));
        assert!(!policy.allows(&json!({"kind":"edit","title":"inside"})));
        assert!(!policy.allows(&json!({"kind":"other","locations":[{"path":"inside"}]})));
        policy.access = Access::Read;
        assert!(!policy.allows(&call));
    }

    #[test]
    fn grok_must_not_work_under_a_writable_temporary_root() {
        let check_directory =
            |dir: &Path| check_directory(dir, Path::new("/home/u/.grok"), Path::new("/grok-state"));
        assert!(check_directory(&std::env::temp_dir().join("work")).is_err());
        for dir in [
            "/tmp",
            "/tmp/work",
            "/private/tmp/work",
            "/var/tmp/work",
            "/home/u/.grok/work",
            "/grok-state/work",
        ] {
            assert!(check_directory(Path::new(dir)).is_err());
        }
        assert!(check_directory(Path::new("/tmp-project")).is_ok());
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let link = temp.path().join("link");
        symlink(temp.path(), &link).unwrap();
        assert!(check_directory(&link.canonicalize().unwrap()).is_err());
    }
}

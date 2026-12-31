//! PreToolUse hook guard across Claude Code, Codex CLI, and Antigravity (`agy`).

use crate::session;
use crate::trigger::{self, Options};
use regex::Regex;
use regex::bytes::Regex as BytesRegex;
use serde::Deserialize;
use serde_json::json;
use serde_json::value::RawValue;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};

/// Subagent tool matcher for Claude Code (`Task` is `Agent`'s legacy name).
pub const MATCHER: &str = "Agent|Task|Workflow";
/// Subagent tool matcher for Codex CLI.
pub const CODEX_MATCHER: &str = "^collaborationspawn_agent$|^spawn_agent$";
/// Subagent tool matcher for Antigravity (`agy`).
pub const AGY_MATCHER: &str = "invoke_subagent";

/// The tools that say which model a subagent gets. `agent_run` starts its own agent
/// and says nothing about others.
const PLAN_TOOLS: [&str; 2] = ["plan", "agent_pick"];
/// The same as Claude Code names them. The last two are what the server was called
/// before, for sessions that were open when it changed.
const PLAN_SUFFIXES: [&str; 4] = [
    "swarmyard__plan",
    "swarmyard__agent_pick",
    "paceyard__plan",
    "model-pacer__plan",
];

const OFFLINE_NOTE: &str = "The swarmyard MCP server is not running in this session, so this subagent started without pacing. Tell the user pacing was skipped and that `/mcp reconnect swarmyard` restores it.";

/// The process table does not say for which session a server above it runs, so this
/// neither refuses nor claims that the server is missing.
const HOST_APP_NOTE: &str = "A program above this session runs the swarmyard MCP server, so this session may have it. This subagent started without a plan. If you have the swarmyard `plan` tool, call it before the next subagent.";

/// Where the session's `swarmyard serve` runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Server {
    /// Under the session itself.
    Session,
    /// Under the app that started the session, such as a desktop app.
    HostApp,
    Missing,
}

pub type OnlineCheck = Arc<dyn Fn() -> Result<Server, String> + Send + Sync>;

/// Evaluates PreToolUse payloads and fails open on unreadable or non-session calls.
pub struct Guard {
    pub host: String,
    pub online: Option<OnlineCheck>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Allow,
    Offline,
    HostApp,
    Deny,
    /// The user's message asked for a swarm and the model reached for a native subagent.
    DenySwarm,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HostKind {
    Claude,
    Codex,
    Agy,
}

struct HostSpec {
    kind: HostKind,
    proc: &'static str,
    reason: String,
    swarm_reason: String,
}

fn deny_reason(tool: &str) -> String {
    format!(
        "Ask swarmyard first: no plan call has been answered since the user's last message. \
         Call the swarmyard plan tool ({tool}) \
         with every step's kind and difficulty, then start the subagents on the models, efforts and wrappers it returns. The `swarmyard` skill says how. \
         This applies to every subagent. If the user named a model, pass it to plan. Grok works only after the user adds it. Use grok-wrapper only when assigned. \
         Use opencode-wrapper only when assigned for light, read-only work on a local model the user added."
    )
}

fn swarm_reason(tool: &str) -> String {
    format!(
        "The user's message asked for a swarm, ultracode or subagents. If they asked for a swarm, call the swarmyard swarm_start tool ({tool}) instead of starting subagents yourself, and load the `swarm` skill first if you have not. \
         If they only mentioned the word, or want you to use your own subagents or workflow, repeat the same call: it goes through this time."
    )
}

fn host_spec(name: &str) -> Option<HostSpec> {
    match name {
        "claude" => Some(HostSpec {
            kind: HostKind::Claude,
            proc: "claude",
            reason: deny_reason(
                r#"mcp__swarmyard__plan; if it is deferred, load it with ToolSearch "select:mcp__swarmyard__plan""#,
            ),
            swarm_reason: swarm_reason(
                r#"mcp__swarmyard__swarm_start; if it is deferred, load it with ToolSearch "select:mcp__swarmyard__swarm_start""#,
            ),
        }),
        "codex" => Some(HostSpec {
            kind: HostKind::Codex,
            proc: "codex",
            reason: deny_reason("mcp__swarmyard__plan"),
            swarm_reason: swarm_reason("mcp__swarmyard__swarm_start"),
        }),
        "agy" => Some(HostSpec {
            kind: HostKind::Agy,
            proc: "agy",
            reason: deny_reason(r#"call_mcp_tool with ServerName "swarmyard" and ToolName "plan""#),
            swarm_reason: swarm_reason(
                r#"call_mcp_tool with ServerName "swarmyard" and ToolName "swarm_start""#,
            ),
        }),
        _ => None,
    }
}

impl Guard {
    pub fn run(&self, input: &mut dyn Read, output: &mut dyn Write) {
        self.run_with_env(input, output, |k| std::env::var_os(k));
    }

    pub(crate) fn run_with_env<F>(&self, input: &mut dyn Read, output: &mut dyn Write, get_env: F)
    where
        F: Fn(&str) -> Option<OsString>,
    {
        let name = if self.host.is_empty() {
            "claude"
        } else {
            self.host.as_str()
        };
        let Some(host) = host_spec(name) else {
            let _ = output.write_all(b"{}\n");
            return;
        };
        let outcome = self.decide(&host, input, &get_env);
        let reason = if outcome == Outcome::DenySwarm {
            &host.swarm_reason
        } else {
            &host.reason
        };
        let rendered = render_outcome(host.kind, outcome, reason);
        let _ = serde_json::to_writer(&mut *output, &rendered);
        let _ = output.write_all(b"\n");
    }

    fn decide<F>(&self, host: &HostSpec, input: &mut dyn Read, get_env: &F) -> Outcome
    where
        F: Fn(&str) -> Option<OsString>,
    {
        if get_env(crate::TOKEN_ENV).is_some_and(|v| !v.is_empty())
            || get_env(crate::ADVISOR_ENV).is_some_and(|v| v == "1")
        {
            return Outcome::Allow;
        }
        let mut raw = Vec::new();
        if input.read_to_end(&mut raw).is_err() {
            return Outcome::Allow;
        }
        let Some(seen) = extract_transcript(host.kind, &raw) else {
            return Outcome::Allow;
        };
        let path = expand_home(&seen.transcript, get_env);
        let Ok(mut file) = File::open(path) else {
            return Outcome::Allow;
        };
        let scan = match host.kind {
            HostKind::Claude => claude_scan(&mut file),
            HostKind::Codex => codex_scan(&mut file),
            HostKind::Agy => agy_scan(&mut file),
        };
        let Ok(scan) = scan else {
            return Outcome::Allow;
        };
        let check = self
            .online
            .clone()
            .unwrap_or_else(|| host_online(host.proc));
        if self.swarm_wanted(host, &scan, &seen, &check, get_env) {
            return Outcome::DenySwarm;
        }
        if scan.planned {
            return Outcome::Allow;
        }
        match check() {
            Ok(Server::Session) => Outcome::Deny,
            Ok(Server::HostApp) => Outcome::HostApp,
            Ok(Server::Missing) => Outcome::Offline,
            Err(_) => Outcome::Allow,
        }
    }
}

impl Guard {
    /// After a strong word the model must use `swarm_start`, not a native subagent.
    /// It is told once per user message; a marker file remembers that it was.
    fn swarm_wanted<F>(
        &self,
        host: &HostSpec,
        scan: &Scan,
        seen: &Seen,
        online: &OnlineCheck,
        get_env: &F,
    ) -> bool
    where
        F: Fn(&str) -> Option<OsString>,
    {
        let Some(user) = &scan.user else {
            return false;
        };
        if scan.swarm_started || seen.session.is_empty() {
            return false;
        }
        let Some(state) = session::state_dir(get_env) else {
            return false;
        };
        // "ultracode" is Claude's own keyword in Claude Code unless the user handed it over.
        let options = Options {
            ultracode: host.kind != HostKind::Claude
                || !claude_config_dir(get_env)
                    .is_some_and(|dir| trigger::claude_keeps_ultracode(&dir, seen.cwd.as_deref())),
            keywords: trigger::keywords_from_env(get_env),
        };
        match trigger::find_with(&user.text, &options) {
            Some(hit) if hit.clear => {}
            _ => return false,
        }
        if trigger::wants_native(&user.text) {
            return false;
        }
        let marks = state.join(MARK_DIR);
        let marker = marks.join(mark_name(host.proc, &seen.session, user));
        if marker.exists() || !matches!(online(), Ok(Server::Session)) {
            return false;
        }
        // If the marker cannot be written the refusal would repeat for ever: allow.
        write_marker(&marks, &marker)
    }
}

const MARK_DIR: &str = "guard-marks";

fn mark_name(host: &str, session: &str, user: &UserMessage) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    for part in [host, session, user.id.as_str(), user.text.as_str()] {
        h.update(part.as_bytes());
        h.update([0]);
    }
    h.finalize()
        .iter()
        .take(16)
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn write_marker(dir: &Path, marker: &Path) -> bool {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    if builder.create(dir).is_err() {
        return false;
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    if opts.open(marker).is_err() {
        return false;
    }
    // Markers older than two days can never matter again.
    if let Ok(entries) = std::fs::read_dir(dir) {
        for e in entries.flatten() {
            let old = e
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age > std::time::Duration::from_secs(2 * 24 * 3600));
            if old {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    true
}

fn claude_config_dir<F>(get_env: &F) -> Option<PathBuf>
where
    F: Fn(&str) -> Option<OsString>,
{
    get_env("CLAUDE_CONFIG_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            get_env("HOME")
                .filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(".claude"))
        })
}

fn render_outcome(kind: HostKind, outcome: Outcome, reason: &str) -> serde_json::Value {
    match kind {
        HostKind::Claude => hook_specific_render(outcome, reason, true),
        HostKind::Codex => hook_specific_render(outcome, reason, false),
        HostKind::Agy => match outcome {
            Outcome::Deny | Outcome::DenySwarm => json!({ "decision": "deny", "reason": reason }),
            Outcome::Offline | Outcome::HostApp | Outcome::Allow => json!({ "decision": "allow" }),
        },
    }
}

fn hook_specific_render(outcome: Outcome, reason: &str, notes: bool) -> serde_json::Value {
    match outcome {
        Outcome::Deny | Outcome::DenySwarm => json!({
            "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "deny",
                "permissionDecisionReason": reason,
            }
        }),
        Outcome::Offline | Outcome::HostApp if notes => json!({
            "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "additionalContext": if outcome == Outcome::HostApp { HOST_APP_NOTE } else { OFFLINE_NOTE },
            }
        }),
        Outcome::Offline | Outcome::HostApp | Outcome::Allow => json!({}),
    }
}

#[derive(Deserialize)]
struct SnakePayload {
    #[serde(default)]
    hook_event_name: Option<String>,
    #[serde(default)]
    transcript_path: Option<String>,
    #[serde(default)]
    agent_id: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
}

#[derive(Deserialize)]
struct AgyPayload {
    #[serde(rename = "hookEventName", default)]
    hook_event_name: Option<String>,
    #[serde(rename = "transcriptPath", default)]
    transcript_path: Option<String>,
    #[serde(rename = "conversationId", default)]
    conversation_id: Option<String>,
    #[serde(rename = "rootConversationId", default)]
    root_conversation_id: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
}

/// What the hook payload says about where the call comes from.
struct Seen {
    transcript: String,
    session: String,
    cwd: Option<PathBuf>,
}

fn extract_transcript(kind: HostKind, raw: &[u8]) -> Option<Seen> {
    match kind {
        HostKind::Claude => snake_transcript(raw, false),
        HostKind::Codex => snake_transcript(raw, true),
        HostKind::Agy => agy_transcript(raw),
    }
}

fn snake_transcript(raw: &[u8], skip_child: bool) -> Option<Seen> {
    let payload: SnakePayload = serde_json::from_slice(raw).ok()?;
    let event = payload.hook_event_name.unwrap_or_default();
    if !event.is_empty() && event != "PreToolUse" {
        return None;
    }
    if skip_child && payload.agent_id.is_some_and(|id| !id.is_empty()) {
        return None;
    }
    let transcript = payload.transcript_path.unwrap_or_default();
    if transcript.is_empty() {
        return None;
    }
    Some(Seen {
        transcript,
        session: payload.session_id.unwrap_or_default(),
        cwd: payload.cwd.filter(|c| !c.is_empty()).map(PathBuf::from),
    })
}

fn agy_transcript(raw: &[u8]) -> Option<Seen> {
    let payload: AgyPayload = serde_json::from_slice(raw).ok()?;
    let event = payload.hook_event_name.unwrap_or_default();
    if !event.is_empty() && event != "PreToolUse" {
        return None;
    }
    let conv = payload.conversation_id.unwrap_or_default();
    let root = payload.root_conversation_id.unwrap_or_default();
    if !conv.is_empty() && !root.is_empty() && conv != root {
        return None;
    }
    let transcript = payload.transcript_path.unwrap_or_default();
    if transcript.is_empty() {
        return None;
    }
    Some(Seen {
        transcript,
        session: if root.is_empty() { conv } else { root },
        cwd: payload.cwd.filter(|c| !c.is_empty()).map(PathBuf::from),
    })
}

fn expand_home<F>(path: &str, get_env: &F) -> PathBuf
where
    F: Fn(&str) -> Option<OsString>,
{
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = get_env("HOME")
        && !home.is_empty()
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(path)
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.len() >= needle.len() && haystack.windows(needle.len()).any(|w| w == needle)
}

fn result_id_regex() -> &'static BytesRegex {
    static RE: OnceLock<BytesRegex> = OnceLock::new();
    RE.get_or_init(|| {
        BytesRegex::new(r#""tool_use_id":\s*"([^"\\]+)""#).expect("valid tool_use_id regex")
    })
}

#[derive(Deserialize)]
struct ClaudeOrigin {
    #[serde(default)]
    kind: String,
}

#[derive(Deserialize)]
struct ClaudeMessage {
    #[serde(default)]
    content: Option<Box<RawValue>>,
}

#[derive(Deserialize)]
struct ClaudeEntry {
    #[serde(rename = "type", default)]
    entry_type: String,
    #[serde(rename = "isMeta", default)]
    meta: bool,
    #[serde(rename = "isSidechain", default)]
    sidechain: bool,
    #[serde(default)]
    uuid: Option<String>,
    #[serde(default)]
    origin: Option<ClaudeOrigin>,
    #[serde(default)]
    message: Option<ClaudeMessage>,
    /// Of a `call-started` entry: the tool and the id of its call.
    #[serde(default)]
    name: String,
    #[serde(rename = "toolUseId", default)]
    tool_use_id: String,
}

#[derive(Deserialize)]
struct ClaudeBlock {
    #[serde(rename = "type", default)]
    block_type: String,
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    text: String,
}

fn is_claude_plan_tool(name: &str) -> bool {
    PLAN_SUFFIXES.iter().any(|suffix| name.ends_with(suffix))
}

const SWARM_START_SUFFIX: &str = "swarmyard__swarm_start";

/// What a backward walk to the user's last message found.
#[derive(Default)]
struct Scan {
    /// An answered `plan` call since that message.
    planned: bool,
    /// A `swarm_start` call since that message, answered or not.
    swarm_started: bool,
    /// The message itself, when the walk reached it.
    user: Option<UserMessage>,
}

struct UserMessage {
    id: String,
    text: String,
}

/// Reads the Claude transcript backwards to the user's last human message,
/// looking for an answered plan call and for a swarm_start call on the way.
fn claude_scan(file: &mut File) -> std::io::Result<Scan> {
    let mut answered = HashSet::new();
    let mut scan = Scan::default();
    let id_re = result_id_regex();
    lines_backward(file, |line| {
        for cap in id_re.captures_iter(line) {
            if let Some(m) = cap.get(1)
                && let Ok(id) = std::str::from_utf8(m.as_bytes())
            {
                answered.insert(id.to_string());
            }
        }
        let has_call = (PLAN_SUFFIXES.iter()).any(|s| contains_bytes(line, s.as_bytes()))
            || contains_bytes(line, SWARM_START_SUFFIX.as_bytes());
        let has_human = contains_bytes(line, br#""human""#);
        if !has_call && !has_human {
            return true;
        }
        let Ok(entry) = serde_json::from_slice::<ClaudeEntry>(line) else {
            return true;
        };
        if entry.entry_type == "user"
            && !entry.meta
            && !entry.sidechain
            && entry.origin.as_ref().is_some_and(|o| o.kind == "human")
        {
            scan.user = Some(UserMessage {
                id: entry.uuid.clone().unwrap_or_default(),
                text: entry
                    .message
                    .and_then(|m| m.content)
                    .map(|c| claude_text(c.get()))
                    .unwrap_or_default(),
            });
            return false;
        }
        let mut called = |name: &str, id: &str| {
            if is_claude_plan_tool(name) && answered.contains(id) {
                scan.planned = true;
            }
            if name.ends_with(SWARM_START_SUFFIX) {
                scan.swarm_started = true;
            }
        };
        // After it has compacted a conversation within a turn, Claude Code writes
        // the messages only when the turn ends, but each call as it starts.
        if entry.entry_type == "call-started" {
            called(&entry.name, &entry.tool_use_id);
            return true;
        }
        if entry.entry_type != "assistant" {
            return true;
        }
        let Some(content) = entry.message.and_then(|m| m.content) else {
            return true;
        };
        let Ok(blocks) = serde_json::from_str::<Vec<ClaudeBlock>>(content.get()) else {
            return true;
        };
        for block in blocks.iter().filter(|b| b.block_type == "tool_use") {
            called(&block.name, &block.id);
        }
        true
    })?;
    Ok(scan)
}

/// The text of a Claude message: a plain string, or the text blocks of a list.
fn claude_text(raw: &str) -> String {
    if let Ok(text) = serde_json::from_str::<String>(raw) {
        return text;
    }
    serde_json::from_str::<Vec<ClaudeBlock>>(raw)
        .map(|blocks| {
            blocks
                .into_iter()
                .filter(|b| b.block_type == "text")
                .map(|b| b.text)
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

#[derive(Deserialize)]
struct CodexText {
    #[serde(default)]
    text: String,
}

#[derive(Deserialize)]
struct CodexItem {
    #[serde(rename = "type", default)]
    item_type: String,
    #[serde(default)]
    id: String,
    #[serde(default)]
    server: String,
    #[serde(default)]
    tool: String,
    #[serde(default)]
    content: Vec<CodexText>,
}

#[derive(Deserialize)]
struct CodexPayload {
    #[serde(rename = "type", default)]
    payload_type: String,
    #[serde(default)]
    item: Option<CodexItem>,
}

#[derive(Deserialize)]
struct CodexEntry {
    #[serde(rename = "type", default)]
    entry_type: String,
    #[serde(default)]
    payload: Option<CodexPayload>,
}

fn is_codex_server(server: &str) -> bool {
    matches!(server, "swarmyard" | "paceyard" | "pacer" | "model-pacer")
}

fn codex_scan(file: &mut File) -> std::io::Result<Scan> {
    let mut scan = Scan::default();
    lines_backward(file, |line| {
        if !contains_bytes(line, br#""UserMessage""#) && !contains_bytes(line, br#""McpToolCall""#)
        {
            return true;
        }
        let Ok(entry) = serde_json::from_slice::<CodexEntry>(line) else {
            return true;
        };
        if entry.entry_type != "event_msg" {
            return true;
        }
        let Some(payload) = entry.payload else {
            return true;
        };
        if payload.payload_type != "item_completed" {
            return true;
        }
        let Some(item) = payload.item else {
            return true;
        };
        match item.item_type.as_str() {
            "UserMessage" => {
                scan.user = Some(UserMessage {
                    id: item.id,
                    text: item
                        .content
                        .into_iter()
                        .map(|c| c.text)
                        .collect::<Vec<_>>()
                        .join("\n"),
                });
                return false;
            }
            "McpToolCall"
                if is_codex_server(&item.server) && PLAN_TOOLS.contains(&item.tool.as_str()) =>
            {
                scan.planned = true;
            }
            "McpToolCall" if is_codex_server(&item.server) && item.tool == "swarm_start" => {
                scan.swarm_started = true;
            }
            _ => {}
        }
        true
    })?;
    Ok(scan)
}

#[derive(Deserialize)]
struct AgyToolCall {
    #[serde(default)]
    name: String,
    #[serde(default)]
    args: Option<Box<RawValue>>,
}

#[derive(Deserialize)]
struct AgyEntry {
    #[serde(rename = "type", default)]
    entry_type: String,
    #[serde(default)]
    source: String,
    #[serde(default)]
    step_index: Option<i64>,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    tool_calls: Option<Vec<AgyToolCall>>,
}

#[derive(Deserialize)]
struct CallMcpArgs {
    #[serde(rename = "ServerName", default)]
    server_name: String,
    #[serde(rename = "ToolName", default)]
    tool_name: String,
}

fn agy_scan(file: &mut File) -> std::io::Result<Scan> {
    let mut results = 0usize;
    let mut scan = Scan::default();
    lines_backward(file, |line| {
        let Ok(entry) = serde_json::from_slice::<AgyEntry>(line) else {
            return true;
        };
        match entry.entry_type.as_str() {
            "USER_INPUT" => {
                if entry.source == "USER_EXPLICIT" {
                    scan.user = Some(UserMessage {
                        id: entry.step_index.map(|n| n.to_string()).unwrap_or_default(),
                        text: agy_user_text(entry.content.as_deref().unwrap_or("")),
                    });
                    return false;
                }
            }
            "PLANNER_RESPONSE" => {
                let calls = entry.tool_calls.unwrap_or_default();
                // Results carry no call id, so plan counts as answered only once
                // every call of its response has a result.
                if calls.len() <= results
                    && calls.iter().any(|tc| {
                        (PLAN_TOOLS.iter())
                            .any(|tool| is_agy_tool_call(&tc.name, tc.args.as_deref(), tool))
                    })
                {
                    scan.planned = true;
                }
                if calls
                    .iter()
                    .any(|tc| is_agy_tool_call(&tc.name, tc.args.as_deref(), "swarm_start"))
                {
                    scan.swarm_started = true;
                }
                results = 0;
            }
            _ => {
                if entry.source == "MODEL" {
                    results += 1;
                }
            }
        }
        true
    })?;
    Ok(scan)
}

/// Antigravity wraps the user's words in <USER_REQUEST> next to its own metadata.
fn agy_user_text(content: &str) -> String {
    match content.split_once("<USER_REQUEST>") {
        Some((_, rest)) => rest
            .split("</USER_REQUEST>")
            .next()
            .unwrap_or(rest)
            .trim()
            .to_string(),
        None => content.to_string(),
    }
}

fn is_agy_tool_call(name: &str, raw_args: Option<&RawValue>, tool: &str) -> bool {
    if name == "call_mcp_tool" {
        let Some(raw) = raw_args else {
            return false;
        };
        let Ok(args) = serde_json::from_str::<CallMcpArgs>(raw.get()) else {
            return false;
        };
        return is_agy_server(&args.server_name) && args.tool_name == tool;
    }
    if let Some(server) = name
        .strip_prefix("mcp_")
        .and_then(|s| s.strip_suffix(&format!("_{tool}")))
    {
        return is_agy_server(server) || server == "model_pacer";
    }
    false
}

fn is_agy_server(server: &str) -> bool {
    matches!(
        server,
        "swarmyard"
            | "swarmyard_swarmyard"
            | "paceyard"
            | "paceyard_paceyard"
            | "pacer"
            | "pacer_pacer"
            | "model-pacer"
    )
}

/// Calls `f` with each non-empty line, last first, until it returns `false`.
fn lines_backward<F>(file: &mut File, mut f: F) -> std::io::Result<()>
where
    F: FnMut(&[u8]) -> bool,
{
    const CHUNK: u64 = 1 << 20;
    let mut pos = file.seek(SeekFrom::End(0))?;
    let mut parts: Vec<Vec<u8>> = Vec::new();
    let join = |head: &[u8], parts: &mut Vec<Vec<u8>>| -> Vec<u8> {
        if parts.is_empty() {
            return head.to_vec();
        }
        let mut line = head.to_vec();
        for part in parts.drain(..).rev() {
            line.extend_from_slice(&part);
        }
        line
    };
    while pos > 0 {
        let n = pos.min(CHUNK);
        pos -= n;
        file.seek(SeekFrom::Start(pos))?;
        let mut buf = vec![0u8; n as usize];
        file.read_exact(&mut buf)?;
        let mut slice = buf.as_slice();
        while let Some(idx) = slice.iter().rposition(|&b| b == b'\n') {
            let line = join(&slice[idx + 1..], &mut parts);
            if !line.is_empty() && !f(&line) {
                return Ok(());
            }
            slice = &slice[..idx];
        }
        parts.push(slice.to_vec());
    }
    let line = join(&[], &mut parts);
    if !line.is_empty() {
        f(&line);
    }
    Ok(())
}

/// Longest the guard waits for `ps`, inside the host's 5 s PreToolUse timeout.
/// On timeout the guard fails open, as it does for any other error.
const PS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(4);

/// Runs `cmd` to completion, killing it if it takes longer than `limit`.
fn output_within(
    cmd: &mut Command,
    limit: std::time::Duration,
) -> Result<std::process::Output, String> {
    let child = cmd
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    let pid = child.id();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    match rx.recv_timeout(limit) {
        Ok(res) => res.map_err(|e| e.to_string()),
        Err(_) => {
            #[cfg(unix)]
            // SAFETY: plain kill(2) on the child we spawned; it is not yet reaped,
            // because its waiting thread has not returned.
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGKILL);
            }
            Err(format!(
                "{} did not answer within {limit:?}",
                cmd.get_program().to_string_lossy()
            ))
        }
    }
}

/// Finds the `swarmyard serve` process of the nearest ancestor `cli` session.
pub fn host_online(cli: &str) -> OnlineCheck {
    let cli = cli.to_string();
    Arc::new(move || {
        let out = output_within(
            Command::new("ps").args(["-axo", "pid=,ppid=,args="]),
            PS_TIMEOUT,
        )?;
        if !out.status.success() {
            return Err(format!("ps exited with {}", out.status));
        }
        let table = String::from_utf8_lossy(&out.stdout);
        online(&table, parent_pid(), &cli)
    })
}

/// Finds the `swarmyard serve` process of the nearest ancestor `claude` session.
pub fn session_online() -> OnlineCheck {
    host_online("claude")
}

#[cfg(unix)]
fn parent_pid() -> i32 {
    std::os::unix::process::parent_id() as i32
}

#[cfg(not(unix))]
fn parent_pid() -> i32 {
    0
}

// Also the earlier name, for sessions that were open when it changed.
fn serve_command_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\d+\s+\d+\s+(?:/.*/)?(?:swarmyard|paceyard) serve$")
            .expect("valid serve command regex")
    })
}

const HOST_CLIS: [&str; 3] = ["claude", "codex", "agy"];

fn online(table: &str, mut pid: i32, cli: &str) -> Result<Server, String> {
    let mut parent = HashMap::new();
    let mut args: HashMap<i32, Vec<String>> = HashMap::new();
    let mut serves = HashSet::new();
    let serve_re = serve_command_regex();

    for line in table.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 3 {
            continue;
        }
        let (Ok(p), Ok(pp)) = (fields[0].parse::<i32>(), fields[1].parse::<i32>()) else {
            continue;
        };
        parent.insert(p, pp);
        args.insert(p, fields[2..].iter().map(|s| (*s).to_string()).collect());
        if serve_re.is_match(line.trim()) {
            serves.insert(pp);
        }
    }

    let mut found = false;
    let mut in_session = true;
    for _ in 0..parent.len() {
        let Some(a) = args.get(&pid) else {
            break;
        };
        if pid <= 1 {
            break;
        }
        if !in_session {
            // A session above this one has its own server, not this one's.
            if HOST_CLIS.iter().any(|c| is_cli(a, c)) {
                break;
            }
            if serves.contains(&pid) {
                return Ok(Server::HostApp);
            }
        } else {
            found |= serves.contains(&pid);
            if is_cli(a, cli) {
                if found {
                    return Ok(Server::Session);
                }
                in_session = false;
            }
        }
        let Some(&pp) = parent.get(&pid) else {
            break;
        };
        pid = pp;
    }
    if in_session {
        return Err(format!("no {cli} session among the parent processes"));
    }
    Ok(Server::Missing)
}

fn base_name(s: &str) -> &str {
    Path::new(s)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
}

fn is_cli(args: &[String], cli: &str) -> bool {
    if args.is_empty() {
        return false;
    }
    if base_name(&args[0]) == cli {
        return true;
    }
    if base_name(&args[0]) == "node" {
        for arg in &args[1..] {
            if !arg.starts_with('-') {
                return base_name(arg) == cli;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn slow_commands_are_cut_off() {
        let started = std::time::Instant::now();
        let err = output_within(
            Command::new("/bin/sleep").arg("10"),
            std::time::Duration::from_millis(200),
        )
        .unwrap_err();
        assert!(err.contains("did not answer"), "{err}");
        assert!(started.elapsed() < std::time::Duration::from_secs(3));
        let out = output_within(
            Command::new("/bin/echo").arg("ok"),
            std::time::Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "ok");
    }
    use std::io::Cursor;

    const HUMAN: &str =
        r#"{"type":"user","origin":{"kind":"human"},"message":{"content":"do it"}}"#;
    const TASK: &str = r#"{"type":"user","origin":{"kind":"task-notification"},"message":{"content":"a \"human\" wrote mcp__swarmyard__plan"}}"#;
    // What Claude Code writes in place of the messages until the turn ends.
    const STARTED: &str = r#"{"type":"call-started","toolUseId":"t1","name":"mcp__swarmyard__plan","input":{"steps":[]}}"#;
    const BLOB_CALL: &str = r#"{"type":"api-request-blob","message":{"role":"assistant","content":[{"type":"tool_use","id":"t1","name":"mcp__swarmyard__plan"}]}}"#;
    const BLOB_ANSWER: &str = r#"{"type":"api-request-blob","message":{"role":"user","content":[{"tool_use_id":"t1","type":"tool_result","content":"{}"}]}}"#;
    const CALL: &str = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"mcp__swarmyard__plan"}]}}"#;
    const ANSWER: &str = r#"{"type":"user","message":{"content":[{"tool_use_id":"t1","type":"tool_result","content":"{}"}]}}"#;
    const STATUS: &str = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"mcp__swarmyard__status"}]}}"#;
    const PROSE: &str = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"I will call mcp__swarmyard__plan"}]}}"#;

    fn empty_env(_: &str) -> Option<OsString> {
        None
    }

    fn map_env<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |key| {
            vars.iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| OsString::from(v))
        }
    }

    fn state(online: bool, err: Option<&str>) -> Guard {
        host_state("", online, err)
    }

    fn host_state(host: &str, online: bool, err: Option<&str>) -> Guard {
        let err = err.map(str::to_string);
        Guard {
            host: host.to_string(),
            online: Some(Arc::new(move || match &err {
                Some(e) => Err(e.clone()),
                None => Ok(if online {
                    Server::Session
                } else {
                    Server::Missing
                }),
            })),
        }
    }

    fn fixture_bytes(name: &str) -> Vec<u8> {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/guard")
            .join(name);
        std::fs::read(&path).expect("read guard fixture")
    }

    fn fixture_lines(name: &str) -> Vec<String> {
        let raw = String::from_utf8(fixture_bytes(name)).expect("utf8 fixture");
        raw.trim_end_matches('\n')
            .split('\n')
            .map(str::to_string)
            .collect()
    }

    fn write_transcript(dir: &Path, lines: &[String]) -> String {
        let path = dir.join("transcript.jsonl");
        let mut content = lines.join("\n");
        content.push('\n');
        std::fs::write(&path, content).expect("write transcript");
        path.to_string_lossy().into_owned()
    }

    fn run_raw_with<F>(g: &Guard, input: &str, get_env: F) -> String
    where
        F: Fn(&str) -> Option<OsString>,
    {
        let mut out = Vec::new();
        g.run_with_env(&mut Cursor::new(input.as_bytes()), &mut out, get_env);
        String::from_utf8(out).expect("utf8 output")
    }

    fn respond(g: &Guard, lines: &[&str]) -> HashMap<String, String> {
        let dir = tempfile::tempdir().expect("tempdir");
        let owned: Vec<String> = lines.iter().map(|s| (*s).to_string()).collect();
        let path = write_transcript(dir.path(), &owned);
        let payload = json!({
            "hook_event_name": "PreToolUse",
            "tool_name": "Agent",
            "transcript_path": path,
        });
        let raw = run_raw_with(g, &payload.to_string(), empty_env);
        #[derive(Deserialize)]
        struct Resp {
            #[serde(rename = "hookSpecificOutput", default)]
            h: HashMap<String, String>,
        }
        serde_json::from_str::<Resp>(&raw)
            .unwrap_or_else(|e| panic!("response {raw:?}: {e}"))
            .h
    }

    fn payload_with_fields(fixture: &str, fields: &[(&str, serde_json::Value)]) -> String {
        let mut m: serde_json::Map<String, serde_json::Value> =
            serde_json::from_slice(&fixture_bytes(fixture)).expect("parse fixture json");
        for (k, v) in fields {
            m.insert((*k).to_string(), v.clone());
        }
        serde_json::to_string(&m).expect("marshal payload")
    }

    #[test]
    fn grok_is_a_worker_for_each_coordinator() {
        for host in ["claude", "codex", "agy"] {
            let why = host_spec(host).unwrap().reason;
            assert!(why.contains("after the user adds it") && why.contains("grok-wrapper"));
        }
        assert!(host_spec("grok").is_none());
    }

    #[test]
    fn subagent_needs_an_answered_plan_since_the_last_message() {
        let long_text = "x".repeat(3 << 20);
        let long = format!(
            r#"{{"type":"assistant","message":{{"content":[{{"type":"text","text":"{long_text}"}}]}}}}"#
        );
        let cases: &[(&str, &[&str], bool)] = &[
            ("planned", &[HUMAN, CALL, ANSWER], false),
            (
                "planned, then a notification",
                &[HUMAN, CALL, ANSWER, TASK],
                false,
            ),
            (
                "planned behind long lines",
                &[HUMAN, CALL, ANSWER, &long, PROSE, &long],
                false,
            ),
            ("never planned", &[HUMAN, PROSE, TASK], true),
            (
                "planned for an older message",
                &[HUMAN, CALL, ANSWER, HUMAN],
                true,
            ),
            (
                "older plan behind long lines",
                &[HUMAN, CALL, ANSWER, &long, HUMAN, &long],
                true,
            ),
            ("plan not answered yet", &[HUMAN, CALL], true),
            (
                "planned after a compaction within the turn",
                &[HUMAN, STARTED, BLOB_ANSWER],
                false,
            ),
            ("started, not answered yet", &[HUMAN, STARTED], true),
            (
                "started for an older message",
                &[STARTED, BLOB_ANSWER, HUMAN],
                true,
            ),
            (
                "old messages written again are no new plan",
                &[HUMAN, BLOB_CALL, BLOB_ANSWER],
                true,
            ),
            ("only status", &[HUMAN, STATUS, ANSWER], true),
            ("unattended and never planned", &[TASK], true),
        ];
        for (name, lines, deny) in cases {
            let r = respond(&state(true, None), lines);
            let got = r.get("permissionDecision").map(String::as_str) == Some("deny");
            assert_eq!(got, *deny, "{name}: denied={got}, want {deny}");
        }
    }

    #[test]
    fn an_answered_agent_pick_counts_as_a_plan_and_an_agent_run_does_not() {
        type Lines = fn(&str) -> [String; 3];
        // The user's message, a call of the tool, and its answer.
        let claude: Lines = |tool| {
            let call = format!(
                r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","id":"p1","name":"mcp__swarmyard__{tool}"}}]}}}}"#
            );
            let answer = r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"p1","content":"ok"}]}}"#;
            [HUMAN.into(), call, answer.into()]
        };
        let claude_compacted: Lines = |tool| {
            let call = format!(
                r#"{{"type":"call-started","name":"mcp__swarmyard__{tool}","toolUseId":"p1"}}"#
            );
            let answer = r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"p1","content":"ok"}]}}"#;
            [HUMAN.into(), call, answer.into()]
        };
        // Codex writes a call down only when it has its answer.
        let codex: Lines = |tool| {
            let user = r#"{"type":"event_msg","payload":{"type":"item_completed","item":{"type":"UserMessage","content":[{"type":"text","text":"go"}]}}}"#;
            let call = r#"{"type":"response_item","payload":{"type":"custom_tool_call"}}"#;
            let answer = format!(
                r#"{{"type":"event_msg","payload":{{"type":"item_completed","item":{{"type":"McpToolCall","server":"swarmyard","tool":"{tool}","status":"completed"}}}}}}"#
            );
            [user.into(), call.into(), answer]
        };
        let agy: Lines = |tool| {
            let user = r#"{"source":"USER_EXPLICIT","type":"USER_INPUT","content":"go"}"#;
            let call = format!(
                r#"{{"source":"MODEL","type":"PLANNER_RESPONSE","tool_calls":[{{"name":"call_mcp_tool","args":{{"ServerName":"swarmyard","ToolName":"{tool}"}}}}]}}"#
            );
            [
                user.into(),
                call,
                r#"{"source":"MODEL","type":"GENERIC"}"#.into(),
            ]
        };
        let agy_eager: Lines = |tool| {
            let user = r#"{"source":"USER_EXPLICIT","type":"USER_INPUT","content":"go"}"#;
            let call = format!(
                r#"{{"source":"MODEL","type":"PLANNER_RESPONSE","tool_calls":[{{"name":"mcp_swarmyard_{tool}","args":{{}}}}]}}"#
            );
            [
                user.into(),
                call,
                r#"{"source":"MODEL","type":"GENERIC"}"#.into(),
            ]
        };
        let denied = |host: &str, lines: &[String]| {
            let dir = tempfile::tempdir().unwrap();
            let path = write_transcript(dir.path(), lines);
            let input = match host {
                "claude" => json!({"transcript_path": path}).to_string(),
                "codex" => {
                    payload_with_fields("codex-spawn.json", &[("transcript_path", json!(path))])
                }
                _ => payload_with_fields("agy-spawn.json", &[("transcriptPath", json!(path))]),
            };
            run_raw_with(&host_state(host, true, None), &input, empty_env).contains("deny")
        };
        for (host, lines) in [
            ("claude", claude),
            ("claude", claude_compacted),
            ("codex", codex),
            ("agy", agy),
            ("agy", agy_eager),
        ] {
            for tool in ["plan", "agent_pick"] {
                let [user, call, answer] = lines(tool);
                let said = [user.clone(), call.clone(), answer.clone()];
                assert!(!denied(host, &said), "{host}: {tool}");
                let unanswered = [user.clone(), call.clone()];
                assert!(denied(host, &unanswered), "{host}: unanswered {tool}");
                let older = [user.clone(), call, answer, user];
                assert!(denied(host, &older), "{host}: {tool} for an older message");
            }
            for tool in ["agent_run", "agent_result", "status"] {
                assert!(denied(host, &lines(tool)), "{host}: {tool}");
            }
        }
    }

    #[test]
    fn guard_lets_calls_through_when_it_cannot_ask() {
        let r = respond(&state(false, None), &[HUMAN]);
        assert!(!r.contains_key("permissionDecision"));
        assert!(
            r.get("additionalContext")
                .is_some_and(|s| s.contains("reconnect swarmyard")),
            "offline: {r:?}"
        );

        let r = respond(&state(false, Some("ps failed")), &[HUMAN]);
        assert!(r.is_empty(), "undetermined: {r:?}");

        let above = Guard {
            host: String::new(),
            online: Some(Arc::new(|| Ok(Server::HostApp))),
        };
        let r = respond(&above, &[HUMAN]);
        assert!(!r.contains_key("permissionDecision"));
        assert_eq!(
            r.get("additionalContext").map(String::as_str),
            Some(HOST_APP_NOTE)
        );

        for input in [
            "",
            "{",
            "null",
            "{}garbage",
            r#"{"transcript_path":null}"#,
            r#"{"transcript_path":"/does/not/exist"}"#,
        ] {
            let got = run_raw_with(&state(true, None), input, empty_env);
            assert_eq!(got, "{}\n", "input {input:?}");
        }

        // Worker token allowed
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_transcript(dir.path(), &[HUMAN.to_string()]);
        let payload = json!({
            "hook_event_name": "PreToolUse",
            "tool_name": "Agent",
            "transcript_path": path,
        })
        .to_string();
        assert_eq!(
            run_raw_with(
                &state(true, None),
                &payload,
                map_env(&[(crate::TOKEN_ENV, "worker-token")])
            ),
            "{}\n"
        );
        assert_eq!(
            run_raw_with(
                &state(true, None),
                &payload,
                map_env(&[(crate::ADVISOR_ENV, "1")])
            ),
            "{}\n"
        );
    }

    #[test]
    fn codex_guard() {
        let full = fixture_lines("codex-transcript.jsonl");
        let codex_user = r#"{"type":"event_msg","payload":{"type":"item_completed","turn_id":"turn-2","item":{"type":"UserMessage","content":[{"type":"text","text":"next request"}]}}}"#;
        let codex_prose = r#"{"type":"event_msg","payload":{"type":"item_completed","turn_id":"turn-2","item":{"type":"AgentMessage","content":[{"type":"Text","text":"I called mcp__swarmyard__plan via McpToolCall"}]}}}"#;
        let codex_custom = r#"{"type":"response_item","payload":{"type":"custom_tool_call","status":"completed","name":"exec","input":"tools.mcp__swarmyard__plan({steps:[]})"}}"#;
        let codex_swarmyard = r#"{"type":"event_msg","payload":{"type":"item_completed","turn_id":"turn-2","item":{"type":"McpToolCall","server":"swarmyard","tool":"plan","status":"completed"}}}"#;
        let codex_legacy = r#"{"type":"event_msg","payload":{"type":"item_completed","turn_id":"turn-2","item":{"type":"McpToolCall","server":"pacer","tool":"plan","status":"failed"}}}"#;
        let codex_status = r#"{"type":"event_msg","payload":{"type":"item_completed","turn_id":"turn-2","item":{"type":"McpToolCall","server":"swarmyard","tool":"status","status":"completed"}}}"#;
        let codex_turn = r#"{"type":"event_msg","payload":{"type":"item_completed","turn_id":"turn-after-child","item":{"type":"Reasoning"}}}"#;

        let mut with_user = full.clone();
        with_user.push(codex_user.to_string());
        let mut with_turn = full.clone();
        with_turn.push(codex_turn.to_string());

        let cases: Vec<(&str, Vec<String>, bool)> = vec![
            ("full real fixture", full.clone(), false),
            (
                "real fixture truncated before McpToolCall",
                full[..6].to_vec(),
                true,
            ),
            (
                "real fixture truncated before custom call",
                full[..5].to_vec(),
                true,
            ),
            ("plan before a newer user message", with_user, true),
            (
                "plan text in prose and custom_tool_call",
                vec![codex_user.into(), codex_prose.into(), codex_custom.into()],
                true,
            ),
            (
                "swarmyard server plan",
                vec![codex_user.into(), codex_swarmyard.into()],
                false,
            ),
            (
                "legacy server and failed plan answer",
                vec![codex_user.into(), codex_legacy.into()],
                false,
            ),
            (
                "new turn_id after plan without user speaking",
                with_turn,
                false,
            ),
            (
                "only status McpToolCall",
                vec![codex_user.into(), codex_status.into()],
                true,
            ),
        ];

        for (name, lines, deny) in cases {
            let dir = tempfile::tempdir().expect("tempdir");
            let path = write_transcript(dir.path(), &lines);
            let input =
                payload_with_fields("codex-spawn.json", &[("transcript_path", json!(path))]);
            let raw = run_raw_with(&host_state("codex", true, None), &input, empty_env);
            if !deny {
                assert_eq!(raw, "{}\n", "{name}");
                continue;
            }
            #[derive(Deserialize)]
            struct Resp {
                #[serde(rename = "hookSpecificOutput", default)]
                h: HashMap<String, String>,
            }
            let r: Resp = serde_json::from_str(&raw).expect("parse codex deny");
            assert_eq!(
                r.h.get("hookEventName").map(String::as_str),
                Some("PreToolUse"),
                "{name}"
            );
            assert_eq!(
                r.h.get("permissionDecision").map(String::as_str),
                Some("deny"),
                "{name}"
            );
            let reason = r.h.get("permissionDecisionReason").expect("reason");
            assert!(
                reason.contains("mcp__swarmyard__plan"),
                "{name}: reason {reason:?} missing mcp__swarmyard__plan"
            );
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let unplanned = write_transcript(dir.path(), &full[..6]);
        let spawn_unplanned =
            payload_with_fields("codex-spawn.json", &[("transcript_path", json!(unplanned))]);

        // child payload allowed
        let child = payload_with_fields(
            "codex-spawn.json",
            &[
                ("transcript_path", json!(unplanned)),
                ("agent_id", json!("01a26f99-3830-73d2-9b9b-564feab5cbf1")),
            ],
        );
        assert_eq!(
            run_raw_with(&host_state("codex", true, None), &child, empty_env),
            "{}\n"
        );

        // worker token allowed
        assert_eq!(
            run_raw_with(
                &host_state("codex", true, None),
                &spawn_unplanned,
                map_env(&[(crate::TOKEN_ENV, "tok")])
            ),
            "{}\n"
        );
        // advisor env allowed
        assert_eq!(
            run_raw_with(
                &host_state("codex", true, None),
                &spawn_unplanned,
                map_env(&[(crate::ADVISOR_ENV, "1")])
            ),
            "{}\n"
        );
        // offline has no note
        assert_eq!(
            run_raw_with(
                &host_state("codex", false, None),
                &spawn_unplanned,
                empty_env
            ),
            "{}\n"
        );
        // online check error allowed
        assert_eq!(
            run_raw_with(
                &host_state("codex", false, Some("no session")),
                &spawn_unplanned,
                empty_env
            ),
            "{}\n"
        );
        // broken input allowed
        for input in [
            "",
            "{",
            "null",
            "not-json",
            "{}garbage",
            r#"{"transcript_path":null}"#,
            r#"{"transcript_path":"/does/not/exist"}"#,
        ] {
            assert_eq!(
                run_raw_with(&host_state("codex", true, None), input, empty_env),
                "{}\n",
                "broken input {input:?}"
            );
        }
    }

    #[test]
    fn agy_guard() {
        let full = fixture_lines("agy-transcript.jsonl");
        let agy_user =
            r#"{"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":"do more"}"#;
        let agy_system =
            r#"{"source":"SYSTEM","type":"USER_INPUT","status":"DONE","content":"injected"}"#;
        let agy_prose = r#"{"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","thinking":"call_mcp_tool swarmyard plan","content":"I ran mcp_swarmyard_plan"}"#;
        let agy_generic_ok =
            r#"{"source":"MODEL","type":"GENERIC","status":"DONE","content":"ok"}"#;
        let agy_generic_err =
            r#"{"source":"MODEL","type":"GENERIC","status":"ERROR","error":"failed"}"#;
        let agy_plan_and_sub = r#"{"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"call_mcp_tool","args":{"ServerName":"swarmyard","ToolName":"plan"}},{"name":"invoke_subagent","args":{"Role":"r","TypeName":"self","Prompt":"p"}}]}"#;
        let agy_swarmyard_lazy = r#"{"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"call_mcp_tool","args":{"ServerName":"swarmyard","ToolName":"plan"}}]}"#;
        let agy_swarmyard_plugin = r#"{"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"call_mcp_tool","args":{"ServerName":"swarmyard_swarmyard","ToolName":"plan"}}]}"#;
        let agy_plugin_lazy = r#"{"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"call_mcp_tool","args":{"ServerName":"pacer_pacer","ToolName":"plan"}}]}"#;
        let agy_legacy_lazy = r#"{"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"call_mcp_tool","args":{"ServerName":"pacer","ToolName":"plan"}}]}"#;
        let agy_eager_main = r#"{"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"mcp_swarmyard_plan","args":{}}]}"#;
        let agy_eager_plugin = r#"{"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"mcp_swarmyard_swarmyard_plan","args":{}}]}"#;
        let agy_eager_legacy = r#"{"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"mcp_pacer_plan","args":{}}]}"#;
        let agy_only_status = r#"{"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"call_mcp_tool","args":{"ServerName":"swarmyard","ToolName":"status"}}]}"#;

        let assert_agy_decision = |raw: &str, want_deny: bool| {
            let d: HashMap<String, String> =
                serde_json::from_str(raw).unwrap_or_else(|e| panic!("unmarshal {raw:?}: {e}"));
            if !want_deny {
                assert_eq!(d.len(), 1);
                assert_eq!(
                    d.get("decision").map(String::as_str),
                    Some("allow"),
                    "{d:?}"
                );
                return;
            }
            assert_eq!(d.get("decision").map(String::as_str), Some("deny"), "{d:?}");
            let want_phrase = r#"call_mcp_tool with ServerName "swarmyard" and ToolName "plan""#;
            assert!(
                d.get("reason").is_some_and(|r| r.contains(want_phrase)),
                "reason {:?} missing {want_phrase:?}",
                d.get("reason")
            );
        };

        let mut with_user = full.clone();
        with_user.push(agy_user.to_string());
        let mut with_system = full.clone();
        with_system.push(agy_system.to_string());

        let cases: Vec<(&str, Vec<String>, bool)> = vec![
            ("full real fixture", full.clone(), false),
            (
                "real fixture truncated before plan call",
                full[..5].to_vec(),
                true,
            ),
            (
                "real fixture truncated at unanswered plan",
                full[..6].to_vec(),
                true,
            ),
            (
                "plan and spawn together without GENERIC yet",
                vec![
                    agy_user.into(),
                    agy_prose.into(),
                    agy_generic_ok.into(),
                    agy_plan_and_sub.into(),
                ],
                true,
            ),
            ("plan before a newer user message", with_user, true),
            (
                "non-explicit USER_INPUT does not reset plan",
                with_system,
                false,
            ),
            (
                "plan text in prose",
                vec![agy_user.into(), agy_prose.into(), agy_generic_ok.into()],
                true,
            ),
            (
                "server swarmyard with GENERIC",
                vec![
                    agy_user.into(),
                    agy_swarmyard_lazy.into(),
                    agy_generic_ok.into(),
                ],
                false,
            ),
            (
                "plugin server swarmyard_swarmyard",
                vec![
                    agy_user.into(),
                    agy_swarmyard_plugin.into(),
                    agy_generic_ok.into(),
                ],
                false,
            ),
            (
                "plugin server pacer_pacer with ERROR GENERIC",
                vec![
                    agy_user.into(),
                    agy_plugin_lazy.into(),
                    agy_generic_err.into(),
                ],
                false,
            ),
            (
                "legacy server pacer",
                vec![
                    agy_user.into(),
                    agy_legacy_lazy.into(),
                    agy_generic_ok.into(),
                ],
                false,
            ),
            (
                "eager mcp_swarmyard_plan",
                vec![
                    agy_user.into(),
                    agy_eager_main.into(),
                    agy_generic_ok.into(),
                ],
                false,
            ),
            (
                "eager mcp_swarmyard_swarmyard_plan",
                vec![
                    agy_user.into(),
                    agy_eager_plugin.into(),
                    agy_generic_ok.into(),
                ],
                false,
            ),
            (
                "eager mcp_pacer_plan",
                vec![
                    agy_user.into(),
                    agy_eager_legacy.into(),
                    agy_generic_ok.into(),
                ],
                false,
            ),
            (
                "only status tool",
                vec![
                    agy_user.into(),
                    agy_only_status.into(),
                    agy_generic_ok.into(),
                ],
                true,
            ),
        ];

        for (name, lines, deny) in cases {
            let dir = tempfile::tempdir().expect("tempdir");
            let path = write_transcript(dir.path(), &lines);
            let input = payload_with_fields("agy-spawn.json", &[("transcriptPath", json!(path))]);
            let raw = run_raw_with(&host_state("agy", true, None), &input, empty_env);
            assert_agy_decision(&raw, deny);
            let _ = name;
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let unplanned = write_transcript(dir.path(), &full[..5]);
        let spawn_unplanned =
            payload_with_fields("agy-spawn.json", &[("transcriptPath", json!(unplanned))]);

        // tilde transcriptPath expanded
        let fake_home = tempfile::tempdir().expect("tempdir");
        write_transcript(fake_home.path(), &full[..5]);
        let tilde_payload = payload_with_fields(
            "agy-spawn.json",
            &[("transcriptPath", json!("~/transcript.jsonl"))],
        );
        let home_str = fake_home.path().to_string_lossy().into_owned();
        assert_agy_decision(
            &run_raw_with(
                &host_state("agy", true, None),
                &tilde_payload,
                map_env(&[("HOME", &home_str)]),
            ),
            true,
        );

        // child payload allowed
        let child = payload_with_fields("agy-child.json", &[("transcriptPath", json!(unplanned))]);
        assert_agy_decision(
            &run_raw_with(&host_state("agy", true, None), &child, empty_env),
            false,
        );
        // worker token allowed
        assert_agy_decision(
            &run_raw_with(
                &host_state("agy", true, None),
                &spawn_unplanned,
                map_env(&[(crate::TOKEN_ENV, "tok")]),
            ),
            false,
        );
        // advisor env allowed
        assert_agy_decision(
            &run_raw_with(
                &host_state("agy", true, None),
                &spawn_unplanned,
                map_env(&[(crate::ADVISOR_ENV, "1")]),
            ),
            false,
        );
        // offline allowed
        assert_agy_decision(
            &run_raw_with(&host_state("agy", false, None), &spawn_unplanned, empty_env),
            false,
        );
        // online check error allowed
        assert_agy_decision(
            &run_raw_with(
                &host_state("agy", false, Some("ps failed")),
                &spawn_unplanned,
                empty_env,
            ),
            false,
        );
        // broken input allowed
        for input in [
            "",
            "{",
            "null",
            "not json",
            "{}garbage",
            r#"{"transcriptPath":null}"#,
            r#"{"transcriptPath":"/does/not/exist"}"#,
        ] {
            assert_agy_decision(
                &run_raw_with(&host_state("agy", true, None), input, empty_env),
                false,
            );
        }
    }

    #[test]
    fn another_tools_result_does_not_answer_agy_plan() {
        let user = r#"{"source":"USER_EXPLICIT","type":"USER_INPUT"}"#;
        let batch = r#"{"source":"MODEL","type":"PLANNER_RESPONSE","tool_calls":[{"name":"read_file","args":{}},{"name":"call_mcp_tool","args":{"ServerName":"swarmyard","ToolName":"plan"}}]}"#;
        let result = r#"{"source":"MODEL","type":"GENERIC"}"#;
        let next = r#"{"source":"MODEL","type":"PLANNER_RESPONSE","tool_calls":[{"name":"invoke_subagent","args":{}}]}"#;

        let cases: &[(&str, &[&str], bool)] = &[
            ("one of two results", &[user, batch, result], false),
            ("both results", &[user, batch, result, result, next], true),
            ("no results", &[user, batch], false),
        ];
        for (name, lines, want) in cases {
            let dir = tempfile::tempdir().expect("tempdir");
            let owned: Vec<String> = lines.iter().map(|s| (*s).to_string()).collect();
            let path = write_transcript(dir.path(), &owned);
            let mut file = File::open(&path).expect("open transcript");
            let got = agy_scan(&mut file).expect("agy_scan").planned;
            assert_eq!(got, *want, "{name}");
        }
    }

    // The swarm rule: after a strong word a native subagent call is refused once.

    struct SwarmRig {
        dir: tempfile::TempDir,
    }

    impl SwarmRig {
        fn new() -> Self {
            let dir = tempfile::tempdir().expect("tempdir");
            std::fs::create_dir_all(dir.path().join("claude")).unwrap();
            SwarmRig { dir }
        }

        fn state(&self) -> PathBuf {
            self.dir.path().join("state")
        }

        fn marks(&self) -> usize {
            std::fs::read_dir(self.state().join(MARK_DIR))
                .map(|d| d.count())
                .unwrap_or(0)
        }

        /// Runs the guard as `host` over `lines`; returns the decision and its reason.
        fn call(&self, host: &str, lines: &[&str], online: bool) -> (bool, String) {
            let owned: Vec<String> = lines.iter().map(|s| (*s).to_string()).collect();
            let path = write_transcript(self.dir.path(), &owned);
            let input = match host {
                "agy" => json!({
                    "hookEventName": "PreToolUse", "transcriptPath": path,
                    "conversationId": "c1", "rootConversationId": "c1",
                })
                .to_string(),
                _ => json!({
                    "hook_event_name": "PreToolUse", "tool_name": "Agent",
                    "transcript_path": path, "session_id": "sess-1", "cwd": self.dir.path(),
                })
                .to_string(),
            };
            let db = self.state().join("swarmyard.db");
            let claude = self.dir.path().join("claude");
            let cfg = self.dir.path().join("config.yaml");
            let db = db.to_string_lossy().into_owned();
            let claude = claude.to_string_lossy().into_owned();
            let cfg = cfg.to_string_lossy().into_owned();
            let raw = run_raw_with(
                &host_state(host, online, None),
                &input,
                map_env(&[
                    ("SWARMYARD_DB", &db),
                    ("CLAUDE_CONFIG_DIR", &claude),
                    (crate::CONFIG_ENV, &cfg),
                ]),
            );
            let v: serde_json::Value = serde_json::from_str(raw.trim()).expect("json out");
            let (decision, reason) = match host {
                "agy" => (v["decision"].clone(), v["reason"].clone()),
                _ => (
                    v["hookSpecificOutput"]["permissionDecision"].clone(),
                    v["hookSpecificOutput"]["permissionDecisionReason"].clone(),
                ),
            };
            (
                decision == "deny",
                reason.as_str().unwrap_or_default().to_string(),
            )
        }
    }

    fn human(uuid: &str, text: &str) -> String {
        json!({"type":"user","uuid":uuid,"origin":{"kind":"human"},"message":{"content":text}})
            .to_string()
    }

    const SWARM_CALL: &str = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"s1","name":"mcp__swarmyard__swarm_start"}]}}"#;

    #[test]
    fn a_strong_word_refuses_a_native_subagent_once_then_the_plan_rule_applies() {
        let rig = SwarmRig::new();
        let msg = human("u1", "Use a swarm to audit the auth code");

        let (denied, reason) = rig.call("claude", &[&msg], true);
        assert!(denied && reason.contains("swarm_start"), "{reason}");
        assert_eq!(rig.marks(), 1);

        // The repeat is judged by today's plan rule, which has not changed.
        let (denied, reason) = rig.call("claude", &[&msg], true);
        assert!(
            denied && reason.contains("mcp__swarmyard__plan"),
            "{reason}"
        );
        let (denied, _) = rig.call("claude", &[&msg, CALL, ANSWER], true);
        assert!(!denied, "planned and already told once");
        assert_eq!(rig.marks(), 1);

        // A new message with the word is a new request.
        let again = human("u2", "swarm it again");
        let (denied, reason) = rig.call("claude", &[&msg, CALL, ANSWER, &again], true);
        assert!(denied && reason.contains("swarm_start"), "{reason}");
        assert_eq!(rig.marks(), 2);
    }

    #[test]
    fn a_mere_mention_sends_nobody_to_swarm_start() {
        let rig = SwarmRig::new();
        let msg = human("u1", "the swarm page needs a new title");
        let (denied, _) = rig.call("claude", &[&msg, CALL, ANSWER], true);
        assert!(!denied);
        assert_eq!(rig.marks(), 0);
    }

    #[test]
    fn a_plan_does_not_excuse_a_native_call_after_a_strong_word() {
        let rig = SwarmRig::new();
        let msg = human("u1", "swarm this");
        let (denied, reason) = rig.call("claude", &[&msg, CALL, ANSWER], true);
        assert!(denied && reason.contains("swarm_start"), "{reason}");
    }

    #[test]
    fn calling_swarm_start_first_is_the_right_move() {
        let rig = SwarmRig::new();
        let msg = human("u1", "swarm this");
        let (denied, _) = rig.call("claude", &[&msg, SWARM_CALL, CALL, ANSWER], true);
        assert!(!denied);
        assert_eq!(rig.marks(), 0);
    }

    #[test]
    fn the_user_can_ask_for_claudes_own_workflow_or_use_a_weak_word() {
        let rig = SwarmRig::new();
        for text in [
            "swarm is fine but use Claude's own workflow for this",
            "do not use a swarm here",
            "fix the typo",
            "autonomous coding please",
            "what does swarm mean?",
            "see `swarm` in the file",
        ] {
            let (denied, _) = rig.call("claude", &[&human("u", text), CALL, ANSWER], true);
            assert!(!denied, "{text}");
        }
        assert_eq!(rig.marks(), 0);
    }

    #[test]
    fn ultracode_is_ours_in_claude_only_when_the_user_handed_it_over() {
        let rig = SwarmRig::new();
        let msg = human("u1", "ultracode the refactor");
        let (denied, _) = rig.call("claude", &[&msg, CALL, ANSWER], true);
        assert!(!denied, "Claude's own keyword is Claude's");
        std::fs::write(
            rig.dir.path().join("claude/settings.json"),
            r#"{"workflowKeywordTriggerEnabled":false}"#,
        )
        .unwrap();
        let (denied, reason) = rig.call("claude", &[&msg, CALL, ANSWER], true);
        assert!(denied && reason.contains("swarm_start"), "{reason}");
    }

    #[test]
    fn without_a_running_server_or_a_writable_marker_it_does_not_refuse() {
        let rig = SwarmRig::new();
        let msg = human("u1", "swarm this");
        let (denied, _) = rig.call("claude", &[&msg, CALL, ANSWER], false);
        assert!(!denied);
        assert_eq!(
            rig.marks(),
            0,
            "an offline call must not use up the one refusal"
        );

        // A state folder that cannot hold markers turns "once" into "never", not "always".
        std::fs::create_dir_all(rig.state()).unwrap();
        std::fs::write(rig.state().join(MARK_DIR), "a file in the way").unwrap();
        let (denied, _) = rig.call("claude", &[&msg, CALL, ANSWER], true);
        assert!(!denied);
    }

    #[test]
    fn the_rule_needs_somewhere_to_remember() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_transcript(
            dir.path(),
            &[human("u1", "swarm this"), CALL.into(), ANSWER.into()],
        );
        let input = json!({
            "hook_event_name": "PreToolUse", "transcript_path": path, "session_id": "s",
        })
        .to_string();
        assert_eq!(run_raw_with(&state(true, None), &input, empty_env), "{}\n");
    }

    #[test]
    fn workers_are_never_refused_by_the_swarm_rule() {
        let rig = SwarmRig::new();
        let path = write_transcript(rig.dir.path(), &[human("u1", "swarm this")]);
        let input = json!({
            "hook_event_name": "PreToolUse", "transcript_path": path, "session_id": "s",
        })
        .to_string();
        let db = rig.state().join("p.db");
        let db = db.to_string_lossy().into_owned();
        let got = run_raw_with(
            &state(true, None),
            &input,
            map_env(&[("SWARMYARD_DB", &db), (crate::TOKEN_ENV, "tok")]),
        );
        assert_eq!(got, "{}\n");
    }

    #[test]
    fn codex_and_agy_read_the_users_words_too() {
        let rig = SwarmRig::new();
        let cx_user = r#"{"type":"event_msg","payload":{"type":"item_completed","item":{"type":"UserMessage","id":"m1","content":[{"type":"text","text":"start a swarm for this"}]}}}"#;
        let (denied, reason) = rig.call("codex", &[cx_user], true);
        assert!(denied && reason.contains("swarm_start"), "{reason}");
        let (denied, reason) = rig.call("codex", &[cx_user], true);
        assert!(
            denied && reason.contains("mcp__swarmyard__plan"),
            "second call: plan rule only: {reason}"
        );

        let cx_started = r#"{"type":"event_msg","payload":{"type":"item_completed","item":{"type":"McpToolCall","server":"swarmyard","tool":"swarm_start"}}}"#;
        let rig2 = SwarmRig::new();
        let (_, reason) = rig2.call("codex", &[cx_user, cx_started], true);
        assert!(
            !reason.contains("swarm_start"),
            "swarm_start was called: {reason}"
        );

        let agy_user = r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","content":"<USER_REQUEST>\nrun a swarm over src\n</USER_REQUEST>\n<ADDITIONAL_METADATA>time</ADDITIONAL_METADATA>"}"#;
        let (denied, reason) = rig.call("agy", &[agy_user], true);
        assert!(denied && reason.contains("swarm_start"), "{reason}");
        // Words outside <USER_REQUEST> are Antigravity's own text, not the user's.
        let agy_meta = r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","content":"<USER_REQUEST>\nfix it\n</USER_REQUEST>\n<ADDITIONAL_METADATA>swarm</ADDITIONAL_METADATA>"}"#;
        let rig3 = SwarmRig::new();
        let (_, reason) = rig3.call("agy", &[agy_meta], true);
        assert!(
            !reason.contains("swarm_start"),
            "metadata is not the user's request: {reason}"
        );
    }

    #[test]
    fn guard_reads_keywords_from_config_and_falls_back_when_broken() {
        let rig = SwarmRig::new();
        let cfg_path = rig.dir.path().join("config.yaml");
        std::fs::write(
            &cfg_path,
            "providers: {claude: {}}\nmodels: {}\nlevels: {light: [], standard: [], frontier: []}\nkinds: {docs: light}\nswarm:\n  keywords:\n    add: [fan out]\n    off: [swarm]\n",
        )
        .unwrap();

        // `swarm` is switched off -> no swarm refusal (allowed once planned).
        let off_msg = human("u1", "use a swarm here");
        let (denied, _) = rig.call("claude", &[&off_msg, CALL, ANSWER], true);
        assert!(!denied);
        assert_eq!(rig.marks(), 0);

        // `fan out` is added as a strong keyword -> refused once with swarm_start.
        let added_msg = human("u2", "fan out across every crate");
        let (denied, reason) = rig.call("claude", &[&added_msg, CALL, ANSWER], true);
        assert!(denied && reason.contains("swarm_start"), "{reason}");
        assert_eq!(rig.marks(), 1);

        // Broken config falls back to built-in keywords (`swarm` refuses once again).
        std::fs::write(&cfg_path, "not: [valid: yaml").unwrap();
        let fallback_msg = human("u3", "use a swarm now");
        let (denied, reason) = rig.call("claude", &[&fallback_msg, CALL, ANSWER], true);
        assert!(denied && reason.contains("swarm_start"), "{reason}");
    }

    #[test]
    fn online_finds_the_nearest_sessions_server() {
        let table = "
  1 0 /sbin/launchd
 10 1 claude --resume a
 11 10 /Users/x/.local/bin/swarmyard serve
 12 10 /bin/zsh -c hook
 20 12 /opt/bin/claude -p nested
 21 20 /bin/sh -c swarmyard guard
 30 1 /bin/zsh
 40 1 node /opt/homebrew/bin/codex
 41 40 /opt/homebrew/lib/node_modules/@openai/codex/vendor/aarch64-apple-darwin/codex/codex
 42 41 /Users/x/.local/bin/swarmyard serve
 43 41 /bin/sh -c swarmyard guard codex
 44 41 node /opt/homebrew/bin/codex exec
 45 44 /opt/homebrew/lib/node_modules/@openai/codex/vendor/aarch64-apple-darwin/codex/codex exec
 46 45 /bin/sh -c swarmyard guard codex
 50 1 node /opt/homebrew/bin/codex
 51 50 /Users/x/.local/bin/swarmyard serve
 52 50 /bin/sh -c swarmyard guard codex
 60 1 /opt/bin/agy
 61 60 /Users/x/.local/bin/swarmyard serve
 62 60 /bin/zsh -c swarmyard guard agy
 63 60 /opt/bin/agy -p child
 64 63 /bin/zsh -c swarmyard guard agy
";
        for (cli, pid, want) in [
            ("claude", 12, Server::Session),
            ("claude", 10, Server::Session),
            ("claude", 21, Server::Missing),
            ("codex", 43, Server::Session),
            ("codex", 46, Server::Missing),
            ("codex", 52, Server::Session),
            ("agy", 62, Server::Session),
            ("agy", 64, Server::Missing),
        ] {
            let got = online(table, pid, cli).expect("online");
            assert_eq!(got, want, "{cli} pid {pid}");
        }

        for (cli, pid) in [("claude", 30), ("codex", 12), ("agy", 12)] {
            assert!(
                online(table, pid, cli).is_err(),
                "want error for {cli} at pid {pid}"
            );
        }
    }

    #[test]
    fn online_finds_the_server_of_the_app_above_the_session() {
        let table = "
  1 0 /sbin/launchd
 10 1 /Applications/Desk.app/Contents/MacOS/Desk
 11 10 /Users/x/.local/bin/swarmyard serve
 12 10 /Users/x/.local/bin/claude --output-format stream-json
 13 12 /bin/sh -c swarmyard guard
 14 12 /opt/bin/claude -p nested
 15 14 /bin/sh -c swarmyard guard
 20 1 /Applications/Term.app/Contents/MacOS/Term
 21 20 claude
 22 21 /bin/sh -c swarmyard guard
";
        for (pid, want) in [
            (13, Server::HostApp),
            (15, Server::Missing),
            (22, Server::Missing),
        ] {
            assert_eq!(online(table, pid, "claude"), Ok(want), "pid {pid}");
        }
    }

    #[test]
    fn online_handles_spaces_in_the_pacers_path() {
        for (row, want) in [
            (
                "102 100 /Users/A B/.local/bin/swarmyard serve",
                Server::Session,
            ),
            ("102 100 swarmyard serve", Server::Session),
            ("102 100 vim notes about swarmyard serve", Server::Missing),
        ] {
            let table = format!("100 1 codex\n101 100 /bin/sh -c guard\n{row}\n");
            let got = online(&table, 101, "codex").expect("online");
            assert_eq!(got, want, "{row}");
        }
    }
}

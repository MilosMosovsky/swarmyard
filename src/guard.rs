//! PreToolUse hook guard across Claude Code, Codex CLI, and Antigravity (`agy`).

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

const PLAN_SUFFIX: &str = "paceyard__plan";
const LEGACY_PLAN_SUFFIX: &str = "model-pacer__plan";

const OFFLINE_NOTE: &str = "The paceyard MCP server is not running in this session, so this subagent started without pacing. Tell the user pacing was skipped and that `/mcp reconnect paceyard` restores it.";

pub type OnlineCheck = Arc<dyn Fn() -> Result<bool, String> + Send + Sync>;

/// Evaluates PreToolUse payloads and fails open on unreadable or non-session calls.
pub struct Guard {
    pub host: String,
    pub online: Option<OnlineCheck>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Allow,
    Offline,
    Deny,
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
}

fn deny_reason(tool: &str) -> String {
    format!(
        "Ask paceyard first: no plan call has been answered since the user's last message. \
         Call the paceyard plan tool ({tool}) \
         with every step's kind and difficulty, then start the subagents on the models, efforts and wrappers it returns. \
         This applies to every subagent. If the user named a model, call plan anyway and then use the user's model."
    )
}

fn host_spec(name: &str) -> Option<HostSpec> {
    match name {
        "claude" => Some(HostSpec {
            kind: HostKind::Claude,
            proc: "claude",
            reason: deny_reason(
                r#"mcp__paceyard__plan; if it is deferred, load it with ToolSearch "select:mcp__paceyard__plan""#,
            ),
        }),
        "codex" => Some(HostSpec {
            kind: HostKind::Codex,
            proc: "codex",
            reason: deny_reason("mcp__paceyard__plan"),
        }),
        "agy" => Some(HostSpec {
            kind: HostKind::Agy,
            proc: "agy",
            reason: deny_reason(r#"call_mcp_tool with ServerName "paceyard" and ToolName "plan""#),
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
        let rendered = render_outcome(host.kind, outcome, &host.reason);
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
        let Some(transcript) = extract_transcript(host.kind, &raw) else {
            return Outcome::Allow;
        };
        let path = expand_home(&transcript, get_env);
        let Ok(mut file) = File::open(path) else {
            return Outcome::Allow;
        };
        let planned = match host.kind {
            HostKind::Claude => claude_planned(&mut file),
            HostKind::Codex => codex_planned(&mut file),
            HostKind::Agy => agy_planned(&mut file),
        };
        if !matches!(planned, Ok(false)) {
            return Outcome::Allow;
        }
        let check = self
            .online
            .clone()
            .unwrap_or_else(|| host_online(host.proc));
        match check() {
            Ok(true) => Outcome::Deny,
            Ok(false) => Outcome::Offline,
            Err(_) => Outcome::Allow,
        }
    }
}

fn render_outcome(kind: HostKind, outcome: Outcome, reason: &str) -> serde_json::Value {
    match kind {
        HostKind::Claude => hook_specific_render(outcome, reason, true),
        HostKind::Codex => hook_specific_render(outcome, reason, false),
        HostKind::Agy => match outcome {
            Outcome::Deny => json!({ "decision": "deny", "reason": reason }),
            Outcome::Offline | Outcome::Allow => json!({ "decision": "allow" }),
        },
    }
}

fn hook_specific_render(outcome: Outcome, reason: &str, note_offline: bool) -> serde_json::Value {
    match outcome {
        Outcome::Deny => json!({
            "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "deny",
                "permissionDecisionReason": reason,
            }
        }),
        Outcome::Offline if note_offline => json!({
            "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "additionalContext": OFFLINE_NOTE,
            }
        }),
        Outcome::Offline | Outcome::Allow => json!({}),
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
}

fn extract_transcript(kind: HostKind, raw: &[u8]) -> Option<String> {
    match kind {
        HostKind::Claude => snake_transcript(raw, false),
        HostKind::Codex => snake_transcript(raw, true),
        HostKind::Agy => agy_transcript(raw),
    }
}

fn snake_transcript(raw: &[u8], skip_child: bool) -> Option<String> {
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
    Some(transcript)
}

fn agy_transcript(raw: &[u8]) -> Option<String> {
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
    Some(transcript)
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
    origin: Option<ClaudeOrigin>,
    #[serde(default)]
    message: Option<ClaudeMessage>,
}

#[derive(Deserialize)]
struct ClaudeBlock {
    #[serde(rename = "type", default)]
    block_type: String,
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
}

fn is_claude_plan_tool(name: &str) -> bool {
    name.ends_with(PLAN_SUFFIX) || name.ends_with(LEGACY_PLAN_SUFFIX)
}

/// Reads the Claude transcript backwards to the user's last human message,
/// looking for a plan call that has been answered.
fn claude_planned(file: &mut File) -> std::io::Result<bool> {
    let mut answered = HashSet::new();
    let mut planned = false;
    let id_re = result_id_regex();
    lines_backward(file, |line| {
        for cap in id_re.captures_iter(line) {
            if let Some(m) = cap.get(1)
                && let Ok(id) = std::str::from_utf8(m.as_bytes())
            {
                answered.insert(id.to_string());
            }
        }
        let has_call = contains_bytes(line, PLAN_SUFFIX.as_bytes())
            || contains_bytes(line, LEGACY_PLAN_SUFFIX.as_bytes());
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
            return false;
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
        for block in blocks {
            if block.block_type == "tool_use"
                && is_claude_plan_tool(&block.name)
                && answered.contains(&block.id)
            {
                planned = true;
                return false;
            }
        }
        true
    })?;
    Ok(planned)
}

#[derive(Deserialize)]
struct CodexItem {
    #[serde(rename = "type", default)]
    item_type: String,
    #[serde(default)]
    server: String,
    #[serde(default)]
    tool: String,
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
    matches!(server, "paceyard" | "pacer" | "model-pacer")
}

fn codex_planned(file: &mut File) -> std::io::Result<bool> {
    let mut planned = false;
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
            "UserMessage" => return false,
            "McpToolCall" => {
                if is_codex_server(&item.server) && item.tool == "plan" {
                    planned = true;
                    return false;
                }
            }
            _ => {}
        }
        true
    })?;
    Ok(planned)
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
    tool_calls: Option<Vec<AgyToolCall>>,
}

#[derive(Deserialize)]
struct CallMcpArgs {
    #[serde(rename = "ServerName", default)]
    server_name: String,
    #[serde(rename = "ToolName", default)]
    tool_name: String,
}

fn agy_planned(file: &mut File) -> std::io::Result<bool> {
    let mut results = 0usize;
    let mut planned = false;
    lines_backward(file, |line| {
        let Ok(entry) = serde_json::from_slice::<AgyEntry>(line) else {
            return true;
        };
        match entry.entry_type.as_str() {
            "USER_INPUT" => {
                if entry.source == "USER_EXPLICIT" {
                    return false;
                }
            }
            "PLANNER_RESPONSE" => {
                let calls = entry.tool_calls.unwrap_or_default();
                // Results carry no call id, so plan counts as answered only once
                // every call of its response has a result.
                if calls.len() <= results {
                    for tc in &calls {
                        if is_agy_plan_call(&tc.name, tc.args.as_deref()) {
                            planned = true;
                            return false;
                        }
                    }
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
    Ok(planned)
}

fn is_agy_plan_call(name: &str, raw_args: Option<&RawValue>) -> bool {
    if name == "call_mcp_tool" {
        let Some(raw) = raw_args else {
            return false;
        };
        let Ok(args) = serde_json::from_str::<CallMcpArgs>(raw.get()) else {
            return false;
        };
        return is_agy_server(&args.server_name) && args.tool_name == "plan";
    }
    if let Some(server) = name
        .strip_prefix("mcp_")
        .and_then(|s| s.strip_suffix("_plan"))
    {
        return is_agy_server(server) || server == "model_pacer";
    }
    false
}

fn is_agy_server(server: &str) -> bool {
    matches!(
        server,
        "paceyard" | "paceyard_paceyard" | "pacer" | "pacer_pacer" | "model-pacer"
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

/// Checks whether a `paceyard serve` process belongs to the nearest ancestor `cli` session.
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

/// Checks whether a `paceyard serve` process belongs to the nearest ancestor `claude` session.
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

fn serve_command_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\d+\s+\d+\s+(?:/.*/)?paceyard serve$").expect("valid serve command regex")
    })
}

fn online(table: &str, mut pid: i32, cli: &str) -> Result<bool, String> {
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
    for _ in 0..parent.len() {
        let Some(a) = args.get(&pid) else {
            break;
        };
        if pid <= 1 {
            break;
        }
        if serves.contains(&pid) {
            found = true;
        }
        if is_cli(a, cli) {
            return Ok(found);
        }
        let Some(&pp) = parent.get(&pid) else {
            break;
        };
        pid = pp;
    }
    Err(format!("no {cli} session among the parent processes"))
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
    const TASK: &str = r#"{"type":"user","origin":{"kind":"task-notification"},"message":{"content":"a \"human\" wrote mcp__paceyard__plan"}}"#;
    const CALL: &str = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"mcp__paceyard__plan"}]}}"#;
    const ANSWER: &str = r#"{"type":"user","message":{"content":[{"tool_use_id":"t1","type":"tool_result","content":"{}"}]}}"#;
    const STATUS: &str = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"mcp__paceyard__status"}]}}"#;
    const PROSE: &str = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"I will call mcp__paceyard__plan"}]}}"#;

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
                None => Ok(online),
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
    fn guard_lets_calls_through_when_it_cannot_ask() {
        let r = respond(&state(false, None), &[HUMAN]);
        assert!(!r.contains_key("permissionDecision"));
        assert!(
            r.get("additionalContext")
                .is_some_and(|s| s.contains("reconnect paceyard")),
            "offline: {r:?}"
        );

        let r = respond(&state(false, Some("ps failed")), &[HUMAN]);
        assert!(r.is_empty(), "undetermined: {r:?}");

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
        let codex_prose = r#"{"type":"event_msg","payload":{"type":"item_completed","turn_id":"turn-2","item":{"type":"AgentMessage","content":[{"type":"Text","text":"I called mcp__paceyard__plan via McpToolCall"}]}}}"#;
        let codex_custom = r#"{"type":"response_item","payload":{"type":"custom_tool_call","status":"completed","name":"exec","input":"tools.mcp__paceyard__plan({steps:[]})"}}"#;
        let codex_paceyard = r#"{"type":"event_msg","payload":{"type":"item_completed","turn_id":"turn-2","item":{"type":"McpToolCall","server":"paceyard","tool":"plan","status":"completed"}}}"#;
        let codex_legacy = r#"{"type":"event_msg","payload":{"type":"item_completed","turn_id":"turn-2","item":{"type":"McpToolCall","server":"pacer","tool":"plan","status":"failed"}}}"#;
        let codex_status = r#"{"type":"event_msg","payload":{"type":"item_completed","turn_id":"turn-2","item":{"type":"McpToolCall","server":"paceyard","tool":"status","status":"completed"}}}"#;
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
                "paceyard server plan",
                vec![codex_user.into(), codex_paceyard.into()],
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
                reason.contains("mcp__paceyard__plan"),
                "{name}: reason {reason:?} missing mcp__paceyard__plan"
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
        let agy_prose = r#"{"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","thinking":"call_mcp_tool paceyard plan","content":"I ran mcp_paceyard_plan"}"#;
        let agy_generic_ok =
            r#"{"source":"MODEL","type":"GENERIC","status":"DONE","content":"ok"}"#;
        let agy_generic_err =
            r#"{"source":"MODEL","type":"GENERIC","status":"ERROR","error":"failed"}"#;
        let agy_plan_and_sub = r#"{"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"call_mcp_tool","args":{"ServerName":"paceyard","ToolName":"plan"}},{"name":"invoke_subagent","args":{"Role":"r","TypeName":"self","Prompt":"p"}}]}"#;
        let agy_paceyard_lazy = r#"{"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"call_mcp_tool","args":{"ServerName":"paceyard","ToolName":"plan"}}]}"#;
        let agy_paceyard_plugin = r#"{"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"call_mcp_tool","args":{"ServerName":"paceyard_paceyard","ToolName":"plan"}}]}"#;
        let agy_plugin_lazy = r#"{"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"call_mcp_tool","args":{"ServerName":"pacer_pacer","ToolName":"plan"}}]}"#;
        let agy_legacy_lazy = r#"{"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"call_mcp_tool","args":{"ServerName":"pacer","ToolName":"plan"}}]}"#;
        let agy_eager_main = r#"{"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"mcp_paceyard_plan","args":{}}]}"#;
        let agy_eager_plugin = r#"{"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"mcp_paceyard_paceyard_plan","args":{}}]}"#;
        let agy_eager_legacy = r#"{"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"mcp_pacer_plan","args":{}}]}"#;
        let agy_only_status = r#"{"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"call_mcp_tool","args":{"ServerName":"paceyard","ToolName":"status"}}]}"#;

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
            let want_phrase = r#"call_mcp_tool with ServerName "paceyard" and ToolName "plan""#;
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
                "server paceyard with GENERIC",
                vec![
                    agy_user.into(),
                    agy_paceyard_lazy.into(),
                    agy_generic_ok.into(),
                ],
                false,
            ),
            (
                "plugin server paceyard_paceyard",
                vec![
                    agy_user.into(),
                    agy_paceyard_plugin.into(),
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
                "eager mcp_paceyard_plan",
                vec![
                    agy_user.into(),
                    agy_eager_main.into(),
                    agy_generic_ok.into(),
                ],
                false,
            ),
            (
                "eager mcp_paceyard_paceyard_plan",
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
        let batch = r#"{"source":"MODEL","type":"PLANNER_RESPONSE","tool_calls":[{"name":"read_file","args":{}},{"name":"call_mcp_tool","args":{"ServerName":"paceyard","ToolName":"plan"}}]}"#;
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
            let got = agy_planned(&mut file).expect("agy_planned");
            assert_eq!(got, *want, "{name}");
        }
    }

    #[test]
    fn online_finds_the_nearest_sessions_server() {
        let table = "
  1 0 /sbin/launchd
 10 1 claude --resume a
 11 10 /Users/x/.local/bin/paceyard serve
 12 10 /bin/zsh -c hook
 20 12 /opt/bin/claude -p nested
 21 20 /bin/sh -c paceyard guard
 30 1 /bin/zsh
 40 1 node /opt/homebrew/bin/codex
 41 40 /opt/homebrew/lib/node_modules/@openai/codex/vendor/aarch64-apple-darwin/codex/codex
 42 41 /Users/x/.local/bin/paceyard serve
 43 41 /bin/sh -c paceyard guard codex
 44 41 node /opt/homebrew/bin/codex exec
 45 44 /opt/homebrew/lib/node_modules/@openai/codex/vendor/aarch64-apple-darwin/codex/codex exec
 46 45 /bin/sh -c paceyard guard codex
 50 1 node /opt/homebrew/bin/codex
 51 50 /Users/x/.local/bin/paceyard serve
 52 50 /bin/sh -c paceyard guard codex
 60 1 /opt/bin/agy
 61 60 /Users/x/.local/bin/paceyard serve
 62 60 /bin/zsh -c paceyard guard agy
 63 60 /opt/bin/agy -p child
 64 63 /bin/zsh -c paceyard guard agy
";
        for (cli, pid, want) in [
            ("claude", 12, true),
            ("claude", 10, true),
            ("claude", 21, false),
            ("codex", 43, true),
            ("codex", 46, false),
            ("codex", 52, true),
            ("agy", 62, true),
            ("agy", 64, false),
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
    fn online_handles_spaces_in_the_pacers_path() {
        for (row, want) in [
            ("102 100 /Users/A B/.local/bin/paceyard serve", true),
            ("102 100 paceyard serve", true),
            ("102 100 vim notes about paceyard serve", false),
        ] {
            let table = format!("100 1 codex\n101 100 /bin/sh -c guard\n{row}\n");
            let got = online(&table, 101, "codex").expect("online");
            assert_eq!(got, want, "{row}");
        }
    }
}

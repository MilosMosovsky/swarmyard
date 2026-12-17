//! Adapts native PostToolUse hook events to hub mailbox deliveries.

use crate::hub::{Agent, Hub, HubError, JOIN_TOOL, JoinInput, Message};
use crate::store::Store;
use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};
use std::io::{Read, Write};
use std::path::Path;

#[derive(Deserialize)]
struct PostToolUse<'a> {
    #[serde(rename = "session_id", default)]
    session: String,
    #[serde(rename = "agent_id", default)]
    agent: Option<String>,
    #[serde(rename = "hook_event_name", default)]
    event: String,
    #[serde(rename = "tool_name", default)]
    tool: String,
    #[serde(rename = "tool_input", borrow)]
    input: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct AgyEvent<'a> {
    #[serde(rename = "rootConversationId", default)]
    conversation: String,
    #[serde(rename = "hookEventName", default)]
    event: String,
    #[serde(rename = "toolCall")]
    tool_call: Option<Value>,
    #[serde(rename = "result", borrow)]
    result: Option<&'a RawValue>,
}

pub(crate) trait PushHub {
    fn resolve(&self, token: &str) -> Result<Agent, HubError>;
    fn bind(
        &self,
        agent: &Agent,
        cli: &str,
        native_session: &str,
        native_agent: &str,
    ) -> Result<(), HubError>;
    fn lookup(
        &self,
        cli: &str,
        native_session: &str,
        native_agent: &str,
    ) -> Result<Agent, HubError>;
    fn deliver(
        &self,
        agent: &Agent,
        send: &mut dyn FnMut(&[Message]) -> Result<(), String>,
    ) -> Result<(), HubError>;
    fn envelope(&self, messages: &[Message]) -> String;
}

pub(crate) struct RealPushHub(Hub);

impl PushHub for RealPushHub {
    fn resolve(&self, token: &str) -> Result<Agent, HubError> {
        self.0.resolve(token)
    }

    fn bind(
        &self,
        agent: &Agent,
        cli: &str,
        native_session: &str,
        native_agent: &str,
    ) -> Result<(), HubError> {
        self.0.bind(agent, cli, native_session, native_agent)
    }

    fn lookup(
        &self,
        cli: &str,
        native_session: &str,
        native_agent: &str,
    ) -> Result<Agent, HubError> {
        self.0.lookup(cli, native_session, native_agent)
    }

    fn deliver(
        &self,
        agent: &Agent,
        send: &mut dyn FnMut(&[Message]) -> Result<(), String>,
    ) -> Result<(), HubError> {
        self.0.deliver(agent, |msgs| send(msgs))
    }

    fn envelope(&self, messages: &[Message]) -> String {
        crate::hub::envelope(messages)
    }
}

/// Writes one native PostToolUse response; fails open with `{}` on error or idle.
/// Until a complete write succeeds, pending messages remain eligible for the next hook.
/// Longest a hook statement waits for another process's lock. A delivery runs a
/// few statements, so this keeps the hook well inside the host's 2 s hook
/// timeout; on timeout the hook fails open and the message is delivered later.
const HOOK_DB_WAIT: std::time::Duration = std::time::Duration::from_millis(400);

/// Opens the mailbox hub over an existing database; the hook never creates one.
pub(crate) fn open_hub(db_path: &Path) -> Result<RealPushHub, String> {
    let st = Store::open_existing_with_wait(db_path, HOOK_DB_WAIT).map_err(|e| e.to_string())?;
    Ok(RealPushHub(Hub::with_system_clock(st)))
}

pub fn hook(cli: &str, token: &str, db_path: &Path, input: &mut dyn Read, output: &mut dyn Write) {
    hook_with(cli, token, || open_hub(db_path), input, output);
}

pub(crate) fn hook_with<H, F>(
    cli: &str,
    token: &str,
    open_hub: F,
    input: &mut dyn Read,
    output: &mut dyn Write,
) where
    H: PushHub,
    F: FnOnce() -> Result<H, String>,
{
    let mut wrote = false;
    deliver(cli, token, open_hub, input, &mut |response| {
        wrote = true;
        let mut encoded = serde_json::to_vec(&response).map_err(|e| e.to_string())?;
        encoded.push(b'\n');
        output.write_all(&encoded).map_err(|e| e.to_string())
    });
    if !wrote {
        let _ = output.write_all(b"{}\n");
    }
}

enum ParsedEvent<'a> {
    Claude {
        session: String,
        agent: String,
        tool: String,
        input: Option<&'a RawValue>,
    },
    Codex,
    Agy {
        conversation: String,
        result: String,
    },
}

fn deliver<H, F>(
    cli: &str,
    token: &str,
    open_hub: F,
    input: &mut dyn Read,
    send: &mut dyn FnMut(Value) -> Result<(), String>,
) where
    H: PushHub,
    F: FnOnce() -> Result<H, String>,
{
    if cli == "codex" && token.is_empty() {
        return;
    }
    let mut raw = Vec::new();
    if input.read_to_end(&mut raw).is_err() {
        return;
    }
    let Ok(raw_str) = std::str::from_utf8(&raw) else {
        return;
    };

    let parsed = match cli {
        "claude" | "codex" => {
            let Ok(ev) = serde_json::from_str::<PostToolUse<'_>>(raw_str) else {
                return;
            };
            if !ev.event.is_empty() && ev.event != "PostToolUse" {
                return;
            }
            if cli == "claude" {
                if ev.session.is_empty() || ev.tool.is_empty() {
                    return;
                }
                let agent = match ev.agent {
                    Some(a) if !a.is_empty() => a,
                    _ => "main".into(),
                };
                ParsedEvent::Claude {
                    session: ev.session,
                    agent,
                    tool: ev.tool,
                    input: ev.input,
                }
            } else {
                ParsedEvent::Codex
            }
        }
        "agy" => {
            let Ok(ev) = serde_json::from_str::<AgyEvent<'_>>(raw_str) else {
                return;
            };
            if !matches!(ev.tool_call, Some(Value::Object(_)))
                || (!ev.event.is_empty() && ev.event != "PostToolUse")
            {
                return;
            }
            let Some(res_raw) = ev.result else {
                return;
            };
            let trimmed = res_raw.get().trim();
            if trimmed.is_empty() {
                return;
            }
            let result = if trimmed.starts_with('"') {
                match serde_json::from_str::<String>(trimmed) {
                    Ok(s) => s,
                    Err(_) => return,
                }
            } else {
                match compact_json_preserving_order(trimmed) {
                    Some(s) => s,
                    None => return,
                }
            };
            ParsedEvent::Agy {
                conversation: ev.conversation,
                result,
            }
        }
        _ => return,
    };

    let Ok(hub) = open_hub() else {
        return;
    };

    let agent_res = match &parsed {
        ParsedEvent::Claude {
            session,
            agent,
            tool,
            input,
        } => claude_mailbox(&hub, session, agent, tool, *input),
        ParsedEvent::Codex => hub.resolve(token),
        ParsedEvent::Agy { conversation, .. } => {
            if !token.is_empty() {
                match hub.resolve(token) {
                    Ok(a) => {
                        if !conversation.is_empty()
                            && let Err(e) = hub.bind(&a, cli, conversation, "main")
                        {
                            Err(e)
                        } else {
                            Ok(a)
                        }
                    }
                    Err(e) => Err(e),
                }
            } else {
                hub.lookup(cli, conversation, "main")
            }
        }
    };

    let Ok(agent) = agent_res else {
        return;
    };

    let _ = hub.deliver(&agent, &mut |messages| {
        let envelope = hub.envelope(messages);
        match &parsed {
            ParsedEvent::Agy { result, .. } => {
                send(json!({ "overwriteResult": format!("{result}\n\n{envelope}") }))
            }
            ParsedEvent::Claude { .. } | ParsedEvent::Codex => send(json!({
                "hookSpecificOutput": {
                    "hookEventName": "PostToolUse",
                    "additionalContext": envelope,
                }
            })),
        }
    });
}

/// Resolves subsequent calls by native identity. Only an authenticated
/// join can establish that identity, including when the MCP server has an alias.
fn claude_mailbox<H: PushHub>(
    hub: &H,
    session: &str,
    native_agent: &str,
    tool: &str,
    raw_input: Option<&RawValue>,
) -> Result<Agent, HubError> {
    let suffix = format!("__{JOIN_TOOL}");
    if let Some(server) = tool.strip_suffix(&suffix)
        && server.starts_with("mcp__")
        && server != "mcp__"
    {
        let raw = raw_input.ok_or(HubError::InvalidToken)?;
        let input: JoinInput =
            serde_json::from_str(raw.get()).map_err(|_| HubError::InvalidToken)?;
        let a = hub.resolve(&input.token)?;
        hub.bind(&a, "claude", session, native_agent)?;
    }
    hub.lookup("claude", session, native_agent)
}

/// Compacts valid JSON without reordering keys or altering large numeric literals.
fn compact_json_preserving_order(raw: &str) -> Option<String> {
    serde_json::from_str::<serde::de::IgnoredAny>(raw).ok()?;
    let mut out = String::with_capacity(raw.len());
    let mut in_string = false;
    let mut escaped = false;
    for ch in raw.chars() {
        if in_string {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
        } else if ch == '"' {
            in_string = true;
            out.push(ch);
        } else if !ch.is_ascii_whitespace() {
            out.push(ch);
        }
    }
    Some(out)
}

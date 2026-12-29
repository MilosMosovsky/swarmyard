//! Adapts native PostToolUse hook events to hub mailbox deliveries.

use crate::hub::{Agent, Hub, HubError, JOIN_TOOL, JoinInput, Message, StartedBy};
use crate::server::SWARM_RESULT_NOTICE;
use crate::store::Store;
use crate::swarm::{self, FinishedNotice, name_of};
use jiff::Timestamp;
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

/// Claude Code says this when a turn of the session or of a subagent is over.
#[derive(Deserialize)]
struct ClaudeStop {
    #[serde(rename = "hook_event_name", default)]
    event: String,
    #[serde(rename = "session_id", default)]
    session: String,
    #[serde(rename = "agent_id", default)]
    agent: String,
    /// What will wake the session up again. They always belong to the session,
    /// also in the event of a subagent.
    #[serde(default)]
    background_tasks: Vec<serde::de::IgnoredAny>,
    #[serde(default)]
    session_crons: Vec<serde::de::IgnoredAny>,
}

impl ClaudeStop {
    /// Who is done: the session and the agent in it.
    fn done(&self) -> Option<(&str, &str)> {
        let waits = !self.background_tasks.is_empty() || !self.session_crons.is_empty();
        match self.event.as_str() {
            "Stop" if !waits => Some((&self.session, "main")),
            "SubagentStop" if !self.agent.is_empty() => Some((&self.session, &self.agent)),
            _ => None,
        }
    }
}

#[derive(Deserialize)]
struct AgyEvent<'a> {
    #[serde(rename = "conversationId", default)]
    current_conversation: String,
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
    /// The agent used a tool, so it is at work.
    fn at_work(&self, _agent: &Agent, _by: StartedBy) {}
    /// The agent's turn is over.
    fn done(&self, _agent: &Agent, _by: StartedBy) {}
    /// The mailbox of the swarm that this session started.
    fn started_by(&self, _cli: &str, _session: &str) -> Result<Agent, HubError> {
        Err(HubError::NoBinding)
    }
    fn take_finished_notes(&self, _cli: &str, _session: &str) -> Vec<FinishedNotice> {
        Vec::new()
    }
}

pub(crate) struct RealPushHub {
    hub: Hub,
    store: Store,
}

impl PushHub for RealPushHub {
    fn resolve(&self, token: &str) -> Result<Agent, HubError> {
        self.hub.resolve(token)
    }

    fn bind(
        &self,
        agent: &Agent,
        cli: &str,
        native_session: &str,
        native_agent: &str,
    ) -> Result<(), HubError> {
        self.hub.bind(agent, cli, native_session, native_agent)
    }

    fn lookup(
        &self,
        cli: &str,
        native_session: &str,
        native_agent: &str,
    ) -> Result<Agent, HubError> {
        self.hub.lookup(cli, native_session, native_agent)
    }

    fn deliver(
        &self,
        agent: &Agent,
        send: &mut dyn FnMut(&[Message]) -> Result<(), String>,
    ) -> Result<(), HubError> {
        self.hub.deliver(agent, |msgs| send(msgs))
    }

    fn envelope(&self, messages: &[Message]) -> String {
        crate::hub::envelope(messages)
    }

    fn started_by(&self, cli: &str, session: &str) -> Result<Agent, HubError> {
        self.hub.started_by(cli, session)
    }

    // Only for the live card and Stats: a failure must not cost the agent its messages.
    fn at_work(&self, agent: &Agent, by: StartedBy) {
        let _ = self.hub.mark_resumed(agent, by);
    }

    fn done(&self, agent: &Agent, by: StartedBy) {
        let _ = self.hub.mark_done(agent, by);
    }

    fn take_finished_notes(&self, cli: &str, session: &str) -> Vec<FinishedNotice> {
        swarm::take_finished_notes(&self.store, cli, session, Timestamp::now()).unwrap_or_default()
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
    Ok(RealPushHub {
        hub: Hub::with_system_clock(st.clone()),
        store: st,
    })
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
    Codex {
        session: String,
        is_main: bool,
    },
    Agy {
        conversation: String,
        is_root: bool,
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
    let mut raw = Vec::new();
    if input.read_to_end(&mut raw).is_err() {
        return;
    }
    let Ok(raw_str) = std::str::from_utf8(&raw) else {
        return;
    };

    if cli == "claude"
        && let Ok(stop) = serde_json::from_str::<ClaudeStop>(raw_str)
        && matches!(stop.event.as_str(), "Stop" | "SubagentStop")
    {
        if let Some((session, agent)) = stop.done()
            && let Ok(hub) = open_hub()
            && let Ok(agent) = hub.lookup(cli, session, agent)
        {
            hub.done(&agent, StartedBy::of(token));
        }
        return;
    }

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
                let is_main = ev.agent.as_deref().unwrap_or("").is_empty();
                if token.is_empty() && (ev.session.is_empty() || !is_main) {
                    return;
                }
                ParsedEvent::Codex {
                    session: ev.session,
                    is_main,
                }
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
            let is_root = ev.current_conversation.is_empty()
                || ev.conversation.is_empty()
                || ev.current_conversation == ev.conversation;
            let conversation = if ev.conversation.is_empty() {
                ev.current_conversation
            } else {
                ev.conversation
            };
            ParsedEvent::Agy {
                conversation,
                is_root,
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
        } => claude_mailbox(&hub, session, agent, tool, *input).or_else(|e| {
            // A worker that Swarmyard started is known without a `join`.
            if token.is_empty() || agent != "main" {
                return Err(e);
            }
            let known = hub.resolve(token)?;
            hub.bind(&known, "claude", session, agent)?;
            Ok(known)
        }),
        ParsedEvent::Codex { .. } => {
            if token.is_empty() {
                Err(HubError::NoBinding)
            } else {
                hub.resolve(token)
            }
        }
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

    let lead_session = match &parsed {
        ParsedEvent::Claude { session, agent, .. } if token.is_empty() && agent == "main" => {
            Some(session.as_str())
        }
        ParsedEvent::Codex { session, is_main } if token.is_empty() && *is_main => {
            Some(session.as_str())
        }
        ParsedEvent::Agy {
            conversation,
            is_root,
            ..
        } if token.is_empty() && *is_root => Some(conversation.as_str()),
        _ => None,
    };
    let lead_session = lead_session.filter(|s| !s.is_empty());
    let finished_notes = lead_session
        .map(|s| hub.take_finished_notes(cli, s))
        .unwrap_or_default();
    let finished_text = format_finished_notes(&finished_notes);

    if let Ok(agent) = &agent_res
        && cli == "claude"
    {
        hub.at_work(agent, StartedBy::of(token));
    }
    let led = lead_session.and_then(|s| hub.started_by(cli, s).ok());
    let mut sent_with_mailbox = false;
    // One event takes one answer, so a second mailbox waits for the next one.
    for agent in agent_res.ok().into_iter().chain(led) {
        let _ = hub.deliver(&agent, &mut |messages| {
            sent_with_mailbox = true;
            let envelope = hub.envelope(messages);
            let combined = if finished_text.is_empty() {
                envelope
            } else {
                format!("{envelope}\n\n{finished_text}")
            };
            emit(&parsed, &combined, send)
        });
        if sent_with_mailbox {
            break;
        }
    }
    if !sent_with_mailbox && !finished_text.is_empty() {
        let _ = emit(&parsed, &finished_text, send);
    }
}

fn emit(
    parsed: &ParsedEvent<'_>,
    context: &str,
    send: &mut dyn FnMut(Value) -> Result<(), String>,
) -> Result<(), String> {
    match parsed {
        ParsedEvent::Agy { result, .. } => {
            send(json!({ "overwriteResult": format!("{result}\n\n{context}") }))
        }
        ParsedEvent::Claude { .. } | ParsedEvent::Codex { .. } => send(json!({
            "hookSpecificOutput": {
                "hookEventName": "PostToolUse",
                "additionalContext": context,
            }
        })),
    }
}

fn format_finished_notes(notes: &[FinishedNotice]) -> String {
    if notes.is_empty() {
        return String::new();
    }
    let clean = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    };
    let mut lines = Vec::with_capacity(notes.len());
    for n in notes {
        let state = name_of(n.state);
        let why = if n.why.is_empty() {
            String::new()
        } else {
            format!(" ({})", clean(&n.why))
        };
        let (what, tool) = if n.one_shot {
            ("Agent", "agent_result")
        } else {
            ("Swarm", "swarm_wait")
        };
        let where_result = if n.result_path.is_empty() {
            format!("Call {tool} with id {} to read the result.", n.swarm_id)
        } else {
            format!(
                "Result file: {} (or call {tool} with id {}).",
                clean(&n.result_path),
                n.swarm_id
            )
        };
        lines.push(format!(
            "{what} {} finished — {state}{why}: {}\nProject: {}\n{where_result}",
            n.swarm_id,
            clean(&n.goal),
            clean(&n.project),
        ));
    }
    format!(
        "<swarmyard-swarm-finished note=\"{SWARM_RESULT_NOTICE}\">\n{}\n</swarmyard-swarm-finished>",
        lines.join("\n\n")
    )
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::advice::{AdviceError, Notifier};
    use crate::config::{Config, DEFAULT_YAML};
    use crate::live;
    use crate::runner::worker::{RunningWorker, WorkerEnd, WorkerSpec, Workers};
    use crate::swarm::{Action, PlanStepSpec, StartRequest, Starter, SwarmDeps};
    use std::collections::HashMap;
    use std::io::Cursor;
    use std::sync::Arc;
    use std::time::Duration;

    struct DummyNotifier;
    impl Notifier for DummyNotifier {
        fn notify(&self, _title: &str, _message: &str) -> Result<(), AdviceError> {
            Ok(())
        }
    }

    struct DoneWorkers;
    struct DoneWorker;
    impl RunningWorker for DoneWorker {
        fn process(&self) -> Option<crate::runner::worker::ProcessId> {
            None
        }
        fn wait(&mut self, _at_most: Duration) -> Option<WorkerEnd> {
            Some(WorkerEnd::Done {
                text: "done".into(),
                structured: None,
            })
        }
        fn stop(&mut self) {}
    }
    impl Workers for DoneWorkers {
        fn start(&self, _spec: WorkerSpec) -> Result<Box<dyn RunningWorker>, String> {
            Ok(Box::new(DoneWorker))
        }
    }

    fn seed_finished_swarm(
        dir: &Path,
        db_path: &Path,
        cli: &str,
        session: &str,
        goal: &str,
    ) -> i64 {
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let store = Store::open(db_path).unwrap();
        let cfg = Arc::new(Config::from_yaml(DEFAULT_YAML, "default").unwrap());
        let now: Timestamp = "2026-12-18T12:00:00Z".parse().unwrap();
        let deps = SwarmDeps {
            store,
            state_dir: dir.to_path_buf(),
            config: Arc::new(move || Ok(Arc::clone(&cfg))),
            readers: HashMap::new(),
            notifier: Arc::new(DummyNotifier),
            now: Arc::new(move || now),
            awake_ms: Arc::new(|| 0),
            chooser: None,
            workers: Arc::new(DoneWorkers),
            end_leftover: Arc::new(|_| {}),
            launch_engine: Arc::new(|_| Ok(())),
            keep_awake: false,
        };
        let req = StartRequest {
            workspace: repo,
            name: goal.to_string(),
            goal: goal.to_string(),
            steps: vec![PlanStepSpec {
                id: "s1".to_string(),
                kind: "exploration".to_string(),
                difficulty: "low".to_string(),
                model: String::new(),
                choice: None,
                effort: String::new(),
                prompt: "look".to_string(),
                returns: Default::default(),
                after: Vec::new(),
                for_each: None,
                variants: None,
                repeat: None,
                edits: false,
            }],
            ..Default::default()
        };
        let id = swarm::start(
            &deps,
            req,
            Starter {
                cli: cli.to_string(),
                session: session.to_string(),
            },
        )
        .unwrap()
        .swarm_id
        .unwrap();
        swarm::control(&deps, id, Action::Stop).unwrap();
        id
    }

    fn call_hook(cli: &str, token: &str, db_path: &Path, payload: Value) -> String {
        let raw = payload.to_string();
        let mut input = Cursor::new(raw.into_bytes());
        let mut output = Vec::new();
        hook(cli, token, db_path, &mut input, &mut output);
        String::from_utf8(output).unwrap().trim().to_string()
    }

    #[test]
    fn messages_reach_the_workers_of_a_swarm_and_the_session_that_started_it() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("swarmyard.db");
        let store = Store::open(&db).unwrap();
        let hub = Hub::with_system_clock(store.clone());
        let nobody = crate::hub::Participant::default();
        let make = |steps: usize| {
            let steps = vec![nobody.clone(); steps];
            let run = store.write_tx(|tx| {
                let now = Timestamp::now();
                crate::hub::create_run_for_workspace_tx(tx, now, tmp.path(), &nobody, &steps)
            });
            run.unwrap()
        };
        let swarm = make(2);
        store
            .write_tx(|tx| {
                tx.conn().execute(
                    "INSERT INTO swarms(run_id, goal, project, plan_json, weekly_share, state, \
                     progress_at, started_at, lead_cli, lead_session) \
                     VALUES (?1, 'g', 'p', '{}', 10, 'running', 0, 0, 'claude', 'lead')",
                    [swarm.run_id],
                )?;
                Ok::<_, crate::store::StoreError>(())
            })
            .unwrap();
        let tool = |token: &str, session: &str| {
            let event = json!({"hook_event_name": "PostToolUse", "session_id": session,
                "tool_name": "Read"});
            call_hook("claude", token, &db, event)
        };
        for (step, token) in swarm.step_tokens.iter().enumerate() {
            let agent = hub.resolve(token).unwrap();
            hub.bind(&agent, "claude", &format!("w{step}"), "main")
                .unwrap();
        }
        hub.post_from_session(swarm.run_id, "all", "stop after this")
            .unwrap();
        hub.post_from_session(swarm.run_id, "coord", "how far are you?")
            .unwrap();
        hub.post(&swarm.step_tokens[0], "coord", "t", "found it", None)
            .unwrap();
        for worker in ["w0", "w1"] {
            let got = tool("", worker);
            assert!(
                got.contains("stop after this") && got.contains("coord"),
                "{got}"
            );
            assert!(!got.contains("how far"), "{got}");
            assert_eq!(tool("", worker), "{}", "once");
        }
        let got = tool("", "lead");
        assert!(
            got.contains("how far") && got.contains("another session"),
            "{got}"
        );
        assert!(got.contains("found it"), "{got}");
        assert_eq!(tool("", "lead"), "{}");
        assert_eq!(tool("", "somebody"), "{}");

        // A worker that Swarmyard started is known by its token, without a join. An
        // agent of its own is not.
        let other = make(1);
        let token = &other.step_tokens[0];
        hub.post_from_session(other.run_id, "1", "hi there")
            .unwrap();
        let event = json!({"hook_event_name": "PostToolUse", "session_id": "new",
            "agent_id": "sub", "tool_name": "Read"});
        assert_eq!(call_hook("claude", token, &db, event), "{}");
        assert!(tool(token, "new").contains("hi there"));
        let known = hub.lookup("claude", "new", "main").unwrap();
        assert_eq!(known.run_id(), other.run_id);
        assert_eq!(tool("not a token", "stranger"), "{}");

        // In a run of somebody else it never speaks for the coordinator.
        let run = make(1);
        hub.post_from_session(run.run_id, "1", "hello").unwrap();
        let got = hub.inbox(&run.step_tokens[0], 0, 0).unwrap();
        assert_eq!(got[0].from_step, "another session");
        hub.close(&run.coordinator_token).unwrap();
        assert!(hub.post_from_session(run.run_id, "1", "late").is_err());
        assert!(hub.post_from_session(999, "all", "x").is_err());
    }

    #[test]
    fn a_claude_agent_is_done_when_its_turn_ends_and_goes_on_with_the_next_tool() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("swarmyard.db");
        let store = Store::open(&db).unwrap();
        let steps = vec![crate::hub::Participant::default(); 2];
        let run = store
            .write_tx(|tx| {
                crate::hub::create_run_for_workspace_tx(
                    tx,
                    Timestamp::now(),
                    tmp.path(),
                    &crate::hub::Participant::default(),
                    &steps,
                )
            })
            .unwrap();
        let hub = Hub::with_system_clock(store.clone());
        for (step, native) in ["main", "sub-1"].iter().enumerate() {
            let agent = hub.resolve(&run.step_tokens[step]).unwrap();
            hub.bind(&agent, "claude", "c-1", native).unwrap();
        }
        let states = || {
            let live = live::load(&store, None, Timestamp::now()).unwrap();
            let agents = live.groups[0].agents.iter();
            agents.map(|a| a.state).collect::<Vec<_>>()
        };
        use live::AgentState::{Done, Running};
        let call = |payload: Value| assert_eq!(call_hook("claude", "", &db, payload), "{}");

        assert_eq!(states(), [Running, Running]);
        let task = json!([{"id": "1", "type": "shell", "status": "running"}]);
        call(json!({"hook_event_name": "Stop", "session_id": "c-1", "background_tasks": task}));
        assert_eq!(states(), [Running, Running], "it waits for its own work");
        call(json!({"hook_event_name": "Stop", "session_id": "c-2"}));
        assert_eq!(states(), [Running, Running], "another session");
        call(
            json!({"hook_event_name": "SubagentStop", "session_id": "c-1", "agent_id": "sub-1",
            "background_tasks": task}),
        );
        assert_eq!(states(), [Running, Done]);
        call(
            json!({"hook_event_name": "PostToolUse", "session_id": "c-1", "agent_id": "sub-1",
            "tool_name": "Read"}),
        );
        assert_eq!(states(), [Running, Running]);
        call(json!({"hook_event_name": "Stop", "session_id": "c-1", "background_tasks": []}));
        assert_eq!(states(), [Done, Running]);
    }

    #[test]
    fn the_hooks_of_a_worker_that_swarmyard_started_change_no_row() {
        use crate::hub::test_support::{add_attempt, attempts};
        use crate::stats::record::{self, Owner, Starter as By};
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("swarmyard.db");
        let store = Store::open(&db).unwrap();
        let hub = Hub::with_system_clock(store.clone());
        let nobody = crate::hub::Participant::default();
        let run = hub
            .create_run(&nobody, &[nobody.clone(), nobody.clone(), nobody.clone()])
            .unwrap();
        let agents: Vec<Agent> = (run.step_tokens.iter())
            .map(|t| hub.resolve(t).unwrap())
            .collect();
        let now = Timestamp::now();
        store
            .write_tx(|tx| {
                for a in &agents[..2] {
                    let (run, agent) = (a.run_id, a.id);
                    add_attempt(tx, Owner::Plan { run, agent });
                }
                // One that `exec` runs, one that it runs after the session did, and
                // one of a swarm.
                record::start_planned(tx, agents[0].id, By::Exec, now).unwrap();
                let native = record::start_planned(tx, agents[1].id, By::Native, now).unwrap();
                record::end(tx, native, crate::stats::Outcome::Done, now);
                let (run, agent) = (agents[2].run_id, agents[2].id);
                let swarm = add_attempt(tx, Owner::Swarm { run, agent });
                record::start(tx, swarm, now);
                Ok::<_, crate::store::StoreError>(())
            })
            .unwrap();
        let rows = || store.view(attempts).unwrap();
        let before = rows();
        assert_eq!(before.len(), 3);
        let events = |session: &str, token: &str| {
            for event in ["PostToolUse", "Stop", "PostToolUse", "Stop"] {
                let payload = json!({"hook_event_name": event, "session_id": session,
                    "tool_name": "Read"});
                assert_eq!(call_hook("claude", token, &db, payload), "{}");
            }
        };
        for (i, token) in run.step_tokens.iter().enumerate() {
            events(&format!("w{i}"), token);
        }
        assert_eq!(rows(), before);
        // The same events of a session's own agent do.
        events("w1", "");
        let after = rows();
        assert_eq!((&after[0], &after[2]), (&before[0], &before[2]));
        assert!(after[1].ended > before[1].ended, "{after:?}");
    }

    #[test]
    fn a_finished_note_names_the_tool_that_reads_it() {
        let note = |one_shot| FinishedNotice {
            swarm_id: 7,
            one_shot,
            goal: "Look".into(),
            project: "/p".into(),
            state: swarm::SwarmState::Done,
            why: String::new(),
            result_path: "/r.md".into(),
        };
        let agent = format_finished_notes(&[note(true)]);
        assert!(agent.contains("Agent 7 finished") && agent.contains("agent_result with id 7"));
        assert!(!agent.contains("swarm_wait"));
        let swarm = format_finished_notes(&[note(false)]);
        assert!(swarm.contains("Swarm 7 finished") && swarm.contains("swarm_wait with id 7"));
    }

    #[test]
    fn finished_swarm_is_announced_once_only_to_starting_session_across_all_three_clis() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("swarmyard.db");

        // 1. Claude session "c-starter".
        let id_claude = seed_finished_swarm(
            tmp.path(),
            &db,
            "claude",
            "c-starter",
            "Review <auth> & tokens",
        );

        // Other Claude session, subagent in starting session, worker with token, and Codex with same session id get nothing.
        assert_eq!(
            call_hook(
                "claude",
                "",
                &db,
                json!({"session_id": "c-other", "tool_name": "Read", "hook_event_name": "PostToolUse"})
            ),
            "{}"
        );
        assert_eq!(
            call_hook(
                "claude",
                "",
                &db,
                json!({"session_id": "c-starter", "agent_id": "sub-1", "tool_name": "Read", "hook_event_name": "PostToolUse"})
            ),
            "{}"
        );
        assert_eq!(
            call_hook(
                "claude",
                "worker-token",
                &db,
                json!({"session_id": "c-starter", "tool_name": "Read", "hook_event_name": "PostToolUse"})
            ),
            "{}"
        );
        assert_eq!(
            call_hook(
                "codex",
                "",
                &db,
                json!({"session_id": "c-starter", "tool_name": "Bash", "hook_event_name": "PostToolUse"})
            ),
            "{}"
        );

        // Starting session receives the finished notice once, HTML-escaped and tagged as data.
        let first = call_hook(
            "claude",
            "",
            &db,
            json!({"session_id": "c-starter", "tool_name": "Read", "hook_event_name": "PostToolUse"}),
        );
        let parsed: Value = serde_json::from_str(&first).unwrap();
        let ctx = parsed["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(ctx.contains(&format!("Swarm {id_claude} finished")));
        assert!(ctx.contains("Review &lt;auth&gt; &amp; tokens"));
        assert!(ctx.contains("result.md"));
        assert!(ctx.contains("<swarmyard-swarm-finished"));

        // Never announced a second time.
        assert_eq!(
            call_hook(
                "claude",
                "",
                &db,
                json!({"session_id": "c-starter", "tool_name": "Read", "hook_event_name": "PostToolUse"})
            ),
            "{}"
        );

        // 2. Codex session "cx-starter".
        let id_codex = seed_finished_swarm(tmp.path(), &db, "codex", "cx-starter", "Audit parser");
        assert_eq!(
            call_hook(
                "codex",
                "",
                &db,
                json!({"session_id": "cx-starter", "agent_id": "child", "hook_event_name": "PostToolUse"})
            ),
            "{}"
        );
        let cx_out = call_hook(
            "codex",
            "",
            &db,
            json!({"session_id": "cx-starter", "hook_event_name": "PostToolUse"}),
        );
        assert!(cx_out.contains(&format!("Swarm {id_codex} finished")));
        assert_eq!(
            call_hook(
                "codex",
                "",
                &db,
                json!({"session_id": "cx-starter", "hook_event_name": "PostToolUse"})
            ),
            "{}"
        );

        // 3. Antigravity root conversation "agy-root".
        let id_agy = seed_finished_swarm(tmp.path(), &db, "agy", "agy-root", "Inspect retries");
        // Subagent conversation inside agy-root does not consume the root's notice.
        assert_eq!(
            call_hook(
                "agy",
                "",
                &db,
                json!({
                    "hookEventName": "PostToolUse",
                    "conversationId": "agy-sub",
                    "rootConversationId": "agy-root",
                    "toolCall": {"name": "read_file"},
                    "result": "ok"
                })
            ),
            "{}"
        );
        let agy_out = call_hook(
            "agy",
            "",
            &db,
            json!({
                "hookEventName": "PostToolUse",
                "conversationId": "agy-root",
                "rootConversationId": "agy-root",
                "toolCall": {"name": "read_file"},
                "result": "tool output"
            }),
        );
        let agy_val: Value = serde_json::from_str(&agy_out).unwrap();
        let overwrite = agy_val["overwriteResult"].as_str().unwrap();
        assert!(overwrite.starts_with("tool output\n\n<swarmyard-swarm-finished"));
        assert!(overwrite.contains(&format!("Swarm {id_agy} finished")));
        assert_eq!(
            call_hook(
                "agy",
                "",
                &db,
                json!({
                    "hookEventName": "PostToolUse",
                    "rootConversationId": "agy-root",
                    "toolCall": {"name": "read_file"},
                    "result": "tool output"
                })
            ),
            "{}"
        );
    }
}

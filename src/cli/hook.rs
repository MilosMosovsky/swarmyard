//! `swarmyard hook <claude|codex|agy|deny>` PostToolUse mailbox push command.

use crate::cli::{CliEnv, parse_common_flags};
use crate::push;
use crate::push::PushHub;
use std::io::Write;
use std::path::Path;

pub fn run(env: &mut CliEnv, args: &[String]) -> i32 {
    run_with(env, args, push::open_hub)
}

pub(crate) fn run_with<H, F>(env: &mut CliEnv, args: &[String], open_hub: F) -> i32
where
    H: PushHub,
    F: FnOnce(&Path) -> Result<H, String>,
{
    if let Ok(pos) = parse_common_flags(env, args, false)
        && pos.len() == 1
    {
        if pos[0] == "deny" {
            let _ = writeln!(
                env.stdout,
                r#"{{"decision":"deny","reason":"Swarmyard does not allow this tool here"}}"#
            );
            return 0;
        }
        let token = std::env::var(crate::TOKEN_ENV).unwrap_or_default();
        let db_path = env.db_path.clone();
        push::hook_with(
            &pos[0],
            &token,
            move || open_hub(&db_path),
            &mut *env.stdin,
            &mut *env.stdout,
        );
        return 0;
    }
    let _ = writeln!(env.stdout, "{{}}");
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::test_support::test_cli_env;
    use crate::hub::{Agent, HubError, MESSAGE_NOTICE, Message, Participant};
    use crate::runner::test_support::ProcessGuard;
    use jiff::Timestamp;
    use serde_json::{Value, json};
    use std::collections::{BTreeMap, HashMap};
    use std::fs;
    use std::io::{self, Write};
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    struct FakeHubState {
        closed: bool,
        tokens: HashMap<String, Agent>,
        bindings: HashMap<(String, String, String), i64>,
        agents_by_id: HashMap<i64, Agent>,
        messages: Vec<Message>,
        cursors: HashMap<i64, i64>,
        next_msg_id: i64,
    }

    #[derive(Clone)]
    struct FakeHub(Arc<Mutex<FakeHubState>>);

    impl FakeHub {
        fn new(steps: usize) -> (Self, String, Vec<String>) {
            let mut tokens = HashMap::new();
            let mut agents_by_id = HashMap::new();
            let coord_tok = "coord-token".to_string();
            let coord = Agent {
                id: 1,
                run_id: 1,
                step: "coord".into(),
                role: "coordinator".into(),
                participant: Participant::default(),
                workspace: String::new(),
                workspace_identity: String::new(),
            };
            tokens.insert(coord_tok.clone(), coord.clone());
            agents_by_id.insert(coord.id, coord);

            let mut step_tokens = Vec::new();
            for i in 0..steps {
                let id = (i + 2) as i64;
                let tok = format!("step-token-{}", i + 1);
                let agent = Agent {
                    id,
                    run_id: 1,
                    step: (i + 1).to_string(),
                    role: "worker".into(),
                    participant: Participant {
                        cli_model_id: "gpt-6.2-sol".into(),
                        model: "sol".into(),
                        origin: "openai".into(),
                    },
                    workspace: String::new(),
                    workspace_identity: String::new(),
                };
                tokens.insert(tok.clone(), agent.clone());
                agents_by_id.insert(id, agent);
                step_tokens.push(tok);
            }

            let state = FakeHubState {
                closed: false,
                tokens,
                bindings: HashMap::new(),
                agents_by_id,
                messages: Vec::new(),
                cursors: HashMap::new(),
                next_msg_id: 1,
            };
            (Self(Arc::new(Mutex::new(state))), coord_tok, step_tokens)
        }

        fn post(&self, to_step: &str, topic: &str, body: &str) -> i64 {
            let mut st = self.0.lock().unwrap();
            let to_agent = st
                .agents_by_id
                .values()
                .find(|a| a.step == to_step)
                .map(|a| a.id)
                .expect("recipient step");
            let id = st.next_msg_id;
            st.next_msg_id += 1;
            st.messages.push(Message {
                id,
                run_id: 1,
                from_agent: 1,
                from_step: "coord".into(),
                to_agent: Some(to_agent),
                topic: topic.into(),
                body: body.into(),
                reply_to: None,
                created_at: Timestamp::UNIX_EPOCH,
            });
            id
        }

        fn inbox(&self, token: &str) -> Vec<Message> {
            let st = self.0.lock().unwrap();
            let a = st.tokens.get(token).expect("token");
            st.messages
                .iter()
                .filter(|m| m.to_agent == Some(a.id))
                .cloned()
                .collect()
        }

        fn close(&self) -> BTreeMap<String, i64> {
            let mut st = self.0.lock().unwrap();
            st.closed = true;
            let mut unread = BTreeMap::new();
            for a in st.agents_by_id.values() {
                let cursor = st.cursors.get(&a.id).copied().unwrap_or(0);
                let count = st
                    .messages
                    .iter()
                    .filter(|m| m.to_agent == Some(a.id) && m.id > cursor)
                    .count() as i64;
                if count > 0 {
                    unread.insert(a.step.clone(), count);
                }
            }
            unread
        }
    }

    fn fake_envelope(messages: &[Message]) -> String {
        let raw = serde_json::to_string(messages).unwrap();
        let escaped = raw
            .replace('&', "\\u0026")
            .replace('<', "\\u003c")
            .replace('>', "\\u003e");
        format!("<swarmyard-messages note=\"{MESSAGE_NOTICE}\">\n{escaped}\n</swarmyard-messages>")
    }

    impl PushHub for FakeHub {
        fn resolve(&self, token: &str) -> Result<Agent, HubError> {
            let st = self.0.lock().unwrap();
            if st.closed {
                return Err(HubError::RunClosed);
            }
            st.tokens.get(token).cloned().ok_or(HubError::InvalidToken)
        }

        fn bind(
            &self,
            agent: &Agent,
            cli: &str,
            native_session: &str,
            native_agent: &str,
        ) -> Result<(), HubError> {
            let mut st = self.0.lock().unwrap();
            if st.closed {
                return Err(HubError::RunClosed);
            }
            let key = (
                cli.to_string(),
                native_session.to_string(),
                native_agent.to_string(),
            );
            if let Some(&existing) = st.bindings.get(&key)
                && existing != agent.id
            {
                return Err(HubError::BindingInUse);
            }
            st.bindings.insert(key, agent.id);
            Ok(())
        }

        fn lookup(
            &self,
            cli: &str,
            native_session: &str,
            native_agent: &str,
        ) -> Result<Agent, HubError> {
            let st = self.0.lock().unwrap();
            if st.closed {
                return Err(HubError::RunClosed);
            }
            let key = (
                cli.to_string(),
                native_session.to_string(),
                native_agent.to_string(),
            );
            let id = st.bindings.get(&key).copied().ok_or(HubError::NoBinding)?;
            st.agents_by_id.get(&id).cloned().ok_or(HubError::NoBinding)
        }

        fn deliver(
            &self,
            agent: &Agent,
            send: &mut dyn FnMut(&[Message]) -> Result<(), String>,
        ) -> Result<(), HubError> {
            let pending: Vec<Message> = {
                let st = self.0.lock().unwrap();
                if st.closed {
                    return Err(HubError::RunClosed);
                }
                let cursor = st.cursors.get(&agent.id).copied().unwrap_or(0);
                st.messages
                    .iter()
                    .filter(|m| m.to_agent == Some(agent.id) && m.id > cursor)
                    .cloned()
                    .collect()
            };
            if pending.is_empty() {
                return Ok(());
            }
            let last_id = pending.last().unwrap().id;
            if send(&pending).is_ok() {
                self.0.lock().unwrap().cursors.insert(agent.id, last_id);
            }
            Ok(())
        }

        fn envelope(&self, messages: &[Message]) -> String {
            fake_envelope(messages)
        }
    }

    fn hook_fixture(name: &str) -> String {
        fs::read_to_string(
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/hooks")
                .join(format!("{name}.json")),
        )
        .expect("read hook fixture")
    }

    fn invoke_hook(hub: &FakeHub, input: &str, args: &[&str]) -> String {
        let (mut env, out, diag) = test_cli_env(input.as_bytes());
        env.db_path = PathBuf::from("/fake/swarmyard.db");
        let h = hub.clone();
        let arg_vec: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
        let code = run_with(&mut env, &arg_vec, move |_| Ok(h));
        assert_eq!(code, 0, "stderr = {:?}", diag.to_string_lossy());
        assert!(diag.to_string_lossy().is_empty());
        out.to_string_lossy().trim().to_string()
    }

    fn assert_hook_output(output: &str, cli: &str, original: &str, envelope: &str) {
        let want = if cli == "agy" {
            json!({ "overwriteResult": format!("{original}\n\n{envelope}") })
        } else {
            json!({
                "hookSpecificOutput": {
                    "hookEventName": "PostToolUse",
                    "additionalContext": envelope,
                }
            })
        };
        assert_eq!(output, serde_json::to_string(&want).unwrap());
    }

    #[test]
    fn test_claude_join_binds_main_subagent_and_workflow() {
        let mut guard = ProcessGuard::acquire();
        let (hub, coord_tok, step_tokens) = FakeHub::new(3);
        // Claude must use the native identity, not SWARMYARD_TOKEN.
        guard.set_env(crate::TOKEN_ENV, &coord_tok);

        let names = ["claude-main", "claude-subagent", "claude-workflow"];
        let mut calls = Vec::new();
        for (i, name) in names.iter().enumerate() {
            let event = hook_fixture(name).replace("FIXTURE_TOKEN", &step_tokens[i]);
            assert_eq!(invoke_hook(&hub, &event, &["claude"]), "{}");
            let mut call: Value = serde_json::from_str(&event).unwrap();
            call["tool_name"] = json!("Read");
            call["tool_input"] = json!({ "file_path": "README.md" });
            if i == 0 {
                // Absent and JSON null both refer to main.
                call["agent_id"] = Value::Null;
            }
            calls.push(serde_json::to_string(&call).unwrap());
            hub.post(&(i + 1).to_string(), "check", name);
        }

        for (i, name) in names.iter().enumerate() {
            let msgs = hub.inbox(&step_tokens[i]);
            assert_eq!(msgs.len(), 1);
            assert_eq!(msgs[0].body, *name);
            let got = invoke_hook(&hub, &calls[i], &["claude"]);
            assert_hook_output(&got, "claude", "", &fake_envelope(&msgs));
            assert_eq!(invoke_hook(&hub, &calls[i], &["claude"]), "{}");
        }
    }

    #[test]
    fn test_token_hook_preserves_tool_result() {
        let mut guard = ProcessGuard::acquire();
        let cases = [
            ("codex", "codex", ""),
            ("agy", "agy-string", "first line\nsecond line"),
            (
                "agy",
                "agy-object",
                r#"{"text":"original","sequence":9007199254740993}"#,
            ),
        ];
        for (cli, fixture, original) in cases {
            let (hub, _coord, step_tokens) = FakeHub::new(1);
            guard.set_env(crate::TOKEN_ENV, &step_tokens[0]);
            hub.post("1", "status", "ready");

            let event = hook_fixture(fixture);
            assert_eq!(invoke_hook(&hub, &format!("{event}garbage"), &[cli]), "{}");

            let msgs = hub.inbox(&step_tokens[0]);
            let got = invoke_hook(&hub, &event, &[cli]);
            assert_hook_output(&got, cli, original, &fake_envelope(&msgs));
            assert_eq!(invoke_hook(&hub, &event, &[cli]), "{}");
        }
    }

    #[test]
    fn test_hook_fails_open() {
        let mut guard = ProcessGuard::acquire();
        let (hub, _coord, _steps) = FakeHub::new(1);
        guard.set_env(crate::TOKEN_ENV, "");

        let cases = [
            ("claude", r#"{"session_id":"unbound","tool_name":"Read"}"#),
            (
                "claude",
                r#"{"session_id":"s","tool_name":"mcp__alias__join","tool_input":{"token":"unknown"}}"#,
            ),
            ("claude", "{"),
            ("claude", "null"),
            ("codex", "{}"),
            ("agy", "{}"),
            ("unknown", "{}"),
        ];
        for (cli, input) in cases {
            assert_eq!(invoke_hook(&hub, input, &[cli]), "{}", "{cli} {input:?}");
        }

        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("absent").join("swarmyard.db");
        for args in [vec![], vec!["--bogus"], vec!["claude"]] {
            let (mut env, out, diag) = test_cli_env(hook_fixture("claude-main").into_bytes());
            env.db_path = missing.clone();
            let arg_vec: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
            let code = run_with(&mut env, &arg_vec, |_| Err::<FakeHub, _>("absent".into()));
            assert_eq!(code, 0);
            assert!(diag.to_string_lossy().is_empty());
            assert_eq!(out.to_string_lossy().trim(), "{}");
        }
        assert!(
            !missing.parent().unwrap().exists(),
            "hook touched missing state"
        );
    }

    #[test]
    fn test_claude_join_delivers_waiting_message() {
        let mut guard = ProcessGuard::acquire();
        guard.set_env(crate::TOKEN_ENV, "");
        let (hub, _coord, step_tokens) = FakeHub::new(1);
        hub.post("1", "status", "waiting");
        let msgs = hub.inbox(&step_tokens[0]);
        let event = hook_fixture("claude-subagent").replace("FIXTURE_TOKEN", &step_tokens[0]);
        let got = invoke_hook(&hub, &event, &["claude"]);
        assert_hook_output(&got, "claude", "", &fake_envelope(&msgs));
    }

    #[test]
    fn test_closed_run_hook_keeps_unread_count() {
        let mut guard = ProcessGuard::acquire();
        let (hub, _coord, step_tokens) = FakeHub::new(1);
        guard.set_env(crate::TOKEN_ENV, &step_tokens[0]);
        hub.post("1", "status", "waiting");
        hub.close();
        assert_eq!(invoke_hook(&hub, &hook_fixture("codex"), &["codex"]), "{}");
        let counts = hub.close();
        assert_eq!(counts.get("1"), Some(&1));
    }

    #[test]
    fn test_advisor_deny_hook() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("absent.db");
        let (mut env, out, diag) = test_cli_env("{}");
        env.db_path = missing.clone();
        let code = run(&mut env, &["deny".into()]);
        assert_eq!(code, 0);
        assert!(diag.to_string_lossy().is_empty());
        assert_eq!(
            out.to_string_lossy().trim(),
            r#"{"decision":"deny","reason":"Swarmyard does not allow this tool here"}"#
        );
        assert!(!missing.exists(), "deny hook opened DB");
    }

    struct ClosedOutput;
    impl Write for ClosedOutput {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed pipe"))
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn test_hook_retries_after_closed_output() {
        let mut guard = ProcessGuard::acquire();
        let (hub, _coord, step_tokens) = FakeHub::new(1);
        guard.set_env(crate::TOKEN_ENV, &step_tokens[0]);
        hub.post("1", "topic", "retry me");
        let event = hook_fixture("codex");

        let (mut env, _out, _diag) = test_cli_env(event.as_bytes());
        env.stdout = Box::new(ClosedOutput);
        env.db_path = PathBuf::from("/fake/swarmyard.db");
        let h = hub.clone();
        run_with(&mut env, &["codex".into()], move |_| Ok(h));

        let got = invoke_hook(&hub, &event, &["codex"]);
        assert!(got.contains("retry me"), "message lost: {got}");
        assert_eq!(invoke_hook(&hub, &event, &["codex"]), "{}");
    }

    #[test]
    fn test_agy_conversation_shares_claude_mailbox() {
        let mut guard = ProcessGuard::acquire();
        let (hub, _coord, step_tokens) = FakeHub::new(1);
        let claude = hook_fixture("claude-main").replace("FIXTURE_TOKEN", &step_tokens[0]);
        invoke_hook(&hub, &claude, &["claude"]);

        let agy_event = hook_fixture("agy-string");
        guard.set_env(crate::TOKEN_ENV, &step_tokens[0]);
        invoke_hook(&hub, &agy_event, &["agy"]);
        guard.set_env(crate::TOKEN_ENV, "");

        hub.post("1", "topic", "agy mail");
        let got = invoke_hook(&hub, &agy_event, &["agy"]);
        assert!(got.contains("agy mail"), "expected agy mail: {got}");

        let mut c: Value = serde_json::from_str(&claude).unwrap();
        c["tool_name"] = json!("Read");
        c.as_object_mut().unwrap().remove("tool_input");
        let raw = serde_json::to_string(&c).unwrap();

        hub.post("1", "topic", "Claude mail");
        let got = invoke_hook(&hub, &raw, &["claude"]);
        assert!(got.contains("Claude mail"), "expected Claude mail: {got}");
    }
}

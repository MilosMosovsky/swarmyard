//! `swarmyard guard [claude|codex|agy]` command: PreToolUse hook enforcing `plan` first.

use crate::cli::CliEnv;
use crate::guard::Guard;
use std::ffi::OsString;

pub fn run(env: &mut CliEnv, args: &[String]) -> i32 {
    run_with_env(env, args, |k| std::env::var_os(k))
}

pub(crate) fn run_with_env<F>(env: &mut CliEnv, args: &[String], get_env: F) -> i32
where
    F: Fn(&str) -> Option<OsString>,
{
    let Some(host) = parse_guard_args(args) else {
        let _ = env.stdout.write_all(b"{}\n");
        return 0;
    };
    let online = (env.guard_online)(&host);
    let guard = Guard {
        host,
        online: Some(online),
    };
    guard.run_with_env(&mut env.stdin, &mut env.stdout, get_env);
    0
}

fn parse_guard_args(args: &[String]) -> Option<String> {
    let mut positional = Vec::new();
    let mut i = 0;
    let mut stop_flags = false;
    while i < args.len() {
        let arg = &args[i];
        if !stop_flags && arg == "--" {
            stop_flags = true;
            i += 1;
            continue;
        }
        if !stop_flags && arg.starts_with('-') && arg != "-" {
            if arg == "--config" || arg == "-config" || arg == "--db" || arg == "-db" {
                i += 2;
                if i > args.len() {
                    return None;
                }
                continue;
            }
            if arg.starts_with("--config=")
                || arg.starts_with("-config=")
                || arg.starts_with("--db=")
                || arg.starts_with("-db=")
            {
                i += 1;
                continue;
            }
            return None;
        }
        positional.push(arg.clone());
        i += 1;
    }
    match positional.len() {
        0 => Some("claude".to_string()),
        1 => Some(positional.into_iter().next().unwrap()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::BoxFuture;
    use crate::advice::AdviceError;
    use crate::advice::Notifier;
    use crate::guard::{OnlineCheck, Server};
    use crate::provider::Reading;
    use crate::provider::codex::{CodexApi, CodexError};
    use jiff::Timestamp;
    use serde_json::json;
    use std::collections::HashMap;
    use std::io::Cursor;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    struct NoopCodex;
    impl CodexApi for NoopCodex {
        fn read(&self) -> BoxFuture<'_, Reading> {
            Box::pin(async { unreachable!() })
        }
        fn redeem<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<String, CodexError>> {
            Box::pin(async { unreachable!() })
        }
    }

    struct NoopNotifier;
    impl Notifier for NoopNotifier {
        fn notify(&self, _: &str, _: &str) -> Result<(), AdviceError> {
            Ok(())
        }
    }

    #[derive(Clone)]
    struct SharedBuf(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn invoke_guard(online: bool, input: &str, args: &[&str]) -> String {
        let out_buf = Arc::new(Mutex::new(Vec::new()));
        let err_buf = Arc::new(Mutex::new(Vec::new()));
        let mut env = CliEnv {
            config_path: PathBuf::new(),
            db_path: PathBuf::new(),
            stdin: Box::new(Cursor::new(input.as_bytes().to_vec())),
            stdout: Box::new(SharedBuf(out_buf.clone())),
            stderr: Box::new(SharedBuf(err_buf.clone())),
            readers: HashMap::new(),
            codex: Arc::new(NoopCodex),
            notifier: Arc::new(NoopNotifier),
            now: Arc::new(Timestamp::now),
            guard_online: Arc::new(move |_| -> OnlineCheck {
                let server = if online {
                    Server::Session
                } else {
                    Server::Missing
                };
                Arc::new(move || Ok(server))
            }),
            missing: std::sync::Arc::new(Default::default),
        };
        let owned_args: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
        let code = run_with_env(&mut env, &owned_args, |_| None);
        assert_eq!(code, 0);
        assert!(err_buf.lock().unwrap().is_empty());
        String::from_utf8(out_buf.lock().unwrap().clone())
            .unwrap()
            .trim()
            .to_string()
    }

    #[test]
    fn guard_command_hosts_and_unknown_args() {
        let dir = tempfile::tempdir().expect("tempdir");
        let claude_path = dir.path().join("claude.jsonl");
        std::fs::write(
            &claude_path,
            "{\"type\":\"user\",\"origin\":{\"kind\":\"human\"},\"message\":{\"content\":\"go\"}}\n",
        )
        .unwrap();
        let claude_in = json!({
            "hook_event_name": "PreToolUse",
            "transcript_path": claude_path,
        })
        .to_string();

        let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/guard");
        let codex_raw = std::fs::read_to_string(fixtures.join("codex-transcript.jsonl")).unwrap();
        let codex_lines: Vec<&str> = codex_raw.trim_end_matches('\n').split('\n').collect();
        let codex_path = dir.path().join("codex.jsonl");
        std::fs::write(&codex_path, format!("{}\n", codex_lines[..5].join("\n"))).unwrap();
        let codex_in = json!({
            "hook_event_name": "PreToolUse",
            "transcript_path": codex_path,
        })
        .to_string();

        let agy_raw = std::fs::read_to_string(fixtures.join("agy-transcript.jsonl")).unwrap();
        let agy_lines: Vec<&str> = agy_raw.trim_end_matches('\n').split('\n').collect();
        let agy_path = dir.path().join("agy.jsonl");
        std::fs::write(&agy_path, format!("{}\n", agy_lines[..5].join("\n"))).unwrap();
        let agy_in = json!({
            "hookEventName": "PreToolUse",
            "transcriptPath": agy_path,
        })
        .to_string();

        for args in [&[][..], &["claude"][..]] {
            let got = invoke_guard(true, &claude_in, args);
            assert!(
                got.contains("mcp__swarmyard__plan"),
                "guard {args:?} = {got}"
            );
        }
        let got_codex = invoke_guard(true, &codex_in, &["codex"]);
        assert!(
            got_codex.contains("mcp__swarmyard__plan"),
            "guard codex = {got_codex}"
        );
        let got_agy = invoke_guard(true, &agy_in, &["agy"]);
        assert!(
            got_agy.contains(r#""decision":"deny""#),
            "guard agy = {got_agy}"
        );

        for args in [&["unknown"][..], &["--bogus"][..], &["claude", "extra"][..]] {
            let got = invoke_guard(true, &claude_in, args);
            assert_eq!(got, "{}", "guard {args:?} = {got}");
        }
    }
}

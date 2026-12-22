//! `swarmyard exec` and `swarmyard install-codex-trust` commands.

use crate::cli::{CliEnv, Flag, parse_common_flags, parse_flags};
use crate::hub::{Agent, Hub};
use crate::runner::RunnerError;
use crate::runner::args::{allowed, check_options};
use crate::store::Store;
use std::io::{self, BufRead, BufReader, Write};
use std::path::Path;
use std::sync::Arc;

pub fn run(env: &mut CliEnv, args: &[String]) -> i32 {
    let now = Arc::clone(&env.now);
    run_with(env, args, move |db_path, token| {
        let st = Store::open_existing(db_path).map_err(|e| format!("open database: {e}"))?;
        let hub = Hub::new(st, Arc::clone(&now));
        hub.resolve(token).map_err(|e| e.to_string())
    })
}

pub(crate) fn run_with<F>(env: &mut CliEnv, args: &[String], resolve_token: F) -> i32
where
    F: FnOnce(&Path, &str) -> Result<Agent, String>,
{
    let split = args.iter().position(|a| a == "--");
    let valid_cli = split
        .and_then(|idx| args.get(idx + 1))
        .is_some_and(|cli| matches!(cli.as_str(), "claude" | "codex" | "agy"));
    let flags = match split {
        Some(idx) if valid_cli => {
            parse_flags(env, &args[..idx], false, &[Flag::Bool("no-mcp")]).ok()
        }
        _ => None,
    };
    let Some((_, flags)) = flags.filter(|(pos, _)| pos.is_empty()) else {
        let _ = writeln!(
            env.stderr,
            "usage: {} exec [--no-mcp] [flags] -- <claude|codex|agy> [options] (stdin: token line, then prompt)",
            crate::APP_NAME
        );
        let _ = writeln!(env.stderr, "\noptions of a worker; others are refused:");
        for (cli, name) in [
            ("claude", "claude"),
            ("codex", "codex exec"),
            ("agy", "agy"),
        ] {
            let _ = writeln!(env.stderr, "  {name}: {}", allowed(cli));
        }
        return 2;
    };
    let split = split.expect("checked above");
    let cli = &args[split + 1];
    let worker_args = &args[split + 2..];

    // Before the token, so that a wrong option shows without a valid one.
    if let Err(err) = check_options(cli, worker_args) {
        let _ = writeln!(env.stderr, "{err}");
        return 1;
    }

    let raw_stdin = std::mem::replace(&mut env.stdin, Box::new(io::empty()));
    let mut input = BufReader::new(raw_stdin);
    let mut line = Vec::new();
    let read_res = input.read_until(b'\n', &mut line);
    if read_res.is_err() || !line.ends_with(b"\n") || line.len() < 2 {
        let _ = writeln!(env.stderr, "missing token line on stdin");
        return 2;
    }
    let token = String::from_utf8_lossy(&line[..line.len() - 1]).into_owned();

    let mut runner = match env.runner() {
        Ok(r) => r,
        Err(err) => {
            let _ = writeln!(env.stderr, "configure runner: {err}");
            return 1;
        }
    };
    runner.stdin = Box::new(input);
    runner.user_mcp = !flags.contains_key("no-mcp");

    let agent = match resolve_token(&runner.db_path, &token) {
        Ok(a) => a,
        Err(msg) => {
            env.restore_outputs(runner.stdout, runner.stderr);
            let _ = writeln!(env.stderr, "{msg}");
            return 1;
        }
    };

    // A refused command is no failed step: the caller corrects it and starts again.
    if let Err(err) = runner.check(&agent, cli, worker_args) {
        env.restore_outputs(runner.stdout, runner.stderr);
        let _ = writeln!(env.stderr, "{err}");
        return 1;
    }

    // Only for the live card: never a reason not to run.
    let hub = Store::open_existing(&runner.db_path)
        .ok()
        .map(|store| Hub::new(store, Arc::clone(&env.now)));
    if let Some(hub) = &hub {
        let _ = hub.mark_joined(&agent);
    }
    let run_res = runner.run(&token, &agent, cli, worker_args);
    if let Some(hub) = &hub {
        let _ = hub.mark_ended(&agent, run_res.is_ok());
    }
    env.restore_outputs(runner.stdout, runner.stderr);
    match run_res {
        Ok(()) => 0,
        Err(err) => {
            let _ = writeln!(env.stderr, "{err}");
            if let RunnerError::Exit { status, .. } = err {
                #[cfg(unix)]
                {
                    use std::os::unix::process::ExitStatusExt;
                    if let Some(sig) = status.signal() {
                        return 128 + sig;
                    }
                }
                return status.code().unwrap_or(1);
            }
            1
        }
    }
}

pub fn run_install_codex_trust(env: &mut CliEnv, args: &[String]) -> i32 {
    let pos = match parse_common_flags(env, args, true) {
        Ok(pos) => pos,
        Err(code) => return code,
    };
    if !pos.is_empty() {
        let _ = writeln!(env.stderr, "usage: {} install-codex-trust", crate::APP_NAME);
        return 2;
    }
    let runner = match env.runner() {
        Ok(r) => r,
        Err(err) => {
            let _ = writeln!(env.stderr, "install Codex trust: {err}");
            return 1;
        }
    };
    let res = runner.install_codex_trust();
    env.restore_outputs(runner.stdout, runner.stderr);
    if let Err(err) = res {
        let _ = writeln!(env.stderr, "install Codex trust: {err}");
        return 1;
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::test_support::test_cli_env;
    use crate::hub::{Agent, Participant};
    use crate::runner::test_support::ProcessGuard;
    use base64::Engine;
    use std::fs;
    use std::path::PathBuf;

    fn make_agent(origin: &str, model: &str, cli_model_id: &str) -> Agent {
        Agent {
            id: 1,
            run_id: 1,
            step: "1".into(),
            role: "worker".into(),
            participant: Participant {
                cli_model_id: cli_model_id.into(),
                model: model.into(),
                origin: origin.into(),
            },
            workspace: String::new(),
            workspace_identity: String::new(),
        }
    }

    fn write_executable(path: &Path, contents: &str) {
        fs::write(path, contents).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
    }

    #[test]
    fn test_exec_streams_and_returns_child_exit_code() {
        let mut guard = ProcessGuard::acquire();
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("swarmyard.db");
        let bin = tempfile::tempdir().unwrap();
        let fake = format!(
            "#!/bin/sh\nprintf '%s\\n' \"${}\" \"${}\"\nprintf 'fixture stderr\\n' >&2\nexit 37\n",
            crate::TOKEN_ENV,
            crate::DB_ENV
        );
        write_executable(&bin.path().join("codex"), &fake);
        guard.prepend_path(bin.path());
        guard.set_env(crate::DB_ENV, &db);

        let token = "step-token-stream";
        let (mut env, out, diag) = test_cli_env(format!("{token}\nprompt"));
        let agent = make_agent("openai", "sol", "gpt-6.2-sol");
        let code = run_with(
            &mut env,
            &["--".into(), "codex".into(), "exec".into()],
            |_db, tok| {
                assert_eq!(tok, token);
                Ok(agent)
            },
        );
        assert_eq!(code, 37, "stderr = {:?}", diag.to_string_lossy());
        assert_eq!(
            out.to_string_lossy(),
            format!("{token}\n{}\n", db.display())
        );
        assert!(diag.to_string_lossy().contains("fixture stderr"));
    }

    #[test]
    fn a_refused_command_leaves_the_step_for_the_next_try() {
        let mut guard = ProcessGuard::acquire();
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("swarmyard.db");
        let bin = tempfile::tempdir().unwrap();
        write_executable(&bin.path().join("claude"), "#!/bin/sh\nprintf ran\n");
        guard.prepend_path(bin.path());

        let who = |origin: &str, model: &str| Participant {
            cli_model_id: model.into(),
            model: model.into(),
            origin: origin.into(),
        };
        let hub = Hub::new(Store::open(&db).unwrap(), Arc::new(jiff::Timestamp::now));
        let run_ids = hub
            .create_run(&who("openai", "sol"), &[who("anthropic", "opus")])
            .unwrap();
        let token = run_ids.step_tokens[0].clone();
        let noted = || -> Vec<Option<bool>> {
            let conn = rusqlite::Connection::open(&db).unwrap();
            let mut stmt = conn.prepare("SELECT ok FROM agent_work").unwrap();
            let rows = stmt.query_map([], |r| r.get(0)).unwrap();
            rows.map(Result::unwrap).collect()
        };
        let exec = |args: &[&str]| {
            let (mut env, out, diag) = test_cli_env(format!("{token}\nprompt"));
            env.db_path = db.clone();
            let args: Vec<String> = ["--", "claude"]
                .iter()
                .chain(args)
                .map(|a| (*a).to_string())
                .collect();
            let code = run(&mut env, &args);
            (code, out.to_string_lossy(), diag.to_string_lossy())
        };

        let (code, out, diag) = exec(&["--verbose"]);
        assert_eq!((code, out.as_str()), (1, ""));
        assert!(
            diag.starts_with("unsupported claude worker argument: --verbose; allowed: --model, "),
            "{diag}"
        );
        assert_eq!(noted(), [], "the step has not started");

        let (code, out, diag) = exec(&["--output-format", "json"]);
        assert_eq!((code, out.as_str()), (0, "ran"), "{diag}");
        assert_eq!(noted(), [Some(true)]);
    }

    #[test]
    fn the_help_and_a_wrong_option_need_no_token() {
        let exec = |args: &[&str]| {
            let (mut env, _, diag) = test_cli_env(String::new());
            let args: Vec<String> = args.iter().map(|a| (*a).to_string()).collect();
            let code = run_with(&mut env, &args, |_, _| panic!("no token to look up"));
            (code, diag.to_string_lossy())
        };
        let (code, help) = exec(&["--help"]);
        assert_eq!(code, 2);
        assert!(help.contains("usage: swarmyard exec"), "{help}");
        for (cli, name) in [
            ("claude", "claude"),
            ("codex", "codex exec"),
            ("agy", "agy"),
        ] {
            assert!(help.contains(&format!("  {name}: {}\n", allowed(cli))));
        }
        let (code, said) = exec(&["--", "agy", "--effort", "high"]);
        assert_eq!(code, 1);
        assert!(said.starts_with("unsupported agy worker argument: --effort; "));
    }

    #[test]
    fn test_exec_accepts_issued_dash_token_privately_and_enforces_assignment() {
        let mut guard = ProcessGuard::acquire();
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("swarmyard.db");

        // A valid 32-byte raw URL-base64 capability starting with '-'.
        let mut raw = [0u8; 32];
        raw[0] = 248;
        let token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw);
        assert!(
            token.starts_with('-'),
            "fixture is not a leading-dash token"
        );

        let bin = tempfile::tempdir().unwrap();
        let script = format!(
            "#!/bin/sh\nfor arg in \"$@\"; do case \"$arg\" in *\"${t}\"*) exit 61;; esac; done\nIFS= read -r line\n[ \"$line\" = \"join ${t}\" ] || exit 62\nprintf 'worker ran'\n",
            t = crate::TOKEN_ENV
        );
        for cli in ["claude", "codex", "agy"] {
            write_executable(&bin.path().join(cli), &script);
        }
        guard.prepend_path(bin.path());

        let cases: Vec<(Vec<String>, i32)> = vec![
            (vec!["--".into(), "codex".into(), "exec".into()], 0),
            (vec!["--".into(), "claude".into()], 1),
            (
                vec![
                    "--".into(),
                    "agy".into(),
                    "--model".into(),
                    "gemini-other".into(),
                ],
                1,
            ),
            (
                vec![
                    "--".into(),
                    "codex".into(),
                    "exec".into(),
                    "-m".into(),
                    "another".into(),
                ],
                1,
            ),
            (
                vec![
                    "--".into(),
                    "codex".into(),
                    "exec".into(),
                    "-c".into(),
                    "model_provider=another".into(),
                ],
                1,
            ),
            (
                vec![token.clone(), "--".into(), "codex".into(), "exec".into()],
                2,
            ),
        ];

        for (args, want_code) in cases {
            let (mut env, out, diag) = test_cli_env(format!("{token}\njoin {token}\n"));
            env.db_path = db.clone();
            let agent = make_agent("openai", "sol", "gpt-6.2-sol");
            let expected_tok = token.clone();
            let code = run_with(&mut env, &args, move |_db, tok| {
                if tok == expected_tok {
                    Ok(agent)
                } else {
                    Err("invalid agent token".into())
                }
            });
            assert_eq!(code, want_code, "args={args:?}");
            assert!(
                !diag.to_string_lossy().contains(&token),
                "capability leaked in stderr"
            );
            assert_eq!(
                code == 0,
                out.to_string_lossy() == "worker ran",
                "stdout mismatch for args={args:?}"
            );
        }
    }

    #[test]
    fn test_exec_claude_dispatches_headless_in_caller_dir() {
        let mut guard = ProcessGuard::acquire();
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("swarmyard.db");
        let cfg = tmp.path().join("routing.yaml");
        let bin = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        guard.chdir(work.path());
        let cwd = std::env::current_dir().unwrap();

        let fake = format!(
            "#!/bin/sh\nprintf 'cwd=%s\\n' \"$PWD\"\nprintf 'env=%s|%s|%s\\n' \"${}\" \"${}\" \"${}\"\nprintf 'arg=%s\\n' \"$@\"\nIFS= read -r line\nprintf 'in=%s\\n' \"$line\"\n",
            crate::TOKEN_ENV,
            crate::DB_ENV,
            crate::CONFIG_ENV
        );
        write_executable(&bin.path().join("claude"), &fake);
        guard.prepend_path(bin.path());

        let token = "claude-step-token";
        let (mut env, out, diag) = test_cli_env(format!("{token}\n[pacer] prompt body\n"));
        env.db_path = db.clone();
        env.config_path = cfg.clone();

        let agent = make_agent("anthropic", "sonnet", "sonnet");
        let code = run_with(
            &mut env,
            &[
                "--".into(),
                "claude".into(),
                "--effort".into(),
                "high".into(),
                "--permission-mode".into(),
                "dontAsk".into(),
                "--tools".into(),
                String::new(),
            ],
            |_db, tok| {
                assert_eq!(tok, token);
                Ok(agent)
            },
        );
        assert_eq!(code, 0, "stderr = {:?}", diag.to_string_lossy());

        let want = [
            format!("cwd={}", cwd.display()),
            format!("env={token}|{}|{}", db.display(), cfg.display()),
            "arg=-p".into(),
            "arg=--model".into(),
            "arg=sonnet".into(),
            "arg=--output-format".into(),
            "arg=json".into(),
            "arg=--no-session-persistence".into(),
            "arg=--effort".into(),
            "arg=high".into(),
            "arg=--permission-mode".into(),
            "arg=dontAsk".into(),
            "arg=--tools".into(),
            "arg=".into(),
            "arg=--allowedTools".into(),
            "arg=mcp__swarmyard".into(),
            "arg=--disallowedTools".into(),
            "arg=Task".into(),
        ]
        .join("\n");

        let got = out.to_string_lossy();
        assert!(got.starts_with(&want), "{got}");
        assert!(got.ends_with("\nin=[pacer] prompt body\n"), "{got}");
        assert!(diag.to_string_lossy().is_empty());
        let _ = PathBuf::from(&cwd);
    }
}

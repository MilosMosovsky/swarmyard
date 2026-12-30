//! `swarmyard exec` and `swarmyard install-codex-trust` commands.

use crate::cli::{CliEnv, Flag, parse_common_flags, parse_flags};
use crate::config::{Config, UsageConfig, origin_provider};
use crate::hub::{Agent, Hub, HubError, StartedBy};
use crate::live;
use crate::runner::args::{allowed, check_options};
use crate::runner::tokens::Tokens;
use crate::runner::{OnStart, RunnerError};
use crate::stats::Outcome;
use crate::stats::record::{self, AttemptId, ExecAgain, Starter};
use crate::store::{Store, Tx};
use jiff::Timestamp;
use std::io::{self, BufRead, BufReader, Write};
use std::path::Path;
use std::sync::{Arc, OnceLock};

/// What the live card and Stats know of the worker that this process runs. Its
/// row in Stats is nobody else's from the spawn to the exit.
struct Noted {
    hub: Hub,
    log: UsageConfig,
    agent: Agent,
    /// Whether the agent had a row before the spawn.
    had_row: bool,
    /// Its row, once the process started. Without one then there is none later
    /// either: the user may have cleared the records meanwhile.
    row: OnceLock<AttemptId>,
}

impl Noted {
    fn before_spawn(hub: Hub, log: UsageConfig, agent: Agent) -> Self {
        let had_row = hub.view(|tx| Ok::<_, HubError>(record::has_row(tx, agent.id)));
        Self {
            hub,
            log,
            agent,
            had_row: had_row.unwrap_or_default(),
            row: OnceLock::new(),
        }
    }

    fn started(&self) {
        let at = self.hub.now();
        if let Some(row) = record::briefly(self.hub.store(), |tx| self.open_row(tx, at)).flatten() {
            let _ = self.row.set(row);
        }
    }

    /// The row of the planned step, or another one when the step ran before. None
    /// when the user cleared the records since the spawn.
    fn open_row(&self, tx: &Tx<'_>, at: Timestamp) -> Option<AttemptId> {
        let agent = &self.agent;
        if self.had_row && !record::has_row(tx, agent.id) {
            return None;
        }
        record::start_planned(tx, agent.id, Starter::Exec, at).or_else(|| {
            let effort = live::effort_of(tx, agent.id).ok().flatten();
            let again = ExecAgain {
                run: agent.run_id,
                agent: agent.id,
                provider: origin_provider(agent.origin()).unwrap_or_default(),
                model: agent.model(),
                cli_model_id: agent.cli_model_id(),
                effort: &effort.unwrap_or_default(),
                at,
            };
            let row = record::create_again(tx, &self.log, &again)?;
            record::start(tx, row, at);
            Some(row)
        })
    }

    fn ended(&self, result: &Result<(), RunnerError>, tokens: &Tokens) {
        let outcome = match result {
            Ok(()) => Outcome::Done,
            Err(RunnerError::TimedOut(_)) => Outcome::TimedOut,
            Err(RunnerError::Stopped(_)) => Outcome::Stopped,
            Err(_) => Outcome::Failed,
        };
        let now = self.hub.now();
        let _ = self.hub.write_tx(|tx| {
            live::ended(tx, self.agent.id, result.is_ok())?;
            if let Some(&row) = self.row.get() {
                record::save_tokens(tx, row, tokens, now);
                record::end(tx, row, outcome, now);
            }
            Ok::<_, HubError>(())
        });
    }
}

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
    let programs = crate::providers::PROVIDERS
        .iter()
        .filter(|p| p.supported)
        .map(|p| p.program);
    let valid_cli = split
        .and_then(|idx| args.get(idx + 1))
        .is_some_and(|cli| programs.clone().any(|program| program == cli));
    let flags = match split {
        Some(idx) if valid_cli => {
            parse_flags(env, &args[..idx], false, &[Flag::Bool("no-mcp")]).ok()
        }
        _ => None,
    };
    let Some((_, flags)) = flags.filter(|(pos, _)| pos.is_empty()) else {
        let _ = writeln!(
            env.stderr,
            "usage: {} exec [--no-mcp] [flags] -- <{}> [options] (stdin: token line, then prompt)",
            crate::APP_NAME,
            programs.clone().collect::<Vec<_>>().join("|")
        );
        let _ = writeln!(env.stderr, "\noptions of a worker; others are refused:");
        for cli in programs {
            let name = if cli == "codex" { "codex exec" } else { cli };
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
    if let Err(err) = runner.check(&agent, cli, worker_args, &(env.missing)()) {
        env.restore_outputs(runner.stdout, runner.stderr);
        let _ = writeln!(env.stderr, "{err}");
        return 1;
    }

    // Only for the live card and Stats: never a reason not to run.
    let noted = (Store::open_existing(&runner.db_path).ok())
        .zip(Config::load_or_builtin(&runner.config_path).ok())
        .map(|(store, cfg)| {
            let hub = Hub::new(store, Arc::clone(&env.now));
            Arc::new(Noted::before_spawn(hub, cfg.usage, agent.clone()))
        });
    if let Some(noted) = &noted {
        let _ = noted.hub.mark_joined(&agent, StartedBy::Swarmyard);
        let at_start = Arc::clone(noted);
        runner.on_start = OnStart::new(move || at_start.started());
    }
    let run_res = runner.run(&token, &agent, cli, worker_args);
    if let Some(noted) = &noted {
        noted.ended(&run_res, &runner.tokens);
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
    use crate::hub::test_support::{add_attempt, attempts};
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

    /// Settings of the test's own, never the user's.
    fn settings(dir: &Path, yaml: &str) -> PathBuf {
        let file = dir.join("routing.yaml");
        fs::write(&file, yaml).unwrap();
        file
    }

    fn write_executable(path: &Path, contents: &str) {
        fs::write(path, contents).unwrap();
        crate::runner::test_support::make_runnable(path);
    }

    #[test]
    fn opencode_exec_requires_the_assigned_model_and_its_server() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.yaml");
        let yaml = crate::providers::test_support::LOCAL.replace("server: ollama", "");
        fs::write(&file, yaml).unwrap();
        let dispatch = |origin, id| {
            let (mut env, _, err) = test_cli_env("private-token\nquestion");
            env.config_path = file.clone();
            env.db_path = dir.path().join("test.db");
            let code = run_with(&mut env, &["--".into(), "opencode".into()], |_, _| {
                Ok(make_agent(origin, "toy", id))
            });
            assert_eq!(code, 1);
            err.to_string_lossy()
        };
        assert!(dispatch("xai", "toy:7b").contains("planned provider"));
        assert!(dispatch("local", "changed").contains("no longer in the settings"));
        let err = dispatch("local", "toy:7b");
        assert!(err.contains("which app serves the local model"), "{err}");
    }

    #[test]
    fn added_grok_runs_the_planned_worker_and_rechecks_the_account() {
        use crate::config_edit::{ConfigEdit, apply};
        use crate::server::{self, PlanInput};
        use serde_json::json;
        let dir = tempfile::tempdir().unwrap();
        let mut guard = ProcessGuard::acquire();
        guard.prepend_path(dir.path());
        let file = dir.path().join("config.yaml");
        let db = dir.path().join("test.db");
        apply(
            &file,
            &ConfigEdit::AddProvider {
                provider: "grok".into(),
                server: None,
                model: None,
            },
        )
        .unwrap();
        let store = Store::open(&db).unwrap();
        let mut env = CliEnv::with_io(
            Box::new(io::empty()),
            Box::new(io::sink()),
            Box::new(io::sink()),
        );
        env.config_path = file.clone();
        env.db_path = db.clone();
        let program = dir.path().join("grok");
        write_executable(
            &program,
            r#"#!/bin/sh
if [ "$1" = "--version" ]; then echo 1.0.116; exit 0; fi
if [ "$2" = inspect ]; then echo '{"mcpServers":[]}'; exit 0; fi
echo "$*" >> "$0.starts"
while IFS= read -r line; do
  case "$line" in
    *initialize*) id=1; result='{"protocolVersion":1}' ;;
    *_x.ai/auth/info*) id=2; result='{"methodId":"cached_token","principalType":"Team"}'
        if [ -f "$0.paid" ]; then result='{"methodId":"xai.api_key","principalType":"User"}'; fi ;;
    *session/new*) id=3; result='{"sessionId":"s"}'; echo session >> "$0.calls" ;;
    *reasoning_effort*) id=4; result='{}'; echo "$line" >> "$0.calls" ;;
    *configId*model*) id=5; result='{}'; echo "$line" >> "$0.calls" ;;
    *session/prompt*question*) id=6; result='{"stopReason":"end_turn"}'
        case "$line" in *"join self"*) ;; *) exit 12 ;; esac
        echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"planned answer"}}}}' ;;
    *) exit 11 ;;
  esac
  printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$result"
done
"#,
        );
        let bins = [dir.path().to_path_buf()];
        env.missing = Arc::new(move || crate::installed::missing_in(&bins));
        let deps = Arc::new(env.server_deps(env.config_source(), store.clone()));
        let plan = || {
            let input: PlanInput = serde_json::from_value(json!({
                "project": dir.path(), "name": "Test dispatch", "run": true,
                "steps": [{"kind":"docs","title":"Ask", "difficulty":"low", "model":"grok"}]
            }))
            .unwrap();
            crate::runner::block_on_async({
                let deps = deps.clone();
                async move { server::plan(&deps, input).await }
            })
            .unwrap()
        };
        let dispatch = |step: &server::plan::PlanStep, options: &[&str]| {
            let (mut env, out, err) =
                test_cli_env(format!("{}\njoin {}\nquestion", step.token, step.token));
            env.config_path = file.clone();
            env.db_path = db.clone();
            let args = options
                .is_empty()
                .then_some("--no-mcp")
                .into_iter()
                .chain(["--", "grok"])
                .chain(options.iter().copied())
                .map(str::to_string)
                .collect::<Vec<_>>();
            let code = run(&mut env, &args);
            (code, out.to_string_lossy(), err.to_string_lossy())
        };
        for (options, sandbox) in [
            (&[][..], "read-only"),
            (&["--effort", "high", "--edits"], "workspace"),
        ] {
            let step = plan().unwrap().steps.remove(0);
            assert_eq!(step.assignment.wrapper, "grok-wrapper");
            let (code, out, err) = dispatch(&step, options);
            assert_eq!(code, 0, "{err}");
            assert_eq!(out, "planned answer\n");
            let calls = fs::read_to_string(program.with_extension("calls")).unwrap();
            assert!(calls.contains(&step.assignment.cli_model_id));
            assert!(calls.contains(options.get(1).copied().unwrap_or(&step.assignment.effort)));
            let starts = fs::read_to_string(program.with_extension("starts")).unwrap();
            assert!(starts.contains(&format!("--sandbox {sandbox}")));
            assert!(!starts.contains(&step.token));
        }
        let step = plan().unwrap().steps.remove(0);
        fs::write(program.with_extension("paid"), "").unwrap();
        let (code, out, err) = dispatch(&step, &[]);
        assert_eq!((code, out.as_str()), (1, ""));
        assert!(err.contains("API key"), "{err}");
        let calls = fs::read_to_string(program.with_extension("calls")).unwrap();
        assert_eq!(calls.lines().filter(|line| *line == "session").count(), 2);

        // A stored refusal must stop even a token issued before the account changed.
        assert_eq!(crate::cli::collect::run(&mut env, &[]), 0);
        let starts = || fs::read_to_string(program.with_extension("starts")).unwrap();
        let before = starts();
        let (code, _, err) = dispatch(&step, &[]);
        assert_eq!(code, 1);
        assert!(err.contains("API key"), "{err}");
        assert_eq!(starts(), before);
        // The last one did not start, so it is no run.
        let ended: Vec<(String, String)> = (store.view(attempts).unwrap().into_iter())
            .map(|a| (a.source, a.outcome))
            .collect();
        let row = |outcome: &str| ("exec".to_string(), outcome.to_string());
        assert_eq!(ended, [row("done"), row("done"), row("failed")]);
        assert!(plan().unwrap_err().to_string().contains("API key"));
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
        env.config_path = settings(tmp.path(), crate::config::DEFAULT_YAML);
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
        let config = settings(tmp.path(), crate::config::DEFAULT_YAML);
        let noted = || -> Vec<Option<bool>> {
            let conn = rusqlite::Connection::open(&db).unwrap();
            let mut stmt = conn.prepare("SELECT ok FROM agent_work").unwrap();
            let rows = stmt.query_map([], |r| r.get(0)).unwrap();
            rows.map(Result::unwrap).collect()
        };
        let exec = |args: &[&str]| {
            let (mut env, out, diag) = test_cli_env(format!("{token}\nprompt"));
            env.db_path = db.clone();
            env.config_path = config.clone();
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
    fn the_output_passes_byte_for_byte_and_each_exec_is_a_row_of_its_own() {
        use crate::runner::tokens::samples;
        let mut guard = ProcessGuard::acquire();
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("swarmyard.db");
        let bin = tempfile::tempdir().unwrap();
        guard.prepend_path(bin.path());
        let config = settings(tmp.path(), crate::config::DEFAULT_YAML);
        let store = Store::open(&db).unwrap();
        let hub = Hub::new(store.clone(), Arc::new(Timestamp::now));

        let mut claude = b"\xff\xfe a note\r\n\n".to_vec();
        claude.extend(samples::CLAUDE_FINISHED.lines().last().unwrap().bytes());
        let codex = samples::CODEX_FINISHED.as_bytes().to_vec();
        let stopped = samples::CODEX_STOPPED.as_bytes().to_vec();
        for (origin, args, printed, code, outcome, tokens) in [
            ("anthropic", &["claude"][..], &claude, 0, "done", "complete"),
            (
                "openai",
                &["codex", "exec", "--json"],
                &codex,
                37,
                "failed",
                "complete",
            ),
            // Without --json it is only an answer that looks like events.
            ("openai", &["codex", "exec"], &codex, 0, "done", "unknown"),
            (
                "openai",
                &["codex", "exec", "--json"],
                &stopped,
                1,
                "failed",
                "unknown",
            ),
        ] {
            let text = tmp.path().join("printed");
            fs::write(&text, printed).unwrap();
            let script = format!(
                "#!/bin/sh\ncat '{}'\necho 'a warning' >&2\nexit {code}\n",
                text.display()
            );
            write_executable(&bin.path().join(args[0]), &script);
            let who = Participant {
                cli_model_id: "m-1".into(),
                model: "m".into(),
                origin: origin.into(),
            };
            let run_ids = hub.create_run(&who, std::slice::from_ref(&who)).unwrap();
            let token = run_ids.step_tokens[0].clone();
            let agent = hub.resolve(&token).unwrap();
            store
                .write_tx(|tx| {
                    let (run, agent) = (agent.run_id, agent.id);
                    add_attempt(tx, record::Owner::Plan { run, agent });
                    Ok::<_, crate::store::StoreError>(())
                })
                .unwrap();
            let rows = || {
                let mut rows = store.view(attempts).unwrap();
                rows.retain(|r| r.agent == Some(agent.id));
                rows
            };
            let exec = || {
                let (mut env, out, diag) = test_cli_env(format!("{token}\nprompt"));
                env.db_path = db.clone();
                env.config_path = config.clone();
                let args: Vec<String> = (["--"].iter().chain(args))
                    .map(|a| (*a).to_string())
                    .collect();
                assert_eq!(run(&mut env, &args), code);
                assert_eq!(&out.bytes(), printed, "{args:?}");
                assert!(diag.to_string_lossy().contains("a warning\n"));
            };
            exec();
            let first = rows();
            assert_eq!(first.len(), 1);
            assert_eq!((first[0].source.as_str(), first[0].number), ("exec", 1));
            assert_eq!(first[0].outcome, outcome);
            assert_eq!(first[0].tokens, tokens, "{args:?}");
            assert!(first[0].started <= first[0].ended);
            exec();
            let both = rows();
            assert_eq!(both.len(), 2);
            assert_eq!(both[0], first[0]);
            assert_eq!((both[1].number, both[1].kind.as_str()), (2, "docs"));
            assert_eq!(
                (&both[1].source, &both[1].outcome),
                (&both[0].source, &both[0].outcome)
            );
        }
    }

    #[test]
    fn the_row_of_an_exec_is_open_while_its_worker_runs() {
        let mut guard = ProcessGuard::acquire();
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("swarmyard.db");
        let bin = tempfile::tempdir().unwrap();
        guard.prepend_path(bin.path());
        let gate = tmp.path().join("go");
        // It gives up by itself, so a failed test leaves nothing behind.
        let script = format!(
            "#!/bin/sh\ni=0\nwhile [ ! -f '{}' ] && [ $i -lt 600 ]; do sleep 0.1; i=$((i+1)); done\n",
            gate.display()
        );
        write_executable(&bin.path().join("claude"), &script);
        let store = Store::open(&db).unwrap();
        let hub = Hub::new(store.clone(), Arc::new(Timestamp::now));
        let who = Participant {
            cli_model_id: "m-1".into(),
            model: "m".into(),
            origin: "anthropic".into(),
        };
        let token = hub
            .create_run(&who, std::slice::from_ref(&who))
            .unwrap()
            .step_tokens[0]
            .clone();
        let agent = hub.resolve(&token).unwrap();
        store
            .write_tx(|tx| {
                let (run, agent) = (agent.run_id, agent.id);
                add_attempt(tx, record::Owner::Plan { run, agent });
                Ok::<_, crate::store::StoreError>(())
            })
            .unwrap();
        let config = settings(tmp.path(), crate::config::DEFAULT_YAML);
        let exec = std::thread::spawn(move || {
            let (mut env, _, _) = test_cli_env(format!("{token}\nprompt"));
            env.db_path = db;
            env.config_path = config;
            run(&mut env, &["--".into(), "claude".into()])
        });
        let row = || store.view(attempts).unwrap().remove(0);
        while row().source == "plan" && !exec.is_finished() {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let open = row();
        assert_eq!((open.source.as_str(), open.outcome.as_str()), ("exec", ""));
        assert!(open.started.is_some());
        fs::write(&gate, "").unwrap();
        assert_eq!(exec.join().unwrap(), 0);
        assert_eq!(row().outcome, "done");
    }

    #[test]
    fn an_exec_without_a_row_at_its_start_adds_none_at_its_end() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("swarmyard.db");
        let store = Store::open(&db).unwrap();
        let hub = Hub::new(store.clone(), Arc::new(Timestamp::now));
        let who = Participant::default();
        let run = hub.create_run(&who, std::slice::from_ref(&who)).unwrap();
        let agent = hub.resolve(&run.step_tokens[0]).unwrap();
        let noted = Noted::before_spawn(hub, UsageConfig::default(), agent);
        let busy = rusqlite::Connection::open(&db).unwrap();
        busy.execute_batch("BEGIN IMMEDIATE").unwrap();
        noted.started();
        busy.execute_batch("COMMIT").unwrap();
        noted.ended(&Ok(()), &Tokens::default());
        assert!(store.view(attempts).unwrap().is_empty());
    }

    #[test]
    fn records_cleared_between_spawn_and_start_stay_cleared() {
        let store = Store::open_memory().unwrap();
        let hub = Hub::new(store.clone(), Arc::new(Timestamp::now));
        let who = Participant::default();
        let run = hub.create_run(&who, std::slice::from_ref(&who)).unwrap();
        let agent = hub.resolve(&run.step_tokens[0]).unwrap();
        let exec = || Noted::before_spawn(hub.clone(), UsageConfig::default(), agent.clone());
        let rows = || store.view(attempts).unwrap().len();
        let plan = || {
            let (run, agent) = (agent.run_id, agent.id);
            store
                .write_tx(|tx| {
                    add_attempt(tx, record::Owner::Plan { run, agent });
                    Ok::<_, crate::store::StoreError>(())
                })
                .unwrap();
        };
        // The first exec of a planned step, and then one more.
        for earlier in 0..2 {
            plan();
            (0..earlier).for_each(|_| exec().started());
            let noted = exec();
            crate::usage::clear(&store).unwrap();
            noted.started();
            noted.ended(&Ok(()), &Tokens::default());
            assert_eq!(rows(), 0);
        }
        // Without a row before the spawn, as when recording was off, it adds one.
        exec().started();
        assert_eq!(rows(), 1);
        exec().started();
        assert_eq!(rows(), 2);
    }

    #[test]
    fn a_provider_that_is_out_of_use_starts_nothing() {
        let mut guard = ProcessGuard::acquire();
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("swarmyard.db");
        let bin = tempfile::tempdir().unwrap();
        let ran = bin.path().join("ran");
        for program in ["claude", "codex", "agy"] {
            let fake = format!("#!/bin/sh\ntouch '{}'\n", ran.display());
            write_executable(&bin.path().join(program), &fake);
        }
        guard.prepend_path(bin.path());

        let who = |origin: &str, model: &str| Participant {
            cli_model_id: model.into(),
            model: model.into(),
            origin: origin.into(),
        };
        let hub = Hub::new(Store::open(&db).unwrap(), Arc::new(jiff::Timestamp::now));
        for (provider, origin, command) in [
            ("claude", "anthropic", &["claude"][..]),
            ("codex", "openai", &["codex", "exec"]),
            ("antigravity", "google", &["agy"]),
        ] {
            let token = hub
                .create_run(&who("openai", "sol"), &[who(origin, "some-model")])
                .unwrap()
                .step_tokens
                .remove(0);
            let off = format!("  {provider}:\n    enabled: false\n");
            let off = match provider {
                "claude" => crate::config::DEFAULT_YAML.replace("  claude:\n", &off),
                "codex" => crate::config::DEFAULT_YAML.replace("  codex: {}\n", &off),
                _ => crate::config::DEFAULT_YAML.replace("  antigravity: {}", &off),
            };
            assert_ne!(off, crate::config::DEFAULT_YAML);
            for (yaml, missing, why) in [
                (off.as_str(), None, "is switched off"),
                (
                    crate::config::DEFAULT_YAML,
                    Some(provider),
                    "is not installed",
                ),
            ] {
                let (mut env, _, diag) = test_cli_env(format!("{token}\nprompt"));
                env.db_path = db.clone();
                env.config_path = settings(tmp.path(), yaml);
                env.missing = Arc::new(move || missing.map(str::to_string).into_iter().collect());
                let args: Vec<String> = ["--"]
                    .iter()
                    .chain(command)
                    .map(|a| (*a).to_string())
                    .collect();
                assert_eq!(run(&mut env, &args), 1);
                assert!(
                    diag.to_string_lossy().contains(why),
                    "{}",
                    diag.to_string_lossy()
                );
            }
        }
        assert!(!ran.exists(), "a CLI was started");
        let conn = rusqlite::Connection::open(&db).unwrap();
        let joined: i64 = conn
            .query_row("SELECT COUNT(*) FROM agent_work", [], |r| r.get(0))
            .unwrap();
        assert_eq!(joined, 0);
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
            ("grok", "grok"),
            ("opencode", "opencode"),
        ] {
            assert!(help.contains(&format!("  {name}: {}\n", allowed(cli))));
        }
        assert!(help.contains("grok: --effort, --edits"));
        assert!(help.contains("opencode: no options (read-only)"));
        for option in [
            "--edits", "--effort", "--model", "-m", "--config", "--server", "prompt",
        ] {
            let (code, said) = exec(&["--", "opencode", option]);
            assert_eq!(code, 1);
            assert!(said.contains("read-only"), "{said}");
        }
        for options in [
            &["--always-approve"][..],
            &["--model", "anything"],
            &["-m", "anything"],
            &["--effort", "max"],
            &["--effort"],
            &["--edits", "--edits"],
            &["--effort", "low", "--effort", "high"],
            &["--edits=yes"],
            &["--sandbox", "workspace"],
            &["prompt"],
            &["--effort", "--edits"],
        ] {
            let args = [&["--", "grok"][..], options].concat();
            let (code, said) = exec(&args);
            assert_eq!(code, 1, "{args:?}: {said}");
            assert!(!said.contains("missing token"), "{said}");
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

        let config = settings(tmp.path(), crate::config::DEFAULT_YAML);
        for (args, want_code) in cases {
            let (mut env, out, diag) = test_cli_env(format!("{token}\njoin {token}\n"));
            env.db_path = db.clone();
            env.config_path = config.clone();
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
        let cfg = settings(tmp.path(), crate::config::DEFAULT_YAML);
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

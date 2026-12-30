//! Confined toolless advisor invocation across `claude`, `codex`, and `agy`.

use crate::git::Git;
use crate::pace::Assignment;
use crate::runner::agy::{AGY_HOOKS, agy_hook};
use crate::runner::agystream::{AGY_STREAM_ARGS, agy_input, agy_result};
use crate::runner::args::is_agy_model;
use crate::runner::codex::create_dir_all_0700;
use crate::runner::metered::Metered;
use crate::runner::tokens::{Meter, Tokens};
use crate::runner::worker::Cli;
use crate::runner::{CommandSpec, OnStart, Runner, RunnerError, TempDir, hook_command};
use serde::Deserialize;
use std::fs::{self, OpenOptions};
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

pub(crate) fn advisor_env() -> (Vec<(String, String)>, Vec<String>) {
    let mut removals: Vec<String> = std::env::vars_os()
        .filter_map(|(k, _)| {
            let s = k.to_string_lossy();
            if s.starts_with("GIT_") {
                Some(s.into_owned())
            } else {
                None
            }
        })
        .collect();
    removals.extend(super::paid_api_env());
    removals.push(crate::TOKEN_ENV.into());
    removals.push(crate::ADVISOR_ENV.into());
    removals.sort();
    removals.dedup();

    let overrides = vec![
        ("GIT_CONFIG_GLOBAL".into(), "/dev/null".into()),
        ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
        (crate::ADVISOR_ENV.into(), "1".into()),
    ];
    (overrides, removals)
}

/// Probes `codex exec --help` to confirm `--tools ""` is natively supported.
pub fn codex_advisor_available() -> bool {
    let (overrides, removals) = advisor_env();
    let mut cmd = Command::new("codex");
    cmd.args(["exec", "--help"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    for k in &removals {
        cmd.env_remove(k);
    }
    for (k, v) in &overrides {
        cmd.env(k, v);
    }
    let Ok(mut child) = cmd.spawn() else {
        return false;
    };
    let Some(mut stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return false;
    };

    let (tx, rx) = mpsc::channel();
    let reader = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        let _ = tx.send(buf);
    });

    let deadline = Instant::now() + Duration::from_secs(2);
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };

    let data = rx
        .recv_timeout(Duration::from_millis(200))
        .unwrap_or_default();
    let _ = reader.join();

    let Some(st) = status else {
        return false;
    };
    if !st.success() {
        return false;
    }

    let text = String::from_utf8_lossy(&data);
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        if fields.next() == Some("--tools")
            && fields.next() == Some("<TOOLS>")
            && line
                .to_ascii_lowercase()
                .contains("empty string disables all tools")
        {
            return true;
        }
    }
    false
}

#[derive(Deserialize)]
struct ClaudeEvent {
    #[serde(rename = "type", default)]
    event_type: String,
    #[serde(default)]
    subtype: String,
    #[serde(default)]
    result: String,
    #[serde(default)]
    tools: Option<Vec<String>>,
    #[serde(default)]
    mcp_servers: Option<Vec<serde_json::Value>>,
    #[serde(default)]
    is_error: bool,
}

pub(crate) fn claude_result(data: &[u8]) -> Result<String, RunnerError> {
    let trimmed = trim_ascii_start(data);
    let events: Vec<ClaudeEvent> = if trimmed.starts_with(b"[") {
        serde_json::from_slice(data)
            .map_err(|e| RunnerError::Invalid(format!("parse Claude result: {e}")))?
    } else {
        let e: ClaudeEvent = serde_json::from_slice(data)
            .map_err(|e| RunnerError::Invalid(format!("parse Claude result: {e}")))?;
        vec![e]
    };

    let mut isolated = false;
    for e in events {
        if e.event_type == "system" && e.subtype == "init" {
            let empty_tools = matches!(&e.tools, Some(t) if t.is_empty());
            let empty_servers = matches!(&e.mcp_servers, Some(s) if s.is_empty());
            if !empty_tools || !empty_servers {
                return Err(RunnerError::Invalid(
                    "Claude reported an unverified advisor tool set".into(),
                ));
            }
            isolated = true;
        }
        if e.event_type == "result" {
            if e.is_error {
                return Err(RunnerError::Invalid(format!("Claude result: {}", e.result)));
            }
            if !isolated {
                return Err(RunnerError::Invalid(
                    "Claude did not report an empty advisor tool set".into(),
                ));
            }
            return Ok(e.result);
        }
    }
    Err(RunnerError::Invalid("missing Claude result event".into()))
}

fn trim_ascii_start(mut data: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = data.split_first() {
        if first.is_ascii_whitespace() {
            data = rest;
        } else {
            break;
        }
    }
    data
}

pub(crate) struct ConfinedInvocation {
    pub(crate) spec: CommandSpec,
    pub(crate) stdin: Vec<u8>,
    pub(crate) output_file: Option<PathBuf>,
    pub(crate) _temp: TempDir,
}

pub(crate) fn claude_toolless_invocation(
    model_id: &str,
    effort: Option<&str>,
    prompt: &str,
    prefix: &str,
    set_pgid: bool,
) -> Result<ConfinedInvocation, RunnerError> {
    let temp = TempDir::new_in(&std::env::temp_dir(), prefix)?;
    let cwd = temp.path().join("cwd");
    create_dir_all_0700(&cwd)?;
    let (env_overrides, env_removals) = advisor_env();
    let mut args = vec![
        "--safe-mode".into(),
        "--setting-sources".into(),
        String::new(),
        "--settings".into(),
        r#"{"disableAllHooks":true}"#.into(),
        "--disable-slash-commands".into(),
        "--verbose".into(),
        "--no-session-persistence".into(),
        "-p".into(),
        "--model".into(),
        model_id.to_string(),
    ];
    if let Some(effort) = effort.filter(|e| !e.is_empty()) {
        args.push("--effort".into());
        args.push(effort.to_string());
    }
    args.extend([
        "--tools".into(),
        String::new(),
        "--strict-mcp-config".into(),
        "--mcp-config".into(),
        r#"{"mcpServers":{}}"#.into(),
        "--output-format".into(),
        "json".into(),
    ]);
    Ok(ConfinedInvocation {
        spec: CommandSpec {
            program: "claude".into(),
            args,
            dir: Some(cwd),
            env_overrides,
            env_removals,
            set_pgid,
            wait_delay: Some(Duration::from_secs(1)),
            on_start: OnStart::default(),
        },
        stdin: prompt.as_bytes().to_vec(),
        output_file: None,
        _temp: temp,
    })
}

pub(crate) fn codex_toolless_invocation(
    model_id: &str,
    effort: Option<&str>,
    prompt: &str,
    schema_json: Option<&str>,
    prefix: &str,
    set_pgid: bool,
) -> Result<ConfinedInvocation, RunnerError> {
    let temp = TempDir::new_in(&std::env::temp_dir(), prefix)?;
    let cwd = temp.path().join("cwd");
    create_dir_all_0700(&cwd)?;
    let output = temp.path().join("answer");
    let (env_overrides, env_removals) = advisor_env();
    let mut args = vec![
        "exec".into(),
        "--tools".into(),
        String::new(),
        "-m".into(),
        model_id.to_string(),
    ];
    if let Some(effort) = effort.filter(|e| !e.is_empty()) {
        args.push("-c".into());
        args.push(format!("model_reasoning_effort={effort}"));
    }
    args.extend([
        "-s".into(),
        "read-only".into(),
        "--skip-git-repo-check".into(),
        "--ephemeral".into(),
        "--ignore-user-config".into(),
        "-c".into(),
        "features.shell_tool=false".into(),
        "-c".into(),
        "features.unified_exec=false".into(),
        "-c".into(),
        "features.code_mode=false".into(),
        "-c".into(),
        "features.code_mode_host=false".into(),
        "-c".into(),
        "mcp_servers={}".into(),
    ]);
    if let Some(schema) = schema_json {
        let schema_path = temp.path().join("schema.json");
        fs::write(&schema_path, schema)?;
        args.push("--output-schema".into());
        args.push(schema_path.to_string_lossy().into_owned());
    }
    args.extend([
        "-o".into(),
        output.to_string_lossy().into_owned(),
        "-".into(),
    ]);
    Ok(ConfinedInvocation {
        spec: CommandSpec {
            program: "codex".into(),
            args,
            dir: Some(cwd),
            env_overrides,
            env_removals,
            set_pgid,
            wait_delay: Some(Duration::from_secs(1)),
            on_start: OnStart::default(),
        },
        stdin: prompt.as_bytes().to_vec(),
        output_file: Some(output),
        _temp: temp,
    })
}

impl Runner {
    pub(crate) fn advise_impl(
        &mut self,
        assignment: &Assignment,
        prompt: &str,
    ) -> Result<String, RunnerError> {
        self.tokens = Tokens::default();
        let mut invocation = match assignment.wrapper.as_str() {
            "claude-agent" => claude_toolless_invocation(
                &assignment.cli_model_id,
                Some(&assignment.effort),
                prompt,
                "swarmyard-advisor-",
                !self.supervised,
            )?,
            "codex-wrapper" => {
                if !codex_advisor_available() {
                    return Err(RunnerError::Invalid(
                        "Codex exec lacks a native tool allowlist".into(),
                    ));
                }
                let mut codex = codex_toolless_invocation(
                    &assignment.cli_model_id,
                    Some(&assignment.effort),
                    prompt,
                    None,
                    "swarmyard-advisor-",
                    !self.supervised,
                )?;
                // Only its events say what it used. The answer is in the file.
                codex.spec.args.insert(1, "--json".into());
                codex
            }
            "agy-wrapper" => {
                if !is_agy_model(&assignment.cli_model_id) {
                    return Err(RunnerError::Invalid(format!(
                        "agy requires a gemini-* model, got {:?}",
                        assignment.cli_model_id
                    )));
                }
                let temp = TempDir::new_in(&std::env::temp_dir(), "swarmyard-advisor-")?;
                let cwd = temp.path().join("cwd");
                create_dir_all_0700(&cwd)?;
                let (env_overrides, env_removals) = advisor_env();
                Git::init(&cwd).map_err(|e| {
                    RunnerError::Invalid(format!("initialize advisor workspace: {e}"))
                })?;
                let hooks_dir = temp.path().join("hooks");
                self.advisor_hook(&hooks_dir)
                    .map_err(|e| RunnerError::Invalid(format!("create advisor deny hook: {e}")))?;
                let mut agy_args = vec![
                    "--model".into(),
                    assignment.cli_model_id.clone(),
                    "--sandbox".into(),
                    "--add-dir".into(),
                    hooks_dir.to_string_lossy().into_owned(),
                ];
                agy_args.extend(AGY_STREAM_ARGS.iter().map(|s| (*s).to_string()));
                ConfinedInvocation {
                    spec: CommandSpec {
                        program: "agy".into(),
                        args: agy_args,
                        dir: Some(cwd),
                        env_overrides,
                        env_removals,
                        set_pgid: !self.supervised,
                        wait_delay: Some(Duration::from_secs(1)),
                        on_start: OnStart::default(),
                    },
                    stdin: agy_input(prompt.as_bytes())?,
                    output_file: None,
                    _temp: temp,
                }
            }
            other => {
                return Err(RunnerError::Invalid(format!(
                    "unknown advisor wrapper {other:?}"
                )));
            }
        };

        invocation.spec.on_start = self.on_start.clone();
        let cli = invocation.spec.program.clone();
        let mut stdout_buf = Vec::new();
        let (to, events): (&mut dyn Write, _) = match cli.as_str() {
            "codex" => (&mut *self.stdout, Cli::Codex),
            "agy" => (&mut stdout_buf, Cli::Agy),
            _ => (&mut stdout_buf, Cli::Claude),
        };
        let mut out = Metered::new(to, Some(Meter::new(events, &assignment.cli_model_id)));
        let mut reader = Cursor::new(invocation.stdin);
        let status = (self.exec)(invocation.spec, &mut reader, &mut out, &mut *self.stderr);
        self.tokens = out.tokens();
        let status = status.map_err(|e| RunnerError::Invalid(format!("run {cli} advisor: {e}")))?;

        if !status.success() {
            return Err(RunnerError::Exit {
                cli: format!("{cli} advisor"),
                status,
                message: format!("exit status {status}"),
            });
        }

        let answer = match cli.as_str() {
            "codex" => {
                let output = invocation.output_file.as_ref().expect("codex output file");
                let bytes = fs::read(output)
                    .map_err(|e| RunnerError::Invalid(format!("read {cli} advisor answer: {e}")))?;
                String::from_utf8(bytes).map_err(|_| {
                    RunnerError::Invalid(format!("invalid UTF-8 in {cli} advisor answer"))
                })?
            }
            "agy" => {
                let (_raw, out, err) = agy_result(&stdout_buf);
                err.map_err(|e| RunnerError::Invalid(format!("read {cli} advisor answer: {e}")))?;
                out.response
            }
            "claude" => claude_result(&stdout_buf)
                .map_err(|e| RunnerError::Invalid(format!("read {cli} advisor answer: {e}")))?,
            _ => unreachable!(),
        };

        if answer.trim().is_empty() {
            return Err(RunnerError::Invalid(format!("empty {cli} advisor answer")));
        }

        Ok(answer)
    }

    fn advisor_hook(&self, dir: &Path) -> Result<(), RunnerError> {
        let file = dir.join(AGY_HOOKS);
        if let Some(parent) = file.parent() {
            create_dir_all_0700(parent)?;
        }
        let payload = serde_json::json!({
            "swarmyard": agy_hook("PreToolUse", "*", &hook_command(&self.binary.to_string_lossy(), "deny"))
        });
        let data = serde_json::to_vec(&payload)
            .map_err(|e| RunnerError::Invalid(format!("encode advisor hook: {e}")))?;
        let mut opts = OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&file)?;
        f.write_all(&data)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::test_support::{ProcessGuard, SharedBuf, ok_status};
    use serde_json::Value;
    use std::io::Cursor;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    fn fixture_bytes(name: &str) -> Vec<u8> {
        fs::read(
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/runner")
                .join(name),
        )
        .expect("read runner fixture")
    }

    fn fake_codex_help(guard: &mut ProcessGuard) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("codex");
        fs::write(
            &script,
            "#!/bin/sh\nprintf '%s\\n' '  --tools <TOOLS> An empty string disables all tools.'\n",
        )
        .unwrap();
        crate::runner::test_support::make_runnable(&script);
        guard.prepend_path(dir.path());
        dir
    }

    fn advisor_runner() -> (Runner, tempfile::TempDir) {
        let tmp = tempfile::tempdir().unwrap();
        let r = Runner {
            supervised: false,
            user_mcp: false,
            binary: PathBuf::from("/path with space/swarmyard"),
            db_path: tmp.path().join("swarmyard.db"),
            config_path: tmp.path().join("routing.yaml"),
            hub_tools: vec!["join".into()],
            stdin: Box::new(Cursor::new(Vec::new())),
            stdout: Box::new(SharedBuf::new()),
            stderr: Box::new(SharedBuf::new()),
            exec: Arc::new(|_, _, _, _| Ok(ok_status())),
            on_start: OnStart::default(),
            tokens: Tokens::default(),
        };
        (r, tmp)
    }

    fn make_assignment(wrapper: &str, model: &str, effort: &str) -> Assignment {
        Assignment {
            kind: "review".into(),
            difficulty: "medium".into(),
            cell: "review:medium".into(),
            model: model.into(),
            cli_model_id: model.into(),
            effort: effort.into(),
            wrapper: wrapper.into(),
            provider: String::new(),
            reason: String::new(),
            warning: String::new(),
            fallback: false,
            unavailable: false,
            why: Default::default(),
        }
    }

    #[test]
    fn test_toolless_advisor_recipes_and_answers() {
        const PROMPT: &str = "Second opinion\nwith quotes: ' and --model";
        let cases = [
            ("claude", "claude-agent", "opus", "claude-answer.json"),
            (
                "codex",
                "codex-wrapper",
                "gpt-6.3-astra",
                "codex-answer.txt",
            ),
            (
                "agy",
                "agy-wrapper",
                "gemini-4-carbon-high",
                "agy-answer.json",
            ),
        ];

        for (cli, wrapper, model, fixture) in cases {
            let mut guard = ProcessGuard::acquire();
            guard.set_env("GIT_CONFIG_GLOBAL", "/dev/null");
            guard.set_env("GIT_CONFIG_NOSYSTEM", "1");
            guard.set_env(crate::TOKEN_ENV, "private-worker-token");
            let _codex_dir = if wrapper == "codex-wrapper" {
                Some(fake_codex_help(&mut guard))
            } else {
                None
            };

            let (mut r, _tmp) = advisor_runner();
            let cwd_holder = Arc::new(Mutex::new(PathBuf::new()));
            let cwd_ref = Arc::clone(&cwd_holder);
            let cli_owned = cli.to_string();
            let model_owned = model.to_string();
            let fixture_owned = fixture.to_string();

            r.exec = Arc::new(move |spec, stdin, stdout, _stderr| {
                let cwd = spec.dir.clone().expect("advisor cwd");
                *cwd_ref.lock().unwrap() = cwd.clone();
                let entries: Vec<String> = fs::read_dir(&cwd)?
                    .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                    .collect();

                assert!(
                    spec.env_overrides
                        .contains(&(crate::ADVISOR_ENV.into(), "1".into()))
                        && spec.env_removals.contains(&crate::TOKEN_ENV.into())
                        && spec.env_removals.contains(&"ANTHROPIC_API_KEY".into())
                        && spec.set_pgid,
                    "missing process isolation"
                );
                if cli_owned != "agy" {
                    assert!(entries.is_empty(), "workspace contained {entries:?}");
                }

                let mut in_bytes = Vec::new();
                stdin.read_to_end(&mut in_bytes)?;
                let want_in = if cli_owned == "agy" {
                    agy_input(PROMPT.as_bytes()).unwrap()
                } else {
                    PROMPT.as_bytes().to_vec()
                };
                assert_eq!(in_bytes, want_in);

                let mut output = fixture_bytes(&fixture_owned);
                let mut got_argv = vec![spec.program.clone()];
                got_argv.extend(spec.args.clone());

                let want_argv: Vec<String> = match cli_owned.as_str() {
                    "claude" => vec![
                        "claude",
                        "--safe-mode",
                        "--setting-sources",
                        "",
                        "--settings",
                        r#"{"disableAllHooks":true}"#,
                        "--disable-slash-commands",
                        "--verbose",
                        "--no-session-persistence",
                        "-p",
                        "--model",
                        &model_owned,
                        "--effort",
                        "high",
                        "--tools",
                        "",
                        "--strict-mcp-config",
                        "--mcp-config",
                        r#"{"mcpServers":{}}"#,
                        "--output-format",
                        "json",
                    ]
                    .into_iter()
                    .map(String::from)
                    .collect(),
                    "codex" => {
                        let out_file = got_argv[got_argv.len() - 2].clone();
                        fs::write(&out_file, &output)?;
                        output = b"diagnostics are not the answer".to_vec();
                        vec![
                            "codex",
                            "exec",
                            "--json",
                            "--tools",
                            "",
                            "-m",
                            &model_owned,
                            "-c",
                            "model_reasoning_effort=high",
                            "-s",
                            "read-only",
                            "--skip-git-repo-check",
                            "--ephemeral",
                            "--ignore-user-config",
                            "-c",
                            "features.shell_tool=false",
                            "-c",
                            "features.unified_exec=false",
                            "-c",
                            "features.code_mode=false",
                            "-c",
                            "features.code_mode_host=false",
                            "-c",
                            "mcp_servers={}",
                            "-o",
                            &out_file,
                            "-",
                        ]
                        .into_iter()
                        .map(String::from)
                        .collect()
                    }
                    "agy" => {
                        let add_dir = got_argv[5].clone();
                        assert_eq!(entries, vec![".git".to_string()]);
                        let hooks_raw = fs::read_to_string(Path::new(&add_dir).join(AGY_HOOKS))?;
                        let hooks: Value = serde_json::from_str(&hooks_raw).unwrap();
                        let h = &hooks["swarmyard"]["PreToolUse"];
                        assert_eq!(h.as_array().unwrap().len(), 1);
                        assert_eq!(h[0]["matcher"], "*");
                        assert_eq!(h[0]["hooks"][0]["type"], "command");
                        assert_eq!(
                            h[0]["hooks"][0]["command"],
                            "'/path with space/swarmyard' hook deny"
                        );
                        let mut v: Vec<String> = vec![
                            "agy".into(),
                            "--model".into(),
                            model_owned.clone(),
                            "--sandbox".into(),
                            "--add-dir".into(),
                            add_dir,
                        ];
                        v.extend(AGY_STREAM_ARGS.iter().map(|s| (*s).to_string()));
                        v
                    }
                    _ => unreachable!(),
                };

                assert_eq!(got_argv, want_argv);
                stdout.write_all(&output)?;
                Ok(ok_status())
            });

            let answer = r
                .advise(&make_assignment(wrapper, model, "high"), PROMPT)
                .expect("advise succeeded");
            assert_eq!(answer.trim(), "A second opinion.");
            let cwd = cwd_holder.lock().unwrap().clone();
            assert!(!cwd.exists(), "workspace retained: {cwd:?}");
        }
    }

    #[test]
    fn an_advisor_says_when_it_started_and_what_it_used_also_when_it_fails() {
        use crate::runner::tokens::{Coverage, samples};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let claude = format!(
            "[{},{}]",
            r#"{"type":"system","subtype":"init","tools":[],"mcp_servers":[]}"#,
            samples::CLAUDE_FINISHED.lines().last().unwrap()
        );
        for (wrapper, model, printed) in [
            ("claude-agent", "opus", claude.as_str()),
            ("codex-wrapper", "gpt-6.3-astra", samples::CODEX_FINISHED),
            ("agy-wrapper", "gemini-helium-medium", samples::AGY_FINISHED),
        ] {
            let mut guard = ProcessGuard::acquire();
            guard.set_env("GIT_CONFIG_GLOBAL", "/dev/null");
            guard.set_env("GIT_CONFIG_NOSYSTEM", "1");
            let _codex_dir = fake_codex_help(&mut guard);
            for code in [0, 1] {
                let (mut r, _tmp) = advisor_runner();
                let starts = Arc::new(AtomicUsize::new(0));
                let seen = Arc::clone(&starts);
                r.on_start = OnStart::new(move || {
                    seen.fetch_add(1, Ordering::SeqCst);
                });
                let printed = printed.to_string();
                r.exec = Arc::new(move |spec, _, stdout, _| {
                    spec.on_start.call();
                    if let Some(at) = spec.args.iter().position(|a| a == "-o") {
                        fs::write(&spec.args[at + 1], "answer")?;
                    }
                    stdout.write_all(printed.as_bytes())?;
                    Ok(match code {
                        0 => ok_status(),
                        code => crate::runner::test_support::exit_code_status(code),
                    })
                });
                let answer = r.advise(&make_assignment(wrapper, model, "high"), "q");
                match code {
                    0 => assert_eq!(answer.unwrap(), "answer"),
                    _ => assert!(answer.is_err()),
                }
                assert_eq!(r.tokens.coverage(), Coverage::Complete, "{wrapper} {code}");
                assert_eq!(starts.load(Ordering::SeqCst), 1);
            }
        }
    }

    #[test]
    fn test_advisor_rejects_invalid_output_and_non_gemini() {
        let cases = [
            (
                "claude-agent",
                "opus",
                r#"[{"type":"assistant","result":"wrong"}]"#,
            ),
            (
                "claude-agent",
                "opus",
                r#"{"type":"result","is_error":true,"result":"over quota"}"#,
            ),
            (
                "agy-wrapper",
                "gemini-test",
                r#"{"event":"result","result":{"status":"SUCCESS","response":" "}}"#,
            ),
            ("codex-wrapper", "astra", "missing output file"),
            ("agy-wrapper", "opus", ""),
        ];

        for (wrapper, model, output) in cases {
            let mut guard = ProcessGuard::acquire();
            guard.set_env("GIT_CONFIG_GLOBAL", "/dev/null");
            guard.set_env("GIT_CONFIG_NOSYSTEM", "1");
            let _codex_dir = if wrapper == "codex-wrapper" {
                Some(fake_codex_help(&mut guard))
            } else {
                None
            };
            let (mut r, _tmp) = advisor_runner();
            let w_owned = wrapper.to_string();
            let m_owned = model.to_string();
            let out_owned = output.to_string();
            r.exec = Arc::new(move |_spec, _stdin, stdout, _stderr| {
                if w_owned == "agy-wrapper" && m_owned == "opus" {
                    panic!("non-Gemini reached agy");
                }
                stdout.write_all(out_owned.as_bytes())?;
                Ok(ok_status())
            });
            assert!(
                r.advise(&make_assignment(wrapper, model, "high"), "q")
                    .is_err(),
                "expected failure for {wrapper}/{model}"
            );
        }
    }

    #[test]
    fn test_claude_rejects_unexpected_capabilities() {
        for init in [
            r#"{"type":"system","subtype":"init","tools":["Read"],"mcp_servers":[]}"#,
            r#"{"type":"system","subtype":"init","tools":[],"mcp_servers":[{}]}"#,
            r#"{"type":"system","subtype":"init"}"#,
        ] {
            let raw = format!("[{init},{{\"type\":\"result\",\"result\":\"answer\"}}]");
            assert!(
                claude_result(raw.as_bytes()).is_err(),
                "accepted unexpected tool surface: {init}"
            );
        }
    }

    #[test]
    fn test_codex_advisor_without_allowlist_fails_closed() {
        let mut guard = ProcessGuard::acquire();
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("codex");
        fs::write(
            &script,
            "#!/bin/sh\nprintf '%s\\n' 'codex exec --sandbox <SANDBOX>'\n",
        )
        .unwrap();
        crate::runner::test_support::make_runnable(&script);
        guard.prepend_path(dir.path());

        let (mut r, _tmp) = advisor_runner();
        r.exec = Arc::new(|_, _, _, _| panic!("launched advisor without a tool allowlist"));
        assert!(
            r.advise(
                &make_assignment("codex-wrapper", "fixture", "high"),
                "private evidence"
            )
            .is_err(),
            "accepted an unconfined advisor"
        );
    }
}

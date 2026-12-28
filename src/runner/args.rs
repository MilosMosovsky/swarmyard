//! Strict CLI argument allowlists for `swarmyard exec -- <claude|codex|agy|grok|opencode>`.

use crate::runner::RunnerError;
use crate::runner::agystream::AGY_STREAM_ARGS;
use crate::runner::lockdown::{AGY_LOCK, CODEX_LOCK};
use regex::Regex;
use std::sync::OnceLock;

use crate::providers::{GROK, KNOWN_EFFORTS, OPENCODE};
/// What the caller may choose. Without a choice, the user's own settings count:
/// a caller may narrow them, but not open more than they do. So
/// `danger-full-access` is missing on purpose.
const CODEX_SANDBOXES: &[&str] = &["read-only", "workspace-write"];
/// `auto` and `bypassPermissions` are missing on purpose. `manual` is another
/// name for `default`.
const CLAUDE_PERMISSION_MODES: &[&str] = &["acceptEdits", "plan", "dontAsk", "default", "manual"];
/// `auto` is missing on purpose.
const AGY_MODES: &[&str] = &["accept-edits", "plan"];

/// Approving every command equals bypassing permissions.
fn any_command_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(^|[\s,])(Bash|\*)([\s,]|$)|Bash\(\s*:?\*\s*\)")
            .expect("valid any_command regex")
    })
}

pub(crate) fn is_agy_model(id: &str) -> bool {
    crate::config::is_agy_model_id(id)
}

/// The options a caller may pass to one CLI, besides `--model`.
struct Options {
    /// Without a value.
    switches: &'static [&'static str],
    /// What every worker of this CLI gets anyway. A caller may say it too, as in
    /// the usual headless command.
    always_set: &'static [&'static str],
    /// With a value.
    values: &'static [&'static str],
}

fn options(cli: &str) -> Option<Options> {
    Some(match cli {
        "claude" => Options {
            switches: &[],
            always_set: &["-p", "--print", "--no-session-persistence"],
            values: &[
                "--output-format",
                "--effort",
                "--permission-mode",
                "--allowedTools",
                "--disallowedTools",
                "--tools",
                "--add-dir",
                "--json-schema",
            ],
        },
        "codex" => Options {
            switches: &["--ephemeral", "--skip-git-repo-check", "--json"],
            always_set: &[],
            values: &[
                "-C",
                "--cd",
                "-s",
                "--sandbox",
                "--add-dir",
                "-o",
                "--output-last-message",
                "--output-schema",
                "-c",
                "--config",
            ],
        },
        "opencode" => Options {
            switches: &[],
            always_set: &[],
            values: &[],
        },
        "grok" => Options {
            switches: &["--edits"],
            always_set: &[],
            values: &["--effort"],
        },
        "agy" => Options {
            switches: &["--sandbox"],
            always_set: &["-p", "--print", "--no-server"],
            values: &["--output-format", "--print-timeout", "--mode", "--add-dir"],
        },
        _ => return None,
    })
}

/// The options a worker of this CLI takes, for a message or the help.
pub(crate) fn allowed(cli: &str) -> String {
    if cli == OPENCODE.program {
        return "no options (read-only)".into();
    }
    let mut names = if cli == GROK.program {
        vec![]
    } else {
        vec!["--model"]
    };
    if let Some(o) = options(cli) {
        names.extend([o.values, o.switches, o.always_set].concat());
    }
    names.join(", ")
}

/// Names the refused option, but never repeats a value or other text: that may
/// be a prompt or a token.
fn unsupported(cli: &str, flag: &str) -> RunnerError {
    static NAME: OnceLock<Regex> = OnceLock::new();
    let name = NAME.get_or_init(|| {
        Regex::new(r"^(-[A-Za-z]|--?[a-z][A-Za-z]*(-[A-Za-z]+)*)$").expect("valid option regex")
    });
    let prompt = matches!(flag, "-p" | "--print" | "--prompt");
    let what = if flag.len() > 40 || !name.is_match(flag) {
        format!("{cli} workers take only options as arguments; send the prompt on stdin")
    } else if prompt {
        format!("unsupported {cli} worker argument: {flag} (send the prompt on stdin)")
    } else {
        format!("unsupported {cli} worker argument: {flag}")
    };
    RunnerError::Invalid(format!("{what}; allowed: {}", allowed(cli)))
}

/// The last value of an option in an argument list made by [`worker_args`].
pub(crate) fn last_value<'a>(args: &'a [String], names: &[&str]) -> Option<&'a str> {
    let at = args.iter().rposition(|a| names.contains(&a.as_str()))?;
    args.get(at + 1).map(String::as_str)
}

/// Options that passed the check, and the models they named.
struct Parsed {
    out: Vec<String>,
    models: Vec<String>,
}

/// Whether a worker of this CLI may start with these options, as far as that
/// shows without its assignment.
pub(crate) fn check_options(cli: &str, args: &[String]) -> Result<(), RunnerError> {
    parse(cli, args).map(|_| ())
}

/// Accepts only the options used for dispatch and constructs a fresh invocation so that
/// subcommands, config overrides, and ambiguous flag values cannot select another model.
pub(crate) fn worker_args(
    cli: &str,
    model: &str,
    args: &[String],
) -> Result<Vec<String>, RunnerError> {
    let own: &[&str] = match cli {
        "claude" => &[
            "-p",
            "--model",
            model,
            "--output-format",
            "json",
            "--no-session-persistence",
        ],
        "codex" => &["exec", "-m", model, "-c", r#"model_provider="openai""#],
        _ => &["--model", model],
    };
    if cli == "agy" && !is_agy_model(model) {
        return Err(RunnerError::Invalid(
            "agy requires an assigned gemini-* model".into(),
        ));
    }
    let parsed = parse(cli, args)?;
    if parsed.models.iter().any(|named| named != model) {
        return Err(RunnerError::Invalid(
            "model does not match the planned assignment".into(),
        ));
    }
    let mut out: Vec<String> = own.iter().map(|s| (*s).to_string()).collect();
    out.extend(parsed.out);

    match cli {
        "claude" | "grok" | "opencode" => {}
        "codex" => out.extend(CODEX_LOCK.iter().map(|s| (*s).to_string())),
        _ => {
            out.extend(AGY_LOCK.iter().map(|s| (*s).to_string()));
            out.extend(AGY_STREAM_ARGS.iter().map(|s| (*s).to_string()));
        }
    }
    Ok(out)
}

fn parse(cli: &str, args: &[String]) -> Result<Parsed, RunnerError> {
    let Some(Options {
        switches,
        always_set,
        values,
    }) = options(cli)
    else {
        return Err(RunnerError::Invalid("unknown worker CLI".into()));
    };
    let mut slice = args;
    if cli == "codex" {
        if slice.first().map(String::as_str) != Some("exec") {
            return Err(RunnerError::Invalid("expected codex exec".into()));
        }
        slice = &slice[1..];
    }
    let mut out = Vec::new();
    let mut models = Vec::new();

    let mut i = 0;
    while i < slice.len() {
        let (flag, inline_val) = match slice[i].split_once('=') {
            Some((f, v)) => (f, Some(v)),
            None => (slice[i].as_str(), None),
        };
        let inline = inline_val.is_some();
        if cli == GROK.program && (inline || out.iter().any(|a| a == flag)) {
            return Err(unsupported(cli, flag));
        }

        if flag == "-" && !inline && i == slice.len() - 1 && cli == "codex" {
            break;
        }
        if !inline && always_set.contains(&flag) {
            i += 1;
            continue;
        }
        if !inline && switches.contains(&flag) {
            out.push(flag.into());
            i += 1;
            continue;
        }
        let is_model = cli != GROK.program
            && cli != OPENCODE.program
            && (flag == "--model"
                || (cli != "claude" && flag == "-m")
                || (cli == "agy" && flag == "-model"));
        if !is_model && !values.contains(&flag) {
            return Err(unsupported(cli, flag));
        }

        let value = match inline_val {
            Some(v) => v,
            None => {
                i += 1;
                if i >= slice.len() {
                    return Err(RunnerError::Invalid("missing worker option value".into()));
                }
                slice[i].as_str()
            }
        };

        if (value.is_empty() && !(cli == "claude" && flag == "--tools")) || value.starts_with('-') {
            return Err(RunnerError::Invalid("ambiguous worker option value".into()));
        }

        if is_model {
            models.push(value.to_string());
            i += 1;
            continue;
        }

        match flag {
            // The answer of these workers always comes as JSON.
            "--output-format" if value == "json" => {
                i += 1;
                continue;
            }
            "--output-format" => {
                return Err(RunnerError::Invalid(format!(
                    "{cli} workers always answer with --output-format json"
                )));
            }
            "-c" | "--config" => {
                let Some((key, effort)) = value.split_once('=') else {
                    return Err(RunnerError::Invalid(
                        "unsupported Codex config override".into(),
                    ));
                };
                if key != "model_reasoning_effort"
                    || !KNOWN_EFFORTS.contains(&effort.trim_matches('"'))
                {
                    return Err(RunnerError::Invalid(
                        "unsupported Codex config override".into(),
                    ));
                }
            }
            "-s" | "--sandbox" if !CODEX_SANDBOXES.contains(&value) => {
                return Err(RunnerError::Invalid(
                    "a Codex worker's sandbox is read-only or workspace-write; without one, \
                     your own config counts"
                        .into(),
                ));
            }
            "--effort" => {
                let efforts = if cli == GROK.program {
                    GROK.efforts
                } else {
                    KNOWN_EFFORTS
                };
                if !efforts.contains(&value) {
                    return Err(RunnerError::Invalid("unsupported worker effort".into()));
                }
            }
            "--allowedTools" if any_command_regex().is_match(value) => {
                return Err(RunnerError::Invalid(
                    "name the commands a Claude worker may run, such as Bash(go test:*)".into(),
                ));
            }
            "--permission-mode" if !CLAUDE_PERMISSION_MODES.contains(&value) => {
                return Err(RunnerError::Invalid(
                    "unsupported Claude permission mode".into(),
                ));
            }
            "--mode" if !AGY_MODES.contains(&value) => {
                return Err(RunnerError::Invalid(
                    "an agy worker's mode is accept-edits or plan".into(),
                ));
            }
            _ => {}
        }

        out.push(flag.into());
        out.push(value.into());
        i += 1;
    }

    Ok(Parsed { out, models })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|x| (*x).to_string()).collect()
    }

    #[test]
    fn a_codex_worker_keeps_the_users_sandbox_unless_the_caller_names_one() {
        let sandbox = |args: &[&str]| {
            worker_args("codex", "gpt-6.2-sol", &s(args)).map(|out| {
                let at = out.iter().position(|a| a == "-s" || a == "--sandbox");
                at.map(|at| out[at + 1].clone())
            })
        };
        assert_eq!(sandbox(&["exec"]).unwrap(), None);
        assert_eq!(sandbox(&["exec", "-"]).unwrap(), None);
        for mode in ["read-only", "workspace-write"] {
            assert_eq!(sandbox(&["exec", "-s", mode]).unwrap().unwrap(), mode);
            let inline = format!("--sandbox={mode}");
            assert_eq!(sandbox(&["exec", &inline]).unwrap().unwrap(), mode);
        }
        // A caller may narrow the user's config, not open it further.
        for args in [
            ["exec", "-s", "danger-full-access"].as_slice(),
            &["exec", "--sandbox=danger-full-access"],
            &["exec", "-s", "everything"],
        ] {
            assert!(sandbox(args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn a_codex_worker_has_no_agents() {
        let got = worker_args("codex", "gpt-6.2-sol", &s(&["exec"])).unwrap();
        let has = |pair: [&str; 2]| got.windows(2).any(|w| w == pair);
        assert!(!got.iter().any(|a| a == "--ignore-rules"));
        assert!(has(["-c", "agents.enabled=false"]));
        assert!(has(["--disable", "multi_agent_v2"]));
        for args in [
            ["exec", "-c", "agents.enabled=true"].as_slice(),
            &["exec", "--enable", "multi_agent_v2"],
            &["exec", "--trust"],
            &["exec", "--profile", "x"],
        ] {
            assert!(
                worker_args("codex", "gpt-6.2-sol", &s(args)).is_err(),
                "{args:?}"
            );
        }
    }

    #[test]
    fn a_claude_worker_takes_the_tools_and_mode_it_is_given_or_the_users() {
        let got = worker_args("claude", "opus", &[]).unwrap();
        assert!(
            !got.iter()
                .any(|a| a == "--permission-mode" || a == "--tools")
        );
        for value in [
            "Bash(go test:*)",
            "Read,Bash(git diff *),Edit",
            "mcp__mail__send",
        ] {
            let got = worker_args("claude", "opus", &s(&["--allowedTools", value])).unwrap();
            assert_eq!(last_value(&got, &["--allowedTools"]), Some(value));
        }
        for mode in ["acceptEdits", "plan", "dontAsk"] {
            let got = worker_args("claude", "opus", &s(&["--permission-mode", mode])).unwrap();
            assert_eq!(last_value(&got, &["--permission-mode"]), Some(mode));
        }
        // A caller may narrow the user's settings, not open them further.
        for args in [
            s(&["--allowedTools", "Bash"]),
            s(&["--allowedTools", "Read,Bash"]),
            s(&["--allowedTools=*"]),
            s(&["--allowedTools", "Bash(:*)"]),
            s(&["--permission-mode", "auto"]),
            s(&["--permission-mode=bypassPermissions"]),
            s(&["--permission-mode", "anything"]),
            s(&["--allowed-tools", "Bash"]),
            s(&["--allowed-tools=Bash"]),
        ] {
            assert!(
                worker_args("claude", "opus", &args).is_err(),
                "{args:?} was unexpectedly accepted"
            );
        }
    }

    #[test]
    fn test_claude_parses_options_and_rejects_disallowed() {
        let base = s(&[
            "-p",
            "--model",
            "opus",
            "--output-format",
            "json",
            "--no-session-persistence",
        ]);
        let ends = |extra: &[&str]| {
            let mut v = base.clone();
            v.extend(s(extra));
            v
        };

        let accepted: Vec<(Vec<String>, Vec<String>)> = vec![
            (vec![], ends(&[])),
            (s(&["--model", "opus", "--model=opus"]), ends(&[])),
            // The usual headless command: each part is set once.
            (
                s(&["-p", "--no-session-persistence", "--output-format", "json"]),
                ends(&[]),
            ),
            (s(&["--print", "--output-format=json"]), ends(&[])),
            (
                s(&["--effort", "low", "--effort=xhigh", "--effort", "max"]),
                ends(&["--effort", "low", "--effort", "xhigh", "--effort", "max"]),
            ),
            (
                s(&["--permission-mode", "plan", "--effort", "medium"]),
                ends(&["--permission-mode", "plan", "--effort", "medium"]),
            ),
            (
                s(&["--permission-mode=acceptEdits"]),
                ends(&["--permission-mode", "acceptEdits"]),
            ),
            (
                s(&[
                    "--tools",
                    "",
                    "--disallowedTools",
                    "Write",
                    "--add-dir",
                    "/tmp/extra",
                    "--json-schema",
                    r#"{"type":"object"}"#,
                ]),
                ends(&[
                    "--tools",
                    "",
                    "--disallowedTools",
                    "Write",
                    "--add-dir",
                    "/tmp/extra",
                    "--json-schema",
                    r#"{"type":"object"}"#,
                ]),
            ),
        ];

        for (args, want) in accepted {
            let got = worker_args("claude", "opus", &args).expect("should accept");
            assert_eq!(got, want, "args={args:?}");
        }

        let rejected: Vec<Vec<String>> = vec![
            s(&["prompt on argv"]),
            s(&["-"]),
            s(&["-p", "prompt on argv"]),
            s(&["-p=prompt on argv"]),
            s(&["-m", "opus"]),
            s(&["--model", "sonnet"]),
            s(&["--model="]),
            s(&["--effort", "ultra"]),
            s(&["--effort", r#""high""#]),
            s(&["--effort", ""]),
            s(&["--effort"]),
            s(&["--permission-mode", ""]),
            s(&["--dangerously-skip-permissions"]),
            s(&["--allowedTools", ""]),
            s(&["--allowedTools="]),
            s(&["--disallowedTools", ""]),
            s(&["--add-dir", ""]),
            s(&["--json-schema", ""]),
            s(&["--tools"]),
            s(&["--tools", "--effort", "high"]),
            s(&["--tools=-p"]),
            s(&["--output-format", "stream-json"]),
            s(&["--output-format"]),
            s(&["--mcp-config", r#"{"mcpServers":{}}"#]),
            s(&["--settings", "{}"]),
            s(&["--", "--effort", "high"]),
        ];

        for args in rejected {
            let res = worker_args("claude", "opus", &args);
            assert!(res.is_err(), "allowed claude {args:?} -> {res:?}");
        }
    }

    #[test]
    fn a_refusal_names_the_option_and_nothing_else() {
        let said = |cli: &str, model: &str, args: &[&str]| {
            worker_args(cli, model, &s(args)).unwrap_err().to_string()
        };
        let agy = |args: &[&str]| said("agy", "gemini-4-neon-high", args);
        assert_eq!(
            agy(&["--effort", "high"]),
            "unsupported agy worker argument: --effort; allowed: --model, --output-format, \
             --print-timeout, --mode, --add-dir, --sandbox, -p, --print, --no-server"
        );
        assert!(
            agy(&["--settings=private"])
                .starts_with("unsupported agy worker argument: --settings; allowed: ")
        );
        assert!(agy(&["-p", "private"]).starts_with(
            "agy workers take only options as arguments; send the prompt on stdin; allowed: "
        ));
        assert!(!agy(&["-p", "private"]).contains("private"));
        assert_eq!(
            agy(&["--output-format", "private"]),
            "agy workers always answer with --output-format json"
        );
        let codex = |args: &[&str]| said("codex", "gpt-6.2-sol", args);
        assert!(
            codex(&["exec", "--enable", "x"])
                .starts_with("unsupported codex worker argument: --enable; allowed: --model, -C, ")
        );
        assert!(
            codex(&["exec", "-p", "x"])
                .starts_with("unsupported codex worker argument: -p (send the prompt on stdin); ")
        );
        for text in [
            "a private prompt",
            "- a private list",
            "--private prompt",
            "-private_0token",
            "",
        ] {
            assert_eq!(
                said("claude", "opus", &[text]),
                format!(
                    "claude workers take only options as arguments; send the prompt on stdin; \
                     allowed: {}",
                    allowed("claude")
                )
            );
        }
    }

    #[test]
    fn every_option_that_is_listed_is_taken() {
        for (cli, model) in [
            ("claude", "opus"),
            ("codex", "gpt-6.2-sol"),
            ("agy", "gemini-4-neon-high"),
        ] {
            let o = options(cli).unwrap();
            for flag in allowed(cli).split(", ") {
                let value = match flag {
                    "--model" => Some(model),
                    "--output-format" => Some("json"),
                    "--effort" => Some("high"),
                    "--permission-mode" | "--mode" => Some("plan"),
                    "-s" | "--sandbox" if cli == "codex" => Some("read-only"),
                    "-c" | "--config" => Some("model_reasoning_effort=high"),
                    _ => o.values.contains(&flag).then_some("x"),
                };
                let mut args = s(if cli == "codex" { &["exec"] } else { &[] });
                args.push(flag.into());
                args.extend(value.map(String::from));
                assert!(worker_args(cli, model, &args).is_ok(), "{cli} {args:?}");
            }
        }
    }

    #[test]
    fn test_agy_parses_options_and_emits_only_planned_model() {
        let got = worker_args(
            "agy",
            "gemini-4-neon-high",
            &s(&["-m", "gemini-4-neon-high", "--model=gemini-4-neon-high"]),
        )
        .expect("should accept planned gemini model");
        let stream = AGY_STREAM_ARGS.iter().map(|x| (*x).to_string());
        let mut want = s(&["--model", "gemini-4-neon-high", "--no-server"]);
        want.extend(stream.clone());
        assert_eq!(got, want, "no sandbox unless the caller asks");
        let again = worker_args(
            "agy",
            "gemini-4-neon-high",
            &s(&["--sandbox", "--no-server"]),
        );
        let mut sandboxed = s(&["--model", "gemini-4-neon-high", "--sandbox", "--no-server"]);
        sandboxed.extend(stream);
        assert_eq!(again.unwrap(), sandboxed, "each flag appears once");
        for json in [
            ["--sandbox", "--output-format", "json"].as_slice(),
            &["--sandbox", "--output-format=json"],
            // The usual headless command.
            &["-p", "--sandbox", "--output-format", "json"],
            &["--print", "--sandbox"],
        ] {
            let got = worker_args("agy", "gemini-4-neon-high", &s(json)).unwrap();
            assert_eq!(got, sandboxed, "the answer is JSON anyway");
        }
        for (mode, ok) in [
            ("accept-edits", true),
            ("plan", true),
            ("auto", false),
            ("x", false),
        ] {
            for args in [s(&["--mode", mode]), s(&[&format!("--mode={mode}")])] {
                let res = worker_args("agy", "gemini-4-neon-high", &args);
                assert_eq!(res.is_ok(), ok, "{args:?}");
            }
        }

        assert!(
            worker_args("agy", "opus", &[]).is_err(),
            "accepted a non-Gemini assignment"
        );

        for args in [
            s(&["--output-format", "-p", "--model", "opus"]),
            s(&["--output-format", "stream-json"]),
            s(&["--output-format=text"]),
            s(&["--output-format"]),
            s(&["-p", "prompt on argv"]),
            s(&["--unknown", "--model=opus"]),
            s(&["--model", "gemini-other"]),
            s(&["--", "--model", "opus"]),
            s(&["--sandbox=false"]),
            s(&["--settings", "{}"]),
        ] {
            assert!(
                worker_args("agy", "gemini-4-neon-high", &args).is_err(),
                "allowed {args:?}"
            );
        }
    }
}

//! Strict CLI argument allowlists for `paceyard exec -- <claude|codex|agy>`.

use crate::runner::RunnerError;
use crate::runner::agystream::AGY_STREAM_ARGS;
use regex::Regex;
use std::sync::OnceLock;

const WORKER_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];
const CLAUDE_PERMISSION_MODES: &[&str] = &["acceptEdits", "plan", "dontAsk", "default"];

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

/// Accepts only the options used for dispatch and constructs a fresh invocation so that
/// subcommands, config overrides, and ambiguous flag values cannot select another model.
pub(crate) fn worker_args(
    cli: &str,
    model: &str,
    args: &[String],
) -> Result<Vec<String>, RunnerError> {
    let mut out: Vec<String>;
    let switches: &[&str];
    let values: &[&str];
    let mut slice = args;

    match cli {
        "claude" => {
            out = vec![
                "-p".into(),
                "--model".into(),
                model.into(),
                "--output-format".into(),
                "json".into(),
                "--no-session-persistence".into(),
            ];
            switches = &[];
            values = &[
                "--effort",
                "--permission-mode",
                "--allowedTools",
                "--disallowedTools",
                "--tools",
                "--add-dir",
                "--json-schema",
            ];
        }
        "codex" => {
            if slice.first().map(String::as_str) != Some("exec") {
                return Err(RunnerError::Invalid("expected codex exec".into()));
            }
            slice = &slice[1..];
            out = vec![
                "exec".into(),
                "-m".into(),
                model.into(),
                "-c".into(),
                r#"model_provider="openai""#.into(),
            ];
            switches = &["--ephemeral", "--skip-git-repo-check", "--json"];
            values = &[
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
            ];
        }
        "agy" => {
            if !is_agy_model(model) {
                return Err(RunnerError::Invalid(
                    "agy requires an assigned gemini-* model".into(),
                ));
            }
            out = vec!["--model".into(), model.into()];
            switches = &["--sandbox"];
            values = &["--print-timeout", "--mode", "--add-dir"];
        }
        _ => return Err(RunnerError::Invalid("unknown worker CLI".into())),
    }

    let mut i = 0;
    while i < slice.len() {
        let (flag, inline_val) = match slice[i].split_once('=') {
            Some((f, v)) => (f, Some(v)),
            None => (slice[i].as_str(), None),
        };
        let inline = inline_val.is_some();

        if flag == "-" && !inline && i == slice.len() - 1 && cli == "codex" {
            break;
        }
        if switches.contains(&flag) && !inline {
            out.push(flag.into());
            i += 1;
            continue;
        }
        let is_model = flag == "--model"
            || (cli != "claude" && flag == "-m")
            || (cli == "agy" && flag == "-model");
        if !is_model && !values.contains(&flag) {
            return Err(RunnerError::Invalid(
                "unsupported worker argument (send the prompt on stdin)".into(),
            ));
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
            if model != value {
                return Err(RunnerError::Invalid(
                    "model does not match the planned assignment".into(),
                ));
            }
            i += 1;
            continue;
        }

        match flag {
            "-c" | "--config" => {
                let Some((key, effort)) = value.split_once('=') else {
                    return Err(RunnerError::Invalid(
                        "unsupported Codex config override".into(),
                    ));
                };
                if key != "model_reasoning_effort"
                    || !WORKER_EFFORTS.contains(&effort.trim_matches('"'))
                {
                    return Err(RunnerError::Invalid(
                        "unsupported Codex config override".into(),
                    ));
                }
            }
            "--effort" => {
                if !WORKER_EFFORTS.contains(&value) {
                    return Err(RunnerError::Invalid("unsupported worker effort".into()));
                }
            }
            "--allowedTools" => {
                if any_command_regex().is_match(value) {
                    return Err(RunnerError::Invalid(
                        "name the commands a Claude worker may run, such as Bash(go test:*)".into(),
                    ));
                }
            }
            "--permission-mode" => {
                if !CLAUDE_PERMISSION_MODES.contains(&value) {
                    return Err(RunnerError::Invalid(
                        "unsupported Claude permission mode".into(),
                    ));
                }
            }
            _ => {}
        }

        out.push(flag.into());
        out.push(value.into());
        i += 1;
    }

    if cli == "agy" {
        out.extend(AGY_STREAM_ARGS.iter().map(|s| (*s).to_string()));
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|x| (*x).to_string()).collect()
    }

    #[test]
    fn test_claude_worker_cannot_approve_every_command() {
        let cases = [
            ("Bash", false),
            ("Read,Bash", false),
            ("Read Bash Edit", false),
            ("Bash(*)", false),
            ("Bash(:*)", false),
            ("*", false),
            ("Bash(go test:*)", true),
            ("Read,Bash(git diff *),Edit", true),
        ];
        for (value, ok) in cases {
            let res = worker_args("claude", "opus", &s(&["--allowedTools", value]));
            assert_eq!(res.is_ok(), ok, "{value:?}: expected ok={ok}, got {res:?}");
        }
        for args in [
            s(&["--allowedTools=Bash"]),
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
        let extend = |extra: &[&str]| {
            let mut v = base.clone();
            v.extend(s(extra));
            v
        };

        let accepted: Vec<(Vec<String>, Vec<String>)> = vec![
            (vec![], base.clone()),
            (s(&["--model", "opus", "--model=opus"]), base.clone()),
            (
                s(&["--effort", "low", "--effort=xhigh", "--effort", "max"]),
                extend(&["--effort", "low", "--effort", "xhigh", "--effort", "max"]),
            ),
            (
                s(&["--effort", "medium", "--permission-mode", "plan"]),
                extend(&["--effort", "medium", "--permission-mode", "plan"]),
            ),
            (
                s(&["--permission-mode", "dontAsk", "--permission-mode=default"]),
                extend(&[
                    "--permission-mode",
                    "dontAsk",
                    "--permission-mode",
                    "default",
                ]),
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
                extend(&[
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
            (
                s(&["--tools=", "--tools", "Read,Grep"]),
                extend(&["--tools", "", "--tools", "Read,Grep"]),
            ),
        ];

        for (args, want) in accepted {
            let got = worker_args("claude", "opus", &args).expect("should accept");
            assert_eq!(got, want, "args={args:?}");
        }

        let rejected: Vec<Vec<String>> = vec![
            s(&["prompt on argv"]),
            s(&["-"]),
            s(&["-p"]),
            s(&["-m", "opus"]),
            s(&["--model", "sonnet"]),
            s(&["--model="]),
            s(&["--effort", "ultra"]),
            s(&["--effort", r#""high""#]),
            s(&["--effort", ""]),
            s(&["--effort"]),
            s(&["--permission-mode", "bypassPermissions"]),
            s(&["--permission-mode=bypassPermissions"]),
            s(&["--permission-mode", "auto"]),
            s(&["--permission-mode", ""]),
            s(&["--dangerously-skip-permissions"]),
            s(&["--allow-dangerously-skip-permissions"]),
            s(&["--allowedTools", ""]),
            s(&["--allowedTools="]),
            s(&["--disallowedTools", ""]),
            s(&["--add-dir", ""]),
            s(&["--json-schema", ""]),
            s(&["--tools"]),
            s(&["--tools", "--effort", "high"]),
            s(&["--tools=-p"]),
            s(&["--output-format", "stream-json"]),
            s(&["--no-session-persistence"]),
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
    fn test_agy_parses_options_and_emits_only_planned_model() {
        let got = worker_args(
            "agy",
            "gemini-4-neon-high",
            &s(&["-m", "gemini-4-neon-high", "--model=gemini-4-neon-high"]),
        )
        .expect("should accept planned gemini model");
        let mut want = s(&["--model", "gemini-4-neon-high"]);
        want.extend(AGY_STREAM_ARGS.iter().map(|x| (*x).to_string()));
        assert_eq!(got, want);

        assert!(
            worker_args("agy", "opus", &[]).is_err(),
            "accepted a non-Gemini assignment"
        );

        for args in [
            s(&["--output-format", "-p", "--model", "opus"]),
            s(&["--unknown", "--model=opus"]),
            s(&["--model", "gemini-other"]),
            s(&["--", "--model", "opus"]),
        ] {
            assert!(
                worker_args("agy", "gemini-4-neon-high", &args).is_err(),
                "allowed {args:?}"
            );
        }
    }
}

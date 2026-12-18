//! Strict CLI argument allowlists for `swarmyard exec -- <claude|codex|agy>`.

use crate::runner::RunnerError;
use crate::runner::agystream::AGY_STREAM_ARGS;
use crate::runner::lockdown::{
    AGY_LOCK, CLAUDE_EDIT_TOOLS, CLAUDE_READ_TOOLS, CODEX_LOCK, is_claude_worker_tool,
};
use regex::Regex;
use std::sync::OnceLock;

pub(crate) const WORKER_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];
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

/// The last value of an option in an argument list made by [`worker_args`].
pub(crate) fn last_value<'a>(args: &'a [String], names: &[&str]) -> Option<&'a str> {
    let at = args.iter().rposition(|a| names.contains(&a.as_str()))?;
    args.get(at + 1).map(String::as_str)
}

/// Splits a list of permission rules at commas and spaces, but not inside
/// brackets, as in `Read,Bash(git diff *)`.
fn rules(list: &str) -> Vec<&str> {
    let mut depth = 0usize;
    list.split(|c: char| {
        match c {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            _ => {}
        }
        depth == 0 && (c == ',' || c.is_whitespace())
    })
    .filter(|rule| !rule.is_empty())
    .collect()
}

/// The built-in tools a list names. Everything that is not for workers is an
/// error, so that a caller does not wonder later why a tool was missing.
fn claude_tools(list: &str, or_mailbox: bool) -> Result<Vec<&str>, RunnerError> {
    let mut out = Vec::new();
    for rule in rules(list) {
        let name = rule.split('(').next().unwrap_or(rule);
        if is_claude_worker_tool(name) {
            out.push(name);
        } else if !(or_mailbox
            && (name == "mcp__swarmyard" || name.starts_with("mcp__swarmyard__")))
        {
            return Err(RunnerError::Invalid(
                "a Claude worker can get Read, Grep, Glob, Edit, Write, NotebookEdit, Bash, \
                 WebFetch and WebSearch; it has no agents and no MCP server but Swarmyard's"
                    .into(),
            ));
        }
    }
    Ok(out)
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
            switches = AGY_LOCK;
            values = &["--print-timeout", "--mode", "--add-dir"];
        }
        _ => return Err(RunnerError::Invalid("unknown worker CLI".into())),
    }

    let mut sandboxed = false;
    let mut claude_mode = "dontAsk";
    let mut claude_list: Option<Vec<&str>> = None;
    let mut claude_named: Vec<&str> = Vec::new();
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
            // agy's are always set, below.
            if cli != "agy" {
                out.push(flag.into());
            }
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
            "-s" | "--sandbox" => {
                if !CODEX_SANDBOXES.contains(&value) {
                    return Err(RunnerError::Invalid(
                        "a Codex worker's sandbox is read-only or workspace-write".into(),
                    ));
                }
                sandboxed = true;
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
                claude_named.extend(claude_tools(value, true)?);
            }
            // These two are set once, below.
            "--tools" => {
                claude_list = Some(claude_tools(value, false)?);
                i += 1;
                continue;
            }
            "--permission-mode" => {
                if !CLAUDE_PERMISSION_MODES.contains(&value) {
                    return Err(RunnerError::Invalid(
                        "unsupported Claude permission mode".into(),
                    ));
                }
                claude_mode = value;
                i += 1;
                continue;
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

    match cli {
        "claude" => {
            // Without a list, a worker also gets agents; without a mode, the
            // user's own, which may approve everything.
            let tools = claude_list.unwrap_or_else(|| {
                let mut tools = CLAUDE_READ_TOOLS.to_vec();
                if claude_mode == "acceptEdits" {
                    tools.extend(CLAUDE_EDIT_TOOLS);
                }
                for name in claude_named {
                    if !tools.contains(&name) {
                        tools.push(name);
                    }
                }
                tools
            });
            out.extend([
                "--permission-mode".into(),
                claude_mode.into(),
                "--tools".into(),
                tools.join(","),
            ]);
        }
        "codex" => {
            // Codex would take it from the user's own config, which may be full
            // access.
            if !sandboxed {
                out.extend(["-s".into(), "read-only".into()]);
            }
            out.extend(CODEX_LOCK.iter().map(|s| (*s).to_string()));
        }
        _ => {
            out.extend(AGY_LOCK.iter().map(|s| (*s).to_string()));
            out.extend(AGY_STREAM_ARGS.iter().map(|s| (*s).to_string()));
        }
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
    fn a_codex_worker_never_takes_the_sandbox_from_the_users_config() {
        let sandbox = |args: &[&str]| {
            worker_args("codex", "gpt-6.2-sol", &s(args)).map(|out| {
                let at = out.iter().position(|a| a == "-s" || a == "--sandbox");
                out[at.expect("a sandbox flag") + 1].clone()
            })
        };
        assert_eq!(sandbox(&["exec"]).unwrap(), "read-only");
        assert_eq!(sandbox(&["exec", "-"]).unwrap(), "read-only");
        for mode in ["read-only", "workspace-write"] {
            assert_eq!(sandbox(&["exec", "-s", mode]).unwrap(), mode);
            assert_eq!(
                sandbox(&["exec", &format!("--sandbox={mode}")]).unwrap(),
                mode
            );
        }
        for args in [
            ["exec", "-s", "danger-full-access"].as_slice(),
            &["exec", "--sandbox=danger-full-access"],
            &["exec", "-s", "read-only", "-s", "danger-full-access"],
        ] {
            assert!(sandbox(args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn a_codex_worker_has_no_agents_and_not_the_users_config() {
        let got = worker_args("codex", "gpt-6.2-sol", &s(&["exec"])).unwrap();
        let has = |pair: [&str; 2]| got.windows(2).any(|w| w == pair);
        assert!(got.iter().any(|a| a == "--ignore-user-config"));
        assert!(got.iter().any(|a| a == "--ignore-rules"));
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
        let ends = |mode: &str, tools: &str, extra: &[&str]| {
            let mut v = base.clone();
            v.extend(s(extra));
            v.extend(s(&["--permission-mode", mode, "--tools", tools]));
            v
        };
        let read = "Read,Grep,Glob";

        let accepted: Vec<(Vec<String>, Vec<String>)> = vec![
            (vec![], ends("dontAsk", read, &[])),
            (
                s(&["--model", "opus", "--model=opus"]),
                ends("dontAsk", read, &[]),
            ),
            (
                s(&["--effort", "low", "--effort=xhigh", "--effort", "max"]),
                ends(
                    "dontAsk",
                    read,
                    &["--effort", "low", "--effort", "xhigh", "--effort", "max"],
                ),
            ),
            (
                s(&["--permission-mode", "plan", "--effort", "medium"]),
                ends("plan", read, &["--effort", "medium"]),
            ),
            (
                s(&["--permission-mode", "dontAsk", "--permission-mode=default"]),
                ends("default", read, &[]),
            ),
            (
                s(&["--permission-mode", "acceptEdits"]),
                ends("acceptEdits", "Read,Grep,Glob,Edit,Write,NotebookEdit", &[]),
            ),
            (
                s(&[
                    "--allowedTools",
                    "Read,Bash(git diff *),Bash(go test:*) WebFetch(domain:docs.rs)",
                    "--allowedTools=mcp__swarmyard__join",
                ]),
                ends(
                    "dontAsk",
                    "Read,Grep,Glob,Bash,WebFetch",
                    &[
                        "--allowedTools",
                        "Read,Bash(git diff *),Bash(go test:*) WebFetch(domain:docs.rs)",
                        "--allowedTools",
                        "mcp__swarmyard__join",
                    ],
                ),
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
                ends(
                    "dontAsk",
                    "",
                    &[
                        "--disallowedTools",
                        "Write",
                        "--add-dir",
                        "/tmp/extra",
                        "--json-schema",
                        r#"{"type":"object"}"#,
                    ],
                ),
            ),
            (
                // The list wins over what is merely allowed.
                s(&["--tools=", "--tools", "Read,Grep", "--allowedTools", "Edit"]),
                ends("dontAsk", "Read,Grep", &["--allowedTools", "Edit"]),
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
            s(&["--restricted"]),
            s(&["--tools", "default"]),
            s(&["--tools", "Read,Agent"]),
            s(&["--tools", "Task"]),
            s(&["--tools", "Workflow Read"]),
            s(&["--tools", "mcp__swarmyard"]),
            s(&["--allowedTools", "Read,Agent(Explore)"]),
            s(&["--allowedTools", "Skill"]),
            s(&["--allowedTools", "mcp__mail__send"]),
            s(&["--allowedTools", "mcp__swarmyardish"]),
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
        let mut want = s(&["--model", "gemini-4-neon-high", "--sandbox", "--no-server"]);
        want.extend(AGY_STREAM_ARGS.iter().map(|x| (*x).to_string()));
        assert_eq!(got, want);
        let again = worker_args(
            "agy",
            "gemini-4-neon-high",
            &s(&["--sandbox", "--no-server"]),
        );
        assert_eq!(again.unwrap(), want, "each lock flag appears once");
        for (mode, ok) in [("accept-edits", true), ("plan", true), ("auto", false)] {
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

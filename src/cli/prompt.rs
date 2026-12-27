//! `swarmyard prompt <claude|codex|agy>`: the prompt hook of each CLI.
//!
//! When the user's message holds a trigger word or names a model it adds one short
//! note, and it
//! notes which session the user spoke in, so a finished swarm is reported there,
//! and which models they named, so an agent can use one only when they did.
//! It never starts anything, never blocks or changes the prompt, does nothing inside workers, and answers `{}` on every doubt. It reads no
//! database, falls back to built-in keywords on any config error, and finishes
//! in a few milliseconds.

use crate::cli::CliEnv;
use crate::config::Config;
use crate::session::{self, Said, Session};
use crate::trigger::{self, Hit, Host, Keywords, Options, Strength};
use jiff::Timestamp;
use serde_json::{Value, json};
use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};

/// A hook input is a prompt plus a few ids; refuse to buffer more than this.
const MAX_INPUT: u64 = 4 * 1024 * 1024;

pub fn run(env: &mut CliEnv, args: &[String]) -> i32 {
    run_with_env(env, args, |k| std::env::var_os(k))
}

pub(crate) fn run_with_env<F>(env: &mut CliEnv, args: &[String], get_env: F) -> i32
where
    F: Fn(&str) -> Option<OsString>,
{
    let answer = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let host = args.iter().find_map(|a| Host::parse(a))?;
        if get_env(crate::TOKEN_ENV).is_some_and(|v| !v.is_empty())
            || get_env(crate::ADVISOR_ENV).is_some_and(|v| !v.is_empty())
        {
            return None;
        }
        let mut raw = Vec::new();
        env.stdin
            .by_ref()
            .take(MAX_INPUT)
            .read_to_end(&mut raw)
            .ok()?;
        let ctx = Context::from_env(&get_env);
        respond(host, &raw, &ctx)
    }));
    let text = answer.ok().flatten().unwrap_or_else(|| "{}".to_string());
    let _ = writeln!(env.stdout, "{text}");
    0
}

use std::io::Write;

/// What the hook needs from the machine, given by the caller.
pub(crate) struct Context {
    pub state_dir: Option<PathBuf>,
    pub claude_config_dir: Option<PathBuf>,
    pub keywords: Keywords,
    /// `None` when there is no config or it is broken: no model is known then.
    pub config: Option<Config>,
}

impl Context {
    fn from_env(get_env: &dyn Fn(&str) -> Option<OsString>) -> Self {
        let claude_config_dir = get_env("CLAUDE_CONFIG_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                get_env("HOME")
                    .filter(|v| !v.is_empty())
                    .map(|h| PathBuf::from(h).join(".claude"))
            });
        Context {
            state_dir: session::state_dir(get_env),
            claude_config_dir,
            keywords: trigger::keywords_from_env(&|k| get_env(k)),
            config: crate::config::path_from_env(&|k| get_env(k))
                .and_then(|path| Config::load(&path).ok()),
        }
    }
}

/// The hook's whole decision. `None` means: say nothing.
pub(crate) fn respond(host: Host, raw: &[u8], ctx: &Context) -> Option<String> {
    let input: Value = serde_json::from_slice(raw).ok()?;
    let seen = Seen::read(host, &input)?;
    let options = Options {
        // In Claude Code the word "ultracode" is Claude's own unless the user handed it over.
        ultracode: host != Host::Claude
            || !ctx
                .claude_config_dir
                .as_deref()
                .is_some_and(|dir| trigger::claude_keeps_ultracode(dir, seen.project.as_deref())),
        keywords: ctx.keywords.clone(),
    };
    let session = Session {
        host,
        id: seen.session.clone(),
    };
    let named = (ctx.config.as_ref())
        .map(|cfg| cfg.requests_named_in(&seen.prompt))
        .unwrap_or_default();
    let mut notes: Vec<String> = Vec::new();
    notes.extend(trigger::find_with(&seen.prompt, &options).map(|hit| note(&hit)));
    notes.extend((ctx.config.as_ref()).and_then(|cfg| model_note(cfg, &named)));
    if let (Some(state), Some(folder)) = (&ctx.state_dir, &seen.project) {
        // Without it the notice of a finished swarm only goes to the desktop.
        let now = Timestamp::now().as_millisecond();
        let said = Said {
            named,
            transcript: seen.transcript,
        };
        let _ = session::spoke(state, &session, folder, now, said);
    }
    (!notes.is_empty()).then(|| render(host, &notes.join("\n")))
}

/// The user's message and where it was said.
struct Seen {
    prompt: String,
    session: String,
    project: Option<PathBuf>,
    /// Only Claude Code's: its subagents follow the version of the session.
    transcript: Option<PathBuf>,
}

impl Seen {
    fn read(host: Host, input: &Value) -> Option<Seen> {
        let text = |key: &str| input.get(key).and_then(Value::as_str).unwrap_or("");
        match host {
            Host::Claude | Host::Codex => {
                let event = text("hook_event_name");
                if !event.is_empty() && event != "UserPromptSubmit" {
                    return None;
                }
                // A subagent's own prompt is not the user's.
                if !text("agent_id").is_empty() {
                    return None;
                }
                Some(Seen {
                    prompt: text("prompt").to_string(),
                    session: text("session_id").to_string(),
                    project: some_path(text("cwd")),
                    transcript: some_path(text("transcript_path")).filter(|_| host == Host::Claude),
                })
            }
            Host::Agy => {
                // The hook fires before every model call; only the first of a turn
                // carries a new user message, and only the root conversation is the user's.
                if input.get("invocationNum").and_then(Value::as_i64) != Some(0) {
                    return None;
                }
                let conversation = text("conversationId");
                let root = text("rootConversationId");
                if !conversation.is_empty() && !root.is_empty() && conversation != root {
                    return None;
                }
                let project = some_path(text("cwd")).or_else(|| {
                    input
                        .get("workspacePaths")
                        .and_then(Value::as_array)
                        .and_then(|a| a.first())
                        .and_then(Value::as_str)
                        .and_then(some_path)
                });
                Some(Seen {
                    prompt: text("lastUserInput").to_string(),
                    session: if conversation.is_empty() {
                        root.to_string()
                    } else {
                        conversation.to_string()
                    },
                    project,
                    transcript: None,
                })
            }
        }
    }
}

fn some_path(s: &str) -> Option<PathBuf> {
    (!s.is_empty()).then(|| Path::new(s).to_path_buf())
}

/// One short note for the model. The hook sees words, not intent, so it says
/// what to do if the user means it and what to do if they do not.
fn note(hit: &Hit) -> String {
    match hit.strength {
        Strength::Strong if hit.clear => format!(
            "Swarmyard: the message above mentions \"{}\". If the user wants the work done by a swarm (several models working in parallel in the background), load the `swarm` skill and call the swarmyard `swarm_start` tool. If they only ask about the word, or it is part of their subject, ignore this note and start nothing.",
            hit.word
        ),
        Strength::Strong | Strength::Weak => format!(
            "Swarmyard: the message above mentions \"{}\", which may not be a request. If the user means for a swarm to do the work, load the `swarm` skill and call the swarmyard `swarm_start` tool; ask them if you are not sure. Otherwise ignore this note and start nothing.",
            hit.word
        ),
    }
}

/// How an agent passes on a model the user named, which it otherwise tends to forget.
fn model_note(cfg: &Config, named: &[String]) -> Option<String> {
    let names: Vec<String> = (named.iter())
        .filter_map(|id| Some(format!("{} (`model: \"{id}\"`)", cfg.request_label(id)?)))
        .collect();
    (!names.is_empty()).then(|| {
        format!(
            "Swarmyard: the message above names {}. If the user wants it to do work, pass it as `model` in the swarmyard `plan` or `swarm_start` call, on every step it is for, which is all of them when they named it for the whole job. If they only mention it, or do not want it, ignore this note.",
            names.join(", ")
        )
    })
}

fn render(host: Host, note: &str) -> String {
    let value = match host {
        Host::Claude | Host::Codex => json!({
            "hookSpecificOutput": {
                "hookEventName": "UserPromptSubmit",
                "additionalContext": note,
            }
        }),
        Host::Agy => json!({
            "injectSteps": [{"systemMessage": {"systemMessage": note}}],
            "terminationBehavior": "",
        }),
    };
    value.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::test_support::test_cli_env;

    struct Rig {
        dir: tempfile::TempDir,
        state: PathBuf,
        project: PathBuf,
    }

    fn rig() -> Rig {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let project = dir.path().join("repo");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(dir.path().join("claude")).unwrap();
        Rig {
            dir,
            state,
            project,
        }
    }

    fn call(rig: &Rig, host: &str, input: &str, extra_env: &[(&str, &str)]) -> (i32, String) {
        let (mut env, out, _err) = test_cli_env(input);
        let db = rig.state.join("swarmyard.db");
        let claude = rig.dir.path().join("claude");
        let mut vars: Vec<(String, String)> = vec![
            ("SWARMYARD_DB".into(), db.to_string_lossy().into()),
            ("CLAUDE_CONFIG_DIR".into(), claude.to_string_lossy().into()),
        ];
        vars.extend(
            extra_env
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string())),
        );
        let code = run_with_env(&mut env, &[host.to_string()], move |k| {
            vars.iter()
                .find(|(n, _)| n == k)
                .map(|(_, v)| OsString::from(v))
        });
        (code, out.to_string_lossy().trim().to_string())
    }

    fn claude_input(rig: &Rig, prompt: &str) -> String {
        json!({
            "session_id": "sess-1",
            "transcript_path": "/x/t.jsonl",
            "cwd": rig.project,
            "permission_mode": "default",
            "hook_event_name": "UserPromptSubmit",
            "prompt": prompt,
        })
        .to_string()
    }

    fn note_of(out: &str) -> String {
        let v: Value = serde_json::from_str(out).unwrap();
        v["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap()
            .to_string()
    }

    fn spoken(rig: &Rig, host: Host) -> Option<String> {
        session::latest(&rig.state, host, &rig.project).map(|s| s.id)
    }

    #[test]
    fn claude_gets_a_note_and_the_session_is_known() {
        let rig = rig();
        let (code, out) = call(
            &rig,
            "claude",
            &claude_input(&rig, "use a swarm to audit this"),
            &[],
        );
        assert_eq!(code, 0);
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["hookSpecificOutput"]["hookEventName"], "UserPromptSubmit");
        let note = note_of(&out);
        assert!(
            note.contains("\"swarm\"") && note.contains("swarm_start"),
            "{note}"
        );
        assert!(note.len() < 500, "one short note: {} bytes", note.len());
        assert_eq!(spoken(&rig, Host::Claude).as_deref(), Some("sess-1"));
    }

    #[test]
    fn codex_has_the_same_shape_and_skips_subagents() {
        let rig = rig();
        let input = json!({
            "session_id": "cx-1", "turn_id": "t", "cwd": rig.project,
            "hook_event_name": "UserPromptSubmit", "model": "m", "prompt": "swarm this",
        })
        .to_string();
        let (_, out) = call(&rig, "codex", &input, &[]);
        assert!(note_of(&out).contains("swarm_start"));
        assert_eq!(spoken(&rig, Host::Codex).as_deref(), Some("cx-1"));

        let child = json!({
            "session_id": "cx-1", "agent_id": "child", "cwd": rig.project,
            "hook_event_name": "UserPromptSubmit", "prompt": "swarm this",
        })
        .to_string();
        let (_, out) = call(&rig, "codex", &child, &[]);
        assert_eq!(out, "{}");
    }

    #[test]
    fn agy_injects_only_at_the_start_of_a_turn_in_the_root_conversation() {
        let rig = rig();
        let base = |n: i64, conv: &str| {
            json!({
                "invocationNum": n, "conversationId": conv, "rootConversationId": "root",
                "cwd": rig.project, "lastUserInput": "ultracode this", "hookEventName": "PreInvocation",
            })
            .to_string()
        };
        let (_, out) = call(&rig, "agy", &base(0, "root"), &[]);
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["terminationBehavior"], "");
        assert!(
            v["injectSteps"][0]["systemMessage"]["systemMessage"]
                .as_str()
                .unwrap()
                .contains("swarm_start")
        );
        assert!(
            v.as_object()
                .unwrap()
                .keys()
                .all(|k| k == "injectSteps" || k == "terminationBehavior")
        );
        assert_eq!(spoken(&rig, Host::Agy).as_deref(), Some("root"));

        for later in [base(1, "root"), base(0, "sub-agent")] {
            let (_, out) = call(&rig, "agy", &later, &[]);
            assert_eq!(out, "{}", "{later}");
        }
    }

    #[test]
    fn nothing_to_say_prints_an_empty_object() {
        let rig = rig();
        for prompt in [
            "fix the typo",
            "what does swarm mean?",
            "docker swarm init",
            "don't use a swarm",
        ] {
            let (code, out) = call(&rig, "claude", &claude_input(&rig, prompt), &[]);
            assert_eq!((code, out.as_str()), (0, "{}"), "{prompt}");
        }
    }

    #[test]
    fn a_mention_gets_a_careful_note() {
        let rig = rig();
        for prompt in [
            "try agentic coding on the backlog",
            "run the tests in parallel",
            "the swarm page needs a new title",
        ] {
            let (_, out) = call(&rig, "claude", &claude_input(&rig, prompt), &[]);
            assert!(
                note_of(&out).contains("ask them if you are not sure"),
                "{prompt}"
            );
        }
    }

    #[test]
    fn workers_and_advisors_are_left_alone() {
        let rig = rig();
        let input = claude_input(&rig, "use a swarm");
        for var in [crate::TOKEN_ENV, crate::ADVISOR_ENV] {
            let (code, out) = call(&rig, "claude", &input, &[(var, "1")]);
            assert_eq!((code, out.as_str()), (0, "{}"), "{var}");
        }
        assert_eq!(spoken(&rig, Host::Claude), None);
    }

    #[test]
    fn claude_keeps_its_own_ultracode_unless_the_user_handed_it_over() {
        let rig = rig();
        let input = claude_input(&rig, "ultracode the refactor");
        let (_, out) = call(&rig, "claude", &input, &[]);
        assert_eq!(out, "{}", "Claude's own keyword stays Claude's");
        std::fs::write(
            rig.dir.path().join("claude/settings.json"),
            r#"{"workflowKeywordTriggerEnabled":false}"#,
        )
        .unwrap();
        let (_, out) = call(&rig, "claude", &input, &[]);
        assert!(note_of(&out).contains("ultracode"));
        // Codex and agy have no such keyword of their own.
        let cx = json!({"session_id":"c","cwd":rig.project,"prompt":"ultracode it"}).to_string();
        std::fs::write(rig.dir.path().join("claude/settings.json"), "{}").unwrap();
        let (_, out) = call(&rig, "codex", &cx, &[]);
        assert!(out.contains("swarm_start"));
    }

    #[test]
    fn it_never_breaks_a_prompt() {
        let rig = rig();
        for input in [
            "",
            "{",
            "null",
            "[]",
            "42",
            r#"{"prompt":7}"#,
            r#"{"hook_event_name":"Stop","prompt":"swarm"}"#,
        ] {
            let (code, out) = call(&rig, "claude", input, &[]);
            assert_eq!((code, out.as_str()), (0, "{}"), "{input:?}");
        }
        let (code, out) = call(&rig, "unknown", &claude_input(&rig, "swarm"), &[]);
        assert_eq!((code, out.as_str()), (0, "{}"));
        // A state folder that cannot be written is not the user's problem.
        std::fs::write(&rig.state, "a file where the folder should be").unwrap();
        let (code, out) = call(&rig, "claude", &claude_input(&rig, "swarm"), &[]);
        assert_eq!(code, 0);
        assert!(out.contains("swarm_start"));
    }

    #[test]
    fn it_is_fast_on_a_large_prompt() {
        let rig = rig();
        let big = "lorem ipsum ".repeat(300_000);
        let started = std::time::Instant::now();
        let (code, out) = call(&rig, "claude", &claude_input(&rig, &big), &[]);
        assert_eq!((code, out.as_str()), (0, "{}"));
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }

    #[test]
    fn config_keywords_are_honoured_and_broken_config_uses_builtins() {
        let rig = rig();
        let cfg_path = rig.dir.path().join("config.yaml");
        let cfg_str = cfg_path.to_string_lossy().into_owned();
        std::fs::write(
            &cfg_path,
            "providers: {claude: {}}\nmodels: {}\nlevels: {light: [], standard: [], frontier: []}\nkinds: {docs: light}\nswarm:\n  keywords:\n    add: [fan out]\n    off: [swarm]\n",
        )
        .unwrap();

        // Switched-off built-in word does not trigger.
        let (_, out) = call(
            &rig,
            "claude",
            &claude_input(&rig, "use a swarm here"),
            &[(crate::CONFIG_ENV, &cfg_str)],
        );
        assert_eq!(out, "{}");

        // Added phrase triggers a Strong note.
        let (_, out) = call(
            &rig,
            "claude",
            &claude_input(&rig, "fan out over the modules"),
            &[(crate::CONFIG_ENV, &cfg_str)],
        );
        assert!(note_of(&out).contains("\"fan out\""));

        // Broken config falls back to the built-in list instead of failing.
        std::fs::write(&cfg_path, "swarm: {keywords: [not, valid}").unwrap();
        let (_, out) = call(
            &rig,
            "claude",
            &claude_input(&rig, "use a swarm here"),
            &[(crate::CONFIG_ENV, &cfg_str)],
        );
        assert!(note_of(&out).contains("\"swarm\""));
    }

    #[test]
    fn naming_a_backup_reminds_the_agent_to_pass_the_provider() {
        let cfg = crate::providers::test_support::added(crate::config::DEFAULT_YAML, "grok");
        let named = cfg.requests_named_in("Use xAI");
        assert!(
            model_note(&cfg, &named)
                .unwrap()
                .contains(r#"Grok (`model: "grok"`)"#)
        );
    }

    #[test]
    fn it_notes_the_models_the_user_named_and_not_the_message() {
        let rig = rig();
        let config = rig.dir.path().join("config.yaml");
        std::fs::write(&config, crate::config::DEFAULT_YAML).unwrap();
        let extra = [("SWARMYARD_CONFIG", config.to_str().unwrap())];
        let input = claude_input(&rig, "have opus fix the secret door");
        let (code, out) = call(&rig, "claude", &input, &extra);
        assert_eq!(code, 0);
        let note = note_of(&out);
        assert!(note.contains("`model: \"opus\"`") && note.contains("Opus 5.6"));
        assert!(
            !note.contains("swarm_start` tool"),
            "no swarm was asked for"
        );
        let input = claude_input(&rig, "run this in a swarm with opus");
        let (_, out) = call(&rig, "claude", &input, &extra);
        let note = note_of(&out);
        assert!(note.contains("load the `swarm` skill") && note.contains("`model: \"opus\"`"));
        let (_, out) = call(&rig, "claude", &claude_input(&rig, "fix it"), &extra);
        assert_eq!(out.trim(), "{}");
        let cfg = Config::load(&config).unwrap();
        let ask = |model: &str| {
            let asked = [model].into_iter();
            let host = Some(Host::Claude);
            session::ensure_named(Some(&rig.state), &cfg, host, Some(&rig.project), asked)
        };
        ask("opus").unwrap();
        assert!(ask("astra").is_err());
    }
}

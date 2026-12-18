//! Merges and removes hook entries without reordering other tools' groups.
//!
//! Codex trust keys carry a group's position, so nothing here may move a group
//! that is not ours. Our own older entries (an old binary path, a changed
//! timeout) are found by what they run and replaced where they stand.

use crate::guard;
use crate::install::InstallError;
use crate::install::UltracodeChoice;
use crate::install::json::{JsonObject, marshal_plain, parse_object};
use crate::install::manifest::SwitchValue;
use crate::trigger::CLAUDE_KEYWORD_KEY;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CommandHook {
    #[serde(rename = "type", default)]
    pub(crate) hook_type: String,
    #[serde(default)]
    pub(crate) command: String,
    #[serde(default)]
    pub(crate) timeout: i32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct HookGroup {
    /// Events such as UserPromptSubmit have no matcher; the key is then left out.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) matcher: String,
    pub(crate) hooks: Option<Vec<CommandHook>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StrictCommandHook {
    #[serde(rename = "type", default)]
    hook_type: String,
    #[serde(default)]
    command: String,
    #[serde(default)]
    timeout: i32,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StrictHookGroup {
    #[serde(default)]
    matcher: String,
    hooks: Option<Vec<StrictCommandHook>>,
}

pub(crate) fn guard_group<F>(binary: &str, matcher: &str, args: &str, shell_cmd: &F) -> HookGroup
where
    F: Fn(&str, &str) -> String + ?Sized,
{
    HookGroup {
        matcher: matcher.to_string(),
        hooks: Some(vec![CommandHook {
            hook_type: "command".to_string(),
            command: shell_cmd(binary, args),
            timeout: 5,
        }]),
    }
}

/// The prompt hook runs on every message, so its timeout is short.
pub(crate) fn prompt_handler<F>(binary: &str, host: &str, shell_cmd: &F) -> CommandHook
where
    F: Fn(&str, &str) -> String + ?Sized,
{
    CommandHook {
        hook_type: "command".to_string(),
        command: shell_cmd(binary, &format!("prompt {host}")),
        timeout: 2,
    }
}

pub(crate) fn prompt_group<F>(binary: &str, host: &str, shell_cmd: &F) -> HookGroup
where
    F: Fn(&str, &str) -> String + ?Sized,
{
    HookGroup {
        matcher: String::new(),
        hooks: Some(vec![prompt_handler(binary, host, shell_cmd)]),
    }
}

pub(crate) fn mailbox_group(binary: &str, hook_cmd: &dyn Fn(&str, &str) -> String) -> HookGroup {
    HookGroup {
        matcher: "*".to_string(),
        hooks: Some(vec![CommandHook {
            hook_type: "command".to_string(),
            command: hook_cmd(binary, "claude"),
            timeout: 2,
        }]),
    }
}

/// Tells the live card that an agent is done. These events have no matcher.
fn done_group(binary: &str, hook_cmd: &dyn Fn(&str, &str) -> String) -> HookGroup {
    HookGroup {
        matcher: String::new(),
        ..mailbox_group(binary, hook_cmd)
    }
}

/// What a shell command line runs, when it runs Swarmyard: its arguments, such
/// as `guard codex`. Quoted paths are understood the way `shell_command` writes
/// them. Anything that is not a plain call of a file named `swarmyard` is not ours.
pub(crate) fn swarmyard_args(command: &str) -> Option<String> {
    let command = command.trim();
    let (program, rest) = if let Some(quoted) = command.strip_prefix('\'') {
        let mut program = String::new();
        let mut chars = quoted.char_indices();
        let mut end = None;
        while let Some((i, c)) = chars.next() {
            if c == '\'' {
                // The idiom '"'"' writes a quote inside a quoted word.
                if quoted[i + 1..].starts_with("\"'\"'") {
                    program.push('\'');
                    for _ in 0..4 {
                        chars.next();
                    }
                    continue;
                }
                end = Some(i + 1);
                break;
            }
            program.push(c);
        }
        (program, &quoted[end?..])
    } else {
        let (program, rest) = command
            .split_once(char::is_whitespace)
            .unwrap_or((command, ""));
        (program.to_string(), rest)
    };
    if !crate::install::agy::runs_swarmyard(&program) {
        return None;
    }
    let rest = rest.trim();
    // Only plain arguments: a pipe, a redirect or a second command is somebody's script.
    if rest.chars().any(|c| {
        matches!(
            c,
            '|' | '&' | ';' | '>' | '<' | '$' | '`' | '(' | ')' | '\\' | '"' | '\''
        )
    }) {
        return None;
    }
    Some(rest.split_whitespace().collect::<Vec<_>>().join(" "))
}

fn is_ours(hook: &CommandHook, args: &str) -> bool {
    swarmyard_args(&hook.command).as_deref() == Some(args)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HookState {
    /// Our entry is in place, at this position.
    Current(usize),
    /// An older entry of ours stands at this position and would be replaced.
    Outdated(usize),
    Missing,
}

fn locate(
    groups: &[Box<RawValue>],
    want: &HookGroup,
    event: &str,
) -> Result<HookState, InstallError> {
    let want_args = want
        .hooks
        .as_ref()
        .and_then(|h| h.first())
        .and_then(|h| swarmyard_args(&h.command));
    let mut exact: Option<usize> = None;
    let mut outdated: Option<usize> = None;
    for (i, raw) in groups.iter().enumerate() {
        let Ok(g) = serde_json::from_str::<HookGroup>(raw.get()) else {
            return Err(InstallError::Message(format!("invalid {event} group {i}")));
        };
        if g.hooks.is_none() {
            return Err(InstallError::Message(format!("invalid {event} group {i}")));
        }
        if exact.is_none() && matches_group(raw, &g, want) {
            exact = Some(i);
        } else if outdated.is_none()
            && let Some(args) = &want_args
            && replaceable(raw, &g, want, args)
        {
            outdated = Some(i);
        }
    }
    Ok(match (exact, outdated) {
        (Some(i), _) => HookState::Current(i),
        (None, Some(i)) => HookState::Outdated(i),
        (None, None) => HookState::Missing,
    })
}

/// An old entry of ours that can be swapped for the new one without touching
/// anything else: a group holding only our handler, written with known fields.
fn replaceable(raw: &RawValue, g: &HookGroup, want: &HookGroup, args: &str) -> bool {
    let Some(hooks) = &g.hooks else {
        return false;
    };
    hooks.len() == 1
        && is_ours(&hooks[0], args)
        && serde_json::from_str::<StrictHookGroup>(raw.get()).is_ok()
        && !(want.matcher == guard::CODEX_MATCHER && hooks.len() != 1)
}

/// Where our group for `event` stands under `key`, without changing anything.
pub(crate) fn hook_state(
    before: &[u8],
    key: &str,
    event: &str,
    want: &HookGroup,
) -> Result<HookState, InstallError> {
    let settings = parse_object(before)?;
    let hooks = settings.child(key)?;
    let groups = hooks.array(event)?;
    locate(&groups, want, event)
}

/// Codex trust keys include the group index. Never reorder existing groups.
pub(crate) fn merge_hook(
    before: &[u8],
    key: &str,
    event: &str,
    want: &HookGroup,
) -> Result<(Vec<u8>, usize), InstallError> {
    let mut settings = parse_object(before)?;
    let mut hooks = settings.child(key)?;
    let mut groups = hooks.array(event)?;

    let index = match locate(&groups, want, event)? {
        HookState::Current(idx) => return Ok((before.to_vec(), idx)),
        HookState::Outdated(idx) => {
            groups[idx] = marshal_plain(want)?;
            idx
        }
        HookState::Missing => {
            groups.push(marshal_plain(want)?);
            groups.len() - 1
        }
    };
    let list_raw = marshal_plain(&groups)?;
    hooks.set(event, list_raw);
    let hooks_raw = hooks.to_raw_value()?;
    settings.set(key, hooks_raw);
    Ok((settings.render()?, index))
}

fn matches_group(raw: &RawValue, g: &HookGroup, want: &HookGroup) -> bool {
    let Some(ref g_hooks) = g.hooks else {
        return false;
    };
    let Some(ref want_hooks) = want.hooks else {
        return false;
    };
    if g.matcher != want.matcher || !g_hooks.contains(&want_hooks[0]) {
        return false;
    }
    if want.matcher == guard::CODEX_MATCHER && g_hooks.len() != 1 {
        return false; // the trust key names handler zero
    }
    // An extra option, such as async, can stop the hook from blocking.
    let Ok(strict) = serde_json::from_str::<StrictHookGroup>(raw.get()) else {
        return false;
    };
    let Some(strict_hooks) = strict.hooks else {
        return false;
    };
    strict.matcher == g.matcher
        && strict_hooks.len() == g_hooks.len()
        && strict_hooks.iter().zip(g_hooks.iter()).all(|(s, h)| {
            s.hook_type == h.hook_type && s.command == h.command && s.timeout == h.timeout
        })
}

/// Antigravity's `PreInvocation` takes a flat list of handlers, not groups.
pub(crate) fn merge_flat_hook(
    before: &[u8],
    key: &str,
    event: &str,
    want: &CommandHook,
) -> Result<Vec<u8>, InstallError> {
    let mut settings = parse_object(before)?;
    let mut hooks = settings.child(key)?;
    let mut handlers = hooks.array(event)?;
    match flat_state(&handlers, want)? {
        HookState::Current(_) => return Ok(before.to_vec()),
        HookState::Outdated(i) => handlers[i] = marshal_plain(want)?,
        HookState::Missing => handlers.push(marshal_plain(want)?),
    }
    let list_raw = marshal_plain(&handlers)?;
    hooks.set(event, list_raw);
    let hooks_raw = hooks.to_raw_value()?;
    settings.set(key, hooks_raw);
    settings.render()
}

pub(crate) fn flat_hook_state(
    before: &[u8],
    key: &str,
    event: &str,
    want: &CommandHook,
) -> Result<HookState, InstallError> {
    let settings = parse_object(before)?;
    let hooks = settings.child(key)?;
    let handlers = hooks.array(event)?;
    flat_state(&handlers, want)
}

fn flat_state(handlers: &[Box<RawValue>], want: &CommandHook) -> Result<HookState, InstallError> {
    let want_args = swarmyard_args(&want.command);
    let mut outdated = None;
    for (i, raw) in handlers.iter().enumerate() {
        let Ok(strict) = serde_json::from_str::<StrictCommandHook>(raw.get()) else {
            // Somebody else's handler, or one with options we would drop.
            continue;
        };
        let handler = CommandHook {
            hook_type: strict.hook_type,
            command: strict.command,
            timeout: strict.timeout,
        };
        if handler == *want {
            return Ok(HookState::Current(i));
        }
        if outdated.is_none()
            && want_args.is_some()
            && swarmyard_args(&handler.command) == want_args
        {
            outdated = Some(i);
        }
    }
    Ok(outdated.map_or(HookState::Missing, HookState::Outdated))
}

/// What a Claude settings merge decided, in plain words, and what it did to the switch.
pub(crate) struct ClaudeSettings {
    pub(crate) data: Vec<u8>,
    pub(crate) says: Vec<String>,
    /// Set when the keyword setting changed: (before, after).
    pub(crate) switch: Option<(SwitchValue, SwitchValue)>,
}

pub(crate) fn read_switch(settings: &JsonObject) -> Result<SwitchValue, InstallError> {
    match settings.get(CLAUDE_KEYWORD_KEY) {
        None => Ok(SwitchValue::Absent),
        Some(raw) => match raw.get() {
            "true" => Ok(SwitchValue::On),
            "false" => Ok(SwitchValue::Off),
            other => Err(InstallError::Message(format!(
                "{CLAUDE_KEYWORD_KEY} must be true or false, found {other}"
            ))),
        },
    }
}

pub(crate) fn write_switch(
    settings: &mut JsonObject,
    value: SwitchValue,
) -> Result<(), InstallError> {
    match value {
        SwitchValue::Absent => {
            settings.remove(CLAUDE_KEYWORD_KEY);
        }
        SwitchValue::On | SwitchValue::Off => {
            let text = if value == SwitchValue::On {
                "true"
            } else {
                "false"
            };
            let raw = RawValue::from_string(text.to_string())
                .map_err(|e| InstallError::Message(e.to_string()))?;
            settings.set(CLAUDE_KEYWORD_KEY, raw);
        }
    }
    Ok(())
}

fn describe(state: HookState, what: &str) -> Option<String> {
    match state {
        HookState::Current(_) => None,
        HookState::Missing => Some(format!("Add Swarmyard's {what} to Claude Code's settings")),
        HookState::Outdated(_) => Some(format!(
            "Update Swarmyard's {what} in Claude Code's settings (an older entry of ours is replaced)"
        )),
    }
}

/// The Claude settings Swarmyard owns: the guard, the mailbox hook, the prompt hook,
/// and (by the user's visible choice) who owns the word "ultracode".
pub(crate) fn merge_claude_settings(
    before: &[u8],
    binary: &str,
    shell_cmd: &dyn Fn(&str, &str) -> String,
    hook_cmd: &dyn Fn(&str, &str) -> String,
    choice: UltracodeChoice,
    restore_to: SwitchValue,
) -> Result<ClaudeSettings, InstallError> {
    let wants = [
        (
            "PreToolUse",
            guard_group(binary, guard::MATCHER, "guard", shell_cmd),
            "guard for subagents",
        ),
        (
            "PostToolUse",
            mailbox_group(binary, hook_cmd),
            "message delivery",
        ),
        (
            "UserPromptSubmit",
            prompt_group(binary, "claude", shell_cmd),
            "prompt check",
        ),
        ("Stop", done_group(binary, hook_cmd), "end of an agent"),
        (
            "SubagentStop",
            done_group(binary, hook_cmd),
            "end of a subagent",
        ),
    ];
    let mut says = Vec::new();
    let mut data = before.to_vec();
    for (event, group, what) in &wants {
        if let Some(line) = describe(hook_state(&data, "hooks", event, group)?, what) {
            says.push(line);
        }
        data = merge_hook(&data, "hooks", event, group)?.0;
    }

    let mut settings = parse_object(&data)?;
    let current = read_switch(&settings)?;
    let target = match choice {
        UltracodeChoice::Leave => current,
        UltracodeChoice::Auto if current == SwitchValue::Absent => SwitchValue::Off,
        UltracodeChoice::Auto => current,
        UltracodeChoice::Swarmyard => SwitchValue::Off,
        UltracodeChoice::Claude if current == SwitchValue::Off => match restore_to {
            SwitchValue::Off => SwitchValue::On,
            other => other,
        },
        UltracodeChoice::Claude => current,
    };
    let mut switch = None;
    if target != current {
        write_switch(&mut settings, target)?;
        data = settings.render()?;
        says.push(if target == SwitchValue::Off {
            "Turn off Claude Code's own \"ultracode\" keyword, so that word starts a Swarmyard swarm there (undo with `swarmyard sync --ultracode claude`)".to_string()
        } else {
            "Give the \"ultracode\" keyword back to Claude Code's own workflow".to_string()
        });
        switch = Some((current, target));
    }
    Ok(ClaudeSettings { data, says, switch })
}

/// Removes our handlers from `key.<event>` (group lists) and returns the
/// positions of the groups that went away, in the order they stood.
pub(crate) struct Removed {
    pub(crate) data: Vec<u8>,
    /// (event, index in the original list) of every group that was removed.
    pub(crate) groups: Vec<(String, usize)>,
    /// Groups shared with another tool's handler that were left whole.
    pub(crate) shared_kept: usize,
}

/// `ours` are the argument strings we install, such as `guard codex`. A group we
/// share with another tool's handler has only our handler taken out, unless
/// `strip_shared` is false (Codex keys its trust to the handler's position).
pub(crate) fn remove_groups(
    before: &[u8],
    key: &str,
    events: &[&str],
    ours: &[&str],
    strip_shared: bool,
) -> Result<Removed, InstallError> {
    let mut settings = parse_object(before)?;
    let mut hooks = settings.child(key)?;
    let mut removed = Vec::new();
    let mut shared_kept = 0;
    let mut count = 0;
    for event in events {
        let groups = hooks.array(event)?;
        let mut kept: Vec<Box<RawValue>> = Vec::new();
        let mut changed = false;
        for (i, raw) in groups.iter().enumerate() {
            let parsed = serde_json::from_str::<HookGroup>(raw.get()).ok();
            let handlers = parsed.as_ref().and_then(|g| g.hooks.clone());
            let (Some(g), Some(handlers)) = (parsed, handlers) else {
                kept.push(raw.clone());
                continue;
            };
            let ours_here = handlers
                .iter()
                .filter(|h| ours.iter().any(|a| is_ours(h, a)))
                .count();
            if ours_here == 0 {
                kept.push(raw.clone());
            } else if ours_here == handlers.len() {
                removed.push(((*event).to_string(), i));
                count += ours_here;
                changed = true;
            } else if !strip_shared {
                shared_kept += 1;
                kept.push(raw.clone());
            } else if serde_json::from_str::<StrictHookGroup>(raw.get()).is_ok() {
                // A group shared with someone else's handler: take only ours out.
                let rest: Vec<CommandHook> = handlers
                    .into_iter()
                    .filter(|h| !ours.iter().any(|a| is_ours(h, a)))
                    .collect();
                kept.push(marshal_plain(&HookGroup {
                    matcher: g.matcher,
                    hooks: Some(rest),
                })?);
                count += ours_here;
                changed = true;
            } else {
                kept.push(raw.clone());
            }
        }
        if !changed {
            continue;
        }
        if kept.is_empty() {
            hooks.remove(event);
        } else {
            hooks.set(event, marshal_plain(&kept)?);
        }
    }
    if count == 0 {
        return Ok(Removed {
            data: before.to_vec(),
            groups: removed,
            shared_kept,
        });
    }
    if hooks.keys().all(|k| k == "enabled") {
        settings.remove(key);
    } else {
        settings.set(key, hooks.to_raw_value()?);
    }
    Ok(Removed {
        data: settings.render()?,
        groups: removed,
        shared_kept,
    })
}

/// Removes our flat handlers from `key.<event>`; drops the key when nothing is left.
pub(crate) fn remove_flat(
    before: &[u8],
    key: &str,
    event: &str,
    ours: &str,
) -> Result<(Vec<u8>, usize), InstallError> {
    let mut settings = parse_object(before)?;
    let mut hooks = settings.child(key)?;
    let handlers = hooks.array(event)?;
    let mut kept = Vec::new();
    let mut count = 0;
    for raw in &handlers {
        match serde_json::from_str::<StrictCommandHook>(raw.get()) {
            Ok(h) if swarmyard_args(&h.command).as_deref() == Some(ours) => count += 1,
            _ => kept.push(raw.clone()),
        }
    }
    if count == 0 {
        return Ok((before.to_vec(), 0));
    }
    if kept.is_empty() {
        hooks.remove(event);
    } else {
        hooks.set(event, marshal_plain(&kept)?);
    }
    // A hook name with nothing left in it (or only `enabled`) is ours to drop.
    if hooks.keys().all(|k| k == "enabled") {
        settings.remove(key);
    } else {
        settings.set(key, hooks.to_raw_value()?);
    }
    Ok((settings.render()?, count))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::shell_command;

    fn shell(b: &str, a: &str) -> String {
        shell_command(b, a)
    }

    #[test]
    fn our_commands_are_recognised_by_what_they_run() {
        for (cmd, want) in [
            ("/usr/local/bin/swarmyard guard codex", Some("guard codex")),
            ("swarmyard   hook claude", Some("hook claude")),
            (
                "'/Users/A B/it'\"'\"'s/swarmyard' prompt agy",
                Some("prompt agy"),
            ),
            ("/x/swarmyard-old guard", None),
            ("/x/swarmyard guard | tee log", None),
            ("echo swarmyard guard", None),
            ("/bin/sh -c '/x/swarmyard guard'", None),
            ("", None),
        ] {
            assert_eq!(swarmyard_args(cmd).as_deref(), want, "{cmd:?}");
        }
        // What shell_command writes for an awkward path reads back.
        let written = shell("/Users/it's here/swarmyard", "guard codex");
        assert_eq!(swarmyard_args(&written).as_deref(), Some("guard codex"));
    }

    #[test]
    fn an_older_entry_of_ours_is_replaced_where_it_stands() {
        let old = guard_group(
            "/old/bin/swarmyard",
            guard::CODEX_MATCHER,
            "guard codex",
            &shell,
        );
        let other = HookGroup {
            matcher: "x".into(),
            hooks: Some(vec![CommandHook {
                hook_type: "command".into(),
                command: "echo other".into(),
                timeout: 3,
            }]),
        };
        let mut root = std::collections::BTreeMap::new();
        root.insert(
            "hooks",
            std::collections::BTreeMap::from([("PreToolUse", vec![other.clone(), old])]),
        );
        let before = marshal_plain(&root).unwrap().get().as_bytes().to_vec();

        let want = guard_group(
            "/new/bin/swarmyard",
            guard::CODEX_MATCHER,
            "guard codex",
            &shell,
        );
        assert_eq!(
            hook_state(&before, "hooks", "PreToolUse", &want).unwrap(),
            HookState::Outdated(1)
        );
        let (after, index) = merge_hook(&before, "hooks", "PreToolUse", &want).unwrap();
        assert_eq!(index, 1, "the position, and so the trust key, stays");
        let text = String::from_utf8(after.clone()).unwrap();
        assert!(text.contains("/new/bin/swarmyard guard codex") && !text.contains("/old/bin"));
        assert!(text.contains("echo other"));
        assert_eq!(
            hook_state(&after, "hooks", "PreToolUse", &want).unwrap(),
            HookState::Current(1)
        );
        let again = merge_hook(&after, "hooks", "PreToolUse", &want).unwrap().0;
        assert_eq!(again, after);
    }

    #[test]
    fn an_old_entry_sharing_a_group_is_left_and_a_new_one_added() {
        let shared = HookGroup {
            matcher: guard::MATCHER.into(),
            hooks: Some(vec![
                CommandHook {
                    hook_type: "command".into(),
                    command: "echo mine".into(),
                    timeout: 0,
                },
                CommandHook {
                    hook_type: "command".into(),
                    command: "/old/swarmyard guard".into(),
                    timeout: 5,
                },
            ]),
        };
        let mut root = std::collections::BTreeMap::new();
        root.insert(
            "hooks",
            std::collections::BTreeMap::from([("PreToolUse", vec![shared])]),
        );
        let before = marshal_plain(&root).unwrap().get().as_bytes().to_vec();
        let want = guard_group("/new/swarmyard", guard::MATCHER, "guard", &shell);
        let (_, index) = merge_hook(&before, "hooks", "PreToolUse", &want).unwrap();
        assert_eq!(index, 1);
    }

    #[test]
    fn prompt_groups_are_written_without_an_empty_matcher() {
        let group = prompt_group("/bin/swarmyard", "codex", &shell);
        let json = serde_json::to_string(&group).unwrap();
        assert_eq!(
            json,
            r#"{"hooks":[{"type":"command","command":"/bin/swarmyard prompt codex","timeout":2}]}"#
        );
        let (data, index) = merge_hook(b"", "hooks", "UserPromptSubmit", &group).unwrap();
        assert_eq!(index, 0);
        assert_eq!(
            merge_hook(&data, "hooks", "UserPromptSubmit", &group)
                .unwrap()
                .0,
            data
        );
    }

    #[test]
    fn flat_handlers_for_antigravity() {
        let want = prompt_handler("/new/swarmyard", "agy", &shell);
        let before = br#"{"swarmyard-prompt":{"PreInvocation":[{"type":"command","command":"/old/swarmyard prompt agy","timeout":9},{"type":"command","command":"echo hi","extra":1}]}}"#;
        assert_eq!(
            flat_hook_state(before, "swarmyard-prompt", "PreInvocation", &want).unwrap(),
            HookState::Outdated(0)
        );
        let after = merge_flat_hook(before, "swarmyard-prompt", "PreInvocation", &want).unwrap();
        let text = String::from_utf8(after.clone()).unwrap();
        assert!(text.contains("/new/swarmyard prompt agy") && text.contains(r#""extra": 1"#));
        assert_eq!(
            flat_hook_state(&after, "swarmyard-prompt", "PreInvocation", &want).unwrap(),
            HookState::Current(0)
        );
        let fresh = merge_flat_hook(b"", "swarmyard-prompt", "PreInvocation", &want).unwrap();
        assert!(String::from_utf8(fresh).unwrap().contains("PreInvocation"));
    }

    #[test]
    fn the_ultracode_switch_follows_the_choice() {
        let run = |before: &str, choice, restore| {
            merge_claude_settings(
                before.as_bytes(),
                "/b/swarmyard",
                &shell,
                &shell,
                choice,
                restore,
            )
            .unwrap()
        };
        // First sync on a machine that never decided: hand the word to Swarmyard.
        let r = run("{}", UltracodeChoice::Auto, SwitchValue::Absent);
        assert_eq!(r.switch, Some((SwitchValue::Absent, SwitchValue::Off)));
        assert!(
            String::from_utf8(r.data.clone())
                .unwrap()
                .contains("\"workflowKeywordTriggerEnabled\": false")
        );
        // The user's own explicit choice is respected on every later sync.
        for explicit in [
            r#"{"workflowKeywordTriggerEnabled":true}"#,
            r#"{"workflowKeywordTriggerEnabled":false}"#,
        ] {
            assert_eq!(
                run(explicit, UltracodeChoice::Auto, SwitchValue::Absent).switch,
                None
            );
        }
        // Asking for Claude's own puts the recorded old value back.
        let off = r#"{"workflowKeywordTriggerEnabled":false}"#;
        let back = run(off, UltracodeChoice::Claude, SwitchValue::Absent);
        assert_eq!(back.switch, Some((SwitchValue::Off, SwitchValue::Absent)));
        assert!(
            !String::from_utf8(back.data)
                .unwrap()
                .contains("workflowKeywordTriggerEnabled")
        );
        let on = run(off, UltracodeChoice::Claude, SwitchValue::On);
        assert_eq!(on.switch, Some((SwitchValue::Off, SwitchValue::On)));
        assert_eq!(
            run(off, UltracodeChoice::Swarmyard, SwitchValue::On).switch,
            None
        );
        assert!(
            merge_claude_settings(
                br#"{"workflowKeywordTriggerEnabled":"yes"}"#,
                "/b",
                &shell,
                &shell,
                UltracodeChoice::Auto,
                SwitchValue::Absent
            )
            .is_err()
        );
    }

    #[test]
    fn removal_takes_only_our_handlers_and_reports_positions() {
        let before = br#"{"hooks":{
          "PreToolUse":[
            {"matcher":"a","hooks":[{"type":"command","command":"echo a"}]},
            {"matcher":"x","hooks":[{"type":"command","command":"/p/swarmyard guard codex","timeout":5}]},
            {"matcher":"b","hooks":[{"type":"command","command":"echo b"},{"type":"command","command":"/p/swarmyard guard codex","timeout":5}]}
          ],
          "UserPromptSubmit":[
            {"hooks":[{"type":"command","command":"/p/swarmyard prompt codex","timeout":2}]}
          ]}}"#;
        let r = remove_groups(
            before,
            "hooks",
            &["PreToolUse", "UserPromptSubmit"],
            &["guard codex", "prompt codex"],
            true,
        )
        .unwrap();
        let kept = remove_groups(
            before,
            "hooks",
            &["PreToolUse", "UserPromptSubmit"],
            &["guard codex", "prompt codex"],
            false,
        )
        .unwrap();
        assert_eq!(kept.shared_kept, 1, "Codex keys its trust to positions");
        assert!(String::from_utf8(kept.data).unwrap().contains("echo b"));
        assert_eq!(
            r.groups,
            vec![
                ("PreToolUse".to_string(), 1),
                ("UserPromptSubmit".to_string(), 0)
            ]
        );
        let text = String::from_utf8(r.data).unwrap();
        assert!(text.contains("echo a") && text.contains("echo b"));
        assert!(!text.contains("swarmyard") && !text.contains("UserPromptSubmit"));
        // Nothing of ours: the bytes come back untouched.
        let none = remove_groups(
            b"{\"hooks\":{\"Stop\":[]}}",
            "hooks",
            &["Stop"],
            &["guard"],
            true,
        )
        .unwrap();
        assert_eq!(none.data, b"{\"hooks\":{\"Stop\":[]}}");
    }

    #[test]
    fn removing_the_last_flat_handler_drops_the_hook_name() {
        let before = br#"{"keep":{"Stop":[]},"swarmyard-prompt":{"PreInvocation":[{"type":"command","command":"/p/swarmyard prompt agy","timeout":2}]}}"#;
        let (after, n) =
            remove_flat(before, "swarmyard-prompt", "PreInvocation", "prompt agy").unwrap();
        assert_eq!(n, 1);
        let text = String::from_utf8(after).unwrap();
        assert!(text.contains("keep") && !text.contains("swarmyard-prompt"));
    }
}

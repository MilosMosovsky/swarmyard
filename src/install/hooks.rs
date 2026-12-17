//! Merges PreToolUse / PostToolUse hook entries without reordering existing groups.

use crate::guard;
use crate::install::InstallError;
use crate::install::json::{marshal_plain, parse_object};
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
    #[serde(default)]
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

pub(crate) fn merge_claude_hook(
    before: &[u8],
    binary: &str,
    shell_cmd: &dyn Fn(&str, &str) -> String,
    hook_cmd: &dyn Fn(&str, &str) -> String,
) -> Result<Vec<u8>, InstallError> {
    let pre = guard_group(binary, guard::MATCHER, "guard", shell_cmd);
    let (data, _) = merge_hook(before, "hooks", "PreToolUse", &pre)?;
    let post = HookGroup {
        matcher: "*".to_string(),
        hooks: Some(vec![CommandHook {
            hook_type: "command".to_string(),
            command: hook_cmd(binary, "claude"),
            timeout: 2,
        }]),
    };
    let (data, _) = merge_hook(&data, "hooks", "PostToolUse", &post)?;
    Ok(data)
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

    let mut found: Option<usize> = None;
    for (i, raw) in groups.iter().enumerate() {
        let Ok(g) = serde_json::from_str::<HookGroup>(raw.get()) else {
            return Err(InstallError::Message(format!("invalid {event} group {i}")));
        };
        if g.hooks.is_none() {
            return Err(InstallError::Message(format!("invalid {event} group {i}")));
        }
        if found.is_none() && matches_group(raw, &g, want) {
            found = Some(i);
        }
    }
    if let Some(idx) = found {
        return Ok((before.to_vec(), idx));
    }

    let group_raw = marshal_plain(want)?;
    let index = groups.len();
    groups.push(group_raw);
    let list_raw = marshal_plain(&groups)?;
    hooks.set(event, list_raw);
    let hooks_raw = hooks.to_raw_value()?;
    settings.set(key, hooks_raw);
    let rendered = settings.render()?;
    Ok((rendered, index))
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

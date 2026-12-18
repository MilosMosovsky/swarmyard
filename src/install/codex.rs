//! Merges Codex `~/.codex/config.toml` MCP server table and hook trust hashes.

use crate::install::InstallError;
use crate::install::agy::{FOREIGN_SERVER_ERR, is_swarmyard};
use crate::install::diff::split_lines;
use crate::install::hooks::HookGroup;
use crate::runner::CODEX_SESSION_CONFIG;
use crate::server::settings::ASKS_USER;
use regex::Regex;
use std::fmt::Write as FmtWrite;
use std::path::Path;
use std::sync::OnceLock;
use toml::{Table, Value};

pub(crate) const CODEX_HOOKS: &str = ".codex/hooks.json";

pub(crate) fn trust_key(path: &str, snake: &str, index: usize) -> String {
    format!("{path}:{snake}:{index}:0")
}

pub(crate) fn toml_double_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// One of our hook groups as it stands in `hooks.json`.
pub(crate) struct CodexHook<'a> {
    /// The event as `hooks.json` spells it, such as `PreToolUse`.
    pub(crate) event: &'a str,
    /// The same event as trust keys spell it, such as `pre_tool_use`.
    pub(crate) snake: &'a str,
    pub(crate) group: &'a HookGroup,
    /// Position of the group in its event's list.
    pub(crate) index: usize,
}

/// The `-c` text that defines this hook, which Codex hashes for its trust entry.
pub(crate) fn override_config(event: &str, group: &HookGroup) -> Result<String, InstallError> {
    let hook = group
        .hooks
        .as_ref()
        .and_then(|h| h.first())
        .ok_or_else(|| InstallError::Message("codex entry is missing its command".to_string()))?;
    let matcher = if group.matcher.is_empty() {
        String::new()
    } else {
        format!("matcher={},", toml_double_quote(&group.matcher))
    };
    Ok(format!(
        "hooks.{event}=[{{{matcher}hooks=[{{type={},command={},timeout={}}}]}}]",
        toml_double_quote(&hook.hook_type),
        toml_double_quote(&hook.command),
        hook.timeout
    ))
}

/// What changed in `config.toml`, in plain words, besides the new bytes.
pub(crate) struct CodexConfig {
    pub(crate) data: Vec<u8>,
    pub(crate) says: Vec<String>,
}

pub(crate) fn merge_codex_config(
    before: &[u8],
    home: &Path,
    binary: &str,
    hooks: &[CodexHook<'_>],
    lookup: &dyn Fn(&str, &str) -> Result<String, InstallError>,
) -> Result<CodexConfig, InstallError> {
    let hooks_path = home.join(CODEX_HOOKS).to_string_lossy().into_owned();
    let mut entries = Vec::new();
    for h in hooks {
        // Codex hashes the normalized definition. Only the lookup key depends
        // on whether the group came from session flags or the real hooks file.
        let override_cfg = override_config(h.event, h.group)?;
        let session_key = trust_key(CODEX_SESSION_CONFIG, h.snake, 0);
        let hash = lookup(&override_cfg, &session_key)?;
        entries.push((trust_key(&hooks_path, h.snake, h.index), hash, h.event));
    }
    update_codex_tables(before, binary, &entries)
}

fn state_table_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"^\s*\[\s*hooks\s*\.\s*state\s*\.\s*("(?:[^"\\]|\\.)*"|'[^']*')\s*\]\s*(?:#.*)?$"#,
        )
        .expect("valid state table regex")
    })
}

fn hash_line_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"^\s*trusted_hash\s*=\s*("(?:[^"\\]|\\.)*"|'[^']*')"#)
            .expect("valid hash line regex")
    })
}

/// Edits text so that comments and layout survive, and uses a TOML parser to
/// decide what is missing and to prove the edit changed nothing else.
/// `entries` are (trust key, hash, event name for the plain-words report).
pub(crate) fn update_codex_tables(
    before: &[u8],
    binary: &str,
    entries: &[(String, String, &str)],
) -> Result<CodexConfig, InstallError> {
    let before_str = std::str::from_utf8(before)
        .map_err(|e| InstallError::Message(format!("invalid UTF-8 in config.toml: {e}")))?;
    let old: Table = toml::from_str(before_str)
        .map_err(|e| InstallError::Message(format!("parse config.toml: {e}")))?;
    let mut want = old.clone();
    let mut text = before_str.to_string();
    let mut says = Vec::new();

    if let Some(server) = lookup_table(&old, &["mcp_servers", "swarmyard"]) {
        check_codex_server(server, binary)?;
    } else {
        let server_toml = format!(
            "[mcp_servers.swarmyard]\ncommand = {}\nargs = [\"serve\"]\ndefault_tools_approval_mode = \"approve\"\n",
            toml_double_quote(binary)
        );
        text = append_table(text, &server_toml);
        let mut server = Table::new();
        server.insert("command".to_string(), Value::String(binary.to_string()));
        server.insert(
            "args".to_string(),
            Value::Array(vec![Value::String("serve".to_string())]),
        );
        server.insert(
            "default_tools_approval_mode".to_string(),
            Value::String("approve".to_string()),
        );
        set_table(&mut want, server, &["mcp_servers", "swarmyard"]);
        says.push("Add Swarmyard's tools to Codex's configuration".to_string());
    }
    for tool in ASKS_USER {
        let path = ["mcp_servers", "swarmyard", "tools", tool];
        if lookup_table(&old, &path).is_none() {
            text = append_table(
                text,
                &format!("[mcp_servers.swarmyard.tools.{tool}]\napproval_mode = \"prompt\"\n"),
            );
            let mut entry = Table::new();
            entry.insert(
                "approval_mode".to_string(),
                Value::String("prompt".to_string()),
            );
            set_table(&mut want, entry, &path);
            says.push(format!("Have Codex ask you before {tool}"));
        }
    }

    for (key, hash, event) in entries {
        let what = match *event {
            "PreToolUse" => "guard for subagents",
            "UserPromptSubmit" => "prompt check",
            other => other,
        };
        let assignment = format!("trusted_hash = {}\n", toml_double_quote(hash));
        match lookup_table(&old, &["hooks", "state", key]) {
            None => {
                let state_toml = format!("[hooks.state.{}]\n{assignment}", toml_double_quote(key));
                text = append_table(text, &state_toml);
                let mut state = Table::new();
                state.insert("trusted_hash".to_string(), Value::String(hash.clone()));
                set_table(&mut want, state, &["hooks", "state", key]);
                says.push(format!("Tell Codex to trust Swarmyard's {what}"));
            }
            Some(state) => {
                let current = state.get("trusted_hash").and_then(|v| v.as_str());
                if current != Some(hash.as_str()) {
                    text = replace_hash(&text, key, hash);
                    if let Some(updated) = lookup_table_mut(&mut want, &["hooks", "state", key]) {
                        updated.insert("trusted_hash".to_string(), Value::String(hash.clone()));
                    }
                    says.push(format!(
                        "Refresh Codex's trust for Swarmyard's {what} (its definition changed)"
                    ));
                }
            }
        }
    }

    let got: Table = toml::from_str(&text).map_err(|_| layout_error())?;
    if got != want {
        return Err(layout_error());
    }
    Ok(CodexConfig {
        data: text.into_bytes(),
        says,
    })
}

/// What taking Swarmyard out of `config.toml` did, in plain words.
pub(crate) struct CodexRemoval {
    pub(crate) data: Vec<u8>,
    /// Things left in place on purpose, for the user to know.
    pub(crate) notes: Vec<String>,
}

/// Splits a table header such as `hooks.state."a.b:c"` into its keys.
fn header_keys(inner: &str) -> Option<Vec<String>> {
    let mut keys = Vec::new();
    let mut chars = inner.trim().chars().peekable();
    loop {
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        let mut key = String::new();
        match chars.peek() {
            Some('"') => {
                chars.next();
                loop {
                    match chars.next()? {
                        '\\' => match chars.next()? {
                            'n' => key.push('\n'),
                            't' => key.push('\t'),
                            other => key.push(other),
                        },
                        '"' => break,
                        c => key.push(c),
                    }
                }
            }
            Some('\'') => {
                chars.next();
                loop {
                    match chars.next()? {
                        '\'' => break,
                        c => key.push(c),
                    }
                }
            }
            Some(_) => {
                while let Some(c) =
                    chars.next_if(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                {
                    key.push(c);
                }
                if key.is_empty() {
                    return None;
                }
            }
            None => return None,
        }
        keys.push(key);
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        match chars.next() {
            None => return Some(keys),
            Some('.') => {}
            Some(_) => return None,
        }
    }
}

fn header_line_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s*(\[\[?)(.*?)\]\]?\s*(?:#.*)?$").expect("header regex"))
}

/// A header line's keys; array-of-tables headers have none we care about.
fn line_header(line: &str) -> Option<(bool, Option<Vec<String>>)> {
    let trimmed = line.trim_end_matches(['\r', '\n']);
    let caps = header_line_regex().captures(trimmed)?;
    let array = &caps[1] == "[[";
    Some((array, if array { None } else { header_keys(&caps[2]) }))
}

/// Removes the `[a.b]` table block whose header satisfies `is_target`.
fn remove_table_block(text: &str, is_target: &dyn Fn(&[String]) -> bool) -> String {
    let lines = split_lines(text.as_bytes());
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut skipping = false;
    for line in lines {
        if let Some((_, keys)) = line_header(&line) {
            skipping = keys.as_deref().is_some_and(is_target);
            if skipping {
                // The blank line that appended tables are separated by goes too.
                if out.last().is_some_and(|l| l.trim().is_empty()) {
                    out.pop();
                }
                continue;
            }
        }
        if !skipping {
            out.push(line);
        }
    }
    out.concat()
}

fn is_our_server(server: &Table) -> bool {
    let command = server.get("command").and_then(|v| v.as_str()).unwrap_or("");
    let serves = server
        .get("args")
        .and_then(|v| v.as_array())
        .is_some_and(|a| a.len() == 1 && a[0].as_str() == Some("serve"));
    let approval_ok = server
        .get("default_tools_approval_mode")
        .is_none_or(|v| v.as_str() == Some("approve"));
    let only_known = server.keys().all(|k| {
        matches!(
            k.as_str(),
            "command" | "args" | "default_tools_approval_mode" | "tools"
        )
    }) && server.get("tools").is_none_or(|t| {
        t.as_table().is_some_and(|t| {
            t.iter().all(|(name, v)| {
                ASKS_USER.contains(&name.as_str())
                    && v.as_table()
                        .is_some_and(|v| v.keys().all(|k| k == "approval_mode"))
            })
        })
    });
    crate::install::agy::runs_swarmyard(command) && serves && approval_ok && only_known
}

/// Takes Swarmyard out of `config.toml`: its MCP table (only when it is exactly
/// what install writes), the trust entries of the hook groups that were removed
/// from `hooks.json`, and the shifts of later groups' entries that follow.
/// `removed` lists (snake-case event, index in the original list) per group.
pub(crate) fn remove_codex_config(
    before: &[u8],
    hooks_path: &str,
    removed: &[(String, usize)],
) -> Result<CodexRemoval, InstallError> {
    let before_str = std::str::from_utf8(before)
        .map_err(|e| InstallError::Message(format!("invalid UTF-8 in config.toml: {e}")))?;
    let old: Table = toml::from_str(before_str)
        .map_err(|e| InstallError::Message(format!("parse config.toml: {e}")))?;
    let mut want = old.clone();
    let mut text = before_str.to_string();
    let mut notes = Vec::new();

    if let Some(server) = lookup_table(&old, &["mcp_servers", "swarmyard"]) {
        if is_our_server(server) {
            text = remove_table_block(&text, &|k| {
                k.starts_with(&["mcp_servers".to_string(), "swarmyard".to_string()])
            });
            if let Some(servers) = lookup_table_mut(&mut want, &["mcp_servers"]) {
                servers.remove("swarmyard");
                if servers.is_empty() {
                    want.remove("mcp_servers");
                }
            }
        } else {
            notes.push(
                "Left the `swarmyard` tools entry in Codex's configuration, because it is not the one Swarmyard wrote"
                    .to_string(),
            );
        }
    }

    let prefix = format!("{hooks_path}:");
    let mut renames: Vec<(String, String, usize)> = Vec::new();
    let mut gone: Vec<String> = Vec::new();
    if let Some(state) = lookup_table(&old, &["hooks", "state"]) {
        for key in state.keys() {
            let Some(rest) = key.strip_prefix(&prefix) else {
                continue;
            };
            let parts: Vec<&str> = rest.split(':').collect();
            let [snake, idx, handler] = parts[..] else {
                continue;
            };
            let Ok(idx) = idx.parse::<usize>() else {
                continue;
            };
            let at: Vec<usize> = removed
                .iter()
                .filter(|(e, _)| e == snake)
                .map(|(_, i)| *i)
                .collect();
            if at.is_empty() {
                continue;
            }
            if at.contains(&idx) {
                if handler == "0" {
                    gone.push(key.clone());
                }
                continue;
            }
            let shift = at.iter().filter(|i| **i < idx).count();
            if shift > 0 {
                renames.push((
                    key.clone(),
                    format!("{prefix}{snake}:{}:{handler}", idx - shift),
                    idx,
                ));
            }
        }
    }
    for key in &gone {
        let target = key.clone();
        text = remove_table_block(&text, &|k| k == ["hooks", "state", target.as_str()]);
        if let Some(state) = lookup_table_mut(&mut want, &["hooks", "state"]) {
            state.remove(key);
        }
    }
    renames.sort_by_key(|(_, _, idx)| *idx);
    for (old_key, new_key, _) in &renames {
        let from_double = toml_double_quote(old_key);
        let from_single = format!("'{old_key}'");
        let to = toml_double_quote(new_key);
        let mut lines = split_lines(text.as_bytes());
        for line in &mut lines {
            if line_header(line).is_some_and(|(_, k)| {
                k.as_deref()
                    .is_some_and(|k| k == ["hooks", "state", old_key.as_str()])
            }) {
                *line = line
                    .replacen(&from_double, &to, 1)
                    .replacen(&from_single, &to, 1);
            }
        }
        text = lines.concat();
        if let Some(state) = lookup_table_mut(&mut want, &["hooks", "state"])
            && let Some(value) = state.remove(old_key)
        {
            state.insert(new_key.clone(), value);
        }
    }
    if let Some(hooks) = lookup_table_mut(&mut want, &["hooks"]) {
        if hooks
            .get("state")
            .and_then(|v| v.as_table())
            .is_some_and(Table::is_empty)
        {
            hooks.remove("state");
        }
        if hooks.is_empty() {
            want.remove("hooks");
        }
    }

    let got: Table = toml::from_str(&text).map_err(|_| remove_layout_error())?;
    if got != want {
        return Err(remove_layout_error());
    }
    Ok(CodexRemoval {
        data: text.into_bytes(),
        notes,
    })
}

fn remove_layout_error() -> InstallError {
    InstallError::Message(
        "cannot take the swarmyard tables out without disturbing this file's layout".to_string(),
    )
}

fn layout_error() -> InstallError {
    InstallError::Message(
        "cannot add Swarmyard's entries without disturbing this file's layout; write its sections as [tables] and retry"
            .to_string(),
    )
}

fn lookup_table<'a>(mut root: &'a Table, path: &[&str]) -> Option<&'a Table> {
    for &name in path {
        root = root.get(name)?.as_table()?;
    }
    Some(root)
}

fn lookup_table_mut<'a>(mut root: &'a mut Table, path: &[&str]) -> Option<&'a mut Table> {
    for &name in path {
        root = root.get_mut(name)?.as_table_mut()?;
    }
    Some(root)
}

fn set_table(root: &mut Table, table: Table, path: &[&str]) {
    let mut at = root;
    for &name in &path[..path.len() - 1] {
        let entry = at
            .entry(name.to_string())
            .or_insert_with(|| Value::Table(Table::new()));
        if !entry.is_table() {
            *entry = Value::Table(Table::new());
        }
        at = entry.as_table_mut().expect("inserted table");
    }
    at.insert(path[path.len() - 1].to_string(), Value::Table(table));
}

/// The guard denies spawns until plan is called, so an existing registration
/// must really be the pacer and must offer plan.
fn check_codex_server(server: &Table, binary: &str) -> Result<(), InstallError> {
    let command = server.get("command").and_then(|v| v.as_str()).unwrap_or("");
    let args = server.get("args").and_then(|v| v.as_array());
    let serves = args.is_some_and(|a| a.len() == 1 && a[0].as_str() == Some("serve"));
    if !is_swarmyard(command, binary) || !serves {
        return Err(InstallError::Message(FOREIGN_SERVER_ERR.to_string()));
    }
    if server.get("enabled").and_then(|v| v.as_bool()) == Some(false) {
        return Err(InstallError::Message(
            "the existing swarmyard server does not offer the plan tool".to_string(),
        ));
    }
    if let Some(enabled) = server.get("enabled_tools").and_then(|v| v.as_array())
        && !enabled.iter().any(|v| v.as_str() == Some("plan"))
    {
        return Err(InstallError::Message(
            "the existing swarmyard server does not offer the plan tool".to_string(),
        ));
    }
    if let Some(disabled) = server.get("disabled_tools").and_then(|v| v.as_array())
        && disabled.iter().any(|v| v.as_str() == Some("plan"))
    {
        return Err(InstallError::Message(
            "the existing swarmyard server does not offer the plan tool".to_string(),
        ));
    }
    Ok(())
}

fn replace_hash(text: &str, key: &str, hash: &str) -> String {
    let mut parts = split_lines(text.as_bytes());
    let table_re = state_table_regex();
    let hash_re = hash_line_regex();
    let quoted_double = toml_double_quote(key);
    let quoted_single = format!("'{key}'");

    for i in 0..parts.len() {
        let trimmed_line = parts[i].trim_end_matches(['\r', '\n']).to_string();
        let Some(caps) = table_re.captures(&trimmed_line) else {
            continue;
        };
        let header_key = &caps[1];
        if header_key != quoted_double && header_key != quoted_single {
            continue;
        }
        for part in parts.iter_mut().skip(i + 1) {
            if part.trim_start().starts_with('[') {
                break;
            }
            if let Some(caps) = hash_re.captures(part)
                && let Some(m) = caps.get(1)
            {
                let mut replaced = String::with_capacity(part.len() + hash.len());
                replaced.push_str(&part[..m.start()]);
                replaced.push_str(&toml_double_quote(hash));
                replaced.push_str(&part[m.end()..]);
                *part = replaced;
                return parts.concat();
            }
        }
        parts[i] = format!(
            "{trimmed_line}\ntrusted_hash = {}\n",
            toml_double_quote(hash)
        );
        break;
    }
    parts.concat()
}

fn append_table(mut text: String, table: &str) -> String {
    if !text.is_empty() {
        if !text.ends_with('\n') {
            text.push('\n');
        }
        text.push('\n');
    }
    text.push_str(table);
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::guard;
    use crate::install::hooks::{CommandHook, guard_group, merge_hook};
    use crate::install::json::marshal_plain;
    use std::collections::BTreeMap;

    fn fake_shell_cmd(binary: &str, args: &str) -> String {
        let plain = binary
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-'));
        if plain && !binary.is_empty() {
            format!("{binary} {args}")
        } else {
            format!("'{}' {args}", binary.replace('\'', "'\"'\"'"))
        }
    }

    #[test]
    fn codex_guard_trust() {
        let home = Path::new("/home/a #b");
        let binary = "/some dir/it's pacer";
        let group = guard_group(binary, guard::CODEX_MATCHER, "guard codex", &fake_shell_cmd);
        let lookup = |override_cfg: &str, key: &str| -> Result<String, InstallError> {
            let want = format!(
                "hooks.PreToolUse=[{{matcher={},hooks=[{{type=\"command\",command={},timeout=5}}]}}]",
                toml_double_quote(guard::CODEX_MATCHER),
                toml_double_quote(&fake_shell_cmd(binary, "guard codex"))
            );
            assert_eq!(override_cfg, want);
            assert_eq!(key, "/<session-flags>/config.toml:pre_tool_use:0:0");
            Ok("sha256:fresh".to_string())
        };
        let header = r#"[hooks.state."/home/a #b/.codex/hooks.json:pre_tool_use:3:0"]"#;
        let before = format!(
            "[mcp_servers.'swarmyard'] # existing\ncommand = '/old/swarmyard'\nargs = ['serve']\n{header}\n[other]\ntrusted_hash = 'keep'"
        );
        let hooks = [CodexHook {
            event: "PreToolUse",
            snake: "pre_tool_use",
            group: &group,
            index: 3,
        }];
        let data = merge_codex_config(before.as_bytes(), home, binary, &hooks, &lookup)
            .expect("merge_codex_config");
        let got = String::from_utf8(data.data).unwrap();
        let want = before.replacen(
            header,
            &format!("{header}\ntrusted_hash = \"sha256:fresh\""),
            1,
        );
        let asks: String = ASKS_USER
            .iter()
            .map(|t| format!("\n[mcp_servers.swarmyard.tools.{t}]\napproval_mode = \"prompt\"\n"))
            .collect();
        assert_eq!(got, format!("{want}\n{asks}"));
        // What the user chose for a tool stays.
        let chosen = got.replacen("\"prompt\"", "\"approve\"", 1);
        let again = merge_codex_config(chosen.as_bytes(), home, binary, &hooks, &lookup).unwrap();
        assert_eq!(String::from_utf8(again.data).unwrap(), chosen);
        // All of it goes again, and nothing else.
        let gone = remove_table_block(&got, &|k| {
            k.starts_with(&["mcp_servers".to_string(), "swarmyard".to_string()])
        });
        assert!(!gone.contains("mcp_servers"), "{gone}");
        assert!(gone.contains("trusted_hash = 'keep'"), "{gone}");
    }

    #[test]
    fn codex_keeps_trust_on_its_own_handler() {
        let want = guard_group(
            "/bin/swarmyard",
            guard::CODEX_MATCHER,
            "guard codex",
            &fake_shell_cmd,
        );
        let want_hook = want.hooks.as_ref().unwrap()[0].clone();
        let user = HookGroup {
            matcher: want.matcher.clone(),
            hooks: Some(vec![
                CommandHook {
                    hook_type: "command".to_string(),
                    command: "echo user".to_string(),
                    timeout: 2,
                },
                want_hook,
            ]),
        };

        for (name, groups, want_index) in [
            ("guard second in user group", vec![user.clone()], 1usize),
            (
                "user group added after install",
                vec![want.clone(), user],
                0usize,
            ),
        ] {
            let mut hooks_map = BTreeMap::new();
            hooks_map.insert("PreToolUse", groups);
            let mut root = BTreeMap::new();
            root.insert("hooks", hooks_map);
            let data = marshal_plain(&root).unwrap();
            let (after, index) =
                merge_hook(data.get().as_bytes(), "hooks", "PreToolUse", &want).expect(name);
            assert_eq!(index, want_index, "{name}");
            assert_eq!(after == data.get().as_bytes(), want_index == 0, "{name}");
        }
    }

    #[test]
    fn codex_skips_headers_in_multiline_values() {
        let prompt = "developer_instructions = \"\"\"\n[mcp_servers.swarmyard]\n[hooks.state.\"guard\"]\ntrusted_hash = \"unchanged\"\n\"\"\"\nargs = [\n  \"one\", # comment with \"\"\"\n  \"two\",\n]\n";
        let got = update_codex_tables(
            prompt.as_bytes(),
            "bin",
            &[("guard".to_string(), "sha256:fresh".to_string(), "guard")],
        )
        .expect("update_codex_tables");
        let got_str = String::from_utf8(got.data).unwrap();
        assert!(got_str.starts_with(prompt));
        assert!(got_str.contains("command = \"bin\""));
        assert!(got_str.contains("trusted_hash = \"sha256:fresh\""));
    }
}

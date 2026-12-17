//! Merges Codex `~/.codex/config.toml` MCP server table and hook trust hashes.

use crate::install::InstallError;
use crate::install::agy::{FOREIGN_SERVER_ERR, is_paceyard};
use crate::install::diff::split_lines;
use crate::install::hooks::HookGroup;
use crate::runner::CODEX_SESSION_CONFIG;
use regex::Regex;
use std::fmt::Write as FmtWrite;
use std::path::Path;
use std::sync::OnceLock;
use toml::{Table, Value};

pub(crate) const CODEX_HOOKS: &str = ".codex/hooks.json";

pub(crate) fn pre_tool_key(path: &str, index: usize) -> String {
    format!("{path}:pre_tool_use:{index}:0")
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

pub(crate) fn merge_codex_config(
    before: &[u8],
    home: &Path,
    binary: &str,
    group: &HookGroup,
    index: usize,
    lookup: &dyn Fn(&str, &str) -> Result<String, InstallError>,
) -> Result<Vec<u8>, InstallError> {
    let hooks = group
        .hooks
        .as_ref()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| InstallError::Message("codex guard group missing hook".to_string()))?;
    let hook = &hooks[0];
    // Codex hashes the normalized definition. Only the lookup key depends
    // on whether the group came from session flags or the real hooks file.
    let override_cfg = format!(
        "hooks.PreToolUse=[{{matcher={},hooks=[{{type={},command={},timeout={}}}]}}]",
        toml_double_quote(&group.matcher),
        toml_double_quote(&hook.hook_type),
        toml_double_quote(&hook.command),
        hook.timeout
    );
    let session_key = pre_tool_key(CODEX_SESSION_CONFIG, 0);
    let hash = lookup(&override_cfg, &session_key)?;
    let hooks_path = home.join(CODEX_HOOKS);
    let key = pre_tool_key(&hooks_path.to_string_lossy(), index);
    update_codex_tables(before, binary, &key, &hash)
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
pub(crate) fn update_codex_tables(
    before: &[u8],
    binary: &str,
    key: &str,
    hash: &str,
) -> Result<Vec<u8>, InstallError> {
    let before_str = std::str::from_utf8(before)
        .map_err(|e| InstallError::Message(format!("invalid UTF-8 in config.toml: {e}")))?;
    let old: Table = toml::from_str(before_str)
        .map_err(|e| InstallError::Message(format!("parse config.toml: {e}")))?;
    let mut want = old.clone();
    let mut text = before_str.to_string();

    if let Some(server) = lookup_table(&old, &["mcp_servers", "paceyard"]) {
        check_codex_server(server, binary)?;
    } else {
        let server_toml = format!(
            "[mcp_servers.paceyard]\ncommand = {}\nargs = [\"serve\"]\ndefault_tools_approval_mode = \"approve\"\n",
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
        set_table(&mut want, server, &["mcp_servers", "paceyard"]);
    }

    let assignment = format!("trusted_hash = {}\n", toml_double_quote(hash));
    match lookup_table(&old, &["hooks", "state", key]) {
        None => {
            let state_toml = format!("[hooks.state.{}]\n{assignment}", toml_double_quote(key));
            text = append_table(text, &state_toml);
            let mut state = Table::new();
            state.insert("trusted_hash".to_string(), Value::String(hash.to_string()));
            set_table(&mut want, state, &["hooks", "state", key]);
        }
        Some(state) => {
            let current = state.get("trusted_hash").and_then(|v| v.as_str());
            if current != Some(hash) {
                text = replace_hash(&text, key, hash);
                if let Some(updated) = lookup_table_mut(&mut want, &["hooks", "state", key]) {
                    updated.insert("trusted_hash".to_string(), Value::String(hash.to_string()));
                }
            }
        }
    }

    let got: Table = toml::from_str(&text).map_err(|_| layout_error())?;
    if got != want {
        return Err(layout_error());
    }
    Ok(text.into_bytes())
}

fn layout_error() -> InstallError {
    InstallError::Message(
        "cannot add the paceyard tables without disturbing this file's layout; write mcp_servers and hooks.state as [tables] and retry"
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
    if !is_paceyard(command, binary) || !serves {
        return Err(InstallError::Message(FOREIGN_SERVER_ERR.to_string()));
    }
    if server.get("enabled").and_then(|v| v.as_bool()) == Some(false) {
        return Err(InstallError::Message(
            "the existing paceyard server does not offer the plan tool".to_string(),
        ));
    }
    if let Some(enabled) = server.get("enabled_tools").and_then(|v| v.as_array())
        && !enabled.iter().any(|v| v.as_str() == Some("plan"))
    {
        return Err(InstallError::Message(
            "the existing paceyard server does not offer the plan tool".to_string(),
        ));
    }
    if let Some(disabled) = server.get("disabled_tools").and_then(|v| v.as_array())
        && disabled.iter().any(|v| v.as_str() == Some("plan"))
    {
        return Err(InstallError::Message(
            "the existing paceyard server does not offer the plan tool".to_string(),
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
            "[mcp_servers.'paceyard'] # existing\ncommand = '/old/paceyard'\nargs = ['serve']\n{header}\n[other]\ntrusted_hash = 'keep'"
        );
        let data = merge_codex_config(before.as_bytes(), home, binary, &group, 3, &lookup)
            .expect("merge_codex_config");
        let got = String::from_utf8(data).unwrap();
        let want = before.replacen(
            header,
            &format!("{header}\ntrusted_hash = \"sha256:fresh\""),
            1,
        );
        assert_eq!(got, want);
    }

    #[test]
    fn codex_keeps_trust_on_its_own_handler() {
        let want = guard_group(
            "/bin/paceyard",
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
        let prompt = "developer_instructions = \"\"\"\n[mcp_servers.paceyard]\n[hooks.state.\"guard\"]\ntrusted_hash = \"unchanged\"\n\"\"\"\nargs = [\n  \"one\", # comment with \"\"\"\n  \"two\",\n]\n";
        let got = update_codex_tables(prompt.as_bytes(), "bin", "guard", "sha256:fresh")
            .expect("update_codex_tables");
        let got_str = String::from_utf8(got).unwrap();
        assert!(got_str.starts_with(prompt));
        assert!(got_str.contains("command = \"bin\""));
        assert!(got_str.contains("trusted_hash = \"sha256:fresh\""));
    }
}

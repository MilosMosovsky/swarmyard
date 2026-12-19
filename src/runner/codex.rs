//! Codex worker overrides and cached hook trust hash management.

use crate::provider::codex::CodexClient;
use crate::runner::{Runner, RunnerError, TempDir, block_on_async, hook_command};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::Path;
use std::sync::Arc;
use uuid::Uuid;

pub(crate) const TRUST_FILE: &str = "codex-hook-trust.json";
pub const CODEX_SESSION_CONFIG: &str = "/<session-flags>/config.toml";
pub(crate) const TRUST_KEY: &str = "/<session-flags>/config.toml:post_tool_use:0:0";

fn toml_quote(s: &str) -> String {
    serde_json::to_string(s).expect("string serialization cannot fail")
}

pub(crate) fn codex_hook_override(binary: &Path) -> String {
    format!(
        r#"hooks.PostToolUse=[{{matcher=".*",hooks=[{{type="command",command={}}}]}}]"#,
        toml_quote(&hook_command(&binary.to_string_lossy(), "codex"))
    )
}

/// The mailbox for one Codex session: its server and, when the hook is
/// trusted, the hook that delivers messages. The second value says whether it is.
/// `untrusted` are hooks of the user that must not run.
pub(crate) fn codex_mailbox(
    binary: &Path,
    trust_path: &Path,
    untrusted: &[String],
) -> Result<(Vec<String>, bool), RunnerError> {
    let mut args = Vec::new();
    let off = r#"{enabled=false,trusted_hash=""}"#;
    let mut state: Vec<String> = untrusted
        .iter()
        .filter(|key| *key != TRUST_KEY)
        .map(|key| format!("{}={off}", toml_quote(key)))
        .collect();
    let mut set = |value: String| args.extend(["-c".to_string(), value]);
    let trusted = match fs::read(trust_path) {
        Err(e) if e.kind() == ErrorKind::NotFound => false,
        Err(e) => {
            return Err(RunnerError::Invalid(format!("read Codex hook trust: {e}")));
        }
        Ok(data) => {
            let trust: BTreeMap<String, String> = serde_json::from_slice(&data)
                .map_err(|e| RunnerError::Invalid(format!("parse Codex hook trust: {e}")))?;
            let hash = trust.get(TRUST_KEY).map(String::as_str).unwrap_or("");
            if hash.is_empty() {
                return Err(RunnerError::Invalid(format!(
                    "{TRUST_FILE}: missing hash for {TRUST_KEY}"
                )));
            }
            set(codex_hook_override(binary));
            state.push(format!(
                "{}={{trusted_hash={}}}",
                toml_quote(TRUST_KEY),
                toml_quote(hash)
            ));
            true
        }
    };
    // Codex adds these to the user's own, so one left out would stay trusted.
    if !state.is_empty() {
        set(format!("hooks.state={{{}}}", state.join(",")));
    }
    set(format!(
        "mcp_servers.swarmyard.command={}",
        toml_quote(&binary.to_string_lossy())
    ));
    set(r#"mcp_servers.swarmyard.args=["serve"]"#.into());
    set(format!(
        r#"mcp_servers.swarmyard.env_vars=["{}","{}","{}"]"#,
        crate::TOKEN_ENV,
        crate::DB_ENV,
        crate::CONFIG_ENV
    ));
    set(r#"mcp_servers.swarmyard.default_tools_approval_mode="approve""#.into());
    Ok((args, trusted))
}

impl Runner {
    pub(crate) fn codex_overrides(
        &mut self,
        untrusted: &[String],
    ) -> Result<Vec<String>, RunnerError> {
        let (args, trusted) = codex_mailbox(&self.binary, &self.trust_path(), untrusted)?;
        if !trusted {
            let _ = writeln!(
                self.stderr,
                "warning: Codex push hook unavailable; run swarmyard install-codex-trust"
            );
        }
        Ok(args)
    }

    pub(crate) fn codex_trust_impl(&self) -> Result<Vec<u8>, RunnerError> {
        let hash = codex_hook_hash(&codex_hook_override(&self.binary), TRUST_KEY)?;
        let mut map = BTreeMap::new();
        map.insert(TRUST_KEY, hash);
        let mut data = serde_json::to_vec(&map)
            .map_err(|e| RunnerError::Invalid(format!("encode Codex hook trust: {e}")))?;
        data.push(b'\n');
        Ok(data)
    }

    pub(crate) fn install_codex_trust_impl(&self) -> Result<(), RunnerError> {
        let data = self.codex_trust_impl()?;
        write_trust_file(&self.state_dir(), &self.trust_path(), &data)
    }
}

pub(crate) fn write_trust_file(
    state_dir: &Path,
    trust_path: &Path,
    data: &[u8],
) -> Result<(), RunnerError> {
    create_dir_all_0700(state_dir)?;
    let tmp_path = state_dir.join(format!(".codex-trust-{}", Uuid::new_v4().simple()));
    let write_res = (|| -> std::io::Result<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp_path)?;
        f.write_all(data)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(RunnerError::Io(e));
    }
    if let Err(e) = fs::rename(&tmp_path, trust_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(RunnerError::Io(e));
    }
    Ok(())
}

pub(crate) fn create_dir_all_0700(path: &Path) -> std::io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

/// Queries `codex app-server` in an isolated temp dir for a hook trust hash.
pub fn codex_hook_hash(override_cfg: &str, key: &str) -> Result<String, RunnerError> {
    let temp = TempDir::new_in(&std::env::temp_dir(), "swarmyard-trust-")?;
    let dir = temp.path().to_path_buf();
    let mut client = CodexClient::new(vec!["-c".into(), override_cfg.into()]);
    let base_cmd = Arc::clone(&client.command);
    client.command = Arc::new(move |args: &[String]| {
        let mut cmd = base_cmd(args);
        cmd.current_dir(&dir);
        cmd.env("HOME", &dir);
        cmd.env("CODEX_HOME", &dir);
        cmd
    });
    let key = key.to_string();
    let hash = block_on_async(async move { client.hook_hash(&key).await })??;
    Ok(hash)
}

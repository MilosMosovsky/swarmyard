//! Provider usage snapshot types and reader trait.

pub mod antigravity;
pub mod claude;
pub mod codex;
pub mod grok;
pub mod local;

pub const GROK: &str = crate::providers::GROK.name;

use crate::BoxFuture;
use jiff::{SignedDuration, Timestamp};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::str::FromStr;

/// Main weekly quota name every provider records under by default.
pub const QUOTA_WEEKLY: &str = "weekly";

/// What people call a provider.
pub fn product_name(provider: &str) -> &str {
    crate::providers::get(provider).map_or(provider, |p| p.product)
}

/// Status of a reset credit that can still be redeemed.
pub const CREDIT_AVAILABLE: &str = "available";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadingStatus {
    /// The read succeeded; `windows` holds the measured numbers.
    Ok,
    /// The read was attempted and failed; usage is unknown.
    Failed,
    /// The provider cannot be read at all (e.g. CLI not installed).
    Unavailable,
}

impl ReadingStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Failed => "failed",
            Self::Unavailable => "unavailable",
        }
    }
}

impl FromStr for ReadingStatus {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "ok" => Ok(Self::Ok),
            "failed" => Ok(Self::Failed),
            "unavailable" => Ok(Self::Unavailable),
            other => Err(format!("unknown reading status {other:?}")),
        }
    }
}

/// One quota window of one account.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Window {
    pub quota: String,
    pub account: String,
    pub used_pct: f64,
    pub resets_at: Timestamp,
    pub length: SignedDuration,
    pub read_at: Timestamp,
    pub ok: bool,
    pub active: bool,
}

impl Window {
    /// Window usage at `now`: a window already past its reset counts as 0% used.
    pub fn used_at(&self, now: Timestamp) -> f64 {
        if now >= self.resets_at {
            0.0
        } else {
            self.used_pct
        }
    }
}

/// A free quota-reset credit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Credit {
    pub id: String,
    pub status: String,
    pub expires_at: Timestamp,
}

/// One usage snapshot of a provider.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Reading {
    pub provider: String,
    pub taken_at: Timestamp,
    pub status: ReadingStatus,
    #[serde(default)]
    pub err: String,
    #[serde(default)]
    pub windows: Vec<Window>,
    #[serde(default)]
    pub credits: Vec<Credit>,
    #[serde(default)]
    pub available_credits: i64,
    /// The subscription as the provider names it, such as `pro`; empty when unknown.
    #[serde(default)]
    pub plan: String,
    /// Set by `store` on a last-known reading when a newer read failed.
    #[serde(default)]
    pub newer_err: String,
    /// Whose usage this is, as a hash. Empty when the provider does not tell.
    #[serde(default)]
    pub login: String,
}

/// A child process may start helpers of its own; they end with it.
pub(crate) struct KillGroup(Option<i32>);

impl KillGroup {
    pub fn new(pgid: i32) -> Self {
        Self(Some(pgid))
    }

    pub fn kill_now(&mut self) {
        if let Some(pgid) = self.0.take() {
            // SAFETY: a plain signal to a group whose leader is not collected yet.
            unsafe { libc::kill(-pgid, libc::SIGKILL) };
        }
    }
}

impl Drop for KillGroup {
    fn drop(&mut self) {
        self.kill_now();
    }
}

/// Names a login in the database without telling whose it is.
pub(crate) fn login_hash(text: &str) -> String {
    let mut out = String::with_capacity(16);
    for b in &<sha2::Sha256 as sha2::Digest>::digest(text.as_bytes())[..8] {
        let _ = std::fmt::Write::write_fmt(&mut out, format_args!("{b:02x}"));
    }
    out
}

/// How big a subscription is: 0 free, 1 an ordinary plan or not known, 2 and 3 the
/// large ones. For comparing providers, not prices.
pub fn plan_size(provider: &str, plan: &str) -> u8 {
    let plan = plan.to_lowercase();
    let says = |part: &str| plan.contains(part);
    match provider {
        _ if says("free") => 0,
        "claude" if says("20x") => 3,
        "claude" if says("max") => 2,
        "codex" if plan == "go" => 0,
        "codex" if plan == "pro" => 3,
        "codex" if says("pro") => 2,
        "antigravity" if says("ultra") => 3,
        _ => 1,
    }
}

/// Reads fresh usage data from a provider subscription.
pub trait ProviderReader: Send + Sync {
    fn name(&self) -> &str;
    fn read(&self) -> BoxFuture<'_, Reading>;
    /// Applies the loaded config before a read. Readers without settings ignore it.
    fn configure(&self, _cfg: &crate::config::Config) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_used_at_respects_reset_boundary() {
        let reset: Timestamp = "2026-12-08T22:00:00Z".parse().unwrap();
        let read_at: Timestamp = "2026-12-07T17:30:00Z".parse().unwrap();
        let w = Window {
            quota: QUOTA_WEEKLY.to_string(),
            account: String::new(),
            used_pct: 75.5,
            resets_at: reset,
            length: SignedDuration::from_hours(7 * 24),
            read_at,
            ok: true,
            active: true,
        };
        assert_eq!(w.used_at(read_at), 75.5);
        assert_eq!(w.used_at(reset), 0.0);
        assert_eq!(w.used_at(reset + SignedDuration::from_secs(1)), 0.0);
    }

    #[test]
    fn reading_status_roundtrip() {
        for status in [
            ReadingStatus::Ok,
            ReadingStatus::Failed,
            ReadingStatus::Unavailable,
        ] {
            assert_eq!(status.as_str().parse::<ReadingStatus>().unwrap(), status);
        }
        assert!("bogus".parse::<ReadingStatus>().is_err());
    }

    /// Usage comes only from the providers' own CLIs. Code outside the test modules
    /// must not name a usage endpoint, the Keychain lookup or a credential file.
    #[test]
    fn shipped_code_never_reads_provider_tokens_or_calls_usage_endpoints() {
        const FORBIDDEN: [&str; 7] = [
            "api.anthropic.com",
            "chatgpt.com",
            "/usr/bin/security",
            "find-generic-password",
            "claude code-credentials",
            ".credentials.json",
            "auth.json",
        ];
        // It names secret files only to keep them out of the workers' copies.
        const NAMES_SECRETS: &str = "src/swarm/git.rs";

        /// Clippy refuses code after a test module, so nothing shipped is cut off.
        fn shipped(text: &str) -> &str {
            text.split("\n#[cfg(test)]\nmod ").next().unwrap_or(text)
        }

        fn scan(path: &std::path::Path, seen: &mut usize, hits: &mut Vec<String>) {
            if path.is_dir() {
                if !path.ends_with("tests") {
                    for entry in std::fs::read_dir(path).unwrap() {
                        scan(&entry.unwrap().path(), seen, hits);
                    }
                }
                return;
            }
            let name = path.file_name().unwrap().to_string_lossy();
            if !name.ends_with(".rs") || name.ends_with("tests.rs") || path.ends_with(NAMES_SECRETS)
            {
                return;
            }
            *seen += 1;
            let text = std::fs::read_to_string(path).unwrap();
            let code = shipped(&text).to_lowercase();
            for word in FORBIDDEN.iter().filter(|word| code.contains(**word)) {
                hits.push(format!("{}: {word}", path.display()));
            }
        }

        assert!(shipped("a\n#[cfg(test)]\nmod tests {\n b").ends_with('a'));
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let (mut seen, mut hits) = (0, Vec::new());
        for dir in ["src", "desktop/src"] {
            scan(&root.join(dir), &mut seen, &mut hits);
        }
        assert!(seen > 50, "only {seen} files were read");
        assert!(hits.is_empty(), "{hits:#?}");
    }
}

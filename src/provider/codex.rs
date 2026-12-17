//! Reads Codex usage and free reset credits via `codex app-server` JSON-RPC over stdio.

use crate::BoxFuture;
use crate::provider::{Credit, ProviderReader, QUOTA_WEEKLY, Reading, ReadingStatus, Window};
use jiff::{SignedDuration, Timestamp};
use serde::Deserialize;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use uuid::Uuid;

pub const OUTCOME_RESET: &str = "reset";
pub const OUTCOME_NOTHING_TO_RESET: &str = "nothingToReset";
pub const OUTCOME_NO_CREDIT: &str = "noCredit";
pub const OUTCOME_ALREADY_REDEEMED: &str = "alreadyRedeemed";

const READ_METHOD: &str = "account/rateLimits/read";
const CONSUME_METHOD: &str = "account/rateLimitResetCredit/consume";
const WEEKLY_WINDOW_MINS: i64 = 7 * 24 * 60;

#[derive(Debug, Error)]
pub enum CodexError {
    #[error("start codex app-server: {0}")]
    Spawn(#[from] std::io::Error),
    #[error("codex app-server {method}: no answer within {timeout:?}")]
    Timeout { method: String, timeout: Duration },
    #[error("codex app-server error {code}: {message}")]
    Rpc { code: i64, message: String },
    #[error("parse codex response: {0}")]
    Parse(String),
    #[error("{0}")]
    Other(String),
}

/// Abstracted Codex API used by `redeem` and tests.
pub trait CodexApi: Send + Sync {
    fn read(&self) -> BoxFuture<'_, Reading>;
    fn redeem<'a>(&'a self, credit_id: &'a str) -> BoxFuture<'a, Result<String, CodexError>>;
}

pub type AppServerCommand = Arc<dyn Fn(&[String]) -> tokio::process::Command + Send + Sync>;

pub struct CodexClient {
    pub args: Vec<String>,
    pub timeout: Duration,
    pub command: AppServerCommand,
    pub now: Arc<dyn Fn() -> Timestamp + Send + Sync>,
}

impl CodexClient {
    pub fn new(args: Vec<String>) -> Self {
        let command: AppServerCommand = Arc::new(|extra_args| {
            let mut cmd = tokio::process::Command::new("codex");
            cmd.arg("app-server").args(extra_args);
            cmd
        });
        Self::with_command(
            args,
            Duration::from_secs(120),
            command,
            Arc::new(Timestamp::now),
        )
    }

    pub fn with_command(
        args: Vec<String>,
        timeout: Duration,
        command: AppServerCommand,
        now: Arc<dyn Fn() -> Timestamp + Send + Sync>,
    ) -> Self {
        Self {
            args,
            timeout,
            command,
            now,
        }
    }

    pub async fn read_usage(&self) -> Reading {
        let now = (self.now)();
        let mut out = Reading {
            provider: self.name().to_string(),
            taken_at: now,
            status: ReadingStatus::Failed,
            err: String::new(),
            windows: Vec::new(),
            credits: Vec::new(),
            available_credits: 0,
            newer_err: String::new(),
        };

        let raw = match self.call(READ_METHOD, None).await {
            Ok(v) => v,
            Err(e) => {
                out.err = e.to_string();
                return out;
            }
        };

        let res: RateLimitsResult = match serde_json::from_value(raw) {
            Ok(r) => r,
            Err(e) => {
                out.err = format!("parse rate limits: {e}");
                return out;
            }
        };

        if res.rate_limits.primary.is_none() && res.rate_limits.secondary.is_none() {
            out.err = "rate limits carry no window".to_string();
            return out;
        }

        out.windows = vec![weekly_window(
            res.rate_limits.primary.as_ref(),
            res.rate_limits.secondary.as_ref(),
            now,
        )];

        if let Some(rc) = res.rate_limit_reset_credits {
            out.available_credits = rc.available_count;
            for cr in rc.credits {
                if let Ok(expires_at) = Timestamp::from_second(cr.expires_at) {
                    out.credits.push(Credit {
                        id: cr.id,
                        status: cr.status,
                        expires_at,
                    });
                }
            }
        }

        out.status = ReadingStatus::Ok;
        out
    }

    pub async fn redeem(&self, credit_id: &str) -> Result<String, CodexError> {
        let mut params = serde_json::Map::new();
        params.insert(
            "idempotencyKey".to_string(),
            serde_json::Value::String(Uuid::new_v4().to_string()),
        );
        if !credit_id.is_empty() {
            params.insert(
                "creditId".to_string(),
                serde_json::Value::String(credit_id.to_string()),
            );
        }

        let raw = self
            .call(CONSUME_METHOD, Some(serde_json::Value::Object(params)))
            .await?;

        #[derive(Deserialize)]
        struct RedeemResult {
            #[serde(default)]
            outcome: String,
        }

        let parsed = serde_json::from_value::<RedeemResult>(raw.clone())
            .ok()
            .filter(|r| !r.outcome.is_empty());
        match parsed {
            Some(r) => Ok(r.outcome),
            None => Err(CodexError::Parse(format!(
                "unexpected redeem response: {raw}"
            ))),
        }
    }

    pub async fn hook_hash(&self, key: &str) -> Result<String, CodexError> {
        let raw = self.call("hooks/list", Some(serde_json::json!({}))).await?;

        #[derive(Deserialize)]
        struct HooksList {
            #[serde(default)]
            data: Vec<HooksEntry>,
        }
        #[derive(Deserialize)]
        struct HooksEntry {
            #[serde(default)]
            hooks: Vec<HookInfo>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct HookInfo {
            #[serde(default)]
            key: String,
            #[serde(default)]
            current_hash: String,
        }

        let list: HooksList = serde_json::from_value(raw)
            .map_err(|e| CodexError::Parse(format!("parse hooks/list: {e}")))?;
        for entry in list.data {
            for hook in entry.hooks {
                if hook.key == key && !hook.current_hash.is_empty() {
                    return Ok(hook.current_hash);
                }
            }
        }
        Err(CodexError::Other(format!(
            "hooks/list: no currentHash for {key:?}"
        )))
    }

    async fn call(
        &self,
        method: &str,
        params: Option<serde_json::Value>,
    ) -> Result<serde_json::Value, CodexError> {
        let mut cmd = (self.command)(&self.args);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);

        let mut child = cmd.spawn()?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| CodexError::Other("missing child stdin".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| CodexError::Other("missing child stdout".into()))?;

        let mut request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": method,
        });
        if let Some(p) = params {
            request["params"] = p;
        }

        let init = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "clientInfo": {
                    "name": crate::APP_NAME,
                    "version": "1",
                }
            }
        });
        let initialized = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "initialized",
        });

        let write_res: Result<(), CodexError> = async {
            for msg in [init, initialized, request] {
                let mut line = serde_json::to_vec(&msg)
                    .map_err(|e| CodexError::Other(format!("encode request: {e}")))?;
                line.push(b'\n');
                stdin
                    .write_all(&line)
                    .await
                    .map_err(|e| CodexError::Other(format!("write to codex app-server: {e}")))?;
            }
            stdin
                .flush()
                .await
                .map_err(|e| CodexError::Other(format!("write to codex app-server: {e}")))?;
            Ok(())
        }
        .await;

        if let Err(err) = write_res {
            let _ = child.kill().await;
            let _ = child.wait().await;
            return Err(err);
        }

        let response = tokio::time::timeout(self.timeout, await_response(stdout, 2)).await;

        drop(stdin);
        let _ = child.kill().await;
        let _ = child.wait().await;

        match response {
            Ok(res) => res,
            Err(_) => Err(CodexError::Timeout {
                method: method.to_string(),
                timeout: self.timeout,
            }),
        }
    }
}

impl ProviderReader for CodexClient {
    fn name(&self) -> &str {
        "codex"
    }

    fn read(&self) -> BoxFuture<'_, Reading> {
        Box::pin(self.read_usage())
    }
}

impl CodexApi for CodexClient {
    fn read(&self) -> BoxFuture<'_, Reading> {
        Box::pin(self.read_usage())
    }

    fn redeem<'a>(&'a self, credit_id: &'a str) -> BoxFuture<'a, Result<String, CodexError>> {
        let id = credit_id.to_string();
        Box::pin(async move { self.redeem(&id).await })
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RateLimitWindow {
    used_percent: f64,
    window_duration_mins: Option<i64>,
    resets_at: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RateLimitsResult {
    rate_limits: RateLimits,
    rate_limit_reset_credits: Option<ResetCredits>,
}

#[derive(Debug, Deserialize)]
struct RateLimits {
    primary: Option<RateLimitWindow>,
    secondary: Option<RateLimitWindow>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResetCredits {
    #[serde(default)]
    available_count: i64,
    #[serde(default)]
    credits: Vec<RawCredit>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawCredit {
    id: String,
    status: String,
    expires_at: i64,
}

#[derive(Deserialize)]
struct RpcResponse {
    id: Option<i64>,
    #[serde(default)]
    method: String,
    result: Option<serde_json::Value>,
    error: Option<RpcError>,
}

#[derive(Deserialize)]
struct RpcError {
    code: i64,
    message: String,
}

async fn await_response(
    stdout: tokio::process::ChildStdout,
    target_id: i64,
) -> Result<serde_json::Value, CodexError> {
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader
            .read_line(&mut line)
            .await
            .map_err(|e| CodexError::Other(format!("read codex app-server: {e}")))?;
        if n == 0 {
            return Err(CodexError::Other(
                "codex app-server closed without answering".into(),
            ));
        }
        let Ok(msg) = serde_json::from_str::<RpcResponse>(&line) else {
            continue;
        };
        // A message with a method is a notification or a server-to-client
        // request, never the answer, even when its id matches.
        if !msg.method.is_empty() || msg.id != Some(target_id) {
            continue;
        }
        if let Some(err) = msg.error {
            return Err(CodexError::Rpc {
                code: err.code,
                message: err.message,
            });
        }
        return Ok(msg.result.unwrap_or(serde_json::Value::Null));
    }
}

fn weekly_window(
    primary: Option<&RateLimitWindow>,
    secondary: Option<&RateLimitWindow>,
    now: Timestamp,
) -> Window {
    for w in [primary, secondary].into_iter().flatten() {
        if w.window_duration_mins != Some(WEEKLY_WINDOW_MINS) {
            continue;
        }
        let Some(resets_at_sec) = w.resets_at else {
            continue;
        };
        let Ok(resets_at) = Timestamp::from_second(resets_at_sec) else {
            continue;
        };
        return Window {
            quota: QUOTA_WEEKLY.to_string(),
            account: String::new(),
            used_pct: w.used_percent,
            resets_at,
            length: SignedDuration::from_mins(WEEKLY_WINDOW_MINS),
            read_at: now,
            ok: true,
            active: false,
        };
    }
    Window {
        quota: QUOTA_WEEKLY.to_string(),
        account: String::new(),
        used_pct: 0.0,
        resets_at: Timestamp::UNIX_EPOCH,
        length: SignedDuration::ZERO,
        read_at: now,
        ok: false,
        active: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::Instant;

    const FAKE_SERVER_SCRIPT: &str = r#"
while IFS= read -r line; do
  case "$line" in
    *'"id":1'*)
      printf '%s\n' '{"id":1,"result":{"userAgent":"fake"}}'
      printf '%s\n' '{"method":"account/updated","params":{}}'
      ;;
    *'"id":2'*)
      if [ -n "$FAKE_APP_SERVER_LOG" ]; then
        printf '%s\n' "$line" > "$FAKE_APP_SERVER_LOG"
      fi
      case "$FAKE_APP_SERVER" in
        silent)
          exec sleep 60
          ;;
        hooks)
          printf '%s\n' '{"id":2,"method":"notification","params":{}}'
          printf '%s\n' '{"id":2,"result":{"data":[{"hooks":[{"key":"other","currentHash":"wrong"}]},{"hooks":[{"key":"test-key","currentHash":"sha256:expected"},{"key":"empty","currentHash":""}]}]}}'
          ;;
        ratelimits)
          tr -d '\n' < "$FAKE_APP_SERVER_FIXTURE"
          printf '\n'
          ;;
        *)
          printf '{"id":2,"result":{"outcome":"%s"}}\n' "$FAKE_APP_SERVER"
          ;;
      esac
      ;;
  esac
done
"#;

    fn fixed_now() -> Timestamp {
        "2026-12-07T17:30:00Z".parse().unwrap()
    }

    fn fake_client(mode: &str, timeout: Duration) -> (CodexClient, tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("request.json");
        let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("codex-ratelimits.json");

        let mode = mode.to_string();
        let log_clone = log.clone();
        let command: AppServerCommand = Arc::new(move |_| {
            let mut cmd = tokio::process::Command::new("/bin/sh");
            cmd.arg("-c")
                .arg(FAKE_SERVER_SCRIPT)
                .env("FAKE_APP_SERVER", &mode)
                .env("FAKE_APP_SERVER_LOG", &log_clone)
                .env("FAKE_APP_SERVER_FIXTURE", &fixture);
            cmd
        });

        let client = CodexClient::with_command(Vec::new(), timeout, command, Arc::new(fixed_now));
        (client, dir, log)
    }

    #[tokio::test]
    async fn read_maps_window_and_credits() {
        let (c, _dir, _log) = fake_client("ratelimits", Duration::from_secs(10));
        let r = c.read_usage().await;
        assert_eq!(r.status, ReadingStatus::Ok, "err: {}", r.err);
        assert_eq!(r.windows.len(), 1);
        let w = &r.windows[0];
        assert_eq!(w.quota, "weekly");
        assert_eq!(w.used_pct, 100.0);
        assert_eq!(w.length, SignedDuration::from_mins(10080));
        assert_eq!(w.resets_at, Timestamp::from_second(1796887780).unwrap());
        assert!(w.ok);
        assert_eq!(r.available_credits, 2);
        assert_eq!(r.credits.len(), 2);
        let c0 = &r.credits[0];
        assert_eq!(c0.id, "RateLimitResetCredit_fixture1");
        assert_eq!(c0.status, "available");
        assert_eq!(c0.expires_at, Timestamp::from_second(1797115897).unwrap());
    }

    #[tokio::test]
    async fn silent_app_server_times_out_as_failed_read() {
        let (c, _dir, _log) = fake_client("silent", Duration::from_millis(250));
        let start = Instant::now();
        let r = c.read_usage().await;
        assert_eq!(r.status, ReadingStatus::Failed);
        assert!(!r.err.is_empty());
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn redeem_sends_credit_and_idempotency_key() {
        let (c, _dir, log) = fake_client(OUTCOME_RESET, Duration::from_secs(10));
        let out = c.redeem("RateLimitResetCredit_fixture1").await.unwrap();
        assert_eq!(out, OUTCOME_RESET);

        let raw = std::fs::read_to_string(log).unwrap();
        let req: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(req["method"], CONSUME_METHOD);
        assert_eq!(req["params"]["creditId"], "RateLimitResetCredit_fixture1");
        let idem = req["params"]["idempotencyKey"].as_str().unwrap();
        assert_eq!(idem.len(), 36);
    }

    #[test]
    fn weekly_window_picks_the_week_long_window_or_none() {
        let now = fixed_now();
        let reset = (now + SignedDuration::from_hours(62)).as_second();
        let five_hour = RateLimitWindow {
            used_percent: 12.0,
            window_duration_mins: Some(300),
            resets_at: Some((now + SignedDuration::from_hours(1)).as_second()),
        };
        let weekly = RateLimitWindow {
            used_percent: 100.0,
            window_duration_mins: Some(10080),
            resets_at: Some(reset),
        };

        let w = weekly_window(Some(&five_hour), Some(&weekly), now);
        assert!(w.ok);
        assert_eq!(w.used_pct, 100.0);
        assert_eq!(w.length, SignedDuration::from_hours(7 * 24));
        assert_eq!(w.resets_at.as_second(), reset);

        let null_dur = RateLimitWindow {
            used_percent: 100.0,
            window_duration_mins: None,
            resets_at: Some(reset),
        };
        let null_reset = RateLimitWindow {
            used_percent: 100.0,
            window_duration_mins: Some(10080),
            resets_at: None,
        };
        for (name, win) in [
            ("null duration", &null_dur),
            ("null reset", &null_reset),
            ("lone 5-hour primary", &five_hour),
        ] {
            let w = weekly_window(Some(win), None, now);
            assert!(!w.ok, "{name}: should be unmeasured");
        }
    }

    #[tokio::test]
    async fn hook_hash_reads_matching_hooks_list_entry() {
        let (c, _dir, log) = fake_client("hooks", Duration::from_secs(10));
        assert_eq!(c.hook_hash("test-key").await.unwrap(), "sha256:expected");
        assert!(c.hook_hash("absent").await.is_err());
        assert!(c.hook_hash("empty").await.is_err());

        let raw = std::fs::read_to_string(log).unwrap();
        let req: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(req["method"], "hooks/list");
        assert!(req["params"].is_object());
    }
}

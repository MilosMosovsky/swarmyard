//! Reads Codex usage and free reset credits via `codex app-server` JSON-RPC over stdio.

use crate::BoxFuture;
use crate::provider::claude::{FIVE_HOURS, QUOTA_FIVE_HOUR};
use crate::provider::{
    Credit, KillGroup, ProviderReader, QUOTA_WEEKLY, Reading, ReadingStatus, Window,
};
use crate::runner::lockdown::exec_env_removals;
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
const WEEK: SignedDuration = SignedDuration::from_hours(7 * 24);
const LONG: SignedDuration = SignedDuration::from_hours(6 * 24);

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
            // The subscription counts here, as it does for workers.
            for key in exec_env_removals() {
                cmd.env_remove(key);
            }
            cmd.env_remove("OPENAI_BASE_URL");
            cmd
        });
        Self::with_command(
            args,
            Duration::from_secs(90),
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
        match self.read_cli_usage(now).await {
            Ok(reading) => reading,
            Err(err) => Reading {
                provider: self.name().to_string(),
                taken_at: now,
                status: ReadingStatus::Failed,
                err,
                windows: Vec::new(),
                credits: Vec::new(),
                available_credits: 0,
                newer_err: String::new(),
                login: String::new(),
                plan: String::new(),
            },
        }
    }

    async fn read_cli_usage(&self, now: Timestamp) -> Result<Reading, String> {
        let raw = self
            .call(READ_METHOD, None)
            .await
            .map_err(|e| e.to_string())?;

        let res: RateLimitsResult =
            serde_json::from_value(raw).map_err(|e| format!("parse rate limits: {e}"))?;

        build_reading(self.name(), res, now)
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
            .process_group(0)
            .kill_on_drop(true);

        let mut child = cmd.spawn()?;
        // After `child`, so that it is dropped first: the group dies while its
        // leader is not collected, and its number cannot belong to anyone else.
        let pid = child
            .id()
            .ok_or_else(|| CodexError::Other("missing child pid".into()))?;
        let mut group = KillGroup::new(pid as i32);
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
            group.kill_now();
            let _ = child.kill().await;
            let _ = child.wait().await;
            return Err(err);
        }

        let response = tokio::time::timeout(self.timeout, await_response(stdout, 2)).await;

        drop(stdin);
        group.kill_now();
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
    /// Whether the plan itself still allows use, without paid credits.
    ordinary_usage_allowed: Option<bool>,
    rate_limits: RateLimits,
    rate_limit_reset_credits: Option<ResetCredits>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RateLimits {
    primary: Option<RateLimitWindow>,
    secondary: Option<RateLimitWindow>,
    rate_limit_reached_type: Option<serde_json::Value>,
    plan_type: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResetCredits {
    #[serde(default, deserialize_with = "null_as_default")]
    available_count: i64,
    #[serde(default, deserialize_with = "null_as_default")]
    credits: Vec<RawCredit>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawCredit {
    id: String,
    status: String,
    expires_at: i64,
}

fn null_as_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

fn build_reading(provider: &str, res: RateLimitsResult, now: Timestamp) -> Result<Reading, String> {
    if res.rate_limits.primary.is_none() && res.rate_limits.secondary.is_none() {
        return Err("rate limits carry no window".to_string());
    }

    let windows = windows(&res, now);
    let plan = res.rate_limits.plan_type.clone().unwrap_or_default();
    if !windows.iter().any(|w| w.ok) {
        let sent = [&res.rate_limits.primary, &res.rate_limits.secondary];
        let sent: Vec<String> = (sent.into_iter().flatten())
            .map(|w| match w.window_duration_mins {
                Some(mins) => format!("{}% of {mins} minutes", w.used_percent),
                None => format!("{}% of an unnamed time", w.used_percent),
            })
            .collect();
        return Err(format!(
            "Codex names no limit that Swarmyard knows ({})",
            sent.join(", ")
        ));
    }

    let mut available_credits = 0;
    let mut credits = Vec::new();
    if let Some(rc) = res.rate_limit_reset_credits {
        available_credits = rc.available_count;
        for cr in rc.credits {
            if let Ok(expires_at) = Timestamp::from_second(cr.expires_at) {
                credits.push(Credit {
                    id: cr.id,
                    status: cr.status,
                    expires_at,
                });
            }
        }
    }

    Ok(Reading {
        provider: provider.to_string(),
        taken_at: now,
        status: ReadingStatus::Ok,
        err: String::new(),
        windows,
        credits,
        available_credits,
        newer_err: String::new(),
        login: String::new(),
        plan,
    })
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

/// The long window, a week on most plans and a month on others, and the short one
/// when there is one.
fn windows(answer: &RateLimitsResult, now: Timestamp) -> Vec<Window> {
    let limits = &answer.rate_limits;
    let window = |quota: &str, w: &RateLimitWindow, length: SignedDuration| {
        let reset = w.resets_at.and_then(|at| Timestamp::from_second(at).ok());
        // A window that nobody has used yet has no end: it starts with the first use.
        let unused = || (w.used_percent <= 0.0).then(|| now.checked_add(length).ok());
        match reset.or_else(|| unused().flatten()) {
            Some(resets_at) => Window {
                used_pct: w.used_percent,
                resets_at,
                ok: true,
                ..unmeasured(quota, length, now)
            },
            None => unmeasured(quota, length, now),
        }
    };
    let sent: Vec<_> = [&limits.primary, &limits.secondary]
        .into_iter()
        .flatten()
        .filter_map(|w| Some((w, SignedDuration::from_mins(w.window_duration_mins?))))
        .collect();
    let long = (sent.iter())
        .filter(|(_, length)| *length >= LONG)
        .max_by_key(|(_, length)| *length);
    let short = sent.iter().find(|(_, length)| *length == FIVE_HOURS);
    let mut out = vec![match long {
        Some((w, length)) => window(QUOTA_WEEKLY, w, *length),
        None => unmeasured(QUOTA_WEEKLY, WEEK, now),
    }];
    out.extend(short.map(|(w, length)| window(QUOTA_FIVE_HOUR, w, *length)));
    // Codex may refuse before the number is at 100, or go on with paid credits.
    if limits.rate_limit_reached_type.is_some() || answer.ordinary_usage_allowed == Some(false) {
        let fullest =
            (out.iter_mut().filter(|w| w.ok)).max_by(|a, b| a.used_pct.total_cmp(&b.used_pct));
        if let Some(w) = fullest {
            w.used_pct = w.used_pct.max(100.0);
        }
    }
    out
}

fn unmeasured(quota: &str, length: SignedDuration, now: Timestamp) -> Window {
    Window {
        quota: quota.to_string(),
        account: String::new(),
        used_pct: 0.0,
        resets_at: Timestamp::UNIX_EPOCH,
        length,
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
        close)
          exit 0
          ;;
        auth-required)
          printf '%s\n' '{"id":2,"error":{"code":-32600,"message":"ChatGPT authentication required to read rate limits"}}'
          ;;
        rpc-error)
          printf '%s\n' '{"id":2,"error":{"code":-32603,"message":"internal error"}}'
          ;;
        null-credits)
          printf '%s\n' '{"id":2,"result":{"rateLimits":{"primary":{"usedPercent":25,"windowDurationMins":10080,"resetsAt":1796887780},"secondary":{"usedPercent":10,"windowDurationMins":300,"resetsAt":1796675400},"planType":"pro"},"rateLimitResetCredits":{"availableCount":0,"credits":null}}}'
          ;;
        null-credits-and-count)
          printf '%s\n' '{"id":2,"result":{"rateLimits":{"primary":{"usedPercent":25,"windowDurationMins":10080,"resetsAt":1796887780},"planType":"plus"},"rateLimitResetCredits":{"availableCount":null,"credits":null}}}'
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
    async fn null_reset_credits_list_counts_as_empty() {
        for (mode, expected_plan) in [("null-credits", "pro"), ("null-credits-and-count", "plus")] {
            let (c, _dir, _log) = fake_client(mode, Duration::from_secs(10));
            let r = c.read_usage().await;
            assert_eq!(r.status, ReadingStatus::Ok, "mode={mode} err={}", r.err);
            assert_eq!(r.plan, expected_plan);
            assert_eq!(r.available_credits, 0);
            assert!(r.credits.is_empty());
            assert_eq!(r.windows[0].quota, QUOTA_WEEKLY);
            assert_eq!(r.windows[0].used_pct, 25.0);
        }
    }

    #[test]
    fn a_plan_may_have_a_month_and_a_window_that_has_not_started() {
        let read = |limits: &str| {
            let answer = format!(r#"{{"rateLimits":{limits}}}"#);
            windows(&serde_json::from_str(&answer).unwrap(), fixed_now())
        };
        let month = read(
            r#"{"primary":{"usedPercent":12,"windowDurationMins":43200,"resetsAt":1797890536}}"#,
        );
        assert_eq!((month.len(), month[0].ok), (1, true));
        assert_eq!(month[0].quota, QUOTA_WEEKLY);
        assert_eq!(month[0].length, SignedDuration::from_hours(30 * 24));

        let unused = read(r#"{"primary":{"usedPercent":0,"windowDurationMins":10080}}"#);
        assert!(unused[0].ok);
        assert_eq!(unused[0].resets_at, fixed_now() + WEEK);

        let used = read(r#"{"primary":{"usedPercent":5,"windowDurationMins":10080}}"#);
        assert!(!used[0].ok, "used, but nobody knows until when");
        assert!(
            !read(r#"{"primary":{"usedPercent":5,"windowDurationMins":60,"resetsAt":1797890536}}"#)
                [0]
            .ok
        );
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
    fn windows_are_known_by_their_length() {
        let now = fixed_now();
        let (soon, later) = (now.as_second() + 3600, now.as_second() + 62 * 3600);
        let read = |answer: serde_json::Value| {
            let windows = windows(&serde_json::from_value(answer).unwrap(), now);
            let mut seen = Vec::new();
            for w in windows {
                seen.push((w.quota, w.ok, w.used_pct, w.resets_at.as_second()));
            }
            seen
        };
        let window = |used, minutes: Option<i64>, reset: Option<i64>| serde_json::json!({"usedPercent": used, "windowDurationMins": minutes, "resetsAt": reset});
        let weekly = |used, reset| (QUOTA_WEEKLY.to_string(), true, used, reset);
        let short = |used, reset| (QUOTA_FIVE_HOUR.to_string(), true, used, reset);
        let unknown = |quota: &str| (quota.to_string(), false, 0.0, 0);

        let (five, week) = (
            window(12, Some(300), Some(soon)),
            window(40, Some(10080), Some(later)),
        );
        let both = serde_json::json!({"rateLimits": {"primary": five, "secondary": week}});
        assert_eq!(read(both), [weekly(40.0, later), short(12.0, soon)]);
        // Not every plan has the short one, and its place says nothing.
        let one = serde_json::json!({"rateLimits": {"primary": week, "secondary": null}});
        assert_eq!(read(one), [weekly(40.0, later)]);
        let alone = serde_json::json!({"rateLimits": {"primary": five}});
        assert_eq!(read(alone), [unknown(QUOTA_WEEKLY), short(12.0, soon)]);

        // One that is there but says too little is unknown, not free.
        for (primary, quotas) in [
            (window(100, None, Some(later)), vec![QUOTA_WEEKLY]),
            (window(100, Some(10080), None), vec![QUOTA_WEEKLY]),
            (
                window(100, Some(300), None),
                vec![QUOTA_WEEKLY, QUOTA_FIVE_HOUR],
            ),
        ] {
            let got = read(serde_json::json!({"rateLimits": {"primary": primary}}));
            let want: Vec<_> = quotas.into_iter().map(unknown).collect();
            assert_eq!(got, want);
        }

        // Codex says that a limit is reached before the number says so.
        for (reached, allowed) in [
            (serde_json::json!("rate_limit_reached"), None),
            (serde_json::Value::Null, Some(false)),
        ] {
            let full = window(98, Some(300), Some(soon));
            let answer = serde_json::json!({
                "ordinaryUsageAllowed": allowed,
                "rateLimits": {"primary": full, "secondary": week, "rateLimitReachedType": reached},
            });
            assert_eq!(read(answer), [weekly(40.0, later), short(100.0, soon)]);
        }
    }

    #[tokio::test]
    async fn failing_cli_returns_failed_reading_with_cli_reason_and_keeps_last_good_reading() {
        let mut guard = crate::runner::test_support::ProcessGuard::acquire();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = format!("http://{}", listener.local_addr().unwrap());
        guard.set_env("HTTPS_PROXY", &proxy);
        guard.set_env("HTTP_PROXY", &proxy);

        let store = crate::store::Store::open_memory().unwrap();
        let (ok_client, _ok_dir, _ok_log) = fake_client("null-credits", Duration::from_secs(10));
        let good = ok_client.read_usage().await;
        assert_eq!(good.status, ReadingStatus::Ok);
        store.save_reading(&good).unwrap();

        for (mode, expected) in [
            ("close", "codex app-server closed without answering"),
            ("rpc-error", "codex app-server error -32603: internal error"),
            (
                "auth-required",
                "codex app-server error -32600: ChatGPT authentication required to read rate limits",
            ),
        ] {
            let (mut c, dir, _log) = fake_client(mode, Duration::from_secs(10));
            // Even if an auth.json sits in CODEX_HOME, Swarmyard never reads it or makes a request.
            guard.set_env("CODEX_HOME", dir.path());
            std::fs::write(
                dir.path().join("auth.json"),
                r#"{"auth_mode":"chatgpt","tokens":{"access_token":"unused-token"}}"#,
            )
            .unwrap();
            let later = fixed_now() + SignedDuration::from_mins(15);
            c.now = Arc::new(move || later);

            let r = c.read_usage().await;
            assert_eq!(r.status, ReadingStatus::Failed, "mode={mode}");
            assert_eq!(r.err, expected, "mode={mode}");
            assert!(r.windows.is_empty(), "mode={mode}");
            assert!(r.login.is_empty(), "mode={mode}");
            assert!(
                tokio::time::timeout(Duration::from_millis(50), listener.accept())
                    .await
                    .is_err(),
                "mode={mode}: failing Codex CLI must not trigger any HTTP request"
            );

            store.save_reading(&r).unwrap();
            let latest = store.view(|tx| tx.latest_readings()).unwrap();
            let kept = &latest["codex"];
            assert_eq!(kept.status, ReadingStatus::Ok, "mode={mode}");
            assert_eq!(kept.taken_at, good.taken_at, "mode={mode}");
            assert_eq!(kept.windows[0].used_pct, 25.0, "mode={mode}");
            assert_eq!(kept.newer_err, expected, "mode={mode}");
        }
    }

    #[tokio::test]
    async fn redeem_fails_when_cli_fails() {
        let (c, _dir, _log) = fake_client("close", Duration::from_secs(10));
        assert!(c.redeem("RateLimitResetCredit_fixture1").await.is_err());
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

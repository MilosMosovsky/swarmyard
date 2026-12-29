//! Reads Grok subscription usage with the billing queries of `grok agent stdio` (ACP).
//! It only asks: no session, no prompt, and no credential of Grok is opened here.
//! CLI-only: xAI documents no raw subscription usage endpoint, and public sources do not
//! confirm the `auth.json` token layout, required headers, response shape, or team/API-key check.

use crate::BoxFuture;
use crate::provider::{ProviderReader, QUOTA_WEEKLY, Reading, ReadingStatus, Window};
use jiff::{SignedDuration, Timestamp};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::io::ErrorKind;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Take};
use tokio::process::{ChildStdin, ChildStdout, Command};

const ARGS: [&str; 9] = [
    "--no-auto-update",
    "--no-subagents",
    "--no-memory",
    "--sandbox",
    "read-only",
    "--permission-mode",
    "default",
    "agent",
    "stdio",
];
/// All that Grok gets of our environment. An API key in it would change the account.
const ENV: [&str; 6] = ["PATH", "HOME", "USER", "LANG", "TMPDIR", "GROK_HOME"];
/// For the start of Grok and all answers together.
const TIMEOUT: Duration = Duration::from_secs(15);
const MAX_LINE: u64 = 256 * 1024;
const MAX_OUTPUT: u64 = 1024 * 1024;
pub(crate) const AUTH_INFO: &str = "_x.ai/auth/info";
// Failed readings persist their message, including in the store's newer_err.
const SIGNED_IN: &str = "Grok is signed in. ";
const METHOD_NOT_FOUND: i64 = -32601;
const WEEK: SignedDuration = SignedDuration::from_hours(7 * 24);
const MONTH: SignedDuration = SignedDuration::from_hours(30 * 24);

/// The messages end up in readings, so none of them quotes what Grok sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
enum GrokError {
    #[error("the grok CLI is not installed")]
    Missing,
    #[error("could not start grok")]
    Start,
    #[error("grok did not answer in time")]
    Timeout,
    #[error("grok closed without answering")]
    Closed,
    #[error("grok sent too much data")]
    TooLarge,
    #[error("grok refused the usage query")]
    Refused,
    #[error("this grok version has no usage query that Swarmyard knows")]
    Unsupported,
    #[error("Grok is not signed in. Sign in to a personal plan in the Grok CLI to see usage")]
    Account,
    #[error("Grok is managed by your team. Its quota cannot be read")]
    Team,
    #[error("Swarmyard cannot run Grok with an API key. Sign in to a subscription in the Grok CLI")]
    ApiKey,
    #[error("grok sent an answer that Swarmyard cannot read")]
    Malformed,
    #[error("Grok has not reported usage for this period yet")]
    Unmeasured,
    #[error("grok sent a usage period that is already over")]
    Expired,
}

type GrokCommand = Arc<dyn Fn() -> Command + Send + Sync>;

pub struct GrokReader {
    command: GrokCommand,
    timeout: Duration,
    now: Arc<dyn Fn() -> Timestamp + Send + Sync>,
}

impl GrokReader {
    pub fn new() -> Self {
        Self::with_command(Arc::new(grok_command), TIMEOUT, Arc::new(Timestamp::now))
    }

    fn with_command(
        command: GrokCommand,
        timeout: Duration,
        now: Arc<dyn Fn() -> Timestamp + Send + Sync>,
    ) -> Self {
        Self {
            command,
            timeout,
            now,
        }
    }

    async fn read_usage(&self) -> Reading {
        let now = (self.now)();
        let mut out = Reading {
            provider: self.name().to_string(),
            taken_at: now,
            status: ReadingStatus::Failed,
            err: String::new(),
            windows: Vec::new(),
            credits: Vec::new(),
            available_credits: 0,
            plan: String::new(),
            newer_err: String::new(),
            login: String::new(),
        };
        let mut signed_in = false;
        match self.ask(now, &mut signed_in).await {
            Ok(usage) => {
                out.status = ReadingStatus::Ok;
                out.windows = vec![usage.window];
                out.plan = usage.plan;
            }
            Err(e) => {
                // Unavailable also prevents the store from using a previous
                // subscription reading for an account now billed by API key.
                if matches!(e, GrokError::Missing | GrokError::ApiKey) {
                    out.status = ReadingStatus::Unavailable;
                }
                if signed_in {
                    out.err.push_str(SIGNED_IN);
                }
                out.err.push_str(&e.to_string());
            }
        }
        out
    }

    /// One Grok process for all questions, gone when this returns or is dropped.
    async fn ask(&self, now: Timestamp, signed_in: &mut bool) -> Result<Usage, GrokError> {
        let mut cmd = (self.command)();
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0)
            .kill_on_drop(true);
        let mut child = cmd.spawn().map_err(|e| match e.kind() {
            ErrorKind::NotFound => GrokError::Missing,
            _ => GrokError::Start,
        })?;
        // After `child`, so that it is dropped first: the group dies while its
        // leader is not collected, and its number cannot belong to anyone else.
        let group = KillGroup(child.id().ok_or(GrokError::Start)? as i32);
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(GrokError::Start);
        };
        let mut rpc = Rpc {
            stdin,
            stdout: BufReader::new(stdout.take(MAX_OUTPUT)),
            last_id: 0,
        };

        let answer = tokio::time::timeout(self.timeout, async {
            rpc.call("initialize", initialize_params()).await?;
            account(&rpc.call(AUTH_INFO, json!({})).await?)?;
            *signed_in = true;
            rpc.usage(now).await
        })
        .await;

        drop(rpc);
        drop(group);
        let _ = child.start_kill();
        let _ = child.wait().await;
        answer.unwrap_or(Err(GrokError::Timeout))
    }
}

impl Default for GrokReader {
    fn default() -> Self {
        Self::new()
    }
}

impl ProviderReader for GrokReader {
    fn name(&self) -> &str {
        super::GROK
    }

    fn read(&self) -> BoxFuture<'_, Reading> {
        Box::pin(self.read_usage())
    }
}

fn grok_command() -> Command {
    let mut cmd = Command::new(super::GROK);
    cmd.args(ARGS);
    isolate(&mut cmd);
    cmd
}

/// No project and no inherited variables but the ones in `ENV`.
fn isolate(cmd: &mut Command) {
    cmd.current_dir("/").env_clear();
    cmd.envs(
        ENV.iter()
            .filter_map(|key| Some((key, std::env::var_os(key)?))),
    );
}

/// Grok may start helpers of its own; they end with it.
struct KillGroup(i32);

impl Drop for KillGroup {
    fn drop(&mut self) {
        // SAFETY: a plain signal to a group whose leader is not collected yet.
        unsafe { libc::kill(-self.0, libc::SIGKILL) };
    }
}

struct Rpc {
    stdin: ChildStdin,
    stdout: BufReader<Take<ChildStdout>>,
    last_id: u64,
}

#[derive(Deserialize)]
struct Message {
    id: Option<Value>,
    method: Option<Value>,
    result: Option<Value>,
    error: Option<MessageError>,
}

#[derive(Deserialize)]
struct MessageError {
    code: i64,
}

/// Both the usage query and the worker leave tool execution to Grok.
pub(crate) fn initialize_params() -> Value {
    json!({
        "protocolVersion": 1,
        "clientCapabilities": {},
        "clientInfo": {"name": crate::APP_NAME, "version": "1"},
    })
}

impl Rpc {
    async fn usage(&mut self, now: Timestamp) -> Result<Usage, GrokError> {
        match self.call("_x.ai/billing", json!({})).await {
            Ok(result) => parse::<Billing>(result)?.usage(now),
            Err(GrokError::Unsupported) => {
                let result = self.call("_x.ai/account/usage", json!({})).await?;
                parse::<AccountUsage>(result)?.usage(now)
            }
            Err(e) => Err(e),
        }
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value, GrokError> {
        self.last_id += 1;
        let id = Value::from(self.last_id);
        let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let line = format!("{request}\n");
        self.stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|_| GrokError::Closed)?;
        self.stdin.flush().await.map_err(|_| GrokError::Closed)?;

        loop {
            let line = self.line().await?;
            let Ok(msg) = serde_json::from_slice::<Message>(&line) else {
                continue;
            };
            // A message with a method is a notification or a request of Grok's,
            // never the answer, even when its id matches.
            if msg.method.is_some() || msg.id.as_ref() != Some(&id) {
                continue;
            }
            return match msg.error {
                Some(e) if e.code == METHOD_NOT_FOUND => Err(GrokError::Unsupported),
                Some(_) => Err(GrokError::Refused),
                None => msg.result.ok_or(GrokError::Malformed),
            };
        }
    }

    async fn line(&mut self) -> Result<Vec<u8>, GrokError> {
        let mut line = Vec::new();
        (&mut self.stdout)
            .take(MAX_LINE + 1)
            .read_until(b'\n', &mut line)
            .await
            .map_err(|_| GrokError::Closed)?;
        if line.ends_with(b"\n") {
            return Ok(line);
        }
        let cut = line.len() as u64 > MAX_LINE || self.stdout.get_ref().limit() == 0;
        Err(if cut {
            GrokError::TooLarge
        } else {
            GrokError::Closed
        })
    }
}

fn parse<T: DeserializeOwned>(result: Value) -> Result<T, GrokError> {
    serde_json::from_value(result).map_err(|_| GrokError::Malformed)
}

/// Check the method first, even when the principal also belongs to a team.
fn account(info: &Value) -> Result<(), GrokError> {
    match info["methodId"].as_str() {
        Some("xai.api_key") => return Err(GrokError::ApiKey),
        Some("cached_token") => {}
        _ => return Err(GrokError::Account),
    }
    match info["principalType"].as_str() {
        Some("User") if info["teamName"].is_null() => Ok(()),
        Some("Team" | "User") => Err(GrokError::Team),
        _ => Err(GrokError::Account),
    }
}

/// A team can run a named task even though it has no personal usage window.
pub(crate) fn check_worker_account(info: &Value) -> Result<(), String> {
    match account(info) {
        Ok(()) | Err(GrokError::Team) => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

fn last_error(reading: &Reading) -> Option<&str> {
    if !reading.newer_err.is_empty() {
        Some(&reading.newer_err)
    } else if reading.status == ReadingStatus::Ok {
        None
    } else {
        Some(&reading.err)
    }
}

pub(crate) fn signed_in(reading: &Reading) -> bool {
    last_error(reading)
        .is_none_or(|err| err.starts_with(SIGNED_IN) || err == GrokError::Team.to_string())
}

/// Why no task can run, also not one the user asked for by name. A check that only
/// failed says nothing about the account.
pub(crate) fn cannot_run(reading: &Reading) -> Option<&str> {
    let known = [GrokError::Missing, GrokError::Account, GrokError::ApiKey];
    last_error(reading).filter(|err| known.iter().any(|e| e.to_string() == *err))
}

struct Usage {
    window: Window,
    plan: String,
}

/// The answer of `_x.ai/billing`.
#[derive(Deserialize)]
struct Billing {
    config: BillingConfig,
    /// Spelled like this by Grok, unlike the fields of `config`.
    subscription_tier: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BillingConfig {
    credit_usage_percent: Option<f64>,
    // Earlier billing responses give consumed and included credits in cents.
    used: Option<Cents>,
    monthly_limit: Option<Cents>,
    current_period: Period,
}

#[derive(Deserialize)]
struct Cents {
    val: f64,
}

#[derive(Deserialize)]
struct Period {
    #[serde(rename = "type", alias = "periodType")]
    kind: String,
    start: Timestamp,
    end: Timestamp,
}

impl Billing {
    fn usage(self, now: Timestamp) -> Result<Usage, GrokError> {
        let period = self.config.current_period;
        let known = matches!(
            period.kind.as_str(),
            "USAGE_PERIOD_TYPE_WEEKLY" | "USAGE_PERIOD_TYPE_MONTHLY"
        );
        if !known || period.start > now || period.end <= period.start {
            return Err(GrokError::Malformed);
        }
        let length = period.end.duration_since(period.start);
        let used = match (
            self.config.credit_usage_percent,
            self.config.used,
            self.config.monthly_limit,
        ) {
            (Some(pct), _, _) => pct,
            (None, Some(used), Some(limit)) if limit.val > 0.0 && used.val >= 0.0 => {
                (100.0 * used.val / limit.val).min(100.0)
            }
            _ => return Err(GrokError::Unmeasured),
        };
        Ok(Usage {
            window: window(used, period.end, length, now)?,
            plan: self.subscription_tier.unwrap_or_default(),
        })
    }
}

/// The answer of `_x.ai/account/usage`, for a Grok without the billing query.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AccountUsage {
    kind: String,
    used_percent: f64,
    period: String,
    resets_at_ms: i64,
}

impl AccountUsage {
    fn usage(self, now: Timestamp) -> Result<Usage, GrokError> {
        if self.kind != "planUsage" {
            return Err(GrokError::Unsupported);
        }
        let length = match self.period.as_str() {
            "weekly" => WEEK,
            "monthly" => MONTH,
            _ => return Err(GrokError::Malformed),
        };
        let resets_at =
            Timestamp::from_millisecond(self.resets_at_ms).map_err(|_| GrokError::Malformed)?;
        Ok(Usage {
            window: window(self.used_percent, resets_at, length, now)?,
            plan: String::new(),
        })
    }
}

/// A month is recorded under the weekly name too: it is the main quota.
fn window(
    used_pct: f64,
    resets_at: Timestamp,
    length: SignedDuration,
    now: Timestamp,
) -> Result<Window, GrokError> {
    if !(0.0..=100.0).contains(&used_pct) {
        return Err(GrokError::Malformed);
    }
    if resets_at <= now {
        return Err(GrokError::Expired);
    }
    Ok(Window {
        quota: QUOTA_WEEKLY.to_string(),
        account: String::new(),
        used_pct,
        resets_at,
        length,
        read_at: now,
        ok: true,
        active: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    /// Logs each request and answers it with the variable of its method.
    const FAKE_GROK: &str = r#"
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$LOG"
  case "$line" in
    *'"method":"initialize"'*) reply=$INIT ;;
    *'"method":"_x.ai/auth/info"'*) reply=$AUTH ;;
    *'"method":"_x.ai/billing"'*) reply=$BILLING ;;
    *'"method":"_x.ai/account/usage"'*) reply=$ACCOUNT ;;
    *) reply=exit ;;
  esac
  case "$reply" in
    exit) exit 0 ;;
    huge) head -c 300000 /dev/zero | tr '\0' x; echo ;;
    flood) exec yes '{"jsonrpc":"2.0","method":"noise"}' ;;
    helper) sleep 60 >/dev/null 2>&1 & echo $! > "$LOG.helper" ;;
    *) printf '%s\n' "$reply" ;;
  esac
done
"#;

    #[derive(Clone)]
    struct Replies {
        auth: String,
        billing: String,
        account: String,
    }

    fn fixed_now() -> Timestamp {
        "2026-12-04T12:00:00Z".parse().unwrap()
    }

    fn at(time: &str) -> Timestamp {
        time.parse().unwrap()
    }

    fn answer(id: u64, result: Value) -> String {
        json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string()
    }

    fn refusal(id: u64, code: i64) -> String {
        let error = json!({"code": code, "message": "secret person@example.com"});
        json!({"jsonrpc": "2.0", "id": id, "error": error}).to_string()
    }

    fn signed_in() -> Value {
        json!({
            "methodId": "cached_token",
            "principalType": "User",
            "teamName": null,
            "email": "person@example.com",
        })
    }

    fn billing() -> Value {
        json!({
            "config": {
                "creditUsagePercent": 12.5,
                "currentPeriod": {
                    "type": "USAGE_PERIOD_TYPE_WEEKLY",
                    "start": "2026-12-01T10:00:00Z",
                    "end": "2026-12-08T10:00:00Z",
                },
            },
            "subscription_tier": "SuperGrok",
        })
    }

    fn account_usage() -> Value {
        json!({
            "kind": "planUsage",
            "usedPercent": 20,
            "period": "weekly",
            "resetsAtMs": at("2026-12-08T10:00:00Z").as_millisecond(),
        })
    }

    fn good() -> Replies {
        Replies {
            auth: answer(2, signed_in()),
            billing: answer(3, billing()),
            account: answer(4, account_usage()),
        }
    }

    fn reader(replies: Replies, timeout: Duration) -> (GrokReader, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let command: GrokCommand = Arc::new(move || {
            let mut cmd = Command::new("/bin/sh");
            cmd.env("PATH", "/usr/bin:/bin")
                .arg("-c")
                .arg(FAKE_GROK)
                .env("LOG", &log)
                .env("INIT", answer(1, json!({"protocolVersion": 1})))
                .env("AUTH", &replies.auth)
                .env("BILLING", &replies.billing)
                .env("ACCOUNT", &replies.account);
            cmd
        });
        let reader = GrokReader::with_command(command, timeout, Arc::new(fixed_now));
        (reader, dir)
    }

    /// The reading, and the methods that Grok was asked for.
    async fn read_within(replies: Replies, timeout: Duration) -> (Reading, Vec<String>) {
        let (reader, dir) = reader(replies, timeout);
        let reading = reader.read_usage().await;
        let log = std::fs::read_to_string(dir.path().join("log")).unwrap_or_default();
        let methods = log
            .lines()
            .map(|line| {
                let request: Value = serde_json::from_str(line).unwrap();
                assert_eq!(request["jsonrpc"], "2.0");
                request["method"].as_str().unwrap().to_string()
            })
            .collect();
        (reading, methods)
    }

    async fn read(replies: Replies) -> (Reading, Vec<String>) {
        read_within(replies, Duration::from_secs(10)).await
    }

    fn assert_fails(reading: &Reading, error: GrokError) {
        assert_eq!(reading.status, ReadingStatus::Failed);
        let message = if matches!(error, GrokError::Team | GrokError::Account) {
            error.to_string()
        } else {
            format!("{SIGNED_IN}{error}")
        };
        assert_eq!(reading.err, message);
        assert!(reading.windows.is_empty() && reading.plan.is_empty());
    }

    const BILLING_PATH: [&str; 3] = ["initialize", "_x.ai/auth/info", "_x.ai/billing"];

    #[tokio::test]
    async fn billing_gives_the_week_and_the_plan() {
        let (r, methods) = read(good()).await;
        assert_eq!(r.status, ReadingStatus::Ok, "err: {}", r.err);
        assert_eq!(methods, BILLING_PATH);
        assert_eq!(
            (r.provider.as_str(), r.plan.as_str()),
            ("grok", "SuperGrok")
        );
        assert_eq!(r.windows.len(), 1);
        let w = &r.windows[0];
        assert_eq!(w.quota, QUOTA_WEEKLY);
        assert_eq!(w.used_pct, 12.5);
        assert_eq!(w.resets_at, at("2026-12-08T10:00:00Z"));
        assert_eq!(w.length, WEEK);
        assert_eq!(w.read_at, fixed_now());
        assert!(w.ok);
    }

    #[tokio::test]
    async fn a_month_is_as_long_as_it_says() {
        let mut result = billing();
        result["config"]["currentPeriod"] = json!({
            "type": "USAGE_PERIOD_TYPE_MONTHLY",
            "start": "2026-12-01T00:00:00Z",
            "end": "2027-01-01T00:00:00Z",
        });
        let replies = Replies {
            billing: answer(3, result),
            ..good()
        };
        let (r, _) = read(replies).await;
        assert_eq!(r.status, ReadingStatus::Ok, "err: {}", r.err);
        assert_eq!(r.windows[0].length, SignedDuration::from_hours(31 * 24));
    }

    #[tokio::test]
    async fn notifications_and_requests_of_grok_are_not_the_answer() {
        let noise = [
            "not json".to_string(),
            json!({"jsonrpc": "2.0", "method": "session/update", "params": {}}).to_string(),
            json!({"jsonrpc": "2.0", "id": 3, "method": "fs/read", "params": {}}).to_string(),
            answer(99, json!({})),
            answer(3, billing()),
        ];
        let replies = Replies {
            billing: noise.join("\n"),
            ..good()
        };
        let (r, methods) = read(replies).await;
        assert_eq!(r.status, ReadingStatus::Ok, "err: {}", r.err);
        assert_eq!(methods, BILLING_PATH);
    }

    #[tokio::test]
    async fn without_the_billing_method_the_account_usage_counts() {
        for (period, length) in [("weekly", WEEK), ("monthly", MONTH)] {
            let mut result = account_usage();
            result["period"] = json!(period);
            let replies = Replies {
                billing: refusal(3, METHOD_NOT_FOUND),
                account: answer(4, result),
                ..good()
            };
            let (r, methods) = read(replies).await;
            assert_eq!(r.status, ReadingStatus::Ok, "err: {}", r.err);
            assert_eq!(methods[3], "_x.ai/account/usage");
            let w = &r.windows[0];
            assert_eq!((w.used_pct, w.length), (20.0, length));
            assert_eq!(w.resets_at, at("2026-12-08T10:00:00Z"));
            assert!(r.plan.is_empty());
        }
    }

    #[tokio::test]
    async fn other_refusals_have_no_fallback_and_quote_nothing() {
        let replies = Replies {
            billing: refusal(3, -32603),
            ..good()
        };
        let (r, methods) = read(replies).await;
        assert_fails(&r, GrokError::Refused);
        assert!(super::signed_in(&r));
        assert_eq!(methods, BILLING_PATH);

        let (r, _) = read(Replies {
            auth: refusal(2, -32603),
            ..good()
        })
        .await;
        assert!(!super::signed_in(&r));
        assert_eq!(r.err, GrokError::Refused.to_string());

        let replies = Replies {
            billing: refusal(3, METHOD_NOT_FOUND),
            account: refusal(4, METHOD_NOT_FOUND),
            ..good()
        };
        let (r, _) = read(replies).await;
        assert_fails(&r, GrokError::Unsupported);
    }

    #[tokio::test]
    async fn only_an_individual_plan_is_asked_about_billing() {
        for (field, value, error) in [
            ("methodId", json!("xai.api_key"), GrokError::ApiKey),
            ("methodId", Value::Null, GrokError::Account),
            ("principalType", json!("Team"), GrokError::Team),
            ("principalType", Value::Null, GrokError::Account),
            ("teamName", json!("Example Team"), GrokError::Team),
        ] {
            let mut auth = signed_in();
            auth[field] = value;
            let team = error == GrokError::Team;
            assert_eq!(check_worker_account(&auth).is_ok(), team);
            let replies = Replies {
                auth: answer(2, auth),
                ..good()
            };
            let (r, methods) = read(replies).await;
            assert_eq!(super::signed_in(&r), team);
            if error == GrokError::ApiKey {
                assert_eq!(r.status, ReadingStatus::Unavailable);
                assert!(r.err.contains("API key"));
            } else {
                assert_fails(&r, error);
            }
            assert_eq!(methods, ["initialize", "_x.ai/auth/info"]);
        }
    }

    #[test]
    fn missing_usage_is_not_a_zero_and_older_credit_amounts_can_supply_it() {
        let mut value = billing();
        value["config"]
            .as_object_mut()
            .unwrap()
            .remove("creditUsagePercent");
        let percent = |v| {
            parse::<Billing>(v)
                .and_then(|b| b.usage(fixed_now()))
                .map(|u| u.window.used_pct)
        };
        assert_eq!(percent(value.clone()), Err(GrokError::Unmeasured));
        value["config"]["monthlyLimit"] = json!({"val": 200});
        value["config"]["used"] = json!({"val": 64});
        assert_eq!(percent(value.clone()), Ok(32.0));
        value["config"]["monthlyLimit"]["val"] = json!(0);
        assert_eq!(percent(value), Err(GrokError::Unmeasured));
    }

    #[test]
    fn invalid_and_expired_billing_is_refused() {
        let check = |path: &str, value: Value| {
            let mut result = billing();
            *result.pointer_mut(path).unwrap() = value;
            parse::<Billing>(result)
                .and_then(|b| b.usage(fixed_now()))
                .map(|u| u.window.used_pct)
        };
        let percent = "/config/creditUsagePercent";
        assert_eq!(check(percent, json!(0)), Ok(0.0));
        assert_eq!(check(percent, json!(100)), Ok(100.0));
        for (path, value) in [
            (percent, json!(-0.1)),
            (percent, json!(100.1)),
            (percent, json!("12")),
            ("/config/currentPeriod/start", json!("2026-12-05T12:00:00Z")),
            (
                "/config/currentPeriod/type",
                json!("USAGE_PERIOD_TYPE_DAILY"),
            ),
            ("/config/currentPeriod/start", json!("2026-12-09T10:00:00Z")),
            ("/config/currentPeriod/end", json!("soon")),
            ("/config/currentPeriod", Value::Null),
            ("/config", Value::Null),
        ] {
            assert_eq!(
                check(path, value.clone()),
                Err(GrokError::Malformed),
                "{path} {value}"
            );
        }
        let end = "/config/currentPeriod/end";
        assert_eq!(
            check(end, json!("2026-12-04T12:00:00Z")),
            Err(GrokError::Expired)
        );
    }

    #[test]
    fn invalid_and_expired_account_usage_is_refused() {
        let check = |field: &str, value: Value| {
            let mut result = account_usage();
            result[field] = value;
            parse::<AccountUsage>(result)
                .and_then(|a| a.usage(fixed_now()))
                .map(|u| u.window.used_pct)
        };
        assert_eq!(check("kind", json!("credits")), Err(GrokError::Unsupported));
        assert_eq!(check("usedPercent", json!(101)), Err(GrokError::Malformed));
        assert_eq!(check("period", json!("daily")), Err(GrokError::Malformed));
        assert_eq!(
            check("resetsAtMs", json!(i64::MAX)),
            Err(GrokError::Malformed)
        );
        let now = fixed_now().as_millisecond();
        assert_eq!(check("resetsAtMs", json!(now)), Err(GrokError::Expired));
    }

    #[tokio::test]
    async fn a_broken_grok_fails_the_read() {
        for (billing, error) in [
            ("exit".to_string(), GrokError::Closed),
            ("huge".to_string(), GrokError::TooLarge),
            ("flood".to_string(), GrokError::TooLarge),
            (
                json!({"jsonrpc": "2.0", "id": 3}).to_string(),
                GrokError::Malformed,
            ),
        ] {
            let replies = Replies { billing, ..good() };
            let (r, _) = read(replies).await;
            assert_fails(&r, error);
        }
    }

    #[tokio::test]
    async fn a_silent_grok_times_out() {
        let replies = Replies {
            billing: String::new(),
            ..good()
        };
        let start = Instant::now();
        let (r, _) = read_within(replies, Duration::from_millis(500)).await;
        assert_fails(&r, GrokError::Timeout);
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn helpers_of_grok_end_with_it() {
        let replies = Replies {
            billing: "helper".to_string(),
            ..good()
        };
        let (reader, dir) = reader(replies, Duration::from_secs(3));
        assert_fails(&reader.read_usage().await, GrokError::Timeout);
        let pid = std::fs::read_to_string(dir.path().join("log.helper")).unwrap();
        let pid: i32 = pid.trim().parse().unwrap();
        let start = Instant::now();
        // SAFETY: signal 0 only asks whether the process is there.
        while unsafe { libc::kill(pid, 0) } == 0 {
            assert!(start.elapsed() < Duration::from_secs(5), "helper lives on");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn a_missing_grok_is_unavailable() {
        let command: GrokCommand = Arc::new(|| Command::new("/nonexistent/grok"));
        let reader = GrokReader::with_command(command, TIMEOUT, Arc::new(fixed_now));
        let r = reader.read_usage().await;
        assert_eq!(r.status, ReadingStatus::Unavailable);
        assert_eq!(r.err, GrokError::Missing.to_string());
    }

    #[test]
    fn grok_is_started_read_only_outside_any_project() {
        let cmd = grok_command();
        let cmd = cmd.as_std();
        assert_eq!(cmd.get_program(), "grok");
        assert_eq!(cmd.get_args().collect::<Vec<_>>(), ARGS);
        assert_eq!(cmd.get_current_dir(), Some(std::path::Path::new("/")));
    }

    #[tokio::test]
    async fn grok_inherits_only_the_named_variables() {
        // Cargo sets variables of its own for tests, which must not arrive.
        let mut cmd = Command::new("/usr/bin/env");
        isolate(&mut cmd);
        let out = cmd.output().await.unwrap();
        let out = String::from_utf8_lossy(&out.stdout);
        assert!(!out.contains("CARGO_"));
        for key in out.lines().filter_map(|line| line.split_once('=')) {
            assert!(ENV.contains(&key.0), "{} got through", key.0);
        }
    }
}

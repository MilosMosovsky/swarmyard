//! Reads Antigravity's Gemini quotas from `agy usage --json`.
//!
//! CLI only: the internal quota endpoint contract, required headers, and
//! keyring/file token payload format are not confirmed by public docs.

use crate::BoxFuture;
use crate::provider::claude::{FIVE_HOURS, QUOTA_FIVE_HOUR};
use crate::provider::{ProviderReader, Reading, ReadingStatus, Window};
use jiff::{SignedDuration, Timestamp};
use serde::Deserialize;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

pub const QUOTA_GEMINI: &str = "gemini";
const WEEK: SignedDuration = SignedDuration::from_hours(7 * 24);

pub type AgyUsageRunner =
    Arc<dyn Fn() -> BoxFuture<'static, Result<Vec<u8>, String>> + Send + Sync>;

pub struct AntigravityReader {
    pub run: AgyUsageRunner,
    pub now: Arc<dyn Fn() -> Timestamp + Send + Sync>,
}

impl AntigravityReader {
    pub fn new() -> Self {
        let run: AgyUsageRunner = Arc::new(|| {
            Box::pin(async {
                let mut cmd = tokio::process::Command::new("agy");
                cmd.args(["usage", "--json"])
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .kill_on_drop(true);
                let output = tokio::time::timeout(Duration::from_secs(120), cmd.output())
                    .await
                    .map_err(|_| "timed out after 2m".to_string())?
                    .map_err(|e| e.to_string())?;
                if !output.status.success() {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    return Err(format!("exit {}: {}", output.status, stderr.trim()));
                }
                Ok(output.stdout)
            })
        });
        Self::with_runner(run, Arc::new(Timestamp::now))
    }

    pub fn with_runner(run: AgyUsageRunner, now: Arc<dyn Fn() -> Timestamp + Send + Sync>) -> Self {
        Self { run, now }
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
            login: String::new(),
            plan: String::new(),
        };

        let raw = match (self.run)().await {
            Ok(b) => b,
            Err(e) => {
                out.err = format!("agy usage --json: {e}");
                return out;
            }
        };

        let parsed: Usage = match serde_json::from_slice(&raw) {
            Ok(u) => u,
            Err(e) => {
                out.err = format!("parse agy usage: {e}");
                return out;
            }
        };

        if parsed.status != "SUCCESS" {
            out.err = format!("agy usage status {:?}", parsed.status);
            return out;
        }

        let groups = &parsed.command.data.groups;
        let find = |id: &str, window: &str| {
            let mut buckets = groups.iter().flat_map(|g| &g.buckets);
            buckets.find(|b| b.id == id && b.window == window)
        };
        let window = |quota, length, bucket: Option<&UsageBucket>| {
            let (remaining, reset) = bucket.map_or((None, None), |b| {
                (b.remaining_fraction, b.reset_time.as_deref())
            });
            to_window(quota, length, remaining, reset, now)
        };
        let weekly = find("gemini-weekly", "weekly");
        out.windows.push(window(QUOTA_GEMINI, WEEK, weekly));
        // A plan without the short window is no reason to wait for one.
        if let Some(short) = find("gemini-5h", "5h") {
            let short = window(QUOTA_FIVE_HOUR, FIVE_HOURS, Some(short));
            out.windows.push(short);
        }

        out.status = ReadingStatus::Ok;
        out
    }
}

impl Default for AntigravityReader {
    fn default() -> Self {
        Self::new()
    }
}

impl ProviderReader for AntigravityReader {
    fn name(&self) -> &str {
        "antigravity"
    }

    fn read(&self) -> BoxFuture<'_, Reading> {
        Box::pin(self.read_usage())
    }
}

#[derive(Default, Deserialize)]
struct Usage {
    #[serde(default)]
    status: String,
    #[serde(default)]
    command: UsageCommand,
}

#[derive(Default, Deserialize)]
struct UsageCommand {
    #[serde(default)]
    data: UsageData,
}

#[derive(Default, Deserialize)]
struct UsageData {
    #[serde(default)]
    groups: Vec<UsageGroup>,
}

#[derive(Default, Deserialize)]
struct UsageGroup {
    #[serde(default)]
    buckets: Vec<UsageBucket>,
}

#[derive(Deserialize)]
struct UsageBucket {
    #[serde(default)]
    id: String,
    #[serde(default)]
    window: String,
    remaining_fraction: Option<f64>,
    #[serde(default)]
    reset_time: Option<String>,
}

fn to_window(
    quota: &str,
    length: SignedDuration,
    remaining: Option<f64>,
    reset: Option<&str>,
    now: Timestamp,
) -> Window {
    let mut w = Window {
        quota: quota.to_string(),
        account: String::new(),
        used_pct: 0.0,
        resets_at: Timestamp::UNIX_EPOCH,
        length,
        read_at: now,
        ok: false,
        active: false,
    };
    let Some(rem) = remaining.filter(|v| v.is_finite()) else {
        return w;
    };
    let mut resets_at = now + length;
    if let Some(raw) = reset.map(str::trim).filter(|s| !s.is_empty()) {
        match raw.parse::<Timestamp>() {
            Ok(ts) => resets_at = ts,
            Err(_) => return w,
        }
    }
    w.resets_at = resets_at;
    w.used_pct = (1.0 - rem) * 100.0;
    w.ok = true;
    w
}

#[cfg(test)]
mod tests {
    use super::*;

    const RECORDED: &str = r#"{"conversation_id":"","status":"SUCCESS","response":"...","command":{"name":"usage","data":{"groups":[
 {"name":"Gemini Models","buckets":[
  {"id":"gemini-weekly","window":"weekly","remaining_fraction":0.99,"reset_time":"2026-12-17T14:19:42Z"},
  {"id":"gemini-5h","window":"5h","remaining_fraction":0.5,"reset_time":"2026-12-10T19:19:42Z"}]},
 {"name":"Claude and GPT models","buckets":[
  {"id":"3p-weekly","window":"weekly","remaining_fraction":1},
  {"id":"3p-5h","window":"5h","remaining_fraction":1}]}]}}}"#;

    fn fixed_now() -> Timestamp {
        "2026-12-10T14:00:00Z".parse().unwrap()
    }

    fn reader(out: Result<&str, &str>) -> AntigravityReader {
        let res = out.map(|s| s.as_bytes().to_vec()).map_err(str::to_string);
        AntigravityReader::with_runner(
            Arc::new(move || {
                let cloned = res.clone();
                Box::pin(async move { cloned })
            }),
            Arc::new(fixed_now),
        )
    }

    #[tokio::test]
    async fn reads_only_the_gemini_quotas() {
        let r = reader(Ok(RECORDED)).read_usage().await;
        assert_eq!(r.status, ReadingStatus::Ok, "err: {}", r.err);
        let [g, short] = &r.windows[..] else {
            panic!("{:?}", r.windows);
        };
        assert_eq!((short.quota.as_str(), short.ok), (QUOTA_FIVE_HOUR, true));
        assert_eq!((short.used_pct, short.length), (50.0, FIVE_HOURS));
        let reset: Timestamp = "2026-12-10T19:19:42Z".parse().unwrap();
        assert_eq!(short.resets_at, reset);
        assert_eq!(g.quota, QUOTA_GEMINI);
        assert!(g.ok);
        assert!((g.used_pct - 1.0).abs() < 0.01);
        assert_eq!(
            g.resets_at,
            "2026-12-17T14:19:42Z".parse::<Timestamp>().unwrap()
        );
    }

    #[tokio::test]
    async fn unused_gemini_group_is_a_whole_free_week() {
        let out = RECORDED.replace(
            r#""remaining_fraction":0.99,"reset_time":"2026-12-17T14:19:42Z""#,
            r#""remaining_fraction":1"#,
        );
        let r = reader(Ok(&out)).read_usage().await;
        assert_eq!(r.status, ReadingStatus::Ok);
        let g = &r.windows[0];
        assert!(g.ok);
        assert_eq!(g.used_pct, 0.0);
        assert_eq!(g.resets_at, fixed_now() + WEEK);
    }

    #[tokio::test]
    async fn missing_group_is_unmeasured_and_bad_output_fails() {
        let r = reader(Ok(
            r#"{"status":"SUCCESS","command":{"data":{"groups":[]}}}"#,
        ))
        .read_usage()
        .await;
        assert_eq!(r.status, ReadingStatus::Ok);
        assert_eq!(r.windows.len(), 1);
        assert!(!r.windows[0].ok);

        let r = reader(Ok("not json")).read_usage().await;
        assert_eq!(r.status, ReadingStatus::Failed);

        let r = reader(Err("command missing")).read_usage().await;
        assert_eq!(r.status, ReadingStatus::Failed);
    }
}

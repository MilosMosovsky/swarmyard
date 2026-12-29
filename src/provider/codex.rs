//! Reads Codex usage and free reset credits via `codex app-server` JSON-RPC over stdio,
//! with a read-only fallback to the Codex backend usage endpoint when the CLI fails.

use crate::BoxFuture;
use crate::provider::claude::{FIVE_HOURS, QUOTA_FIVE_HOUR};
use crate::provider::fallback::{self, CliFailure, RawError};
use crate::provider::{
    Credit, KillGroup, Limited, ProviderReader, QUOTA_WEEKLY, Reading, ReadingStatus, Window,
    login_hash,
};
use crate::runner::lockdown::exec_env_removals;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use jiff::{SignedDuration, Timestamp};
use serde::Deserialize;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use uuid::Uuid;

pub const OUTCOME_RESET: &str = "reset";
pub const OUTCOME_NOTHING_TO_RESET: &str = "nothingToReset";
pub const OUTCOME_NO_CREDIT: &str = "noCredit";
pub const OUTCOME_ALREADY_REDEEMED: &str = "alreadyRedeemed";

const READ_METHOD: &str = "account/rateLimits/read";
const CONSUME_METHOD: &str = "account/rateLimitResetCredit/consume";
const RAW_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
const RAW_USAGE_LABEL: &str = "Codex usage";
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
    raw_url: String,
    auth_path: Option<PathBuf>,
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
            // With the fallback, still below the time that one reading may take.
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
            raw_url: RAW_USAGE_URL.to_string(),
            auth_path: None,
        }
    }

    pub async fn read_usage(&self) -> Reading {
        self.read_usage_with_limits(true).await.0
    }

    pub async fn read_usage_with_limits(&self, allow_raw: bool) -> (Reading, Vec<Limited>) {
        let now = (self.now)();
        let login = self.login();
        let result = fallback::cli_then_raw(allow_raw, self.read_cli_usage(now), || {
            self.read_raw_usage(now)
        })
        .await;
        let same_login = self.login() == login;
        match result {
            Ok(reading) if same_login => (Reading { login, ..reading }, Vec::new()),
            Ok(reading) => (
                Reading {
                    status: ReadingStatus::Failed,
                    err: "the Codex login changed during the check".into(),
                    windows: Vec::new(),
                    credits: Vec::new(),
                    available_credits: 0,
                    plan: String::new(),
                    ..reading
                },
                Vec::new(),
            ),
            Err(err) => {
                let limited = err.limited().into_iter().collect();
                (
                    Reading {
                        provider: self.name().to_string(),
                        taken_at: now,
                        status: ReadingStatus::Failed,
                        err: err.to_string(),
                        windows: Vec::new(),
                        credits: Vec::new(),
                        available_credits: 0,
                        newer_err: String::new(),
                        login: if same_login { login } else { String::new() },
                        plan: String::new(),
                    },
                    limited,
                )
            }
        }
    }

    /// Who is signed in, as a hash. Empty when `auth.json` does not hold the login.
    fn login(&self) -> String {
        let path = self.auth_path.clone().or_else(default_auth_path);
        path.filter(|path| keeps_login_in_file(&path.with_file_name("config.toml")))
            .and_then(|path| login_of(&path))
            .unwrap_or_default()
    }

    async fn read_cli_usage(&self, now: Timestamp) -> Result<Reading, CliFailure> {
        let raw = match self.call(READ_METHOD, None).await {
            Ok(v) => v,
            Err(e @ CodexError::Rpc { .. }) => return Err(CliFailure::answered(e.to_string())),
            Err(e) => return Err(CliFailure::Retryable(e.to_string())),
        };

        let res: RateLimitsResult = serde_json::from_value(raw)
            .map_err(|e| CliFailure::Retryable(format!("parse rate limits: {e}")))?;

        build_reading(self.name(), res, now).map_err(CliFailure::Retryable)
    }

    async fn read_raw_usage(&self, now: Timestamp) -> Result<Reading, RawError> {
        let path = match &self.auth_path {
            Some(path) => path.clone(),
            None => default_auth_path().ok_or_else(|| {
                RawError::Other("Codex fallback skipped: no Codex home directory".into())
            })?,
        };
        if !keeps_login_in_file(&path.with_file_name("config.toml")) {
            return Err(RawError::Other(
                "Codex fallback skipped: the login is not in auth.json".into(),
            ));
        }
        let creds = load_raw_credentials(&path).await?;
        let auth_header = format!("Bearer {}", creds.access_token);
        let mut headers = vec![
            ("Authorization", auth_header.as_str()),
            ("Accept", "application/json"),
        ];
        if let Some(account_id) = creds.account_id.as_deref() {
            headers.push(("ChatGPT-Account-Id", account_id));
        }
        let bytes = fallback::get(&self.raw_url, RAW_USAGE_LABEL, &headers).await?;
        let payload: RawUsageResponse = fallback::parse_json(&bytes, RAW_USAGE_LABEL)?;
        let res = raw_to_rate_limits(payload);
        build_reading(self.name(), res, now).map_err(RawError::Other)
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

    fn read_with_limits(&self, allow_raw: bool) -> BoxFuture<'_, (Reading, Vec<Limited>)> {
        Box::pin(self.read_usage_with_limits(allow_raw))
    }
}

impl CodexApi for CodexClient {
    /// Only the CLI can redeem, so nothing else is asked for it.
    fn read(&self) -> BoxFuture<'_, Reading> {
        Box::pin(async { self.read_usage_with_limits(false).await.0 })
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

/// Read-only view of `$CODEX_HOME/auth.json` or `~/.codex/auth.json`.
/// Never derives `Debug` so tokens and account IDs cannot be logged.
#[derive(Deserialize)]
struct AuthFile {
    #[serde(default)]
    auth_mode: Option<String>,
    #[serde(default, rename = "OPENAI_API_KEY")]
    openai_api_key: Option<String>,
    #[serde(default)]
    tokens: Option<AuthTokens>,
}

#[derive(Deserialize)]
struct AuthTokens {
    #[serde(default)]
    access_token: Option<String>,
    #[serde(default)]
    account_id: Option<String>,
    #[serde(default)]
    id_token: Option<String>,
}

struct RawCredentials {
    access_token: String,
    account_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawUsageResponse {
    #[serde(default)]
    plan_type: Option<String>,
    #[serde(default)]
    rate_limit: Option<RawRateLimitDetails>,
    #[serde(default)]
    rate_limit_reset_credits: Option<RawResetCredits>,
}

#[derive(Debug, Deserialize)]
struct RawRateLimitDetails {
    #[serde(default)]
    allowed: Option<bool>,
    #[serde(default)]
    limit_reached: Option<bool>,
    #[serde(default)]
    primary_window: Option<RawRateLimitWindow>,
    #[serde(default)]
    secondary_window: Option<RawRateLimitWindow>,
}

#[derive(Debug, Deserialize)]
struct RawRateLimitWindow {
    used_percent: f64,
    #[serde(default)]
    limit_window_seconds: Option<i64>,
    #[serde(default)]
    reset_at: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct RawResetCredits {
    #[serde(default, deserialize_with = "null_as_default")]
    available_count: i64,
    #[serde(default, deserialize_with = "null_as_default")]
    credits: Vec<RawResetCredit>,
}

#[derive(Debug, Deserialize)]
struct RawResetCredit {
    id: String,
    status: String,
    expires_at: i64,
}

/// With another store, a leftover `auth.json` may hold an older login.
fn keeps_login_in_file(config: &Path) -> bool {
    let text = match std::fs::read_to_string(config) {
        Ok(text) => text,
        Err(e) => return e.kind() == std::io::ErrorKind::NotFound,
    };
    toml::from_str::<toml::Table>(&text).is_ok_and(|config| {
        (config.get("cli_auth_credentials_store")).is_none_or(|v| v.as_str() == Some("file"))
    })
}

/// The workspace and, because its members have limits of their own, the user.
fn login_of(auth: &Path) -> Option<String> {
    let auth: AuthFile = serde_json::from_slice(&std::fs::read(auth).ok()?).ok()?;
    if is_api_key_mode(&auth) {
        return None;
    }
    let tokens = auth.tokens?;
    let account = tokens.account_id.filter(|id| !id.is_empty())?;
    let user = (tokens.id_token.as_deref())
        .and_then(|token| token.split('.').nth(1))
        .and_then(|claims| URL_SAFE_NO_PAD.decode(claims).ok())
        .and_then(|claims| serde_json::from_slice::<serde_json::Value>(&claims).ok())
        .and_then(|claims| Some(claims["sub"].as_str()?.to_string()))?;
    Some(login_hash(&format!("{account}/{user}")))
}

fn default_auth_path() -> Option<PathBuf> {
    let codex_home = std::env::var_os("CODEX_HOME");
    let home = std::env::var_os("HOME");
    resolve_auth_path(codex_home.as_deref(), home.as_deref())
}

fn resolve_auth_path(codex_home: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
    if let Some(dir) = codex_home.filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir).join("auth.json"));
    }
    home.filter(|v| !v.is_empty())
        .map(|h| PathBuf::from(h).join(".codex").join("auth.json"))
}

fn is_api_key_mode(auth: &AuthFile) -> bool {
    match auth.auth_mode.as_deref().map(str::trim) {
        Some(mode) if !mode.is_empty() => matches!(
            mode.to_ascii_lowercase().as_str(),
            "apikey" | "api_key" | "api-key"
        ),
        _ => auth
            .openai_api_key
            .as_deref()
            .is_some_and(|k| !k.trim().is_empty()),
    }
}

async fn load_raw_credentials(path: &Path) -> Result<RawCredentials, RawError> {
    let file = tokio::fs::File::open(path).await.map_err(|e| {
        let why = if e.kind() == std::io::ErrorKind::NotFound {
            "auth.json not found"
        } else {
            "could not read auth.json"
        };
        RawError::Other(format!("Codex fallback skipped: {why}"))
    })?;
    let mut bytes = Vec::new();
    file.take((fallback::MAX_BODY_BYTES as u64) + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| RawError::Other("Codex fallback skipped: could not read auth.json".into()))?;
    if bytes.len() > fallback::MAX_BODY_BYTES {
        return Err(RawError::Other(
            "Codex fallback skipped: auth.json too large".into(),
        ));
    }
    let auth: AuthFile = serde_json::from_slice(&bytes)
        .map_err(|_| RawError::Other("Codex fallback skipped: invalid auth.json".into()))?;
    if is_api_key_mode(&auth) {
        return Err(RawError::Other(
            "Codex fallback skipped: API key auth".into(),
        ));
    }
    let tokens = auth
        .tokens
        .ok_or_else(|| RawError::Other("Codex fallback skipped: no OAuth token".into()))?;
    let access_token = tokens
        .access_token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| RawError::Other("Codex fallback skipped: no OAuth token".into()))?;
    let account_id = tokens
        .account_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Ok(RawCredentials {
        access_token,
        account_id,
    })
}

fn window_minutes_from_seconds(seconds: i64) -> Option<i64> {
    if seconds <= 0 {
        return None;
    }
    seconds.checked_add(59).map(|s| s / 60)
}

fn raw_to_rate_limits(payload: RawUsageResponse) -> RateLimitsResult {
    let details = payload.rate_limit;
    let ordinary_usage_allowed = details.as_ref().and_then(|d| d.allowed);
    let rate_limit_reached_type = details
        .as_ref()
        .and_then(|d| d.limit_reached)
        .filter(|&reached| reached)
        .map(|_| serde_json::Value::String("rate_limit_reached".into()));
    let map_window = |w: RawRateLimitWindow| RateLimitWindow {
        used_percent: w.used_percent,
        window_duration_mins: w.limit_window_seconds.and_then(window_minutes_from_seconds),
        resets_at: w.reset_at,
    };
    let (primary, secondary) = match details {
        Some(d) => (
            d.primary_window.map(map_window),
            d.secondary_window.map(map_window),
        ),
        None => (None, None),
    };
    let rate_limit_reset_credits = payload.rate_limit_reset_credits.map(|rc| ResetCredits {
        available_count: rc.available_count,
        credits: rc
            .credits
            .into_iter()
            .map(|c| RawCredit {
                id: c.id,
                status: c.status,
                expires_at: c.expires_at,
            })
            .collect(),
    });
    RateLimitsResult {
        ordinary_usage_allowed,
        rate_limits: RateLimits {
            primary,
            secondary,
            rate_limit_reached_type,
            plan_type: payload.plan_type,
        },
        rate_limit_reset_credits,
    }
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
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;
    use tokio::net::TcpListener;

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

        let mut client =
            CodexClient::with_command(Vec::new(), timeout, command, Arc::new(fixed_now));
        // Never touch the user's real ~/.codex/auth.json or chatgpt.com in tests.
        client.raw_url = "http://127.0.0.1:0/backend-api/wham/usage".to_string();
        client.auth_path = Some(dir.path().join("auth.json"));
        (client, dir, log)
    }

    fn write_auth(dir: &Path, body: &serde_json::Value) -> PathBuf {
        let path = dir.join("auth.json");
        std::fs::write(&path, serde_json::to_vec(body).unwrap()).unwrap();
        path
    }

    async fn serve_once(
        response: String,
    ) -> (
        String,
        Arc<AtomicUsize>,
        tokio::task::JoinHandle<Option<String>>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&hits);
        let task = tokio::spawn(async move {
            let Ok(Ok((mut stream, _))) =
                tokio::time::timeout(Duration::from_secs(2), listener.accept()).await
            else {
                return None;
            };
            hits_clone.fetch_add(1, Ordering::SeqCst);
            let mut req = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let Ok(Ok(n)) =
                    tokio::time::timeout(Duration::from_secs(1), stream.read(&mut buf)).await
                else {
                    break;
                };
                if n == 0 {
                    break;
                }
                req.extend_from_slice(&buf[..n]);
                if req.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.shutdown().await;
            Some(String::from_utf8_lossy(&req).into_owned())
        });
        (format!("http://{addr}/backend-api/wham/usage"), hits, task)
    }

    fn http_json(status: &str, extra_headers: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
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

    #[test]
    fn resolve_auth_path_prefers_codex_home_over_home() {
        assert_eq!(
            resolve_auth_path(
                Some(OsStr::new("/custom/codex")),
                Some(OsStr::new("/home/u"))
            ),
            Some(PathBuf::from("/custom/codex/auth.json"))
        );
        assert_eq!(
            resolve_auth_path(Some(OsStr::new("")), Some(OsStr::new("/home/u"))),
            Some(PathBuf::from("/home/u/.codex/auth.json"))
        );
        assert_eq!(
            resolve_auth_path(None, Some(OsStr::new("/home/u"))),
            Some(PathBuf::from("/home/u/.codex/auth.json"))
        );
        assert_eq!(resolve_auth_path(None, None), None);
    }

    #[test]
    fn raw_payload_maps_to_same_windows_as_cli() {
        let now = fixed_now();
        let (soon, later) = (now.as_second() + 3600, now.as_second() + 62 * 3600);
        let cli_res: RateLimitsResult = serde_json::from_value(serde_json::json!({
            "ordinaryUsageAllowed": false,
            "rateLimits": {
                "primary": {"usedPercent": 98, "windowDurationMins": 300, "resetsAt": soon},
                "secondary": {"usedPercent": 40, "windowDurationMins": 10080, "resetsAt": later},
                "planType": "pro",
                "rateLimitReachedType": "rate_limit_reached"
            }
        }))
        .unwrap();
        let raw_payload: RawUsageResponse = serde_json::from_value(serde_json::json!({
            "plan_type": "pro",
            "rate_limit": {
                "allowed": false,
                "limit_reached": true,
                "primary_window": {"used_percent": 98, "limit_window_seconds": 18000, "reset_at": soon},
                "secondary_window": {"used_percent": 40, "limit_window_seconds": 604800, "reset_at": later}
            },
            "credits": {
                "has_credits": true,
                "unlimited": false,
                "balance": "12.50"
            }
        }))
        .unwrap();

        let cli_reading = build_reading("codex", cli_res, now).unwrap();
        let raw_reading = build_reading("codex", raw_to_rate_limits(raw_payload), now).unwrap();
        assert_eq!(raw_reading.windows, cli_reading.windows);
        assert_eq!(raw_reading.plan, cli_reading.plan);
        assert_eq!(raw_reading.available_credits, 0);
        assert!(raw_reading.credits.is_empty());
    }

    #[tokio::test]
    async fn cli_success_never_calls_raw_fallback() {
        let (url, hits, task) = serve_once(http_json("200 OK", "", "{}")).await;
        let (mut c, dir, _log) = fake_client("ratelimits", Duration::from_secs(10));
        c.raw_url = url;
        c.auth_path = Some(write_auth(
            dir.path(),
            &serde_json::json!({
                "auth_mode": "chatgpt",
                "tokens": {
                    "access_token": "invented-token-never-used",
                    "account_id": "invented-account-never-used"
                }
            }),
        ));

        let (r, limits) = c.read_with_limits(true).await;
        task.abort();
        assert_eq!(r.status, ReadingStatus::Ok, "err: {}", r.err);
        assert!(limits.is_empty());
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn raw_fallback_runs_on_retryable_cli_failure_and_matches_cli_quotas() {
        let token = "invented-access-token-123";
        let account = "invented-acct-456";
        let body = serde_json::json!({
            "plan_type": "pro",
            "rate_limit": {
                "allowed": true,
                "limit_reached": false,
                "primary_window": {
                    "used_percent": 10,
                    "limit_window_seconds": 18000,
                    "reset_after_seconds": 14400,
                    "reset_at": 1796675400
                },
                "secondary_window": {
                    "used_percent": 25,
                    "limit_window_seconds": 604800,
                    "reset_after_seconds": 223200,
                    "reset_at": 1796887780
                }
            },
            "credits": {
                "has_credits": false,
                "unlimited": false,
                "balance": "0"
            }
        })
        .to_string();

        let (url, hits, task) = serve_once(http_json("200 OK", "", &body)).await;
        let (mut c, dir, _log) = fake_client("close", Duration::from_secs(10));
        let auth_json = serde_json::json!({
            "auth_mode": "chatgpt",
            "OPENAI_API_KEY": null,
            "tokens": {
                "access_token": token,
                "account_id": account,
                "refresh_token": "invented-refresh-token"
            }
        });
        let auth_path = write_auth(dir.path(), &auth_json);
        let auth_before = std::fs::read(&auth_path).unwrap();
        c.raw_url = url;
        c.auth_path = Some(auth_path.clone());

        let (raw_reading, limits) = c.read_with_limits(true).await;
        let req = task.await.unwrap().expect("raw server should be hit");
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert!(req.starts_with("GET /backend-api/wham/usage HTTP/1.1"));
        let req_lower = req.to_ascii_lowercase();
        assert!(req_lower.contains(&format!("authorization: bearer {token}")));
        assert!(req_lower.contains(&format!("chatgpt-account-id: {account}")));
        // Auth file is opened read-only and never modified.
        assert_eq!(std::fs::read(&auth_path).unwrap(), auth_before);

        // Compare against CLI path reading the exact same numbers.
        let (cli_client, _dir2, _log2) = fake_client("null-credits", Duration::from_secs(10));
        let cli_reading = cli_client.read_usage().await;
        assert_eq!(
            raw_reading.status,
            ReadingStatus::Ok,
            "err: {}",
            raw_reading.err
        );
        assert!(limits.is_empty());
        assert_eq!(raw_reading.windows, cli_reading.windows);
        assert_eq!(raw_reading.plan, cli_reading.plan);
        assert_eq!(raw_reading.available_credits, 0);
        assert!(raw_reading.credits.is_empty());
    }

    #[tokio::test]
    async fn raw_fallback_omits_account_header_when_absent_and_fills_reset_credits_if_present() {
        let token = "invented-token-no-acct";
        let body = serde_json::json!({
            "plan_type": "pro",
            "rate_limit": {
                "allowed": true,
                "limit_reached": false,
                "primary_window": {
                    "used_percent": 50,
                    "limit_window_seconds": 604800,
                    "reset_at": 1796887780
                }
            },
            "rate_limit_reset_credits": {
                "available_count": 1,
                "credits": [
                    {
                        "id": "RateLimitResetCredit_raw1",
                        "status": "available",
                        "expires_at": 1797115897
                    }
                ]
            }
        })
        .to_string();

        let (url, hits, task) = serve_once(http_json("200 OK", "", &body)).await;
        let (mut c, dir, _log) = fake_client("rpc-error", Duration::from_secs(10));
        c.raw_url = url;
        c.auth_path = Some(write_auth(
            dir.path(),
            &serde_json::json!({
                "tokens": { "access_token": token }
            }),
        ));

        let (r, limits) = c.read_with_limits(true).await;
        let req = task.await.unwrap().expect("raw server should be hit");
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        let req_lower = req.to_ascii_lowercase();
        assert!(req_lower.contains(&format!("authorization: bearer {token}")));
        assert!(!req_lower.contains("chatgpt-account-id:"));

        assert_eq!(r.status, ReadingStatus::Ok, "err: {}", r.err);
        assert!(limits.is_empty());
        assert_eq!(r.available_credits, 1);
        assert_eq!(r.credits.len(), 1);
        assert_eq!(r.credits[0].id, "RateLimitResetCredit_raw1");
        assert_eq!(
            r.credits[0].expires_at,
            Timestamp::from_second(1797115897).unwrap()
        );
    }

    #[tokio::test]
    async fn raw_fallback_skipped_when_disallowed_or_cli_failure_is_final() {
        for (mode, allow_raw) in [("close", false), ("auth-required", true)] {
            let (url, hits, task) = serve_once(http_json("200 OK", "", "{}")).await;
            let (mut c, dir, _log) = fake_client(mode, Duration::from_secs(10));
            c.raw_url = url;
            c.auth_path = Some(write_auth(
                dir.path(),
                &serde_json::json!({
                    "auth_mode": "chatgpt",
                    "tokens": {
                        "access_token": "invented-token",
                        "account_id": "invented-account"
                    }
                }),
            ));

            let (r, limits) = c.read_with_limits(allow_raw).await;
            task.abort();
            assert_eq!(r.status, ReadingStatus::Failed);
            assert!(limits.is_empty());
            assert_eq!(hits.load(Ordering::SeqCst), 0, "mode={mode}");
            assert!(
                !r.err.contains("; "),
                "mode={mode} should only report CLI error, got: {}",
                r.err
            );
        }
    }

    #[tokio::test]
    async fn raw_fallback_skips_api_key_and_missing_tokens_without_http() {
        let cases = [
            serde_json::json!({
                "auth_mode": "apikey",
                "OPENAI_API_KEY": "sk-invented-key",
                "tokens": { "access_token": "stale-token", "account_id": "stale-acct" }
            }),
            serde_json::json!({
                "OPENAI_API_KEY": "sk-invented-legacy-key"
            }),
            serde_json::json!({
                "auth_mode": "chatgpt",
                "tokens": null
            }),
            serde_json::json!({
                "auth_mode": "chatgpt",
                "tokens": { "access_token": "   ", "account_id": "acct" }
            }),
        ];

        for auth_json in cases {
            let (url, hits, task) = serve_once(http_json("200 OK", "", "{}")).await;
            let (mut c, dir, _log) = fake_client("close", Duration::from_secs(10));
            c.raw_url = url;
            c.auth_path = Some(write_auth(dir.path(), &auth_json));

            let (r, limits) = c.read_with_limits(true).await;
            task.abort();
            assert_eq!(r.status, ReadingStatus::Failed);
            assert!(limits.is_empty());
            assert_eq!(hits.load(Ordering::SeqCst), 0);
            assert!(!r.err.contains("sk-invented"));
            assert!(!r.err.contains("stale-token"));
            assert!(!r.err.contains("stale-acct"));
        }
    }

    #[tokio::test]
    async fn raw_fallback_429_and_errors_report_limits_without_leaking_secrets() {
        let token = "invented-secret-token-xyz";
        let account = "invented-secret-acct-789";

        // 429 Too Many Requests with Retry-After and echoed secrets in body
        let body = format!(r#"{{"error":"rate limited {token} {account}"}}"#);
        let (url, hits, task) = serve_once(http_json(
            "429 Too Many Requests",
            "Retry-After: 90\r\n",
            &body,
        ))
        .await;
        let (mut c, dir, _log) = fake_client("close", Duration::from_secs(10));
        c.raw_url = url;
        c.auth_path = Some(write_auth(
            dir.path(),
            &serde_json::json!({
                "auth_mode": "chatgpt",
                "tokens": { "access_token": token, "account_id": account }
            }),
        ));

        let (r, limits) = c.read_with_limits(true).await;
        let _ = task.await;
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(r.status, ReadingStatus::Failed);
        assert_eq!(limits.len(), 1);
        assert_eq!(limits[0].retry_after, Some(SignedDuration::from_secs(90)));
        assert!(
            r.err
                .starts_with("codex app-server closed without answering; ")
        );
        assert!(
            r.err
                .contains("GET Codex usage returned HTTP 429 Too Many Requests")
        );
        assert!(!r.err.contains(token));
        assert!(!r.err.contains(account));

        // Invalid JSON echoing secrets
        let bad_body = format!("not-json {token} {account}");
        let (url, _hits, task) = serve_once(http_json("200 OK", "", &bad_body)).await;
        c.raw_url = url;
        let (r, limits) = c.read_with_limits(true).await;
        let _ = task.await;
        assert_eq!(r.status, ReadingStatus::Failed);
        assert!(limits.is_empty());
        assert!(r.err.contains("Codex usage: invalid response"));
        assert!(!r.err.contains(token));
        assert!(!r.err.contains(account));
    }

    #[tokio::test]
    async fn redeem_stays_cli_only_when_cli_fails() {
        let (url, hits, task) = serve_once(http_json("200 OK", "", "{}")).await;
        let (mut c, dir, _log) = fake_client("close", Duration::from_secs(10));
        c.raw_url = url;
        c.auth_path = Some(write_auth(
            dir.path(),
            &serde_json::json!({
                "auth_mode": "chatgpt",
                "tokens": { "access_token": "invented-token" }
            }),
        ));

        assert!(c.redeem("RateLimitResetCredit_fixture1").await.is_err());
        task.abort();
        assert_eq!(hits.load(Ordering::SeqCst), 0);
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

    #[test]
    fn a_login_outside_auth_json_is_not_read_from_it() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        assert!(keeps_login_in_file(&config));
        for (text, in_file) in [
            ("model = \"x\"", true),
            ("cli_auth_credentials_store = \"file\"", true),
            ("cli_auth_credentials_store = \"keyring\"", false),
            ("cli_auth_credentials_store = \"auto\"", false),
            ("not toml", false),
        ] {
            std::fs::write(&config, text).unwrap();
            assert_eq!(keeps_login_in_file(&config), in_file, "{text}");
        }
    }

    #[tokio::test]
    async fn a_reading_names_the_login_that_auth_json_holds() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        let login = |account: &str, user: &str| {
            let claims = URL_SAFE_NO_PAD.encode(serde_json::json!({"sub": user}).to_string());
            write_auth(
                dir.path(),
                &serde_json::json!({"auth_mode": "chatgpt", "tokens": {
                    "access_token": "invented",
                    "account_id": account,
                    "id_token": format!("e30.{claims}.x"),
                }}),
            );
            login_of(&path).unwrap()
        };
        let one = login("team", "a");
        assert_eq!(login("team", "a"), one);
        assert_ne!(login("team", "b"), one);
        assert_ne!(login("other", "a"), one);
        write_auth(
            dir.path(),
            &serde_json::json!({"OPENAI_API_KEY": "invented"}),
        );
        assert_eq!(login_of(&path), None);
        // Without the user, members of one workspace would look the same.
        write_auth(
            dir.path(),
            &serde_json::json!({"tokens": {"access_token": "invented", "account_id": "team"}}),
        );
        assert_eq!(login_of(&path), None);
    }
}

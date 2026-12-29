//! Built-in read-only Claude Code OAuth usage reader (macOS Keychain + `.credentials.json`).

use crate::BoxFuture;
use crate::config::ClaudeAccount;
use crate::provider::{
    Limited, ProviderReader, QUOTA_WEEKLY, Reading, ReadingStatus, Window, plan_size,
};
use jiff::{SignedDuration, Timestamp};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;

const CREDENTIALS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
pub const USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
pub const ANTHROPIC_BETA: &str = "oauth-2025-04-20";
pub const KEYCHAIN_SERVICE: &str = "Claude Code-credentials";
pub const QUOTA_FIVE_HOUR: &str = "five_hour";

const WEEK: SignedDuration = SignedDuration::from_hours(7 * 24);
pub(crate) const FIVE_HOURS: SignedDuration = SignedDuration::from_hours(5);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthCredentials {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_at: Option<Timestamp>,
    /// The subscription, such as `default_claude_max_20x`.
    pub plan: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct UsageWindow {
    pub utilization: Option<f64>,
    pub resets_at: Option<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct UsageResponse {
    pub five_hour: Option<UsageWindow>,
    pub seven_day: Option<UsageWindow>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

/// Read-only source for Claude Code OAuth credentials (Keychain on macOS, `.credentials.json` fallback).
pub trait CredentialStore: Send + Sync {
    fn load(&self, config_dir: &Path, is_default: bool)
    -> Result<Option<OAuthCredentials>, String>;
}

/// Fetches `/api/oauth/usage` with a bearer token (never refreshes tokens).
pub trait UsageClient: Send + Sync {
    fn fetch_usage<'a>(
        &'a self,
        access_token: &'a str,
    ) -> BoxFuture<'a, Result<UsageResponse, FetchError>>;
}

#[derive(Debug, Clone, PartialEq)]
pub struct FetchError {
    text: String,
    limited: Option<Limited>,
}

impl From<String> for FetchError {
    fn from(text: String) -> Self {
        Self {
            text,
            limited: None,
        }
    }
}

/// Default read-only credential store reading macOS Keychain first, then `<config_dir>/.credentials.json`.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemCredentialStore;

impl CredentialStore for SystemCredentialStore {
    fn load(
        &self,
        config_dir: &Path,
        is_default: bool,
    ) -> Result<Option<OAuthCredentials>, String> {
        #[cfg(target_os = "macos")]
        {
            match load_keychain_credentials(config_dir, is_default) {
                Ok(Some(creds)) => return Ok(Some(creds)),
                Ok(None) => {}
                Err(err) => {
                    // Fall back to `.credentials.json` if present, otherwise report keychain error.
                    if let Ok(Some(creds)) = read_credentials_file(config_dir) {
                        return Ok(Some(creds));
                    }
                    return Err(err);
                }
            }
        }
        #[cfg(not(target_os = "macos"))]
        let _ = is_default;

        read_credentials_file(config_dir)
    }
}

/// Default read-only HTTPS client calling `/api/oauth/usage`.
pub struct HttpUsageClient {
    client: reqwest::Client,
    url: String,
}

impl HttpUsageClient {
    pub fn new() -> Self {
        Self::with_url(USAGE_URL.to_string())
    }

    pub fn with_url(url: String) -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self { client, url }
    }
}

impl Default for HttpUsageClient {
    fn default() -> Self {
        Self::new()
    }
}

fn retry_after(value: &str, now: Timestamp) -> Option<SignedDuration> {
    let value = value.trim();
    if let Ok(seconds) = value.parse::<i64>() {
        return (seconds >= 0).then(|| SignedDuration::from_secs(seconds));
    }
    let retry = jiff::fmt::rfc2822::parse(value).ok()?.timestamp();
    let remaining = retry.duration_since(now);
    Some(SignedDuration::from_secs(
        remaining.as_secs().max(0) + i64::from(remaining.subsec_nanos() > 0),
    ))
}

impl UsageClient for HttpUsageClient {
    fn fetch_usage<'a>(
        &'a self,
        access_token: &'a str,
    ) -> BoxFuture<'a, Result<UsageResponse, FetchError>> {
        Box::pin(async move {
            let resp = self
                .client
                .get(&self.url)
                .header("Authorization", format!("Bearer {access_token}"))
                .header("anthropic-beta", ANTHROPIC_BETA)
                .header(
                    "User-Agent",
                    format!("{}/{}", crate::APP_NAME, crate::VERSION),
                )
                .send()
                .await
                .map_err(|e| format!("request {}: {e}", self.url))?;
            let status = resp.status();
            let limited = (status == reqwest::StatusCode::TOO_MANY_REQUESTS).then(|| {
                let header = |name: &str| resp.headers().get(name)?.to_str().ok().map(str::trim);
                Limited {
                    retry_after: header("retry-after")
                        .and_then(|s| retry_after(s, Timestamp::now())),
                    request_limit: header("anthropic-ratelimit-requests-limit")
                        .and_then(|s| s.parse().ok()),
                    requests_remaining: header("anthropic-ratelimit-requests-remaining")
                        .and_then(|s| s.parse().ok()),
                    requests_reset: header("anthropic-ratelimit-requests-reset")
                        .and_then(|s| s.parse().ok()),
                }
            });
            if !status.is_success() {
                return Err(FetchError {
                    text: format!("GET {} returned HTTP {status}", self.url),
                    limited,
                });
            }
            let body = resp
                .bytes()
                .await
                .map_err(|e| format!("read {} response: {e}", self.url))?;
            serde_json::from_slice(&body)
                .map_err(|e| format!("parse {} response: {e}", self.url).into())
        })
    }
}

pub struct ClaudeReader {
    /// Accounts from `providers.claude.accounts`; replaced by `configure`.
    accounts: RwLock<Vec<ClaudeAccount>>,
    default_dir: PathBuf,
    creds: Arc<dyn CredentialStore>,
    client: Arc<dyn UsageClient>,
    now: Arc<dyn Fn() -> Timestamp + Send + Sync>,
}

impl ClaudeReader {
    /// Build a reader for the configured Claude accounts (or `~/.claude` if empty).
    pub fn new(accounts: Vec<ClaudeAccount>, default_dir: PathBuf) -> Self {
        Self::with_deps(
            accounts,
            default_dir,
            Arc::new(SystemCredentialStore),
            Arc::new(HttpUsageClient::new()),
            Arc::new(Timestamp::now),
        )
    }

    pub fn with_deps(
        accounts: Vec<ClaudeAccount>,
        default_dir: PathBuf,
        creds: Arc<dyn CredentialStore>,
        client: Arc<dyn UsageClient>,
        now: Arc<dyn Fn() -> Timestamp + Send + Sync>,
    ) -> Self {
        Self {
            accounts: RwLock::new(accounts),
            default_dir,
            creds,
            client,
            now,
        }
    }

    pub fn default_config_dir() -> PathBuf {
        match std::env::var_os("HOME") {
            Some(home) if !home.is_empty() => PathBuf::from(home).join(".claude"),
            _ => PathBuf::from(".claude"),
        }
    }

    /// Loads credentials on their own thread. macOS can hold a Keychain read
    /// open for as long as a permission prompt is unanswered; that must not
    /// stall the other providers or hang the collector.
    async fn load_creds(
        &self,
        dir: &Path,
        is_default: bool,
    ) -> Result<Option<OAuthCredentials>, String> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let (creds, dir) = (Arc::clone(&self.creds), dir.to_path_buf());
        std::thread::spawn(move || {
            let _ = tx.send(creds.load(&dir, is_default));
        });
        match tokio::time::timeout(CREDENTIALS_TIMEOUT, rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err("reading the Claude credentials failed".to_string()),
            Err(_) => Err(format!(
                "no Claude credentials within {}s; a Keychain prompt may be waiting",
                CREDENTIALS_TIMEOUT.as_secs()
            )),
        }
    }

    pub async fn read_usage(&self) -> Reading {
        self.read_accounts().await.0
    }

    async fn read_accounts(&self) -> (Reading, Vec<Limited>) {
        let now = (self.now)();
        let resolved = self.resolve_accounts();
        let any_dir_is_default = resolved.iter().any(|a| a.is_default);

        let mut loaded_creds = Vec::with_capacity(resolved.len());
        for acct in &resolved {
            loaded_creds.push(self.load_creds(&acct.dir, acct.is_default).await);
        }

        // If none of the configured accounts directly points to `default_dir`,
        // read `default_dir`'s credentials once so we can still mark whichever
        // configured account shares the active `~/.claude` login.
        let default_creds = if any_dir_is_default {
            None
        } else {
            self.load_creds(&self.default_dir, true)
                .await
                .ok()
                .flatten()
        };

        let mut windows = Vec::new();
        let mut hard_errors = Vec::new();
        let mut any_success = false;
        let mut plan = String::new();
        let mut limits = Vec::new();

        for (acct, creds_res) in resolved.iter().zip(loaded_creds) {
            let active = acct.is_default
                || match (&creds_res, &default_creds) {
                    (Ok(Some(c)), Some(dc)) => credentials_match(c, dc),
                    _ => false,
                };

            let creds = match creds_res {
                Ok(Some(c)) => c,
                Ok(None) => {
                    windows.push(unmeasured_window(
                        QUOTA_WEEKLY,
                        &acct.label,
                        WEEK,
                        now,
                        active,
                    ));
                    continue;
                }
                Err(err) => {
                    hard_errors.push(format_account_error(&acct.label, &err));
                    windows.push(unmeasured_window(
                        QUOTA_WEEKLY,
                        &acct.label,
                        WEEK,
                        now,
                        active,
                    ));
                    continue;
                }
            };

            if creds.expires_at.is_some_and(|exp| exp <= now) {
                windows.push(unmeasured_window(
                    QUOTA_WEEKLY,
                    &acct.label,
                    WEEK,
                    now,
                    active,
                ));
                continue;
            }

            match self.client.fetch_usage(&creds.access_token).await {
                Ok(resp) => {
                    any_success = true;
                    // Of several accounts the biggest plan counts.
                    if plan.is_empty()
                        || plan_size("claude", &creds.plan) > plan_size("claude", &plan)
                    {
                        plan.clone_from(&creds.plan);
                    }
                    windows.extend(parse_usage_windows(&resp, &acct.label, now, active));
                }
                Err(err) => {
                    limits.extend(err.limited);
                    hard_errors.push(format_account_error(&acct.label, &err.text));
                    windows.push(unmeasured_window(
                        QUOTA_WEEKLY,
                        &acct.label,
                        WEEK,
                        now,
                        active,
                    ));
                }
            }
        }

        // A real error fails the reading unless some account was measured; an
        // account without a usable token is unmeasured, not a failure. Errors
        // on other accounts stay visible in `err` either way.
        let err = hard_errors.join("; ");
        if !any_success && !hard_errors.is_empty() {
            return (
                Reading {
                    provider: self.name().to_string(),
                    taken_at: now,
                    status: ReadingStatus::Failed,
                    err,
                    windows: Vec::new(),
                    credits: Vec::new(),
                    available_credits: 0,
                    newer_err: String::new(),
                    plan: String::new(),
                },
                limits,
            );
        }

        (
            Reading {
                provider: self.name().to_string(),
                taken_at: now,
                status: ReadingStatus::Ok,
                err,
                windows,
                credits: Vec::new(),
                available_credits: 0,
                newer_err: String::new(),
                plan,
            },
            limits,
        )
    }

    fn resolve_accounts(&self) -> Vec<ResolvedAccount> {
        let accounts = self.accounts.read().unwrap_or_else(|e| e.into_inner());
        if accounts.is_empty() {
            return vec![ResolvedAccount {
                label: String::new(),
                dir: self.default_dir.clone(),
                is_default: true,
            }];
        }

        let tilde_home = infer_home_from_default(&self.default_dir);
        accounts
            .iter()
            .enumerate()
            .map(|(idx, acct)| {
                let dir = if acct.config_dir.trim().is_empty() {
                    self.default_dir.clone()
                } else {
                    expand_tilde(&acct.config_dir, tilde_home.as_deref())
                };
                let is_default = paths_equal(&dir, &self.default_dir);
                let label = if acct.name.is_empty() {
                    (idx + 1).to_string()
                } else {
                    acct.name.clone()
                };
                ResolvedAccount {
                    label,
                    dir,
                    is_default,
                }
            })
            .collect()
    }
}

impl ProviderReader for ClaudeReader {
    fn name(&self) -> &str {
        "claude"
    }

    fn read(&self) -> BoxFuture<'_, Reading> {
        Box::pin(self.read_usage())
    }

    fn configure(&self, cfg: &crate::config::Config) {
        *self.accounts.write().unwrap_or_else(|e| e.into_inner()) = cfg.claude_accounts();
    }

    fn read_with_limits(&self) -> BoxFuture<'_, (Reading, Vec<Limited>)> {
        Box::pin(self.read_accounts())
    }
}

struct ResolvedAccount {
    label: String,
    dir: PathBuf,
    is_default: bool,
}

fn format_account_error(label: &str, err: &str) -> String {
    if label.is_empty() {
        err.to_string()
    } else {
        format!("account {label}: {err}")
    }
}

fn infer_home_from_default(default_dir: &Path) -> Option<PathBuf> {
    if default_dir.file_name() == Some(OsStr::new(".claude"))
        && let Some(parent) = default_dir.parent()
        && !parent.as_os_str().is_empty()
    {
        return Some(parent.to_path_buf());
    }
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

fn expand_tilde(raw: &str, home: Option<&Path>) -> PathBuf {
    if raw == "~"
        && let Some(h) = home
    {
        return h.to_path_buf();
    }
    if let Some(rest) = raw.strip_prefix("~/")
        && let Some(h) = home
    {
        return h.join(rest);
    }
    PathBuf::from(raw)
}

fn paths_equal(a: &Path, b: &Path) -> bool {
    if let (Ok(ca), Ok(cb)) = (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        return ca == cb;
    }
    normalize_lexical(a) == normalize_lexical(b)
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp.as_os_str());
                }
            }
            _ => out.push(comp.as_os_str()),
        }
    }
    out
}

fn credentials_match(a: &OAuthCredentials, b: &OAuthCredentials) -> bool {
    (!a.access_token.is_empty() && a.access_token == b.access_token)
        || matches!(
            (&a.refresh_token, &b.refresh_token),
            (Some(ra), Some(rb)) if !ra.is_empty() && ra == rb
        )
}

/// Computes the macOS Keychain generic-password service name for a Claude config directory.
pub fn keychain_service_name(config_dir: &Path, is_default: bool) -> String {
    if is_default {
        return KEYCHAIN_SERVICE.to_string();
    }
    let dir_str = config_dir.to_string_lossy();
    let trimmed = dir_str.trim_end_matches('/');
    let key = if trimmed.is_empty() {
        dir_str.as_ref()
    } else {
        trimmed
    };
    let mut hasher = Sha256::new();
    hasher.update(key.as_bytes());
    let digest = hasher.finalize();
    let mut suffix = String::with_capacity(8);
    for b in &digest[..4] {
        let _ = write!(&mut suffix, "{b:02x}");
    }
    format!("{KEYCHAIN_SERVICE}-{suffix}")
}

/// The account name Claude Code stores its keychain item under: `$USER`, else
/// the OS user name (Claude Code's getUsername()).
#[cfg(target_os = "macos")]
fn keychain_account_name() -> String {
    if let Some(user) = std::env::var_os("USER").filter(|u| !u.is_empty()) {
        return user.to_string_lossy().into_owned();
    }
    // SAFETY: getpwuid returns a pointer into static storage or null; the name
    // is copied out before any other call could overwrite it.
    unsafe {
        let pw = libc::getpwuid(libc::getuid());
        if !pw.is_null() && !(*pw).pw_name.is_null() {
            return std::ffi::CStr::from_ptr((*pw).pw_name)
                .to_string_lossy()
                .into_owned();
        }
    }
    String::new()
}

#[cfg(target_os = "macos")]
fn load_keychain_credentials(
    config_dir: &Path,
    is_default: bool,
) -> Result<Option<OAuthCredentials>, String> {
    let service = keychain_service_name(config_dir, is_default);
    if let Some(bytes) = query_keychain_service(&service)? {
        return parse_credentials_bytes(&bytes);
    }
    if !is_default
        && let Ok(canon) = std::fs::canonicalize(config_dir)
        && canon != config_dir
    {
        let canon_service = keychain_service_name(&canon, false);
        if canon_service != service
            && let Some(bytes) = query_keychain_service(&canon_service)?
        {
            return parse_credentials_bytes(&bytes);
        }
    }
    Ok(None)
}

/// Reads one item with Apple's `security` tool, which already has access to the
/// items Claude Code saves. With a direct read macOS asks the user to allow
/// `swarmyard`, and asks again whenever Claude Code renews its sign-in, because
/// saving the item resets who may read it.
#[cfg(target_os = "macos")]
fn query_keychain_service(service: &str) -> Result<Option<Vec<u8>>, String> {
    /// `errSecItemNotFound`, as the tool's exit code.
    const NOT_FOUND: i32 = 44;

    // Claude Code keys its item on the user name as well as the service, and
    // a stale item under another account name can share the service; match
    // both, as Claude Code does.
    let out = std::process::Command::new("/usr/bin/security")
        .args(["find-generic-password", "-w", "-s", service, "-a"])
        .arg(keychain_account_name())
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("read keychain {service:?}: {e}"))?;
    match out.status.code() {
        Some(0) => Ok(Some(keychain_tool_secret(&out.stdout))),
        Some(NOT_FOUND) => Ok(None),
        _ => Err(format!(
            "read keychain {service:?}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )),
    }
}

/// The secret in the tool's output: the text and a newline, or the bytes as hex
/// when the secret is not plain ASCII. The secret is JSON, so it is never valid hex.
#[cfg(target_os = "macos")]
fn keychain_tool_secret(out: &[u8]) -> Vec<u8> {
    let text = out.trim_ascii();
    let digit = |b: u8| char::from(b).to_digit(16).map(|d| d as u8);
    if let (pairs, []) = text.as_chunks::<2>()
        && let Some(bytes) = pairs
            .iter()
            .map(|&[hi, lo]| Some(digit(hi)? << 4 | digit(lo)?))
            .collect()
    {
        return bytes;
    }
    text.to_vec()
}

pub fn read_credentials_file(config_dir: &Path) -> Result<Option<OAuthCredentials>, String> {
    let path = config_dir.join(".credentials.json");
    match std::fs::read(&path) {
        Ok(bytes) => parse_credentials_bytes(&bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("read {}: {e}", path.display())),
    }
}

pub fn parse_credentials_bytes(bytes: &[u8]) -> Result<Option<OAuthCredentials>, String> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct CredentialsFile {
        claude_ai_oauth: Option<RawOAuth>,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct RawOAuth {
        access_token: Option<String>,
        refresh_token: Option<String>,
        expires_at: Option<serde_json::Value>,
        subscription_type: Option<String>,
        rate_limit_tier: Option<String>,
    }

    let parsed: CredentialsFile =
        serde_json::from_slice(bytes).map_err(|e| format!("parse credentials json: {e}"))?;
    let Some(oauth) = parsed.claude_ai_oauth else {
        return Ok(None);
    };
    let Some(access_token) = oauth.access_token.filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let refresh_token = oauth.refresh_token.filter(|s| !s.is_empty());
    let expires_at = match oauth.expires_at {
        None | Some(serde_json::Value::Null) => None,
        Some(v) => Some(parse_expires_at(&v)?),
    };
    let plan = oauth.rate_limit_tier.or(oauth.subscription_type);
    Ok(Some(OAuthCredentials {
        plan: plan.unwrap_or_default(),
        access_token,
        refresh_token,
        expires_at,
    }))
}

fn parse_expires_at(val: &serde_json::Value) -> Result<Timestamp, String> {
    match val {
        serde_json::Value::Number(n) => {
            let ms = n
                .as_i64()
                .or_else(|| n.as_f64().map(|f| f as i64))
                .ok_or_else(|| format!("invalid expiresAt number {n}"))?;
            Timestamp::from_millisecond(ms)
                .map_err(|e| format!("invalid expiresAt unix ms {ms}: {e}"))
        }
        serde_json::Value::String(s) => {
            if let Ok(ms) = s.parse::<i64>() {
                Timestamp::from_millisecond(ms)
                    .map_err(|e| format!("invalid expiresAt unix ms {ms}: {e}"))
            } else {
                s.parse::<Timestamp>()
                    .map_err(|e| format!("invalid expiresAt timestamp {s:?}: {e}"))
            }
        }
        other => Err(format!("invalid expiresAt value {other}")),
    }
}

fn parse_usage_windows(
    resp: &UsageResponse,
    account: &str,
    read_at: Timestamp,
    active: bool,
) -> Vec<Window> {
    let mut out = Vec::new();
    if let Some(seven_day) = &resp.seven_day {
        out.push(to_window(
            seven_day,
            QUOTA_WEEKLY,
            account,
            WEEK,
            read_at,
            active,
        ));
    }
    if let Some(five_hour) = &resp.five_hour {
        out.push(to_window(
            five_hour,
            QUOTA_FIVE_HOUR,
            account,
            FIVE_HOURS,
            read_at,
            active,
        ));
    }
    if let Some(limits) = resp.extra.get("limits").and_then(|v| v.as_array()) {
        for entry in limits {
            let Some(display_name) = entry
                .get("scope")
                .and_then(|s| s.get("model"))
                .and_then(|m| m.get("display_name"))
                .and_then(|d| d.as_str())
                .map(str::trim)
                .filter(|d| !d.is_empty())
            else {
                continue;
            };
            let Some(percent) = entry.get("percent").and_then(|p| p.as_f64()) else {
                continue;
            };
            if !percent.is_finite() {
                continue;
            }
            let resets_at = match entry.get("resets_at") {
                None | Some(serde_json::Value::Null) => None,
                Some(serde_json::Value::String(s)) => Some(s.clone()),
                Some(_) => {
                    out.push(unmeasured_window(
                        &display_name.to_lowercase(),
                        account,
                        WEEK,
                        read_at,
                        active,
                    ));
                    continue;
                }
            };
            let win = UsageWindow {
                utilization: Some(percent),
                resets_at,
            };
            out.push(to_window(
                &win,
                &display_name.to_lowercase(),
                account,
                WEEK,
                read_at,
                active,
            ));
        }
    }
    out
}

fn to_window(
    win: &UsageWindow,
    quota: &str,
    account: &str,
    length: SignedDuration,
    read_at: Timestamp,
    active: bool,
) -> Window {
    let Some(pct) = win.utilization.filter(|v| v.is_finite()) else {
        return unmeasured_window(quota, account, length, read_at, active);
    };
    let resets_at = match win.resets_at.as_deref().map(str::trim) {
        None | Some("") => read_at + length,
        Some(raw) => match raw.parse::<Timestamp>() {
            Ok(ts) => ts,
            Err(_) => return unmeasured_window(quota, account, length, read_at, active),
        },
    };
    Window {
        quota: quota.to_string(),
        account: account.to_string(),
        used_pct: pct,
        resets_at,
        length,
        read_at,
        ok: true,
        active,
    }
}

fn unmeasured_window(
    quota: &str,
    account: &str,
    length: SignedDuration,
    read_at: Timestamp,
    active: bool,
) -> Window {
    Window {
        quota: quota.to_string(),
        account: account.to_string(),
        used_pct: 0.0,
        resets_at: Timestamp::UNIX_EPOCH,
        length,
        read_at,
        ok: false,
        active,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    struct FakeCredStore {
        entries: HashMap<PathBuf, Result<Option<OAuthCredentials>, String>>,
    }

    impl CredentialStore for FakeCredStore {
        fn load(
            &self,
            config_dir: &Path,
            _is_default: bool,
        ) -> Result<Option<OAuthCredentials>, String> {
            match self.entries.get(config_dir) {
                Some(Ok(opt)) => Ok(opt.clone()),
                Some(Err(e)) => Err(e.clone()),
                None => Ok(None),
            }
        }
    }

    struct FakeUsageClient {
        responses: HashMap<String, Result<UsageResponse, String>>,
        seen_tokens: Mutex<Vec<String>>,
    }

    impl FakeUsageClient {
        fn new(responses: HashMap<String, Result<UsageResponse, String>>) -> Self {
            Self {
                responses,
                seen_tokens: Mutex::new(Vec::new()),
            }
        }
    }

    impl UsageClient for FakeUsageClient {
        fn fetch_usage<'a>(
            &'a self,
            access_token: &'a str,
        ) -> BoxFuture<'a, Result<UsageResponse, FetchError>> {
            self.seen_tokens
                .lock()
                .unwrap()
                .push(access_token.to_string());
            let res = match self.responses.get(access_token) {
                Some(r) => r.clone(),
                None => Err(format!("unexpected token {access_token}")),
            };
            Box::pin(async move { res.map_err(FetchError::from) })
        }
    }

    #[test]
    fn retry_after_also_accepts_an_http_date() {
        let header = "Mon, 07 Dec 2026 17:51:00 GMT";
        assert_eq!(
            retry_after(header, fixed_now()),
            Some(SignedDuration::from_mins(20))
        );
        assert_eq!(retry_after("-3", fixed_now()), None);
    }

    #[tokio::test]
    async fn a_refusal_says_how_long_to_wait() {
        use std::io::{Read, Write};
        for (header, asked) in [
            ("retry-after: 1200\r\n", Some(1200)),
            ("retry-after: 0\r\n", Some(0)),
            ("retry-after: broken\r\n", None),
            ("", None),
        ] {
            let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/usage", server.local_addr().unwrap());
            let answer = format!(
                "HTTP/1.1 429 Too Many Requests\r\n{header}anthropic-ratelimit-requests-limit: 17\r\nanthropic-ratelimit-requests-remaining: 0\r\nanthropic-ratelimit-requests-reset: 2026-12-07T17:31:00Z\r\ncontent-length: 12\r\nconnection: close\r\n\r\n"
            );
            std::thread::spawn(move || {
                let (mut conn, _) = server.accept().unwrap();
                let _ = conn.read(&mut [0; 4096]);
                conn.write_all(answer.as_bytes()).unwrap();
            });
            let err = (HttpUsageClient::with_url(url).fetch_usage("t").await).unwrap_err();
            assert!(err.text.contains("429"), "{}", err.text);
            let retry_after = asked.map(SignedDuration::from_secs);
            assert_eq!(
                err.limited,
                Some(Limited {
                    retry_after,
                    request_limit: Some(17),
                    requests_remaining: Some(0),
                    requests_reset: Some(fixed_now())
                })
            );
        }
    }

    fn fixed_now() -> Timestamp {
        "2026-12-07T17:31:00Z".parse().unwrap()
    }

    fn fixture_path(name: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("claude")
            .join(name)
    }

    fn read_fixture_usage(name: &str) -> UsageResponse {
        let bytes = std::fs::read(fixture_path(name)).unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn read_fixture_creds(name: &str) -> OAuthCredentials {
        let bytes = std::fs::read(fixture_path(name)).unwrap();
        parse_credentials_bytes(&bytes).unwrap().unwrap()
    }

    #[tokio::test]
    async fn parses_weekly_five_hour_and_scoped_limits_from_fixture() {
        let tmp = tempfile::tempdir().unwrap();
        let dir1 = tmp.path().join("acct1");
        let dir2 = tmp.path().join(".claude");
        let mut creds = HashMap::new();
        creds.insert(
            dir1.clone(),
            Ok(Some(OAuthCredentials {
                plan: String::new(),
                access_token: "tok-1".into(),
                refresh_token: Some("ref-1".into()),
                expires_at: Some("2026-12-20T00:00:00Z".parse().unwrap()),
            })),
        );
        creds.insert(
            dir2.clone(),
            Ok(Some(read_fixture_creds("credentials-valid.json"))),
        );

        let mut responses = HashMap::new();
        responses.insert("tok-1".into(), Ok(read_fixture_usage("usage-full.json")));
        responses.insert(
            "test-access-token-valid".into(),
            Ok(read_fixture_usage("usage-partial.json")),
        );

        let reader = ClaudeReader::with_deps(
            vec![
                ClaudeAccount {
                    name: "1".into(),
                    config_dir: dir1.to_string_lossy().into_owned(),
                },
                ClaudeAccount {
                    name: "2".into(),
                    config_dir: dir2.to_string_lossy().into_owned(),
                },
            ],
            dir2.clone(),
            Arc::new(FakeCredStore { entries: creds }),
            Arc::new(FakeUsageClient::new(responses)),
            Arc::new(fixed_now),
        );

        let r = reader.read_usage().await;
        assert_eq!(r.status, ReadingStatus::Ok, "err: {}", r.err);
        // acct1: weekly, five_hour, fable (non-model & null-percent limits ignored, extra_usage ignored)
        // acct2: weekly (0%, resets now+7d), five_hour (utilization null -> ok: false)
        assert_eq!(r.windows.len(), 5, "windows: {:?}", r.windows);

        let acct1_weekly = r
            .windows
            .iter()
            .find(|w| w.account == "1" && w.quota == "weekly")
            .unwrap();
        assert!(acct1_weekly.ok);
        assert!(!acct1_weekly.active);
        assert_eq!(acct1_weekly.used_pct, 42.0);
        assert_eq!(acct1_weekly.length, WEEK);
        assert_eq!(
            acct1_weekly.resets_at,
            "2026-12-08T22:00:00.309910Z".parse::<Timestamp>().unwrap()
        );

        let acct1_5h = r
            .windows
            .iter()
            .find(|w| w.account == "1" && w.quota == "five_hour")
            .unwrap();
        assert!(acct1_5h.ok);
        assert_eq!(acct1_5h.used_pct, 12.5);
        assert_eq!(acct1_5h.length, FIVE_HOURS);

        let acct1_fable = r
            .windows
            .iter()
            .find(|w| w.account == "1" && w.quota == "fable")
            .unwrap();
        assert!(acct1_fable.ok);
        assert_eq!(acct1_fable.used_pct, 7.0);
        assert_eq!(acct1_fable.length, WEEK);

        let acct2_weekly = r
            .windows
            .iter()
            .find(|w| w.account == "2" && w.quota == "weekly")
            .unwrap();
        assert!(acct2_weekly.ok);
        assert!(acct2_weekly.active);
        assert_eq!(acct2_weekly.used_pct, 0.0);
        assert_eq!(acct2_weekly.resets_at, fixed_now() + WEEK);

        let acct2_5h = r
            .windows
            .iter()
            .find(|w| w.account == "2" && w.quota == "five_hour")
            .unwrap();
        assert!(!acct2_5h.ok);
        assert!(acct2_5h.active);
    }

    #[tokio::test]
    async fn expired_or_missing_token_is_unmeasured_not_an_error_for_others() {
        let tmp = tempfile::tempdir().unwrap();
        let dir_valid = tmp.path().join(".claude");
        let dir_expired = tmp.path().join("expired");
        let dir_missing = tmp.path().join("missing");

        let mut creds = HashMap::new();
        creds.insert(
            dir_valid.clone(),
            Ok(Some(read_fixture_creds("credentials-valid.json"))),
        );
        creds.insert(
            dir_expired.clone(),
            Ok(Some(read_fixture_creds("credentials-expired.json"))),
        );
        creds.insert(dir_missing.clone(), Ok(None));

        let mut responses = HashMap::new();
        responses.insert(
            "test-access-token-valid".into(),
            Ok(read_fixture_usage("usage-full.json")),
        );
        let client = Arc::new(FakeUsageClient::new(responses));

        let reader = ClaudeReader::with_deps(
            vec![
                ClaudeAccount {
                    name: "primary".into(),
                    config_dir: dir_valid.to_string_lossy().into_owned(),
                },
                ClaudeAccount {
                    name: "expired".into(),
                    config_dir: dir_expired.to_string_lossy().into_owned(),
                },
                ClaudeAccount {
                    name: "missing".into(),
                    config_dir: dir_missing.to_string_lossy().into_owned(),
                },
            ],
            dir_valid,
            Arc::new(FakeCredStore { entries: creds }),
            client.clone(),
            Arc::new(fixed_now),
        );

        let r = reader.read_usage().await;
        assert_eq!(r.status, ReadingStatus::Ok);
        // Never fetches usage for expired or missing tokens.
        assert_eq!(
            *client.seen_tokens.lock().unwrap(),
            vec!["test-access-token-valid".to_string()]
        );

        let exp = r
            .windows
            .iter()
            .filter(|w| w.account == "expired")
            .collect::<Vec<_>>();
        assert_eq!(exp.len(), 1);
        assert!(!exp[0].ok);
        assert_eq!(exp[0].quota, QUOTA_WEEKLY);

        let miss = r
            .windows
            .iter()
            .filter(|w| w.account == "missing")
            .collect::<Vec<_>>();
        assert_eq!(miss.len(), 1);
        assert!(!miss[0].ok);
    }

    #[tokio::test]
    async fn active_account_matches_default_credentials_when_dirs_differ() {
        let tmp = tempfile::tempdir().unwrap();
        let default_dir = tmp.path().join(".claude");
        let acct1_dir = tmp.path().join("acct1");
        let acct2_dir = tmp.path().join("acct2");

        let valid_creds = read_fixture_creds("credentials-valid.json");
        let mut creds = HashMap::new();
        creds.insert(default_dir.clone(), Ok(Some(valid_creds.clone())));
        creds.insert(
            acct1_dir.clone(),
            Ok(Some(OAuthCredentials {
                plan: String::new(),
                access_token: "other-tok".into(),
                refresh_token: Some("other-ref".into()),
                expires_at: None,
            })),
        );
        creds.insert(acct2_dir.clone(), Ok(Some(valid_creds)));

        let mut responses = HashMap::new();
        responses.insert(
            "other-tok".into(),
            Ok(read_fixture_usage("usage-partial.json")),
        );
        responses.insert(
            "test-access-token-valid".into(),
            Ok(read_fixture_usage("usage-partial.json")),
        );

        let reader = ClaudeReader::with_deps(
            vec![
                ClaudeAccount {
                    name: "one".into(),
                    config_dir: acct1_dir.to_string_lossy().into_owned(),
                },
                ClaudeAccount {
                    name: "two".into(),
                    config_dir: acct2_dir.to_string_lossy().into_owned(),
                },
            ],
            default_dir,
            Arc::new(FakeCredStore { entries: creds }),
            Arc::new(FakeUsageClient::new(responses)),
            Arc::new(fixed_now),
        );

        let r = reader.read_usage().await;
        assert_eq!(r.status, ReadingStatus::Ok);
        for w in &r.windows {
            assert_eq!(w.active, w.account == "two", "window: {w:?}");
        }
    }

    #[tokio::test]
    async fn missing_object_means_no_window_and_malformed_reset_is_unmeasured() {
        let tmp = tempfile::tempdir().unwrap();
        let default_dir = tmp.path().join(".claude");
        let mut creds = HashMap::new();
        creds.insert(
            default_dir.clone(),
            Ok(Some(read_fixture_creds("credentials-valid.json"))),
        );

        let usage: UsageResponse = serde_json::from_str(
            r#"{
              "seven_day": {"utilization": 50.0, "resets_at": "soon"}
            }"#,
        )
        .unwrap();
        let mut responses = HashMap::new();
        responses.insert("test-access-token-valid".into(), Ok(usage));

        let reader = ClaudeReader::with_deps(
            vec![],
            default_dir,
            Arc::new(FakeCredStore { entries: creds }),
            Arc::new(FakeUsageClient::new(responses)),
            Arc::new(fixed_now),
        );

        let r = reader.read_usage().await;
        assert_eq!(r.status, ReadingStatus::Ok);
        // Only seven_day was present; five_hour was omitted so no five_hour window exists.
        assert_eq!(r.windows.len(), 1);
        assert_eq!(r.windows[0].quota, QUOTA_WEEKLY);
        assert!(!r.windows[0].ok);
        assert!(r.windows[0].active);
        assert_eq!(r.windows[0].account, "");
    }

    #[tokio::test]
    async fn http_error_on_sole_account_fails_reading() {
        let tmp = tempfile::tempdir().unwrap();
        let default_dir = tmp.path().join(".claude");
        let mut creds = HashMap::new();
        creds.insert(
            default_dir.clone(),
            Ok(Some(read_fixture_creds("credentials-valid.json"))),
        );

        let mut responses = HashMap::new();
        responses.insert(
            "test-access-token-valid".into(),
            Err("HTTP 500 Internal Server Error".into()),
        );

        let reader = ClaudeReader::with_deps(
            vec![],
            default_dir,
            Arc::new(FakeCredStore { entries: creds }),
            Arc::new(FakeUsageClient::new(responses)),
            Arc::new(fixed_now),
        );

        let r = reader.read_usage().await;
        assert_eq!(r.status, ReadingStatus::Failed);
        assert!(r.err.contains("500"));
        assert!(r.windows.is_empty());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn keychain_tool_output_is_text_or_hex() {
        assert_eq!(keychain_tool_secret(b"{\"a\":1}\n"), b"{\"a\":1}");
        assert_eq!(
            keychain_tool_secret(b"7b2261223a22c3a9227d\n"),
            "{\"a\":\"\u{e9}\"}".as_bytes()
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_missing_keychain_item_is_not_an_error() {
        let found = query_keychain_service("swarmyard test: no such item");
        assert_eq!(found, Ok(None));
    }

    #[test]
    fn keychain_service_name_hashes_non_default_dir() {
        assert_eq!(
            keychain_service_name(Path::new("/tmp/.claude"), true),
            "Claude Code-credentials"
        );
        let svc = keychain_service_name(Path::new("/tmp/.claude-secondary/"), false);
        assert!(svc.starts_with("Claude Code-credentials-"));
        assert_eq!(svc.len(), "Claude Code-credentials-".len() + 8);
        // Trailing slash normalized to match dir without trailing slash.
        assert_eq!(
            svc,
            keychain_service_name(Path::new("/tmp/.claude-secondary"), false)
        );
    }

    #[test]
    fn reads_credentials_file_from_temp_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let raw = std::fs::read(fixture_path("credentials-valid.json")).unwrap();
        std::fs::write(tmp.path().join(".credentials.json"), raw).unwrap();
        let creds = read_credentials_file(tmp.path()).unwrap().unwrap();
        assert_eq!(creds.access_token, "test-access-token-valid");
        assert_eq!(
            creds.refresh_token.as_deref(),
            Some("test-refresh-token-valid")
        );
        assert_eq!(
            creds.expires_at,
            Some(Timestamp::from_millisecond(1_800_000_000_000).unwrap())
        );

        let empty_dir = tempfile::tempdir().unwrap();
        assert_eq!(read_credentials_file(empty_dir.path()).unwrap(), None);
    }

    fn account(name: &str, dir: &Path) -> ClaudeAccount {
        ClaudeAccount {
            name: name.into(),
            config_dir: dir.to_string_lossy().into_owned(),
        }
    }

    fn valid_creds(token: &str) -> Result<Option<OAuthCredentials>, String> {
        Ok(Some(OAuthCredentials {
            plan: String::new(),
            access_token: token.into(),
            refresh_token: None,
            expires_at: Some("2026-12-20T00:00:00Z".parse().unwrap()),
        }))
    }

    #[tokio::test]
    async fn one_success_does_not_hide_two_refused_accounts() {
        struct Mixed;
        impl UsageClient for Mixed {
            fn fetch_usage<'a>(
                &'a self,
                token: &'a str,
            ) -> BoxFuture<'a, Result<UsageResponse, FetchError>> {
                Box::pin(async move {
                    if token == "ok" {
                        return Ok(read_fixture_usage("usage-partial.json"));
                    }
                    Err(FetchError {
                        text: "GET example returned HTTP 429".into(),
                        limited: Some(Limited {
                            retry_after: Some(SignedDuration::from_secs(token.parse().unwrap())),
                            ..Default::default()
                        }),
                    })
                })
            }
        }
        let tmp = tempfile::tempdir().unwrap();
        let dirs = ["one", "two", "three"].map(|name| tmp.path().join(name));
        let reader = ClaudeReader::with_deps(
            dirs.iter().map(|dir| account("", dir)).collect(),
            dirs[0].clone(),
            Arc::new(FakeCredStore {
                entries: dirs
                    .into_iter()
                    .zip(["3233", "ok", "0"].map(valid_creds))
                    .collect(),
            }),
            Arc::new(Mixed),
            Arc::new(fixed_now),
        );
        let (reading, limits) = reader.read_with_limits().await;
        assert_eq!(reading.status, ReadingStatus::Ok);
        assert_eq!(limits.len(), 2);
        assert_eq!(limits[0].retry_after, Some(SignedDuration::from_secs(3233)));
        assert_eq!(limits[1].retry_after, Some(SignedDuration::ZERO));
    }

    #[tokio::test]
    async fn configure_reads_the_accounts_from_config() {
        let tmp = tempfile::tempdir().unwrap();
        let default_dir = tmp.path().join(".claude");
        let work = tmp.path().join(".claude-work");
        let cfg = crate::config::Config::from_yaml(&format!(
            "providers:\n  claude:\n    accounts:\n      - {{name: work, config_dir: {}}}\n  codex: {{}}\n  antigravity: {{}}\nmodels:\n  opus: {{provider: claude, cli_model_id: opus, wrapper: claude-agent, tier: frontier}}\nkinds:\n  review: frontier\n",
            work.display()
        ), "test")
        .unwrap();
        let client = Arc::new(FakeUsageClient::new(HashMap::from([(
            "tok-work".to_string(),
            Ok(read_fixture_usage("usage-partial.json")),
        )])));
        let reader = ClaudeReader::with_deps(
            Vec::new(),
            default_dir,
            Arc::new(FakeCredStore {
                entries: HashMap::from([(work.clone(), valid_creds("tok-work"))]),
            }),
            client.clone(),
            Arc::new(fixed_now),
        );
        reader.configure(&cfg);
        let r = reader.read_usage().await;
        assert_eq!(r.status, ReadingStatus::Ok, "err: {}", r.err);
        assert!(
            r.windows.iter().all(|w| w.account == "work"),
            "{:?}",
            r.windows
        );
        assert_eq!(
            *client.seen_tokens.lock().unwrap(),
            vec!["tok-work".to_string()]
        );
    }

    #[tokio::test]
    async fn real_errors_are_not_hidden_by_an_account_without_a_token() {
        let tmp = tempfile::tempdir().unwrap();
        let (a, b, c) = (
            tmp.path().join("a"),
            tmp.path().join("b"),
            tmp.path().join("c"),
        );
        let reader = |accounts: Vec<ClaudeAccount>, ok_token: bool| {
            let mut responses = HashMap::from([(
                "tok-b".to_string(),
                Err::<UsageResponse, String>("HTTP 500".to_string()),
            )]);
            if ok_token {
                responses.insert("tok-c".into(), Ok(read_fixture_usage("usage-partial.json")));
            }
            ClaudeReader::with_deps(
                accounts,
                tmp.path().join(".claude"),
                Arc::new(FakeCredStore {
                    entries: HashMap::from([
                        (a.clone(), Ok(None)),
                        (b.clone(), valid_creds("tok-b")),
                        (c.clone(), valid_creds("tok-c")),
                    ]),
                }),
                Arc::new(FakeUsageClient::new(responses)),
                Arc::new(fixed_now),
            )
        };

        // Nothing measured: one account has no token, the other fails.
        let r = reader(vec![account("a", &a), account("b", &b)], false)
            .read_usage()
            .await;
        assert_eq!(r.status, ReadingStatus::Failed);
        assert!(r.err.contains("HTTP 500"), "{}", r.err);

        // One account measured: the reading counts, and the error stays visible.
        let r = reader(vec![account("b", &b), account("c", &c)], true)
            .read_usage()
            .await;
        assert_eq!(r.status, ReadingStatus::Ok);
        assert!(r.err.contains("HTTP 500"), "{}", r.err);
        assert!(r.windows.iter().any(|w| w.account == "c" && w.ok));
    }
}

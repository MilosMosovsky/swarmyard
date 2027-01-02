//! Asks the Claude Code CLI for the usage of its login (`get_usage`).

use crate::BoxFuture;
use crate::config::ClaudeAccount;
use crate::provider::{
    KillGroup, ProviderReader, QUOTA_WEEKLY, Reading, ReadingStatus, Window, login_hash, plan_size,
};
use crate::runner::lockdown::exec_env_removals;
use jiff::{SignedDuration, Timestamp};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Take};
use tokio::process::ChildStdout;

pub const QUOTA_FIVE_HOUR: &str = "five_hour";

/// It answers within seconds. Two accounts with all waits stay below the time that
/// the app and `usage_turn` give one reading.
const CLI_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_LINE: u64 = 256 * 1024;
const MAX_OUTPUT: u64 = 1024 * 1024;
const LOGIN_CHANGED: &str = "the login changed during the check";

/// Variables that switch login or backend, besides those no worker gets.
const CLAUDE_EXTRA_ENV_REMOVALS: [&str; 7] = [
    "CLAUDE_CONFIG_DIR",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
    "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
    "CLAUDE_CODE_USE_FOUNDRY",
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_CUSTOM_HEADERS",
];

const WEEK: SignedDuration = SignedDuration::from_hours(7 * 24);
pub(crate) const FIVE_HOURS: SignedDuration = SignedDuration::from_hours(5);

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

/// The answer to `get_usage`.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
pub struct CliUsage {
    pub subscription_type: Option<String>,
    /// False without a login that has a subscription.
    #[serde(default)]
    pub rate_limits_available: bool,
    pub rate_limits: Option<UsageResponse>,
}

/// Asks Claude Code for the usage of the login in `config_dir`, or of its default
/// login without one.
pub trait UsageClient: Send + Sync {
    fn fetch_usage<'a>(
        &'a self,
        config_dir: Option<&'a Path>,
    ) -> BoxFuture<'a, Result<CliUsage, String>>;
}

pub struct CliUsageClient {
    program: PathBuf,
    timeout: Duration,
}

impl CliUsageClient {
    pub fn new(program: impl Into<PathBuf>, timeout: Duration) -> Self {
        Self {
            program: program.into(),
            timeout,
        }
    }

    async fn ask(&self, config_dir: Option<&Path>) -> Result<CliUsage, String> {
        let mut cmd = tokio::process::Command::new(&self.program);
        // No settings, hooks, MCP servers or project files: only the login counts.
        cmd.args(["-p", "--input-format", "stream-json"])
            .args(["--output-format", "stream-json", "--verbose"])
            .args(["--no-session-persistence", "--strict-mcp-config"])
            .args(["--setting-sources", ""])
            .current_dir(std::env::temp_dir())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0)
            .kill_on_drop(true);
        // Keep the child on its subscription login rather than an API key or other backend.
        for key in exec_env_removals() {
            cmd.env_remove(key);
        }
        for key in CLAUDE_EXTRA_ENV_REMOVALS {
            cmd.env_remove(key);
        }
        if let Some(dir) = config_dir {
            cmd.env("CLAUDE_CONFIG_DIR", dir);
        }
        let mut child = cmd.spawn().map_err(|e| e.to_string())?;
        // After `child`, so that it is dropped first: the group dies while its
        // leader is not collected, and its number cannot belong to anyone else.
        let mut group = KillGroup::new(child.id().ok_or("no child pid")? as i32);
        let mut stdin = child.stdin.take().ok_or("no stdin")?;
        let stdout = child.stdout.take().ok_or("no stdout")?;
        let mut stdout = BufReader::new(stdout.take(MAX_OUTPUT));
        let request = json!({
            "type": "control_request",
            "request_id": "usage",
            // The behaviors are statistics from local transcripts, slow to collect.
            "request": {"subtype": "get_usage", "skip_behaviors": true},
        });
        let answer = tokio::time::timeout(self.timeout, async {
            // It may end before it reads this. What it said then tells more.
            let _ = stdin.write_all(format!("{request}\n").as_bytes()).await;
            let _ = stdin.flush().await;
            while let Some(line) = read_bounded_line(&mut stdout).await? {
                if let Some(answer) = usage_answer(&line) {
                    return answer;
                }
            }
            Err("it ended without an answer".to_string())
        })
        .await;
        drop(stdin);
        drop(stdout);
        group.kill_now();
        let _ = child.start_kill();
        let _ = child.wait().await;
        answer.unwrap_or_else(|_| Err(format!("no answer within {}s", self.timeout.as_secs())))
    }
}

async fn read_bounded_line(
    stdout: &mut BufReader<Take<ChildStdout>>,
) -> Result<Option<String>, String> {
    let mut line = Vec::new();
    let n = stdout
        .take(MAX_LINE + 1)
        .read_until(b'\n', &mut line)
        .await
        .map_err(|e| e.to_string())?;
    if n == 0 {
        if stdout.get_ref().limit() == 0 {
            return Err("output exceeded limit".into());
        }
        return Ok(None);
    }
    if line.ends_with(b"\n") {
        return Ok(Some(String::from_utf8_lossy(&line).into_owned()));
    }
    let cut = line.len() as u64 > MAX_LINE || stdout.get_ref().limit() == 0;
    if cut {
        return Err("output exceeded limit".into());
    }
    Ok(Some(String::from_utf8_lossy(&line).into_owned()))
}

/// The answer to our request, if this line of the output is one.
fn usage_answer(line: &str) -> Option<Result<CliUsage, String>> {
    let mut line: Value = serde_json::from_str(line).ok()?;
    if line["type"] != "control_response" || line["response"]["request_id"] != "usage" {
        return None;
    }
    let mut response = line["response"].take();
    if response["subtype"] != "success" {
        let why = response["error"].as_str().unwrap_or("it refused");
        return Some(Err(why.to_string()));
    }
    let usage = serde_json::from_value(response["response"].take());
    Some(usage.map_err(|e| format!("parse the answer: {e}")))
}

impl UsageClient for CliUsageClient {
    fn fetch_usage<'a>(
        &'a self,
        config_dir: Option<&'a Path>,
    ) -> BoxFuture<'a, Result<CliUsage, String>> {
        Box::pin(self.ask(config_dir))
    }
}

/// Who is signed in, from the profile that Claude Code keeps beside its settings.
#[derive(Debug, Clone, Default, PartialEq)]
struct Login {
    /// A hash, so that the database does not name the account. Empty when unknown.
    id: String,
    /// The subscription, such as `default_claude_max_20x`.
    plan: Option<String>,
}

impl Login {
    fn of(account: &ResolvedAccount) -> Self {
        // The standard `~/.claude` login keeps this file beside the folder, all others inside.
        let file = profile_path(account);
        let config: Option<Value> = std::fs::read(file)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok());
        let Some(config) = config else {
            return Self::default();
        };
        let profile = &config["oauthAccount"];
        let text = |key: &str| profile[key].as_str().filter(|s| !s.is_empty());
        Self {
            id: text("accountUuid").map_or_else(String::new, |account| {
                login_hash(&format!(
                    "{account}/{}",
                    text("organizationUuid").unwrap_or("")
                ))
            }),
            plan: text("userRateLimitTier")
                .or_else(|| text("organizationRateLimitTier"))
                .map(str::to_string),
        }
    }
}

fn profile_path(account: &ResolvedAccount) -> PathBuf {
    if account.is_home_default {
        account
            .dir
            .parent()
            .map_or_else(|| PathBuf::from(".claude.json"), |p| p.join(".claude.json"))
    } else {
        account.dir.join(".claude.json")
    }
}

pub struct ClaudeReader {
    /// Accounts from `providers.claude.accounts`; replaced by `configure`.
    accounts: RwLock<Vec<ClaudeAccount>>,
    /// The standard `~/.claude` folder (profile `~/.claude.json`).
    home_default_dir: PathBuf,
    /// The default login folder when no accounts are configured (`CLAUDE_CONFIG_DIR` or `~/.claude`).
    default_dir: PathBuf,
    client: Arc<dyn UsageClient>,
    now: Arc<dyn Fn() -> Timestamp + Send + Sync>,
}

impl ClaudeReader {
    /// Build a reader for the configured Claude accounts (or `CLAUDE_CONFIG_DIR` / `~/.claude` if empty).
    pub fn new(accounts: Vec<ClaudeAccount>, default_dir: PathBuf) -> Self {
        let (home_default_dir, default_dir) = split_default_dirs(default_dir);
        Self {
            accounts: RwLock::new(accounts),
            home_default_dir,
            default_dir,
            client: Arc::new(CliUsageClient::new("claude", CLI_TIMEOUT)),
            now: Arc::new(Timestamp::now),
        }
    }

    pub fn with_deps(
        accounts: Vec<ClaudeAccount>,
        default_dir: PathBuf,
        client: Arc<dyn UsageClient>,
        now: Arc<dyn Fn() -> Timestamp + Send + Sync>,
    ) -> Self {
        let (home_default_dir, default_dir) = split_default_dirs(default_dir);
        Self {
            accounts: RwLock::new(accounts),
            home_default_dir,
            default_dir,
            client,
            now,
        }
    }

    pub fn default_config_dir() -> PathBuf {
        env_claude_config_dir().unwrap_or_else(home_claude_dir)
    }

    /// The usage of one account and whose it is.
    async fn read_account(&self, account: &ResolvedAccount) -> (Login, Result<CliUsage, String>) {
        let login = Login::of(account);
        let dir = (!account.is_home_default).then_some(account.dir.as_path());
        let res = self.client.fetch_usage(dir).await;
        // An account switcher may replace the login at any moment.
        if Login::of(account).id != login.id {
            return (
                Login::default(),
                Err(format!("claude get_usage: {LOGIN_CHANGED}")),
            );
        }
        let usage = match res {
            Ok(usage) => {
                if usage.rate_limits_available && usage.rate_limits.is_none() {
                    Err("claude get_usage: Claude Code could not get the usage".into())
                } else {
                    Ok(usage)
                }
            }
            Err(e) => Err(format!("claude get_usage: {e}")),
        };
        (login, usage)
    }

    pub async fn read_usage(&self) -> Reading {
        let now = (self.now)();
        let accounts = self.resolve_accounts();
        let default_account = self.default_account();
        // Marks the configured account that shares the default login (`CLAUDE_CONFIG_DIR` or `~/.claude`).
        let active_login = Login::of(&default_account);
        let any_default = accounts.iter().any(|a| a.is_default);

        let mut windows = Vec::new();
        let mut errors = Vec::new();
        let mut logins = Vec::new();
        let mut any_success = false;
        let mut plan = String::new();
        for account in &accounts {
            let (login, usage) = self.read_account(account).await;
            let active = account.is_default
                || (!any_default && !login.id.is_empty() && login.id == active_login.id);
            let limits = match usage {
                Ok(usage) => {
                    let size = |plan: &str| plan_size("claude", plan);
                    let its = login.plan.or(usage.subscription_type).unwrap_or_default();
                    // Of several accounts the biggest plan counts.
                    if usage.rate_limits.is_some() && (plan.is_empty() || size(&its) > size(&plan))
                    {
                        plan = its;
                    }
                    usage.rate_limits
                }
                Err(e) => {
                    errors.push(format_account_error(&account.label, &e));
                    None
                }
            };
            logins.push((login.id, active));
            if let Some(limits) = limits {
                any_success = true;
                windows.extend(parse_usage_windows(&limits, &account.label, now, active));
            } else {
                windows.push(unmeasured_window(
                    QUOTA_WEEKLY,
                    &account.label,
                    WEEK,
                    now,
                    active,
                ));
            }
        }

        if !any_default && accounts.len() > 1 && Login::of(&default_account).id != active_login.id {
            return Reading {
                provider: self.name().to_string(),
                taken_at: now,
                status: ReadingStatus::Failed,
                err: format!("claude get_usage: {LOGIN_CHANGED}"),
                windows: Vec::new(),
                credits: Vec::new(),
                available_credits: 0,
                newer_err: String::new(),
                login: String::new(),
                plan: String::new(),
            };
        }

        // A real error fails the reading unless some account was measured; an
        // account without a subscription login is unmeasured, not a failure. Errors
        // on other accounts stay visible in `err` either way.
        let failed = !any_success && !errors.is_empty();
        let known = logins.iter().all(|(id, _)| !id.is_empty());
        let login = match logins.as_slice() {
            [(one, _)] => one.clone(),
            all if known => {
                let parts: Vec<String> = all
                    .iter()
                    .map(|(id, active)| format!("{id}:{}", u8::from(*active)))
                    .collect();
                login_hash(&parts.join("/"))
            }
            _ => String::new(),
        };
        Reading {
            provider: self.name().to_string(),
            taken_at: now,
            status: if failed {
                ReadingStatus::Failed
            } else {
                ReadingStatus::Ok
            },
            err: errors.join("; "),
            windows: if failed { Vec::new() } else { windows },
            credits: Vec::new(),
            available_credits: 0,
            newer_err: String::new(),
            login,
            plan,
        }
    }

    fn default_account(&self) -> ResolvedAccount {
        let is_home_default = paths_equal(&self.default_dir, &self.home_default_dir);
        let dir = if is_home_default {
            self.home_default_dir.clone()
        } else {
            self.default_dir.clone()
        };
        ResolvedAccount {
            label: String::new(),
            dir,
            is_home_default,
            is_default: true,
        }
    }

    fn resolve_accounts(&self) -> Vec<ResolvedAccount> {
        let accounts = self.accounts.read().unwrap_or_else(|e| e.into_inner());
        if accounts.is_empty() {
            return vec![self.default_account()];
        }

        let tilde_home = infer_home_from_default(&self.home_default_dir);
        accounts
            .iter()
            .enumerate()
            .map(|(idx, acct)| {
                let raw_dir = if acct.config_dir.trim().is_empty() {
                    self.default_dir.clone()
                } else {
                    absolutize(&expand_tilde(acct.config_dir.trim(), tilde_home.as_deref()))
                };
                let is_home_default = paths_equal(&raw_dir, &self.home_default_dir);
                let dir = if is_home_default {
                    self.home_default_dir.clone()
                } else {
                    raw_dir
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
                    is_home_default,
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
}

struct ResolvedAccount {
    label: String,
    dir: PathBuf,
    /// True when this folder is the standard `~/.claude` login (profile beside the folder,
    /// no `CLAUDE_CONFIG_DIR` passed to the child).
    is_home_default: bool,
    /// True when this folder is the active default login (`CLAUDE_CONFIG_DIR` or `~/.claude`).
    is_default: bool,
}

fn home_claude_dir() -> PathBuf {
    match std::env::var_os("HOME") {
        Some(home) if !home.is_empty() => PathBuf::from(home).join(".claude"),
        _ => PathBuf::from(".claude"),
    }
}

fn env_claude_config_dir() -> Option<PathBuf> {
    let raw = std::env::var_os("CLAUDE_CONFIG_DIR")?;
    if raw.is_empty() || raw.to_str().is_some_and(|s| s.trim().is_empty()) {
        return None;
    }
    Some(absolutize(Path::new(&raw)))
}

fn split_default_dirs(default_dir: PathBuf) -> (PathBuf, PathBuf) {
    let default_dir = absolutize(&default_dir);
    if let Some(env_dir) = env_claude_config_dir()
        && paths_equal(&default_dir, &env_dir)
    {
        return (absolutize(&home_claude_dir()), env_dir);
    }
    (default_dir.clone(), default_dir)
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

/// Resolves relative paths against the current directory and removes `.` and non-symlink `..`
/// without canonicalizing unrelated symlinks such as macOS `/var` -> `/private/var`.
fn absolutize(path: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    };
    let mut out = PathBuf::new();
    for comp in joined.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                let last_is_normal =
                    matches!(out.components().next_back(), Some(Component::Normal(_)));
                let last_is_symlink =
                    std::fs::symlink_metadata(&out).is_ok_and(|meta| meta.file_type().is_symlink());
                if last_is_normal && !last_is_symlink {
                    out.pop();
                } else {
                    out.push(comp.as_os_str());
                }
            }
            _ => out.push(comp.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

fn paths_equal(a: &Path, b: &Path) -> bool {
    canonicalize_best_effort(a) == canonicalize_best_effort(b)
}

fn canonicalize_best_effort(path: &Path) -> PathBuf {
    fn resolve(path: &Path, depth: u8) -> PathBuf {
        if depth == 0 {
            return normalize_lexical(path);
        }
        if let Ok(canon) = std::fs::canonicalize(path) {
            return canon;
        }
        let mut cur = PathBuf::new();
        for comp in path.components() {
            match comp {
                Component::Prefix(p) => cur.push(p.as_os_str()),
                Component::RootDir => cur.push(comp.as_os_str()),
                Component::CurDir => {}
                Component::ParentDir => {
                    if let Ok(canon) = std::fs::canonicalize(&cur) {
                        cur = canon;
                    }
                    if !cur.pop() {
                        cur.push(comp.as_os_str());
                    }
                }
                Component::Normal(part) => {
                    cur.push(part);
                    if let Ok(canon) = std::fs::canonicalize(&cur) {
                        cur = canon;
                    } else if let Ok(target) = std::fs::read_link(&cur) {
                        let next = if target.is_absolute() {
                            target
                        } else {
                            cur.parent()
                                .map_or_else(|| target.clone(), |p| p.join(&target))
                        };
                        cur = resolve(&next, depth - 1);
                    }
                }
            }
        }
        cur
    }
    resolve(path, 16)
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
    use std::os::unix::fs::symlink;
    use std::sync::Mutex;
    use std::time::Instant;

    type Answer = Result<CliUsage, String>;

    /// Answers by folder name; the default login is "default".
    struct FakeClient {
        answers: HashMap<&'static str, Answer>,
        asked: Mutex<Vec<String>>,
        asked_dirs: Mutex<Vec<Option<PathBuf>>>,
        on_ask: Box<dyn Fn() + Send + Sync>,
    }

    impl UsageClient for FakeClient {
        fn fetch_usage<'a>(&'a self, dir: Option<&'a Path>) -> BoxFuture<'a, Answer> {
            let name = dir.map_or("default", |d| d.file_name().unwrap().to_str().unwrap());
            self.asked.lock().unwrap().push(name.to_string());
            self.asked_dirs
                .lock()
                .unwrap()
                .push(dir.map(Path::to_path_buf));
            (self.on_ask)();
            let answer = self.answers[name].clone();
            Box::pin(async move { answer })
        }
    }

    fn fixed_now() -> Timestamp {
        "2026-12-07T17:31:00Z".parse().unwrap()
    }

    fn fixture_bytes(name: &str) -> Vec<u8> {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/claude");
        std::fs::read(path.join(name)).unwrap()
    }

    fn fixture(name: &str) -> Answer {
        let limits = serde_json::from_slice(&fixture_bytes(name)).unwrap();
        Ok(CliUsage {
            subscription_type: Some("max".into()),
            rate_limits_available: true,
            rate_limits: Some(limits),
        })
    }

    fn write_executable(path: &Path, script: &str) {
        std::fs::write(path, script).unwrap();
        crate::runner::test_support::make_runnable(path);
    }

    fn wait_pid_dead(pid: i32) {
        let start = Instant::now();
        // SAFETY: signal 0 only asks whether the process exists.
        while unsafe { libc::kill(pid, 0) } == 0 {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "process {pid} still alive"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    struct Home(tempfile::TempDir);

    impl Home {
        fn new() -> Self {
            Self(tempfile::tempdir().unwrap())
        }

        fn sign_in(&self, dir: &str, who: &str) {
            let file = if dir == "default" {
                self.0.path().join(".claude.json")
            } else {
                let dir = self.0.path().join(dir);
                std::fs::create_dir_all(&dir).unwrap();
                dir.join(".claude.json")
            };
            let profile = json!({"oauthAccount": {
                "accountUuid": who,
                "organizationUuid": "org",
                "organizationRateLimitTier": "default_claude_max_20x",
            }});
            std::fs::write(file, profile.to_string()).unwrap();
        }

        fn reader(
            &self,
            accounts: &[&str],
            answers: impl IntoIterator<Item = (&'static str, Answer)>,
        ) -> (ClaudeReader, Arc<FakeClient>) {
            self.reader_with(accounts, answers, || ())
        }

        fn reader_with(
            &self,
            accounts: &[&str],
            answers: impl IntoIterator<Item = (&'static str, Answer)>,
            on_ask: impl Fn() + Send + Sync + 'static,
        ) -> (ClaudeReader, Arc<FakeClient>) {
            let client = Arc::new(FakeClient {
                answers: answers.into_iter().collect(),
                asked: Mutex::default(),
                asked_dirs: Mutex::default(),
                on_ask: Box::new(on_ask),
            });
            let accounts = accounts.iter().map(|name| ClaudeAccount {
                name: (*name).into(),
                config_dir: self.0.path().join(name).to_string_lossy().into_owned(),
            });
            let reader = ClaudeReader::with_deps(
                accounts.collect(),
                self.0.path().join(".claude"),
                client.clone(),
                Arc::new(fixed_now),
            );
            (reader, client)
        }
    }

    #[tokio::test]
    async fn reads_every_window_of_every_account() {
        let home = Home::new();
        home.sign_in("one", "a");
        home.sign_in("two", "b");
        home.sign_in("default", "b");
        let answers = [
            ("one", fixture("usage-full.json")),
            ("two", fixture("usage-partial.json")),
        ];
        let (reader, _) = home.reader(&["one", "two"], answers);
        let r = reader.read_usage().await;
        assert_eq!(r.status, ReadingStatus::Ok, "{}", r.err);
        assert_eq!(r.plan, "default_claude_max_20x");
        let found: Vec<_> = (r.windows.iter())
            .map(|w| (&*w.account, &*w.quota, w.used_pct, w.ok, w.active))
            .collect();
        // Limits without a model or a percentage are left out. The second account
        // shares the login of `~/.claude`.
        assert_eq!(
            found,
            [
                ("one", "weekly", 42.0, true, false),
                ("one", "five_hour", 12.5, true, false),
                ("one", "fable", 7.0, true, false),
                ("two", "weekly", 0.0, true, true),
                ("two", "five_hour", 0.0, false, true),
            ]
        );
        assert_eq!(
            r.windows[0].resets_at,
            "2026-12-08T22:00:00.309910Z".parse::<Timestamp>().unwrap()
        );
        assert_eq!(r.windows[1].length, FIVE_HOURS);
        assert_eq!(r.windows[3].resets_at, fixed_now() + WEEK);
    }

    #[tokio::test]
    async fn a_malformed_reset_is_unmeasured() {
        let limits = json!({"seven_day": {"utilization": 50.0, "resets_at": "soon"}});
        let answer = CliUsage {
            rate_limits_available: true,
            rate_limits: Some(serde_json::from_value(limits).unwrap()),
            ..Default::default()
        };
        let (reader, _) = Home::new().reader(&[], [("default", Ok(answer))]);
        let r = reader.read_usage().await;
        assert_eq!(r.windows.len(), 1);
        assert_eq!(r.windows[0].quota, QUOTA_WEEKLY);
        assert!(!r.windows[0].ok && r.windows[0].active);
    }

    #[tokio::test]
    async fn one_failure_is_not_hidden_and_no_login_is_not_a_failure() {
        let home = Home::new();
        let signed_out = || ("out", Ok(CliUsage::default()));
        let no_answer = CliUsage {
            rate_limits_available: true,
            ..Default::default()
        };
        let (reader, _) = home.reader(&["out"], [signed_out()]);
        let r = reader.read_usage().await;
        assert_eq!(r.status, ReadingStatus::Ok);
        assert!(r.windows.iter().all(|w| !w.ok));

        let bad = || ("bad", Ok(no_answer.clone()));
        let (reader, _) = home.reader(&["out", "bad"], [signed_out(), bad()]);
        let r = reader.read_usage().await;
        assert_eq!(r.status, ReadingStatus::Failed);
        assert!(r.err.contains("account bad") && r.windows.is_empty());

        let good = ("good", fixture("usage-full.json"));
        let (reader, _) = home.reader(&["bad", "good"], [bad(), good]);
        let r = reader.read_usage().await;
        assert_eq!(r.status, ReadingStatus::Ok);
        assert!(r.err.contains("account bad"));
        assert!(r.windows.iter().any(|w| w.account == "good" && w.ok));
    }

    #[tokio::test]
    async fn a_reading_names_its_login_and_refuses_one_that_changes() {
        let home = Arc::new(Home::new());
        let read = |who: &str| {
            home.sign_in("default", who);
            let (reader, _) = home.reader(&[], [("default", fixture("usage-full.json"))]);
            async move { reader.read_usage().await.login }
        };
        let (a, b) = (read("a").await, read("b").await);
        assert_eq!(a.len(), 16);
        assert_ne!(a, b);
        assert_eq!(read("a").await, a);

        let switcher = Arc::clone(&home);
        let answers = [("default", fixture("usage-full.json"))];
        let (reader, _) = home.reader_with(&[], answers, move || switcher.sign_in("default", "b"));
        let r = reader.read_usage().await;
        assert_eq!(r.status, ReadingStatus::Failed);
        assert!(r.err.contains("login changed"), "{}", r.err);
        // Must never carry the previous login's hash.
        assert!(r.login.is_empty(), "got stale login {}", r.login);
        assert_ne!(r.login, a);
    }

    #[tokio::test]
    async fn multi_account_login_hash_depends_on_active_account() {
        let home = Home::new();
        home.sign_in("one", "a");
        home.sign_in("two", "b");
        let read_with_default = |who: &str| {
            home.sign_in("default", who);
            let answers = [
                ("one", fixture("usage-full.json")),
                ("two", fixture("usage-partial.json")),
            ];
            let (reader, _) = home.reader(&["one", "two"], answers);
            async move { reader.read_usage().await }
        };

        let r_one = read_with_default("a").await;
        let r_two = read_with_default("b").await;
        let r_none = read_with_default("c").await;
        let r_one_again = read_with_default("a").await;

        assert_eq!(r_one.login.len(), 16);
        assert_eq!(r_two.login.len(), 16);
        assert_eq!(r_none.login.len(), 16);
        assert_ne!(r_one.login, r_two.login);
        assert_ne!(r_one.login, r_none.login);
        assert_ne!(r_two.login, r_none.login);
        assert_eq!(r_one.login, r_one_again.login);
    }

    #[tokio::test]
    async fn multi_account_active_login_change_during_check_fails_without_previous_hash() {
        let home = Arc::new(Home::new());
        home.sign_in("one", "a");
        home.sign_in("two", "b");
        home.sign_in("default", "a");
        let switcher = Arc::clone(&home);
        let answers = [
            ("one", fixture("usage-full.json")),
            ("two", fixture("usage-partial.json")),
        ];
        let (reader, _) = home.reader_with(&["one", "two"], answers, move || {
            switcher.sign_in("default", "b")
        });
        let r = reader.read_usage().await;
        assert_eq!(r.status, ReadingStatus::Failed);
        assert!(r.err.contains("login changed"), "{}", r.err);
        assert!(r.login.is_empty());
        assert!(r.windows.is_empty());
    }

    #[tokio::test]
    async fn configure_reads_the_accounts_from_config() {
        let home = Home::new();
        let cfg = crate::config::Config::from_yaml(&format!(
            "providers:\n  claude:\n    accounts:\n      - {{name: work, config_dir: {}}}\n  codex: {{}}\n  antigravity: {{}}\nmodels:\n  opus: {{provider: claude, cli_model_id: opus, wrapper: claude-agent, tier: frontier}}\nkinds:\n  review: frontier\n",
            home.0.path().join("work").display()
        ), "test")
        .unwrap();
        let (reader, client) = home.reader(&[], [("work", fixture("usage-full.json"))]);
        reader.configure(&cfg);
        let r = reader.read_usage().await;
        assert!(r.windows.iter().all(|w| w.account == "work"));
        assert_eq!(*client.asked.lock().unwrap(), ["work"]);
    }

    #[tokio::test]
    async fn failing_cli_returns_failed_reading_with_cli_reason_and_keeps_last_good_reading() {
        let mut guard = crate::runner::test_support::ProcessGuard::acquire();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = format!("http://{}", listener.local_addr().unwrap());
        guard.set_env("HTTPS_PROXY", &proxy);
        guard.set_env("HTTP_PROXY", &proxy);

        let home = Home::new();
        home.sign_in("default", "a");
        // Even if a credentials file sits on disk, Swarmyard never reads it or makes a request.
        let default_dir = home.0.path().join(".claude");
        std::fs::create_dir_all(&default_dir).unwrap();
        std::fs::write(
            default_dir.join(".credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"unused-token"}}"#,
        )
        .unwrap();

        let store = crate::store::Store::open_memory().unwrap();
        let (ok_reader, _) = home.reader(&[], [("default", fixture("usage-full.json"))]);
        let good = ok_reader.read_usage().await;
        assert_eq!(good.status, ReadingStatus::Ok);
        store.save_reading(&good).unwrap();

        let later = fixed_now() + SignedDuration::from_mins(25);
        let client = Arc::new(FakeClient {
            answers: [("default", Err("unknown subtype".into()))]
                .into_iter()
                .collect(),
            asked: Mutex::default(),
            asked_dirs: Mutex::default(),
            on_ask: Box::new(|| ()),
        });
        let failing_reader =
            ClaudeReader::with_deps(Vec::new(), default_dir, client, Arc::new(move || later));
        let failed = failing_reader.read_usage().await;
        assert_eq!(failed.status, ReadingStatus::Failed);
        assert_eq!(failed.err, "claude get_usage: unknown subtype");
        assert_eq!(failed.login, login_hash("a/org"));
        assert!(failed.windows.is_empty());
        assert!(
            tokio::time::timeout(Duration::from_millis(50), listener.accept())
                .await
                .is_err(),
            "failing Claude CLI must not trigger any HTTP request"
        );

        store.save_reading(&failed).unwrap();
        let latest = store.view(|tx| tx.latest_readings()).unwrap();
        let kept = &latest["claude"];
        assert_eq!(kept.status, ReadingStatus::Ok);
        assert_eq!(kept.taken_at, good.taken_at);
        assert_eq!(kept.windows[0].used_pct, 42.0);
        assert_eq!(kept.newer_err, "claude get_usage: unknown subtype");
    }

    #[tokio::test]
    async fn cli_child_does_not_inherit_login_or_backend_env_vars() {
        let mut guard = crate::runner::test_support::ProcessGuard::acquire();
        let vars = [
            "CLAUDE_CODE_OAUTH_TOKEN",
            "CLAUDE_CODE_USE_BEDROCK",
            "CLAUDE_CODE_USE_VERTEX",
            "CLAUDE_CODE_USE_FOUNDRY",
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "ANTHROPIC_BASE_URL",
            "ANTHROPIC_CUSTOM_HEADERS",
            "CLAUDE_CONFIG_DIR",
        ];
        for key in vars {
            guard.set_env(key, "should-not-leak");
        }
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("claude");
        write_executable(
            &program,
            r#"#!/bin/sh
read -r request
for v in CLAUDE_CODE_OAUTH_TOKEN CLAUDE_CODE_USE_BEDROCK CLAUDE_CODE_USE_VERTEX CLAUDE_CODE_USE_FOUNDRY ANTHROPIC_API_KEY ANTHROPIC_AUTH_TOKEN ANTHROPIC_BASE_URL ANTHROPIC_CUSTOM_HEADERS CLAUDE_CONFIG_DIR; do
  eval "val=\${$v:-}"
  if [ -n "$val" ]; then
    printf '{"type":"control_response","response":{"subtype":"error","request_id":"usage","error":"leaked %s"}}\n' "$v"
    exit 0
  fi
done
echo '{"type":"control_response","response":{"subtype":"success","request_id":"usage","response":{"subscription_type":"max","rate_limits_available":true,"rate_limits":{"seven_day":{"utilization":10,"resets_at":null}}}}}'
"#,
        );
        let usage = CliUsageClient::new(program, Duration::from_secs(10))
            .fetch_usage(None)
            .await
            .unwrap();
        assert_eq!(
            usage.rate_limits.unwrap().seven_day.unwrap().utilization,
            Some(10.0)
        );
    }

    #[tokio::test]
    async fn relative_config_dir_means_same_folder_for_profile_and_child() {
        let mut guard = crate::runner::test_support::ProcessGuard::acquire();
        let work = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let rel_dir = work.path().join("rel-claude");
        std::fs::create_dir_all(&rel_dir).unwrap();
        let profile = json!({"oauthAccount": {
            "accountUuid": "rel-user",
            "organizationUuid": "org",
            "organizationRateLimitTier": "default_claude_max_20x",
        }});
        std::fs::write(rel_dir.join(".claude.json"), profile.to_string()).unwrap();

        let program = work.path().join("claude");
        write_executable(
            &program,
            r#"#!/bin/sh
read -r request
if [ ! -f "$CLAUDE_CONFIG_DIR/.claude.json" ]; then
  echo '{"type":"control_response","response":{"subtype":"error","request_id":"usage","error":"missing profile in CLAUDE_CONFIG_DIR"}}'
  exit 0
fi
printf '{"type":"control_response","response":{"subtype":"success","request_id":"usage","response":{"subscription_type":"%s","rate_limits_available":true,"rate_limits":{"seven_day":{"utilization":22,"resets_at":null}}}}}\n' "$CLAUDE_CONFIG_DIR"
"#,
        );

        guard.chdir(work.path());
        let reader = ClaudeReader::with_deps(
            vec![ClaudeAccount {
                name: "rel".into(),
                config_dir: "./rel-claude".into(),
            }],
            home.path().join(".claude"),
            Arc::new(CliUsageClient::new(program, Duration::from_secs(10))),
            Arc::new(fixed_now),
        );
        let r = reader.read_usage().await;
        assert_eq!(r.status, ReadingStatus::Ok, "{}", r.err);
        assert_eq!(r.login, login_hash("rel-user/org"));
        assert_eq!(r.windows[0].used_pct, 22.0);
    }

    #[tokio::test]
    async fn symlink_and_dotdot_aliases_of_default_dir_read_default_profile() {
        let home = Home::new();
        home.sign_in("default", "real-default-user");
        let default_dir = home.0.path().join(".claude");
        std::fs::create_dir_all(&default_dir).unwrap();
        let sub_dir = home.0.path().join("sub");
        std::fs::create_dir_all(&sub_dir).unwrap();
        let link_dir = home.0.path().join("claude-link");
        symlink(&default_dir, &link_dir).unwrap();
        // Decoy file beside the symlink must NOT be read.
        std::fs::write(
            home.0.path().join("claude-link.json"),
            json!({"oauthAccount": {"accountUuid": "wrong-decoy", "organizationUuid": "org"}})
                .to_string(),
        )
        .unwrap();

        for alias in [
            link_dir.to_string_lossy().into_owned(),
            sub_dir.join("../.claude").to_string_lossy().into_owned(),
        ] {
            let client = Arc::new(FakeClient {
                answers: [("default", fixture("usage-full.json"))]
                    .into_iter()
                    .collect(),
                asked: Mutex::default(),
                asked_dirs: Mutex::default(),
                on_ask: Box::new(|| ()),
            });
            let reader = ClaudeReader::with_deps(
                vec![ClaudeAccount {
                    name: "main".into(),
                    config_dir: alias.clone(),
                }],
                default_dir.clone(),
                client.clone(),
                Arc::new(fixed_now),
            );
            let r = reader.read_usage().await;
            assert_eq!(r.status, ReadingStatus::Ok, "{alias}: {}", r.err);
            assert_eq!(r.login, login_hash("real-default-user/org"), "{alias}");
            assert_eq!(*client.asked_dirs.lock().unwrap(), [None], "{alias}");
            assert!(r.windows.iter().all(|w| w.active), "{alias}");
        }
    }

    #[tokio::test]
    async fn env_claude_config_dir_is_default_login_for_profile_and_child() {
        let mut guard = crate::runner::test_support::ProcessGuard::acquire();
        let root = tempfile::tempdir().unwrap();
        let home_dir = root.path().join("home");
        let alt_dir = root.path().join("alt-claude");
        std::fs::create_dir_all(&home_dir).unwrap();
        std::fs::create_dir_all(&alt_dir).unwrap();

        // Different users in `~/.claude.json` vs `<CLAUDE_CONFIG_DIR>/.claude.json`.
        std::fs::write(
            home_dir.join(".claude.json"),
            json!({"oauthAccount": {"accountUuid": "home-user", "organizationUuid": "org"}})
                .to_string(),
        )
        .unwrap();
        std::fs::write(
            alt_dir.join(".claude.json"),
            json!({"oauthAccount": {"accountUuid": "alt-user", "organizationUuid": "org", "organizationRateLimitTier": "default_claude_max_5x"}})
                .to_string(),
        )
        .unwrap();

        guard.set_env("HOME", &home_dir);
        guard.set_env("CLAUDE_CONFIG_DIR", &alt_dir);
        guard.set_env("USER", "envtester");

        // 1. CLI succeeds: child receives `CLAUDE_CONFIG_DIR`, profile reads `<alt>/.claude.json`.
        let program = root.path().join("claude");
        write_executable(
            &program,
            r#"#!/bin/sh
read -r request
if [ "$CLAUDE_CONFIG_DIR" != "$EXPECTED_DIR" ]; then
  printf '{"type":"control_response","response":{"subtype":"error","request_id":"usage","error":"wrong dir %s"}}\n' "$CLAUDE_CONFIG_DIR"
  exit 0
fi
echo '{"type":"control_response","response":{"subtype":"success","request_id":"usage","response":{"subscription_type":"max","rate_limits_available":true,"rate_limits":{"seven_day":{"utilization":33,"resets_at":null}}}}}'
"#,
        );
        guard.set_env("EXPECTED_DIR", &alt_dir);
        let reader = ClaudeReader::with_deps(
            Vec::new(),
            ClaudeReader::default_config_dir(),
            Arc::new(CliUsageClient::new(program, Duration::from_secs(10))),
            Arc::new(fixed_now),
        );
        let r = reader.read_usage().await;
        assert_eq!(r.status, ReadingStatus::Ok, "{}", r.err);
        assert_eq!(r.login, login_hash("alt-user/org"));
        assert_eq!(r.plan, "default_claude_max_5x");
        assert_eq!(r.windows[0].used_pct, 33.0);
        assert!(r.windows[0].active);

        // 2. Relative CLAUDE_CONFIG_DIR resolves consistently for profile and child.
        guard.chdir(root.path());
        guard.set_env("CLAUDE_CONFIG_DIR", "./alt-claude");
        let resolved_alt = std::env::current_dir().unwrap().join("alt-claude");
        let reader = ClaudeReader::with_deps(
            Vec::new(),
            ClaudeReader::default_config_dir(),
            Arc::new(FakeClient {
                answers: [("alt-claude", fixture("usage-full.json"))]
                    .into_iter()
                    .collect(),
                asked: Mutex::default(),
                asked_dirs: Mutex::default(),
                on_ask: Box::new(|| ()),
            }),
            Arc::new(fixed_now),
        );
        let acct = reader.default_account();
        assert!(!acct.is_home_default);
        assert_eq!(acct.dir, resolved_alt);
        let r = reader.read_usage().await;
        assert_eq!(r.status, ReadingStatus::Ok, "{}", r.err);
        assert_eq!(r.login, login_hash("alt-user/org"));
    }

    #[tokio::test]
    async fn cli_kills_whole_process_group_on_success_timeout_and_drop() {
        let _guard = crate::runner::test_support::ProcessGuard::acquire();
        let dir = tempfile::tempdir().unwrap();

        // 1. Success: kills helper spawned by child.
        let pid_file = dir.path().join("success.pid");
        let prog = dir.path().join("claude-success");
        write_executable(
            &prog,
            &format!(
                r#"#!/bin/sh
read -r request
sleep 60 >/dev/null 2>&1 &
echo $! > "{}"
echo '{{"type":"control_response","response":{{"subtype":"success","request_id":"usage","response":{{"subscription_type":"max","rate_limits_available":true,"rate_limits":{{"seven_day":{{"utilization":15,"resets_at":null}}}}}}}}}}'
exec sleep 60
"#,
                pid_file.display()
            ),
        );
        let usage = CliUsageClient::new(&prog, Duration::from_secs(10))
            .fetch_usage(None)
            .await
            .unwrap();
        assert_eq!(
            usage.rate_limits.unwrap().seven_day.unwrap().utilization,
            Some(15.0)
        );
        let pid: i32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        wait_pid_dead(pid);

        // 2. Timeout: kills helper spawned by child.
        let pid_file = dir.path().join("timeout.pid");
        let prog = dir.path().join("claude-timeout");
        write_executable(
            &prog,
            &format!(
                "#!/bin/sh\nread -r request\nsleep 60 >/dev/null 2>&1 &\necho $! > \"{}\"\nexec sleep 60\n",
                pid_file.display()
            ),
        );
        let err = CliUsageClient::new(&prog, Duration::from_secs(3))
            .fetch_usage(None)
            .await
            .unwrap_err();
        assert!(err.contains("no answer within"), "{err}");
        let pid: i32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        wait_pid_dead(pid);

        // 3. Drop: dropping the in-flight future kills the helper process group.
        let pid_file = dir.path().join("drop.pid");
        let prog = dir.path().join("claude-drop");
        write_executable(
            &prog,
            &format!(
                "#!/bin/sh\nread -r request\nsleep 60 >/dev/null 2>&1 &\necho $! > \"{}\"\nexec sleep 60\n",
                pid_file.display()
            ),
        );
        let client = CliUsageClient::new(&prog, Duration::from_secs(30));
        let pid = {
            let fut = client.fetch_usage(None);
            tokio::pin!(fut);
            let wait_for_pid = async {
                let start = Instant::now();
                loop {
                    if let Ok(raw) = std::fs::read_to_string(&pid_file)
                        && let Ok(pid) = raw.trim().parse::<i32>()
                    {
                        return pid;
                    }
                    assert!(start.elapsed() < Duration::from_secs(5), "no helper pid");
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            };
            tokio::select! {
                _ = &mut fut => panic!("drop test script should not exit"),
                pid = wait_for_pid => pid,
            }
        };
        wait_pid_dead(pid);
    }

    #[tokio::test]
    async fn cli_bounds_line_and_total_output_size() {
        let _guard = crate::runner::test_support::ProcessGuard::acquire();
        let dir = tempfile::tempdir().unwrap();

        // Single huge line > MAX_LINE.
        let huge = dir.path().join("claude-huge");
        write_executable(
            &huge,
            "#!/bin/sh\nread -r request\nhead -c 300000 /dev/zero | tr '\\0' x\necho\n",
        );
        let err = CliUsageClient::new(&huge, Duration::from_secs(10))
            .fetch_usage(None)
            .await
            .unwrap_err();
        assert!(err.contains("output exceeded limit"), "{err}");

        // Endless flood of small lines > MAX_OUTPUT.
        let flood = dir.path().join("claude-flood");
        write_executable(
            &flood,
            "#!/bin/sh\nread -r request\nexec yes '{\"type\":\"system\"}'\n",
        );
        let start = Instant::now();
        let err = CliUsageClient::new(&flood, Duration::from_secs(10))
            .fetch_usage(None)
            .await
            .unwrap_err();
        assert!(start.elapsed() < Duration::from_secs(5));
        assert!(err.contains("output exceeded limit"), "{err}");
    }

    #[tokio::test]
    async fn asks_the_cli_for_one_login_and_reports_what_goes_wrong() {
        let _guard = crate::runner::test_support::ProcessGuard::acquire();
        let dir = tempfile::tempdir().unwrap();
        let ask = async |script: &str, timeout| {
            let program = dir.path().join("claude");
            write_executable(&program, &format!("#!/bin/sh\nread -r request\n{script}\n"));
            CliUsageClient::new(program, timeout)
                .fetch_usage(Some(Path::new("/some/login")))
                .await
        };
        let long = Duration::from_secs(30);
        // It stays open after its answer, as the real one does.
        let usage = ask(
            r#"case "$request" in *get_usage*) ;; *) exit 1 ;; esac
echo '{"type":"system"}'
printf '{"type":"control_response","response":{"subtype":"success","request_id":"usage","response":{"subscription_type":"%s","rate_limits_available":true,"rate_limits":{"seven_day":{"utilization":64,"resets_at":null}}}}}\n' "$CLAUDE_CONFIG_DIR"
exec sleep 60"#,
            long,
        )
        .await
        .unwrap();
        assert_eq!(usage.subscription_type.as_deref(), Some("/some/login"));
        let week = usage.rate_limits.unwrap().seven_day.unwrap();
        assert_eq!(week.utilization, Some(64.0));

        let refused = r#"echo '{"type":"control_response","response":{"subtype":"error","request_id":"usage","error":"unknown subtype"}}'"#;
        assert_eq!(ask(refused, long).await.unwrap_err(), "unknown subtype");
        let ended = ask("exit 0", long).await.unwrap_err();
        assert!(ended.contains("without an answer"), "{ended}");
        let slow = ask("exec sleep 60", Duration::from_secs(1)).await;
        assert!(slow.unwrap_err().contains("no answer within"));
    }
}

//! Asks the Claude Code CLI for the usage of its login, the way its Agent SDK does.
//! Swarmyard neither reads the sign-in nor calls Anthropic for it.

use crate::BoxFuture;
use crate::config::ClaudeAccount;
use crate::provider::{ProviderReader, QUOTA_WEEKLY, Reading, ReadingStatus, Window, plan_size};
use jiff::{SignedDuration, Timestamp};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

pub const QUOTA_FIVE_HOUR: &str = "five_hour";

const CLI_TIMEOUT: Duration = Duration::from_secs(60);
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
            .env_remove("CLAUDE_CONFIG_DIR")
            // With a key, Claude Code would leave out the subscription.
            .env_remove("ANTHROPIC_API_KEY")
            .env_remove("ANTHROPIC_AUTH_TOKEN")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        if let Some(dir) = config_dir {
            cmd.env("CLAUDE_CONFIG_DIR", dir);
        }
        let mut child = cmd.spawn().map_err(|e| e.to_string())?;
        let mut stdin = child.stdin.take().ok_or("no stdin")?;
        let stdout = child.stdout.take().ok_or("no stdout")?;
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
            let mut lines = BufReader::new(stdout).lines();
            while let Some(line) = lines.next_line().await.map_err(|e| e.to_string())? {
                if let Some(answer) = usage_answer(&line) {
                    return answer;
                }
            }
            Err("it ended without an answer".to_string())
        })
        .await;
        drop(stdin);
        let _ = child.kill().await;
        answer.unwrap_or_else(|_| Err(format!("no answer within {}s", self.timeout.as_secs())))
    }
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
        // The default login keeps this file beside the folder, all others inside.
        let file = if account.is_default {
            account.dir.with_extension("json")
        } else {
            account.dir.join(".claude.json")
        };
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
                hash(&format!(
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

fn hash(text: &str) -> String {
    let mut out = String::with_capacity(16);
    for b in &Sha256::digest(text.as_bytes())[..8] {
        let _ = write!(out, "{b:02x}");
    }
    out
}

pub struct ClaudeReader {
    /// Accounts from `providers.claude.accounts`; replaced by `configure`.
    accounts: RwLock<Vec<ClaudeAccount>>,
    default_dir: PathBuf,
    client: Arc<dyn UsageClient>,
    now: Arc<dyn Fn() -> Timestamp + Send + Sync>,
}

impl ClaudeReader {
    /// Build a reader for the configured Claude accounts (or `~/.claude` if empty).
    pub fn new(accounts: Vec<ClaudeAccount>, default_dir: PathBuf) -> Self {
        Self::with_deps(
            accounts,
            default_dir,
            Arc::new(CliUsageClient::new("claude", CLI_TIMEOUT)),
            Arc::new(Timestamp::now),
        )
    }

    pub fn with_deps(
        accounts: Vec<ClaudeAccount>,
        default_dir: PathBuf,
        client: Arc<dyn UsageClient>,
        now: Arc<dyn Fn() -> Timestamp + Send + Sync>,
    ) -> Self {
        Self {
            accounts: RwLock::new(accounts),
            default_dir,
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

    /// The usage of one account and whose it is.
    async fn read_account(&self, account: &ResolvedAccount) -> (Login, Result<CliUsage, String>) {
        let login = Login::of(account);
        let dir = (!account.is_default).then_some(account.dir.as_path());
        let usage = self.client.fetch_usage(dir).await;
        // An account switcher may replace the login at any moment.
        if Login::of(account).id != login.id {
            return (login, Err("the login changed during the check".into()));
        }
        let usage = usage.and_then(|usage| {
            if usage.rate_limits_available && usage.rate_limits.is_none() {
                return Err("Claude Code could not get the usage".into());
            }
            Ok(usage)
        });
        (login, usage)
    }

    pub async fn read_usage(&self) -> Reading {
        let now = (self.now)();
        let accounts = self.resolve_accounts();
        // Marks the configured account that shares the login of `~/.claude`.
        let active_login = Login::of(&ResolvedAccount {
            label: String::new(),
            dir: self.default_dir.clone(),
            is_default: true,
        });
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
                    let e = format!("claude get_usage: {e}");
                    errors.push(format_account_error(&account.label, &e));
                    None
                }
            };
            logins.push(login.id);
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

        // A real error fails the reading unless some account was measured; an
        // account without a subscription login is unmeasured, not a failure. Errors
        // on other accounts stay visible in `err` either way.
        let failed = !any_success && !errors.is_empty();
        let known = logins.iter().all(|id| !id.is_empty());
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
            login: match logins.as_slice() {
                [one] => one.clone(),
                all if known => hash(&all.join("/")),
                _ => String::new(),
            },
            plan,
        }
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
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Mutex;

    type Answer = Result<CliUsage, String>;

    /// Answers by folder name; the default login is "default".
    struct FakeClient {
        answers: HashMap<&'static str, Answer>,
        asked: Mutex<Vec<String>>,
        on_ask: Box<dyn Fn() + Send + Sync>,
    }

    impl UsageClient for FakeClient {
        fn fetch_usage<'a>(&'a self, dir: Option<&'a Path>) -> BoxFuture<'a, Answer> {
            let name = dir.map_or("default", |d| d.file_name().unwrap().to_str().unwrap());
            self.asked.lock().unwrap().push(name.to_string());
            (self.on_ask)();
            let answer = self.answers[name].clone();
            Box::pin(async move { answer })
        }
    }

    fn fixed_now() -> Timestamp {
        "2026-12-07T17:31:00Z".parse().unwrap()
    }

    fn fixture(name: &str) -> Answer {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/claude");
        let limits = serde_json::from_slice(&std::fs::read(path.join(name)).unwrap()).unwrap();
        Ok(CliUsage {
            subscription_type: Some("max".into()),
            rate_limits_available: true,
            rate_limits: Some(limits),
        })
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
    async fn asks_the_cli_for_one_login_and_reports_what_goes_wrong() {
        let _guard = crate::runner::test_support::ProcessGuard::acquire();
        let dir = tempfile::tempdir().unwrap();
        let ask = async |script: &str, timeout| {
            let program = dir.path().join("claude");
            std::fs::write(&program, format!("#!/bin/sh\nread -r request\n{script}\n")).unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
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

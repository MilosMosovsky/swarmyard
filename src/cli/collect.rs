//! `swarmyard collect` command: snapshot enabled providers, expire old hub messages, notify advice.

use crate::advice::{self, Claimer, Notifier};
use crate::cli::{CliEnv, Flag, parse_flags};
use crate::config::{Config, ResetAdviceConfig};
use crate::hub::Hub;
use crate::provider::{Limited, ProviderReader, Reading, ReadingStatus};
use crate::store::{Store, StoreError};
use crate::usage_turn::{self, Need};
use jiff::Timestamp;
use jiff::tz::TimeZone;
use std::collections::HashMap;
use std::io::Write;
use std::sync::Arc;

trait CollectStore: Claimer {
    fn save_reading(&self, reading: &Reading) -> Result<i64, StoreError>;
    fn finish_turn(
        &self,
        reading: &Reading,
        limited: &[Limited],
        now: Timestamp,
    ) -> Result<(), StoreError>;
    fn expire_hub(&self) -> Result<(), String>;
}

struct StoreAndHub<'a> {
    store: &'a Store,
    request: usage_turn::Request,
    log_enabled: bool,
    now: Arc<dyn Fn() -> Timestamp + Send + Sync>,
}

impl Claimer for StoreAndHub<'_> {
    fn claim_notification(&self, key: &str, at: Timestamp) -> Result<bool, StoreError> {
        self.store.claim_notification(key, at)
    }

    fn release_notification(&self, key: &str) -> Result<(), StoreError> {
        self.store.release_notification(key)
    }
}

impl CollectStore for StoreAndHub<'_> {
    fn save_reading(&self, reading: &Reading) -> Result<i64, StoreError> {
        self.store.save_reading(reading)
    }

    fn finish_turn(
        &self,
        reading: &Reading,
        limited: &[Limited],
        now: Timestamp,
    ) -> Result<(), StoreError> {
        self.request
            .finish(self.store, reading, limited, self.log_enabled, now)
    }

    fn expire_hub(&self) -> Result<(), String> {
        Hub::new(self.store.clone(), Arc::clone(&self.now))
            .expire()
            .map_err(|e| e.to_string())
    }
}

pub fn run(env: &mut CliEnv, args: &[String]) -> i32 {
    match parse_flags(env, args, true, &[Flag::Bool("scheduled")]) {
        Ok((pos, flags)) if pos.is_empty() => {
            let need = if flags.contains_key("scheduled") {
                Need::ScheduledJob
            } else {
                Need::Collect
            };
            run_once(env, need)
        }
        Ok(_) => {
            let _ = writeln!(
                env.stderr,
                "usage: {} collect [--scheduled]",
                crate::APP_NAME
            );
            2
        }
        Err(code) => code,
    }
}

/// The app passes the trigger directly so its timer cannot act as a manual refresh.
pub fn run_once(env: &mut CliEnv, need: Need) -> i32 {
    env.ensure_default_paths();
    let (cfg, store) = match env.open() {
        Ok(pair) => pair,
        Err(e) => {
            let _ = writeln!(env.stderr, "{e}");
            return 1;
        }
    };

    for reader in env.readers.values() {
        reader.configure(&cfg);
    }
    let backend = StoreAndHub {
        store: &store,
        request: usage_turn::Request::new(need, (env.now)()),
        log_enabled: cfg.usage.enabled,
        now: Arc::clone(&env.now),
    };
    let names = names(&cfg);
    let mine = match backend.request.take(&store, &names) {
        Ok(mine) => mine,
        Err(e) => {
            let _ = writeln!(env.stderr, "collect: {e}");
            return 1;
        }
    };
    for name in names.iter().filter(|name| !mine.contains(name)) {
        let now = (env.now)();
        let why = match usage_turn::refused_until(&store, name, need, now) {
            Ok(Some(until)) => format!(
                "next usage check after {}",
                until.to_zoned(TimeZone::system()).strftime("%H:%M")
            ),
            _ => "using the recent reading".into(),
        };
        let now = now.to_zoned(TimeZone::system()).strftime("%Y-%m-%d %H:%M");
        let _ = writeln!(env.stdout, "{now} {name} kept: {why}");
    }
    let collected = collect_with(
        mine,
        &cfg,
        &env.readers,
        &backend,
        env.notifier.as_ref(),
        env.now.as_ref(),
        &mut env.stdout,
        &mut env.stderr,
    );
    // The log older than the user keeps it. A failure is no reason to fail a collection.
    let _ = crate::usage::prune(&store, (env.now)(), cfg.usage.days());
    // After the readings: a paused swarm may go on with them.
    if let Ok(deps) = crate::cli::swarm::deps(env, env.config_source(), store.clone()) {
        crate::swarm::revive(&deps);
        crate::swarm::cleanup(&deps);
    }
    if let Err(err) = collected {
        let _ = writeln!(env.stderr, "collect: {err}");
        return 1;
    }
    0
}

/// The providers whose usage is read.
pub fn names(cfg: &Config) -> Vec<String> {
    let mut names: Vec<String> = cfg
        .providers
        .keys()
        .filter(|name| cfg.enabled(name))
        .cloned()
        .collect();
    if cfg.grok_monitor() == Some(true) {
        names.push(crate::provider::GROK.into());
    }
    names
}

#[allow(clippy::too_many_arguments)]
fn collect_with(
    names: Vec<String>,
    cfg: &Config,
    readers: &HashMap<String, Arc<dyn ProviderReader>>,
    store: &StoreAndHub<'_>,
    notifier: &dyn Notifier,
    now_fn: &(dyn Fn() -> Timestamp + Send + Sync),
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> Result<(), String> {
    let mut errs = Vec::new();
    let readings = read_all_concurrent(&names, readers, &mut errs);
    if let Err(e) = store.request.give_back_missing(
        store.store,
        &names,
        readings.as_deref().unwrap_or_default(),
    ) {
        errs.push(format!("return unused readings: {e}"));
    }
    let readings = readings?;

    let now = now_fn();
    collect_readings(
        &cfg.reset_advice,
        readings,
        store,
        notifier,
        now,
        stdout,
        stderr,
        &mut errs,
    );

    if let Err(e) = store.expire_hub() {
        errs.push(format!("expire hub messages: {e}"));
    }

    if errs.is_empty() {
        Ok(())
    } else {
        Err(errs.join("; "))
    }
}

pub(crate) fn read_all_concurrent(
    names: &[String],
    readers: &HashMap<String, Arc<dyn ProviderReader>>,
    errs: &mut Vec<String>,
) -> Result<Vec<(Reading, Vec<Limited>)>, String> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("create tokio runtime: {e}"))?;

    let mut selected: Vec<(usize, Arc<dyn ProviderReader>)> = Vec::new();
    for (i, name) in names.iter().enumerate() {
        match readers.get(name) {
            Some(r) => selected.push((i, Arc::clone(r))),
            None => errs.push(format!("no adapter for provider {name}")),
        }
    }

    let mut ordered: Vec<Option<(Reading, Vec<Limited>)>> = vec![None; names.len()];
    rt.block_on(async {
        let mut set = tokio::task::JoinSet::new();
        for (i, reader) in selected {
            set.spawn(async move { (i, reader.read_with_limits().await) });
        }
        while let Some(res) = set.join_next().await {
            match res {
                Ok((i, reading)) => ordered[i] = Some(reading),
                Err(e) => errs.push(format!("provider task failed: {e}")),
            }
        }
    });

    Ok(ordered.into_iter().flatten().collect())
}

#[allow(clippy::too_many_arguments)]
fn collect_readings(
    reset_advice: &ResetAdviceConfig,
    readings: Vec<(Reading, Vec<Limited>)>,
    store: &dyn CollectStore,
    notifier: &dyn Notifier,
    now: Timestamp,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    errs: &mut Vec<String>,
) {
    for (r, limits) in readings {
        let saved = store.save_reading(&r);
        if let Err(e) = store.finish_turn(&r, &limits, now) {
            errs.push(format!("note the {} reading: {e}", r.provider));
        }
        if let Err(e) = saved {
            errs.push(format!("save {} reading: {e}", r.provider));
            continue;
        }
        let _ = writeln!(stdout, "{}", describe_reading(&r, now));
        if r.status != ReadingStatus::Ok {
            continue;
        }
        let advs = advice::evaluate(reset_advice, &r, now);
        for a in &advs {
            let _ = writeln!(stdout, "  advice: {}", a.message);
        }
        for err in advice::dispatch(store, notifier, &advs, now) {
            let _ = writeln!(stderr, "  notification failed: {err}");
        }
    }
}

pub fn describe_reading(r: &Reading, now: Timestamp) -> String {
    let head = format!(
        "{} {} {}",
        now.to_zoned(TimeZone::system()).strftime("%Y-%m-%d %H:%M"),
        r.provider,
        r.status.as_str()
    );
    if r.status != ReadingStatus::Ok {
        return format!("{head}: {}", r.err);
    }
    let mut parts = Vec::new();
    for w in &r.windows {
        let label = if w.account.is_empty() {
            w.quota.clone()
        } else {
            format!("acct {} {}", w.account, w.quota)
        };
        if !w.ok {
            parts.push(format!("{label} unmeasured"));
            continue;
        }
        let reset_str = w
            .resets_at
            .to_zoned(TimeZone::system())
            .strftime("%b %-d %H:%M");
        parts.push(format!("{label} {:.0}% (resets {reset_str})", w.used_pct));
    }
    if r.available_credits > 0 {
        parts.push(format!("{} reset credit(s)", r.available_credits));
    }
    if !r.err.is_empty() {
        parts.push(format!("errors: {}", r.err));
    }
    format!("{head}: {}", parts.join("; "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::BoxFuture;
    use crate::advice::AdviceError;
    use crate::provider::{Credit, QUOTA_WEEKLY, Window};
    use jiff::SignedDuration;
    use std::collections::HashSet;
    use std::sync::Mutex;

    #[test]
    fn grok_is_read_once_as_a_worker_or_optionally_as_a_monitor() {
        use std::os::unix::fs::PermissionsExt;
        let mut guard = crate::runner::test_support::ProcessGuard::acquire();
        let dir = tempfile::tempdir().unwrap();
        let cli = dir.path().join("grok");
        let now = Timestamp::now();
        let start = now - SignedDuration::from_hours(144);
        let reset = now + SignedDuration::from_hours(24);
        let script = r#"#!/bin/sh
if [ "$1" = "--version" ]; then echo 1.0.116; exit 0; fi
echo read >> "$0.calls"
while IFS= read -r line; do
  case "$line" in
    *initialize*) result='{"protocolVersion":1}' ;;
    *_x.ai/auth/info*) result='{"methodId":"cached_token","principalType":"User"}' ;;
    *_x.ai/billing*) result='{"config":{"creditUsagePercent":96,"currentPeriod":{"type":"USAGE_PERIOD_TYPE_WEEKLY","start":"START","end":"END"}},"subscription_tier":"SuperGrok"}' ;;
    *) exit 1 ;;
  esac
  id=$(printf '%s' "$line" | /usr/bin/sed 's/.*"id":\([0-9]*\).*/\1/')
  printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$result"
done
"#.replace("START", &start.to_string()).replace("END", &reset.to_string());
        std::fs::write(&cli, script).unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
        guard.prepend_path(dir.path());
        let mut env = CliEnv::with_io(
            Box::new(std::io::empty()),
            Box::new(std::io::sink()),
            Box::new(std::io::sink()),
        );
        let bins = [dir.path().to_path_buf()];
        env.missing = Arc::new(move || crate::installed::missing_in(&bins));
        env.config_path = dir.path().join("config.yaml");
        env.db_path = dir.path().join("test.db");
        std::fs::write(&env.config_path, crate::config::DEFAULT_YAML).unwrap();
        assert!(!env.load_config().unwrap().enabled("grok"));
        assert!(env.readers.contains_key("grok"));
        assert_eq!(run(&mut env, &[]), 0);
        let status = crate::cli::status::load_status_with_env(&env).unwrap();
        let grok = status
            .providers
            .iter()
            .find(|p| p.provider == "grok")
            .unwrap();
        assert!(grok.monitor_only);
        assert_eq!(grok.state, "fresh", "{}", grok.reason);
        let q = &grok.quotas[0];
        assert_eq!(q.accounts[0].used_pct, 96.0);
        assert_eq!(q.accounts[0].resets_at.as_second(), reset.as_second());
        assert!(q.speed.is_none() && q.stopped_until.is_none());
        let history = crate::forecast::load(&Store::open(&env.db_path).unwrap(), &status).unwrap();
        assert!(
            history
                .iter()
                .any(|f| f.provider == "grok" && f.pct_per_day > 0.)
        );
        let mut text = vec![];
        crate::cli::status::format_status(&status, &mut text).unwrap();
        assert!(String::from_utf8(text).unwrap().contains("monitoring only"));
        std::fs::write(
            &env.config_path,
            format!(
                "{}\napp: {{monitor_grok: false}}\n",
                crate::config::DEFAULT_YAML
            ),
        )
        .unwrap();
        let off = crate::cli::status::load_status_with_env(&env).unwrap();
        assert!(!off.providers.iter().any(|p| p.provider == "grok"));

        use crate::config_edit::{ConfigEdit, apply};
        let calls = || {
            std::fs::read_to_string(cli.with_extension("calls"))
                .unwrap()
                .lines()
                .count()
        };
        assert_eq!(calls(), 1);
        // Asked again at once, the reading of a moment ago will do.
        assert_eq!(run(&mut env, &[]), 0);
        assert_eq!(calls(), 1);
        let mut later = 0;
        let mut wait = |env: &mut CliEnv| {
            later += 3;
            let ahead = SignedDuration::from_mins(later);
            env.now = Arc::new(move || Timestamp::now() + ahead);
        };
        apply(
            &env.config_path,
            &ConfigEdit::AddProvider {
                provider: "grok".into(),
                server: None,
                model: None,
            },
        )
        .unwrap();
        for (enabled, monitor, count) in [
            (true, false, 2),
            (true, true, 3),
            (false, true, 4),
            (false, false, 4),
        ] {
            apply(
                &env.config_path,
                &ConfigEdit::SetProviderEnabled {
                    provider: "grok".into(),
                    enabled,
                },
            )
            .unwrap();
            apply(
                &env.config_path,
                &ConfigEdit::SetMonitorGrok { enabled: monitor },
            )
            .unwrap();
            wait(&mut env);
            assert_eq!(run(&mut env, &[]), 0);
            assert_eq!(calls(), count);
            let status = crate::cli::status::load_status_with_env(&env).unwrap();
            let found = status.providers.iter().find(|p| p.provider == "grok");
            assert_eq!(found.is_some(), enabled || monitor);
            assert_eq!(crate::outlook::all_of(&status, &history).is_some(), enabled);
            if let Some(grok) = found {
                assert_eq!(grok.monitor_only, !enabled);
                assert_eq!(grok.quotas[0].speed.is_some(), enabled);
            }
        }
    }

    fn fixed_now() -> Timestamp {
        "2026-12-07T17:30:00Z".parse().unwrap()
    }

    struct FakeReader {
        name: String,
        reading: Arc<dyn Fn() -> Reading + Send + Sync>,
    }

    impl ProviderReader for FakeReader {
        fn name(&self) -> &str {
            &self.name
        }

        fn read(&self) -> BoxFuture<'_, Reading> {
            let r = (self.reading)();
            Box::pin(async move { r })
        }
    }

    #[derive(Default)]
    struct CountingNotifier {
        sent: Mutex<Vec<String>>,
    }

    impl Notifier for CountingNotifier {
        fn notify(&self, _title: &str, message: &str) -> Result<(), AdviceError> {
            self.sent.lock().unwrap().push(message.to_string());
            Ok(())
        }
    }

    #[derive(Default)]
    struct FakeCollectStore {
        readings: Mutex<Vec<Reading>>,
        claims: Mutex<HashSet<String>>,
        expired_calls: Mutex<usize>,
        expire_err: Option<String>,
    }

    impl Claimer for FakeCollectStore {
        fn claim_notification(&self, key: &str, _at: Timestamp) -> Result<bool, StoreError> {
            Ok(self.claims.lock().unwrap().insert(key.to_string()))
        }

        fn release_notification(&self, key: &str) -> Result<(), StoreError> {
            self.claims.lock().unwrap().remove(key);
            Ok(())
        }
    }

    impl CollectStore for FakeCollectStore {
        fn finish_turn(
            &self,
            _reading: &Reading,
            _limited: &[Limited],
            _now: Timestamp,
        ) -> Result<(), StoreError> {
            Ok(())
        }

        fn save_reading(&self, reading: &Reading) -> Result<i64, StoreError> {
            let mut guard = self.readings.lock().unwrap();
            guard.push(reading.clone());
            Ok(guard.len() as i64)
        }

        fn expire_hub(&self) -> Result<(), String> {
            *self.expired_calls.lock().unwrap() += 1;
            if let Some(err) = &self.expire_err {
                return Err(err.clone());
            }
            Ok(())
        }
    }

    fn codex_at(used: f64, credits: Vec<Credit>) -> Reading {
        let now = fixed_now();
        Reading {
            provider: "codex".to_string(),
            taken_at: now,
            status: ReadingStatus::Ok,
            err: String::new(),
            windows: vec![Window {
                quota: QUOTA_WEEKLY.to_string(),
                account: String::new(),
                used_pct: used,
                resets_at: now + SignedDuration::from_hours(62),
                length: SignedDuration::from_hours(7 * 24),
                read_at: now,
                ok: true,
                active: false,
            }],
            available_credits: credits.len() as i64,
            credits,
            newer_err: String::new(),
            login: String::new(),
            plan: String::new(),
        }
    }

    fn dec12() -> Credit {
        Credit {
            id: "credit-dec12".to_string(),
            status: "available".to_string(),
            expires_at: "2026-12-12T23:51:00Z".parse().unwrap(),
        }
    }

    fn reset_advice_cfg() -> ResetAdviceConfig {
        ResetAdviceConfig {
            usage_threshold: 95.0,
            min_hours_to_reset: 12.0,
            expiry_warning_hours: 48.0,
        }
    }

    fn count_statuses(readings: &[Reading], provider: &str) -> HashMap<String, usize> {
        let mut m = HashMap::new();
        for r in readings.iter().filter(|r| r.provider == provider) {
            *m.entry(r.status.as_str().to_string()).or_insert(0) += 1;
        }
        m
    }

    #[test]
    fn one_failing_provider_does_not_block_the_others() {
        let now = fixed_now();
        let mut readers: HashMap<String, Arc<dyn ProviderReader>> = HashMap::new();
        readers.insert(
            "claude".to_string(),
            Arc::new(FakeReader {
                name: "claude".to_string(),
                reading: Arc::new(move || Reading {
                    provider: "claude".to_string(),
                    taken_at: now,
                    status: ReadingStatus::Failed,
                    err: "oauth failed".to_string(),
                    windows: Vec::new(),
                    credits: Vec::new(),
                    available_credits: 0,
                    newer_err: String::new(),
                    login: String::new(),
                    plan: String::new(),
                }),
            }),
        );
        readers.insert(
            "codex".to_string(),
            Arc::new(FakeReader {
                name: "codex".to_string(),
                reading: Arc::new(|| codex_at(40.0, vec![])),
            }),
        );
        readers.insert(
            "antigravity".to_string(),
            Arc::new(FakeReader {
                name: "antigravity".to_string(),
                reading: Arc::new(move || Reading {
                    provider: "antigravity".to_string(),
                    taken_at: now,
                    status: ReadingStatus::Unavailable,
                    err: "not installed".to_string(),
                    windows: Vec::new(),
                    credits: Vec::new(),
                    available_credits: 0,
                    newer_err: String::new(),
                    login: String::new(),
                    plan: String::new(),
                }),
            }),
        );

        let store = FakeCollectStore::default();
        let notifier = CountingNotifier::default();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let mut errs = Vec::new();
        let names = vec![
            "antigravity".to_string(),
            "claude".to_string(),
            "codex".to_string(),
        ];
        let readings = read_all_concurrent(&names, &readers, &mut errs).unwrap();
        collect_readings(
            &reset_advice_cfg(),
            readings,
            &store,
            &notifier,
            now,
            &mut stdout,
            &mut stderr,
            &mut errs,
        );
        store.expire_hub().unwrap();

        assert!(errs.is_empty());
        let saved = store.readings.lock().unwrap();
        assert_eq!(count_statuses(&saved, "claude").get("failed"), Some(&1));
        assert_eq!(count_statuses(&saved, "codex").get("ok"), Some(&1));
        assert_eq!(
            count_statuses(&saved, "antigravity").get("unavailable"),
            Some(&1)
        );
        assert_eq!(*store.expired_calls.lock().unwrap(), 1);
    }

    #[test]
    fn a_collection_deletes_usage_records_older_than_ninety_days() {
        use crate::usage::{Call, UsageLog};
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.yaml"), crate::config::DEFAULT_YAML).unwrap();
        let db = dir.path().join("swarmyard.db");
        let now = fixed_now();
        let log = UsageLog::inline(Store::open(&db).unwrap());
        for (tool, days) in [("old", 91), ("recent", 89)] {
            log.record(Call {
                at: now - SignedDuration::from_hours(days * 24),
                tool: tool.to_string(),
                cli: "",
                project: String::new(),
                run_id: None,
                error: None,
                took: std::time::Duration::ZERO,
                op: String::new(),
                picks: Vec::new(),
                unknown_kinds: Vec::new(),
                texts: None,
            });
        }
        let (mut env, ..) = crate::cli::test_support::test_cli_env("");
        env.db_path = db.clone();
        env.config_path = dir.path().join("config.yaml");
        env.now = Arc::new(fixed_now);
        // Whatever the providers say, the old records go.
        let _ = run(&mut env, &[]);
        let left = log.summary(&crate::config::UsageConfig::default(), 90, now);
        let names: Vec<&str> = left.tools.iter().map(|t| t.tool.as_str()).collect();
        assert_eq!(names, ["recent"], "{left:?}");
    }

    #[test]
    fn eligible_credit_notifies_once_across_runs() {
        let now = fixed_now();
        let mut readers: HashMap<String, Arc<dyn ProviderReader>> = HashMap::new();
        readers.insert(
            "codex".to_string(),
            Arc::new(FakeReader {
                name: "codex".to_string(),
                reading: Arc::new(|| codex_at(100.0, vec![dec12()])),
            }),
        );

        let store = FakeCollectStore::default();
        let notifier = CountingNotifier::default();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let names = vec!["codex".to_string()];

        for _ in 0..2 {
            let mut errs = Vec::new();
            let readings = read_all_concurrent(&names, &readers, &mut errs).unwrap();
            collect_readings(
                &reset_advice_cfg(),
                readings,
                &store,
                &notifier,
                now,
                &mut stdout,
                &mut stderr,
                &mut errs,
            );
            assert!(errs.is_empty());
        }

        let sent = notifier.sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].contains("credit-dec12"));
    }

    #[test]
    fn describe_reading_formats_accounts_unmeasured_and_failures() {
        let now = fixed_now();
        let ok_reading = Reading {
            provider: "claude".to_string(),
            taken_at: now,
            status: ReadingStatus::Ok,
            err: String::new(),
            windows: vec![
                Window {
                    quota: QUOTA_WEEKLY.to_string(),
                    account: "primary".to_string(),
                    used_pct: 42.0,
                    resets_at: now + SignedDuration::from_hours(24),
                    length: SignedDuration::from_hours(7 * 24),
                    read_at: now,
                    ok: true,
                    active: true,
                },
                Window {
                    quota: QUOTA_WEEKLY.to_string(),
                    account: "secondary".to_string(),
                    used_pct: 0.0,
                    resets_at: Timestamp::UNIX_EPOCH,
                    length: SignedDuration::from_hours(7 * 24),
                    read_at: now,
                    ok: false,
                    active: false,
                },
            ],
            credits: vec![],
            available_credits: 0,
            newer_err: String::new(),
            login: String::new(),
            plan: String::new(),
        };
        let desc = describe_reading(&ok_reading, now);
        assert!(desc.contains("claude ok:"));
        assert!(desc.contains("acct primary weekly 42% (resets "));
        assert!(desc.contains("acct secondary weekly unmeasured"));

        let failed = Reading {
            provider: "codex".to_string(),
            taken_at: now,
            status: ReadingStatus::Failed,
            err: "timed out".to_string(),
            windows: vec![],
            credits: vec![],
            available_credits: 0,
            newer_err: String::new(),
            login: String::new(),
            plan: String::new(),
        };
        let desc_fail = describe_reading(&failed, now);
        assert!(desc_fail.contains("codex failed: timed out"));
    }
}

//! `swarmyard redeem codex [--credit ID]` command: spend a free quota reset credit.

use crate::advice::{self, AdviceKind};
use crate::cli::collect::describe_reading;
use crate::cli::{CliEnv, Flag, parse_flags};
use crate::config::ResetAdviceConfig;
use crate::provider::codex::{CodexApi, OUTCOME_RESET};
use crate::provider::{Reading, ReadingStatus};
use crate::store::{Store, StoreError};
use jiff::Timestamp;
use std::io::Write;

trait RedeemStore {
    fn save_reading(&self, reading: &Reading) -> Result<i64, StoreError>;
}

impl RedeemStore for Store {
    fn save_reading(&self, reading: &Reading) -> Result<i64, StoreError> {
        Store::save_reading(self, reading)
    }
}

pub fn run(env: &mut CliEnv, args: &[String]) -> i32 {
    if args.first().map(String::as_str) != Some("codex") {
        let _ = writeln!(
            env.stderr,
            "usage: {} redeem codex [--credit ID]  (only Codex offers reset credits)",
            crate::APP_NAME
        );
        return 2;
    }

    let credit = match parse_flags(env, &args[1..], true, &[Flag::Value("credit")]) {
        Ok((pos, mut set)) if pos.is_empty() => set.remove("credit").unwrap_or_default(),
        Ok(_) => {
            let _ = writeln!(
                env.stderr,
                "usage: {} redeem codex [--credit ID]",
                crate::APP_NAME
            );
            return 2;
        }
        Err(code) => return code,
    };

    let (cfg, store) = match env.open() {
        Ok(pair) => pair,
        Err(e) => {
            let _ = writeln!(env.stderr, "{e}");
            return 1;
        }
    };

    redeem_with(
        env.codex.as_ref(),
        &store,
        &cfg.reset_advice,
        &credit,
        env.now.as_ref(),
        &mut env.stdout,
        &mut env.stderr,
    )
}

fn redeem_with(
    codex: &dyn CodexApi,
    store: &dyn RedeemStore,
    reset_advice: &ResetAdviceConfig,
    explicit_credit: &str,
    now_fn: &(dyn Fn() -> Timestamp + Send + Sync),
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(stderr, "create tokio runtime: {e}");
            return 1;
        }
    };

    let before = rt.block_on(codex.read());
    if let Err(e) = store.save_reading(&before) {
        let _ = writeln!(stderr, "save reading: {e}");
        return 1;
    }
    if before.status != ReadingStatus::Ok {
        let _ = writeln!(stderr, "cannot read Codex usage: {}", before.err);
        return 1;
    }

    let now = now_fn();
    let _ = writeln!(stdout, "{}", describe_reading(&before, now));

    let credit_id = if explicit_credit.is_empty() {
        let advised = advice::evaluate(reset_advice, &before, now)
            .into_iter()
            .find(|a| a.kind == AdviceKind::Redeem);
        match advised {
            Some(a) => a.credit_id,
            None => {
                let why = advice::why_not_redeem(reset_advice, &before, now).unwrap_or_default();
                let _ = writeln!(
                    stdout,
                    "No reset is advised, so nothing was redeemed: {why}"
                );
                let _ = writeln!(
                    stdout,
                    "To redeem anyway: {}",
                    advice::redeem_command("codex", "<id>")
                );
                return 1;
            }
        }
    } else {
        explicit_credit.to_string()
    };

    let outcome = match rt.block_on(codex.redeem(&credit_id)) {
        Ok(o) => o,
        Err(e) => {
            let _ = writeln!(stderr, "redeem failed: {e}");
            return 1;
        }
    };

    let target = if credit_id.is_empty() {
        "the next available credit"
    } else {
        credit_id.as_str()
    };
    let _ = writeln!(stdout, "Redeem {target}: {outcome}");

    let after = rt.block_on(codex.read());
    if let Err(e) = store.save_reading(&after) {
        let _ = writeln!(stderr, "save reading: {e}");
    }
    let _ = writeln!(stdout, "{}", describe_reading(&after, now_fn()));

    if outcome == OUTCOME_RESET { 0 } else { 1 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::BoxFuture;
    use crate::provider::codex::{CodexError, OUTCOME_NO_CREDIT};
    use crate::provider::{Credit, QUOTA_WEEKLY, Window};
    use jiff::SignedDuration;
    use std::path::PathBuf;
    use std::sync::Mutex;

    fn fixed_now() -> Timestamp {
        "2026-12-07T17:30:00Z".parse().unwrap()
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

    #[derive(Default)]
    struct FakeStore {
        readings: Mutex<Vec<Reading>>,
    }

    impl RedeemStore for FakeStore {
        fn save_reading(&self, reading: &Reading) -> Result<i64, StoreError> {
            let mut guard = self.readings.lock().unwrap();
            guard.push(reading.clone());
            Ok(guard.len() as i64)
        }
    }

    struct FakeCodex {
        state: Mutex<FakeCodexState>,
    }

    struct FakeCodexState {
        used: f64,
        credits: Vec<Credit>,
        outcome: String,
        consumed: Vec<String>,
    }

    impl FakeCodex {
        fn new(used: f64, credits: Vec<Credit>, outcome: &str) -> Self {
            Self {
                state: Mutex::new(FakeCodexState {
                    used,
                    credits,
                    outcome: outcome.to_string(),
                    consumed: Vec::new(),
                }),
            }
        }
    }

    impl CodexApi for FakeCodex {
        fn read(&self) -> BoxFuture<'_, Reading> {
            let st = self.state.lock().unwrap();
            let now = fixed_now();
            let reading = Reading {
                provider: "codex".to_string(),
                taken_at: now,
                status: ReadingStatus::Ok,
                err: String::new(),
                windows: vec![Window {
                    quota: QUOTA_WEEKLY.to_string(),
                    account: String::new(),
                    used_pct: st.used,
                    resets_at: now + SignedDuration::from_hours(62),
                    length: SignedDuration::from_hours(7 * 24),
                    read_at: now,
                    ok: true,
                    active: false,
                }],
                available_credits: st.credits.len() as i64,
                credits: st.credits.clone(),
                newer_err: String::new(),
                login: String::new(),
                plan: String::new(),
            };
            Box::pin(async move { reading })
        }

        fn redeem<'a>(&'a self, credit_id: &'a str) -> BoxFuture<'a, Result<String, CodexError>> {
            let id = credit_id.to_string();
            Box::pin(async move {
                let mut st = self.state.lock().unwrap();
                st.consumed.push(id);
                let outcome = st.outcome.clone();
                if outcome == OUTCOME_RESET {
                    st.used = 0.0;
                    st.credits.clear();
                }
                Ok(outcome)
            })
        }
    }

    #[test]
    fn redeem_spends_advised_credit_once_and_snapshots() {
        let fc = FakeCodex::new(100.0, vec![dec12()], OUTCOME_RESET);
        let store = FakeStore::default();
        let mut out = Vec::new();
        let mut err = Vec::new();

        let code = redeem_with(
            &fc,
            &store,
            &reset_advice_cfg(),
            "",
            &fixed_now,
            &mut out,
            &mut err,
        );
        assert_eq!(code, 0, "err: {}", String::from_utf8_lossy(&err));
        let text = String::from_utf8_lossy(&out);
        assert!(text.contains("reset"));
        assert_eq!(
            fc.state.lock().unwrap().consumed,
            vec!["credit-dec12".to_string()]
        );
        assert_eq!(store.readings.lock().unwrap().len(), 2);

        // Running again finds nothing advised and spends nothing.
        let code2 = redeem_with(
            &fc,
            &store,
            &reset_advice_cfg(),
            "",
            &fixed_now,
            &mut out,
            &mut err,
        );
        assert_ne!(code2, 0);
        assert_eq!(fc.state.lock().unwrap().consumed.len(), 1);
    }

    #[test]
    fn redeem_reports_no_credit_and_fails() {
        let fc = FakeCodex::new(100.0, vec![dec12()], OUTCOME_NO_CREDIT);
        let store = FakeStore::default();
        let mut out = Vec::new();
        let mut err = Vec::new();

        let code = redeem_with(
            &fc,
            &store,
            &reset_advice_cfg(),
            "",
            &fixed_now,
            &mut out,
            &mut err,
        );
        assert_ne!(code, 0);
        let text = String::from_utf8_lossy(&out);
        assert!(text.contains(OUTCOME_NO_CREDIT));
    }

    #[test]
    fn redeem_without_advice_never_calls_consume() {
        let fc = FakeCodex::new(60.0, vec![dec12()], OUTCOME_RESET);
        let store = FakeStore::default();
        let mut out = Vec::new();
        let mut err = Vec::new();

        let code = redeem_with(
            &fc,
            &store,
            &reset_advice_cfg(),
            "",
            &fixed_now,
            &mut out,
            &mut err,
        );
        assert_ne!(code, 0);
        assert!(fc.state.lock().unwrap().consumed.is_empty());
        let text = String::from_utf8_lossy(&out);
        assert!(text.contains("below the 95% threshold"));
    }

    #[test]
    fn explicit_credit_redeems_even_when_not_advised() {
        let fc = FakeCodex::new(60.0, vec![dec12()], OUTCOME_RESET);
        let store = FakeStore::default();
        let mut out = Vec::new();
        let mut err = Vec::new();

        let code = redeem_with(
            &fc,
            &store,
            &reset_advice_cfg(),
            "credit-dec12",
            &fixed_now,
            &mut out,
            &mut err,
        );
        assert_eq!(code, 0);
        assert_eq!(
            fc.state.lock().unwrap().consumed,
            vec!["credit-dec12".to_string()]
        );
    }

    #[test]
    fn redeem_rejects_non_codex_provider_with_exit_2() {
        let mut env = CliEnv {
            config_path: PathBuf::from("/nonexistent"),
            db_path: PathBuf::from("/nonexistent"),
            stdin: Box::new(std::io::empty()),
            stdout: Box::new(Vec::<u8>::new()),
            stderr: Box::new(Vec::<u8>::new()),
            readers: std::collections::HashMap::new(),
            codex: std::sync::Arc::new(FakeCodex::new(0.0, vec![], OUTCOME_RESET)),
            notifier: std::sync::Arc::new(crate::advice::DesktopNotifier),
            now: std::sync::Arc::new(fixed_now),
            guard_online: std::sync::Arc::new(|_| unreachable!()),
            missing: std::sync::Arc::new(Default::default),
        };
        assert_eq!(run(&mut env, &[]), 2);
        assert_eq!(run(&mut env, &["claude".to_string()]), 2);
    }
}

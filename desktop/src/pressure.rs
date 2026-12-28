//! Advice affects the Agent limits page only. The scheduler never consumes it.
use crate::config_view::{Loaded, ProviderView};
use serde::Serialize;
use swarmyard::forecast::Forecast;
use swarmyard::provider::claude::QUOTA_FIVE_HOUR;
use swarmyard::server::StatusResult;
use swarmyard::store::{Store, default_db_path};
use swarmyard::swarm::pressure::{History, history};

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Report {
    #[serde(flatten)]
    counts: History,
    suggested: Option<usize>,
}

pub fn report(
    config: &Loaded,
    status: Option<&StatusResult>,
    forecasts: &[Forecast],
) -> Option<Report> {
    let log = &config.usage;
    let limit = config.capacity?;
    if !log.enabled {
        return None;
    }
    let store = Store::open_read_only_or_empty(default_db_path()).ok()?;
    let counts = history(&store, jiff::Timestamp::now(), log, limit).ok()?;
    let suggested = config
        .modes
        .as_ref()
        .filter(|m| m.active.is_none())
        .and_then(|_| {
            suggest(
                counts,
                limit,
                &config.view.providers,
                status?,
                forecasts,
                config.swarm_weekly_share?,
            )
        });
    Some(Report { counts, suggested })
}

fn suggest(
    h: History,
    limit: usize,
    providers: &[ProviderView],
    status: &StatusResult,
    forecasts: &[Forecast],
    share: f64,
) -> Option<usize> {
    // Don't infer spare capacity from idle time, or a full machine from a brief queue.
    if h.active < 120 || h.span_minutes < 24 * 60 || h.peak < limit as i64 {
        return None;
    }
    let mut measured = false;
    let mut tight = false;
    let mut spare = true;
    for provider in providers
        .iter()
        .filter(|p| p.enabled && !swarmyard::providers::is_local(&p.name))
    {
        let p = status
            .providers
            .iter()
            .find(|p| p.provider == provider.name)?;
        if provider.paid || p.monitor_only || p.state != "fresh" {
            return None;
        }
        if provider
            .default_quotas
            .iter()
            .any(|name| !p.quotas.iter().any(|q| &q.quota == name))
        {
            return None;
        }
        let mut long = false;
        for q in &p.quotas {
            q.ahead?;
            tight |= q.depleted || q.stopped_until.is_some();
            let mut active = q.accounts.iter().filter(|a| !a.inactive).peekable();
            active.peek()?;
            for a in active {
                if a.stale || a.resets_at <= status.now {
                    return None;
                }
                let used = a.used_pct + q.pending_pct;
                if q.quota == QUOTA_FIVE_HOUR {
                    spare &= used < 50.0;
                    tight |= used >= swarmyard::swarm::SwarmLimits::FIVE_HOUR_LIMIT_PCT;
                    continue;
                }
                let forecast = forecasts.iter().find(|f| {
                    f.provider == p.provider && f.quota == q.quota && f.account == a.account
                })?;
                if forecast.provisional(a.used_pct) {
                    return None;
                }
                long = true;
                let ceiling = q.target_pct.min(100.0 - provider.reserve);
                tight |= forecast.hits_limit_at.is_some() || used >= ceiling;
                // Keep room for the configured share of a week, even on a monthly plan.
                let margin = if q.monthly { share / 4.0 } else { share };
                spare &= forecast.projected_pct_at_reset.max(used) + margin < ceiling;
            }
        }
        if !long {
            return None;
        }
        measured = true;
    }
    if measured && tight && limit > 1 {
        Some(limit - 1)
    } else if measured && spare && !tight && 4 * h.full_queue >= h.active {
        limit.checked_add(1)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::summary::fixtures::{forecast, provider, quota, status};

    #[test]
    fn demand_needs_repeated_saturation_and_spare_quota() {
        let config = ProviderView {
            name: "claude".into(),
            server: None,
            installed: true,
            enabled: true,
            reserve: 10.0,
            paid: false,
            accounts: vec![],
            default_quotas: vec!["weekly".into()],
            quota_choices: vec![],
        };
        let mut p = provider(
            "claude",
            "fresh",
            vec![
                quota("weekly", 20.0, -4.0),
                quota(QUOTA_FIVE_HOUR, 15.0, -1.0),
            ],
        );
        let mut f = forecast("claude", "weekly", "", None);
        f.projected_pct_at_reset = 64.0;
        let mut counts = History {
            active: 120,
            full_queue: 30,
            peak: 12,
            peak_queue: 5,
            span_minutes: 1440,
        };
        let check =
            |h, c: &ProviderView, p: &swarmyard::server::ProviderStatus, forecasts: &[Forecast]| {
                suggest(
                    h,
                    12,
                    std::slice::from_ref(c),
                    &status(vec![p.clone()]),
                    forecasts,
                    15.0,
                )
            };
        assert_eq!(check(counts, &config, &p, &[]), None);
        let fs = &[f];
        assert_eq!(check(counts, &config, &p, fs), Some(13));
        assert_eq!(
            check(
                counts,
                &ProviderView {
                    paid: true,
                    ..config.clone()
                },
                &p,
                fs
            ),
            None
        );
        counts.span_minutes = 125;
        assert_eq!(check(counts, &config, &p, fs), None);
        counts.span_minutes = 1440;
        counts.peak = 13;
        assert_eq!(check(counts, &config, &p, fs), Some(13));
        counts.full_queue = 29;
        assert_eq!(check(counts, &config, &p, fs), None);
        counts.full_queue = 50;
        p.quotas[1].accounts[0].used_pct = 57.0;
        assert_eq!(check(counts, &config, &p, fs), None);
        p.quotas[1].accounts[0].used_pct = 71.0;
        assert_eq!(check(counts, &config, &p, fs), Some(11));
        p.quotas[0].accounts[0].stale = true;
        assert_eq!(check(counts, &config, &p, fs), None);
        p.quotas[0].accounts[0].stale = false;
        p.state = "unknown".into();
        assert_eq!(check(counts, &config, &p, fs), None);
    }
}

//! What Stats shows for one period, read from one state of the database.
//!
//! [`Report`] goes to the app as JSON; `tests/fixtures/stats/report.json` is a full
//! example. Times are UTC, shares are percent, and what nobody measured is `null`
//! or left out, never zero. A run belongs to the period in which it started.

use super::compare::{self, Estimate, LeftOut, ModelUse, Used};
use super::prices::{self, Model, Prices};
use super::{Outcome, PERIOD_TIME, Source, record};
use crate::config::{Config, provider_rank};
use crate::forecast::SAME_WINDOW;
use crate::live::{step_title, task_title};
use crate::pace::{self, why::Why};
use crate::provider::claude::QUOTA_FIVE_HOUR;
use crate::provider::{Reading, ReadingStatus, Window};
use crate::providers;
use crate::runner::tokens::{Counts, Coverage};
use crate::store::{Store, StoreError, Tx};
use crate::swarm::pressure;
use crate::usage::{or_empty, since};
use jiff::civil::Date;
use jiff::{SignedDuration, Span, Timestamp, Zoned};
use rusqlite::{OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// Runs in one page.
const PAGE: usize = 50;

/// Which rows of `attempts` are runs. A planned step that nothing started and a
/// worker that was refused are none; one that failed before its start cost a try.
pub(super) const IS_RUN: &str =
    "a.source != 'plan' AND (a.started_at IS NOT NULL OR a.outcome = 'failed')";

/// Whether nobody works on an open row any more, by the job it belongs to. An
/// older version, or an engine that died, can end a job without its rows.
pub(super) const JOB_ENDED: &str = "CASE a.source \
     WHEN 'swarm' THEN NOT EXISTS (SELECT 1 FROM swarms s \
         WHERE s.run_id = a.run_id AND s.state IN ('running', 'paused')) \
     WHEN 'advice' THEN NOT EXISTS (SELECT 1 FROM advise_jobs j \
         WHERE j.id = a.advice_id AND j.state IN ('queued', 'running')) \
     ELSE NOT EXISTS (SELECT 1 FROM runs r \
         WHERE r.id = a.run_id AND r.closed_at IS NULL) END";

super::words! {
    /// Up to now, in local time.
    pub enum Period {
        /// 60 minutes.
        Hour = "hour",
        /// 24 hours.
        Day = "day",
        /// 7 days, today included.
        Week = "week",
        /// 30 days, today included.
        Month = "month",
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Report {
    pub period: Period,
    pub now: Timestamp,
    /// When each bucket of the graphs begins, oldest first. It ends where the next
    /// one begins, and the last one is not over yet. A day has 23 to 25 hours.
    pub buckets: Vec<Timestamp>,
    /// Whether new runs and samples are recorded.
    pub recording: bool,
    /// Set when the period begins before the time for which records are kept: from
    /// here on they are complete. Quota readings are kept by other rules.
    pub kept_from: Option<Timestamp>,
    /// One entry per bucket; `null` when nobody looked in that time.
    pub agents: Vec<Option<Agents>>,
    /// Each provider with a long quota, in the usual order.
    pub limits: Vec<Limit>,
    /// `null` when this database holds no runs yet, not even an empty list.
    pub work: Option<Work>,
}

/// Agents of swarms and `agent_run`, sampled once a minute. Planned, native and
/// advisor runs are not in it. A longer bucket shows the peaks of its samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Agents {
    pub running: i64,
    /// Could start, and wait for a free slot.
    pub waiting: i64,
    /// How many could run at once: the highest limit, so no peak seems to break it.
    pub slots: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Limit {
    pub provider: String,
    /// One per account. Empty when the period has no reading.
    pub lines: Vec<Line>,
    /// The highest use of a 5-hour window in the period.
    pub five_hour_peak: Option<Peak>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Line {
    pub account: String,
    pub points: Vec<Point>,
}

/// The last good reading of a bucket. Buckets without one have no point.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Point {
    pub at: Timestamp,
    /// Of the provider's main long quota.
    pub used: f64,
    /// Where even use would be at that time, with today's reserve.
    pub pace: f64,
    /// Whether the line goes on from the point before. It does not after readings
    /// that failed or are missing, or when another login is read.
    pub joined: bool,
    /// The quota was reset since the reading before.
    pub reset: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Peak {
    pub account: String,
    pub used: f64,
    pub at: Timestamp,
}

/// Everything about runs. The runs of `started`, those of `providers`, and those of
/// the comparison with the ones it leaves out are the same runs.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Work {
    /// One entry per bucket.
    pub started: Vec<Started>,
    pub providers: Vec<ProviderUse>,
    pub comparison: Comparison,
    /// The newest runs.
    pub page: Page,
}

/// The runs that started in a bucket, and what they used until now.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Started {
    pub runs: usize,
    /// Of all kinds together, as far as they are known.
    pub tokens: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ProviderUse {
    pub provider: String,
    pub runs: usize,
    /// Of `runs`: still at work, so their counts can grow.
    pub open: usize,
    /// Of `runs`: ended, and only a part of their tokens is known.
    pub partial: usize,
    /// Of `runs`: ended, and nobody knows what they used.
    pub uncounted: usize,
    /// The most used first.
    pub models: Vec<ModelTokens>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModelTokens {
    /// Its name, or its ID when we do not know it.
    pub model: String,
    #[serde(flatten)]
    pub counts: Counts,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Comparison {
    /// The model whose input tokens are the unit.
    pub with: Choice,
    /// What the user can pick instead, `with` included.
    pub choices: Vec<Choice>,
    /// When the relative worth of the models was looked up.
    pub rates_from: Date,
    /// `null` when no run can be compared.
    pub estimate: Option<Estimate>,
    pub left_out: LeftOut,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Choice {
    /// For [`record::set_comparison_model`].
    pub id: String,
    pub name: String,
}

impl From<&Model> for Choice {
    fn from(model: &Model) -> Self {
        Self {
            id: model.id.clone(),
            name: model.name.clone(),
        }
    }
}

/// Runs, the newest first.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Page {
    pub runs: Vec<Run>,
    /// For [`earlier`]; `null` when these are all of the period.
    pub next: Option<Cursor>,
}

/// The last run of a page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cursor {
    at: Timestamp,
    id: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Run {
    pub id: i64,
    /// `null` for a way of running that a later version added.
    pub source: Option<Source>,
    /// The swarm, the planned run, or the job that several agents share.
    pub job: Option<String>,
    /// What this agent did. For advice, what the agent that asked did.
    pub step: Option<String>,
    /// From 1: which try of the step it is.
    pub number: u32,
    pub kind: String,
    pub difficulty: String,
    pub provider: String,
    /// The name in the settings.
    pub model: String,
    pub effort: String,
    pub why: Why,
    /// `null` when it failed before its start.
    pub started_at: Option<Timestamp>,
    pub ended_at: Option<Timestamp>,
    /// Still at work.
    pub open: bool,
    /// `null` while it is open, and when it ended and nobody saw how.
    pub outcome: Option<Outcome>,
    /// How much of its use `tokens` covers.
    pub counted: Coverage,
    /// All its models together; `null` when nothing was counted.
    pub tokens: Option<Counts>,
}

/// The report up to `now`, whose time zone says where days begin. `provider`
/// limits only the list of runs.
pub fn report(
    store: &Store,
    cfg: &Config,
    period: Period,
    provider: Option<&str>,
    now: &Zoned,
) -> Result<Report, StoreError> {
    let span = Covered::new(cfg, period, now)?;
    store.read_tx(|tx| {
        Ok(Report {
            period,
            now: span.now,
            recording: cfg.usage.enabled,
            kept_from: (span.kept > span.buckets[0]).then_some(span.kept),
            agents: agents(tx, &span)?,
            limits: limits(tx, cfg, &span)?,
            // `None` without the tables.
            work: or_empty(work(tx, cfg, &span, provider).map(Some))?,
            buckets: span.buckets.clone(),
        })
    })
}

/// The page after the one that gave `before`, with the same period and provider.
pub fn earlier(
    store: &Store,
    cfg: &Config,
    period: Period,
    provider: Option<&str>,
    before: Cursor,
    now: &Zoned,
) -> Result<Page, StoreError> {
    let span = Covered::new(cfg, period, now)?;
    store.read_tx(|tx| or_empty(page(tx, cfg, &span, provider, Some(before))))
}

/// The time that a report covers.
struct Covered {
    /// The beginnings; never empty.
    buckets: Vec<Timestamp>,
    now: Timestamp,
    /// Records from before may be deleted at any time, so none of them count.
    kept: Timestamp,
}

impl Covered {
    fn new(cfg: &Config, period: Period, now: &Zoned) -> Result<Self, StoreError> {
        let invalid = |e: jiff::Error| StoreError::Invalid(format!("no such period: {e}"));
        let at = now.timestamp();
        let into_minute = SignedDuration::new(now.second().into(), now.subsec_nanosecond());
        let into_hour = into_minute + SignedDuration::from_mins(now.minute().into());
        let even = |into, count: i64, step: SignedDuration| {
            (0..count)
                .rev()
                .map(|back| at.checked_sub(into + step * back as i32))
                .collect::<Result<Vec<_>, _>>()
        };
        let days = |count: i64| {
            (0..count)
                .rev()
                .map(|back| {
                    let day = now.date().checked_sub(Span::new().days(back))?;
                    Ok(day.to_zoned(now.time_zone().clone())?.timestamp())
                })
                .collect()
        };
        let buckets = match period {
            Period::Hour => even(into_minute, 60, SignedDuration::from_mins(1)),
            Period::Day => even(into_hour, 24, SignedDuration::from_hours(1)),
            Period::Week => days(7),
            Period::Month => days(30),
        };
        Ok(Self {
            buckets: buckets.map_err(invalid)?,
            now: at,
            kept: Timestamp::from_millisecond(since(at, cfg.usage.days())).map_err(invalid)?,
        })
    }

    fn bucket(&self, at: Timestamp) -> Option<usize> {
        let after = self.buckets.partition_point(|start| *start <= at);
        (at <= self.now).then(|| after.checked_sub(1)).flatten()
    }

    /// From when on records count.
    fn records_from(&self) -> Timestamp {
        self.kept.max(self.buckets[0])
    }
}

fn agents(tx: &Tx<'_>, span: &Covered) -> Result<Vec<Option<Agents>>, StoreError> {
    let mut out: Vec<Option<Agents>> = vec![None; span.buckets.len()];
    for sample in or_empty(pressure::samples(tx, span.records_from(), span.now))? {
        let Some(bucket) = span.bucket(sample.at) else {
            continue;
        };
        let before = out[bucket].map_or((0, 0, 0), |a| (a.running, a.waiting, a.slots));
        out[bucket] = Some(Agents {
            running: sample.running.max(before.0),
            waiting: sample.queued.max(before.1),
            slots: sample.capacity.max(before.2),
        });
    }
    Ok(out)
}

fn limits(tx: &Tx<'_>, cfg: &Config, span: &Covered) -> Result<Vec<Limit>, StoreError> {
    let mut readings: BTreeMap<String, Vec<Reading>> = (cfg.providers.keys())
        .filter(|p| cfg.enabled(p))
        .map(|p| (p.clone(), Vec::new()))
        .collect();
    for reading in tx.readings_between(span.buckets[0], span.now)? {
        readings
            .entry(reading.provider.clone())
            .or_default()
            .push(reading);
    }
    let mut out: Vec<Limit> = readings
        .into_iter()
        .filter_map(|(provider, readings)| {
            let quota = providers::get(&provider)?.default_quota?;
            let accounts: BTreeSet<&str> = good_windows(&readings, quota)
                .map(|w| w.account.as_str())
                .collect();
            let stale_after = SignedDuration::from_mins(cfg.stale_minutes(&provider) as i64);
            let line = |account: &str| Line {
                account: account.to_string(),
                points: points(
                    &readings,
                    |w| w.quota == quota && w.account == account,
                    cfg.target(&provider),
                    stale_after,
                    span,
                ),
            };
            Some(Limit {
                lines: accounts.into_iter().map(line).collect(),
                five_hour_peak: five_hour_peak(&readings, span),
                provider,
            })
        })
        .collect();
    out.sort_by_key(|l| provider_rank(&l.provider));
    Ok(out)
}

fn good_windows<'a>(
    readings: &'a [Reading],
    quota: &'a str,
) -> impl Iterator<Item = &'a Window> + 'a {
    (readings.iter())
        .filter(|r| r.status == ReadingStatus::Ok)
        .flat_map(|r| &r.windows)
        .filter(move |w| w.ok && w.quota == quota)
}

fn five_hour_peak(readings: &[Reading], span: &Covered) -> Option<Peak> {
    good_windows(readings, QUOTA_FIVE_HOUR)
        .filter(|w| span.bucket(w.read_at).is_some())
        // Of equal ones the first.
        .reduce(|best, w| if w.used_pct > best.used_pct { w } else { best })
        .map(|w| Peak {
            account: w.account.clone(),
            used: tenths(w.used_pct),
            at: w.read_at,
        })
}

fn tenths(share: f64) -> f64 {
    (share * 10.0).round() / 10.0
}

/// The line of the one window per reading that `is_ours` finds.
///
/// Many readings fail and the next one works, so a failed one breaks the line only
/// when its bucket has no good one.
fn points(
    readings: &[Reading],
    is_ours: impl Fn(&Window) -> bool,
    target: f64,
    stale_after: SignedDuration,
    span: &Covered,
) -> Vec<Point> {
    let mut out: Vec<Point> = Vec::new();
    let mut last: Option<(usize, &Window)> = None;
    let mut last_login = "";
    // Since the last good reading.
    let mut failed: Vec<usize> = Vec::new();
    let mut other_login = false;
    for reading in readings {
        // An empty one is not known, which is no change.
        if !reading.login.is_empty() {
            other_login |= !last_login.is_empty() && last_login != reading.login;
            last_login = &reading.login;
        }
        let window = (reading.windows.iter())
            .find(|w| reading.status == ReadingStatus::Ok && w.ok && is_ours(w));
        let Some(window) = window else {
            failed.extend(span.bucket(reading.taken_at));
            continue;
        };
        let at = window.read_at;
        let Some(bucket) = span.bucket(at) else {
            continue;
        };
        // The provider can repeat an old measurement.
        if last.is_some_and(|(_, before)| at <= before.read_at) {
            continue;
        }
        let reset = !other_login && last.is_some_and(|(_, before)| was_reset(before, window));
        let joined = !other_login
            && last.is_some_and(|(from, before)| {
                let skipped = from + 1..bucket;
                skipped.is_empty()
                    || at.duration_since(before.read_at) <= stale_after
                        && !failed.iter().any(|f| skipped.contains(f))
            });
        let pace = pace::measure(window, target, at);
        let mut point = Point {
            at,
            used: tenths(pace.used),
            pace: tenths(pace.line),
            joined,
            reset,
        };
        if last.is_some_and(|(from, _)| from == bucket)
            && let Some(replaced) = out.pop()
        {
            point.joined &= replaced.joined;
            point.reset |= replaced.reset;
        }
        out.push(point);
        last = Some((bucket, window));
        failed.clear();
        other_login = false;
    }
    out
}

/// Whether a new window began. One that nobody uses can begin anew all the time,
/// and that is no reset.
fn was_reset(before: &Window, now: &Window) -> bool {
    let moved = now.resets_at.duration_since(before.resets_at).abs() > SAME_WINDOW;
    moved && (now.read_at >= before.resets_at || now.used_pct < before.used_pct)
}

/// A row of `attempt_tokens`.
struct ModelRow {
    cli_model_id: String,
    counts: Counts,
    largest_prompt: Option<u64>,
}

/// What the sums need of a run.
struct Tally {
    provider: String,
    at: Timestamp,
    started: bool,
    open: bool,
    outcome: Option<Outcome>,
    coverage: Coverage,
    models: Vec<ModelRow>,
}

fn work(
    tx: &Tx<'_>,
    cfg: &Config,
    span: &Covered,
    provider: Option<&str>,
) -> Result<Work, StoreError> {
    let runs = tallies(tx, span)?;
    let prices = prices::all();
    let mut started = vec![Started::default(); span.buckets.len()];
    for run in &runs {
        if let Some(bucket) = span.bucket(run.at) {
            let used = run.models.iter().map(|m| m.counts.total());
            started[bucket].runs += 1;
            started[bucket].tokens = used.fold(started[bucket].tokens, u64::saturating_add);
        }
    }
    let picked = record::comparison_model(tx);
    Ok(Work {
        started,
        providers: by_provider(&runs, prices),
        comparison: comparison(&runs, prices.comparison(picked.as_deref()), prices),
        page: page(tx, cfg, span, provider, None)?,
    })
}

fn tallies(tx: &Tx<'_>, span: &Covered) -> Result<Vec<Tally>, StoreError> {
    let period = params![
        span.records_from().as_millisecond(),
        span.now.as_millisecond()
    ];
    let mut tokens: HashMap<i64, Vec<ModelRow>> = HashMap::new();
    let mut stmt = tx.conn().prepare(&format!(
        "SELECT a.id, t.model_id, t.input, t.cache_read, t.cache_write, t.cache_write_long, \
                t.output, t.largest_prompt \
         FROM attempts a JOIN attempt_tokens t ON t.attempt_id = a.id \
         WHERE {PERIOD_TIME} BETWEEN ?1 AND ?2 ORDER BY t.model_id"
    ))?;
    let rows = stmt.query_map(period, |r| {
        let row = ModelRow {
            cli_model_id: r.get(1)?,
            counts: counts_at(r, 2)?,
            largest_prompt: (r.get::<_, Option<i64>>(7)?).and_then(|n| u64::try_from(n).ok()),
        };
        Ok((r.get(0)?, row))
    })?;
    for row in rows {
        let (id, model) = row?;
        tokens.entry(id).or_default().push(model);
    }
    let mut stmt = tx.conn().prepare(&format!(
        "SELECT a.id, a.provider, {PERIOD_TIME}, a.started_at IS NOT NULL, a.outcome, a.tokens, \
                {JOB_ENDED} \
         FROM attempts a WHERE {PERIOD_TIME} BETWEEN ?1 AND ?2 AND {IS_RUN}"
    ))?;
    let rows = stmt.query_map(period, |r| {
        let outcome: Option<String> = r.get(4)?;
        Ok(Tally {
            provider: r.get(1)?,
            at: time_at(r, 2)?,
            started: r.get(3)?,
            open: outcome.is_none() && !r.get::<_, bool>(6)?,
            outcome: outcome.and_then(|word| Outcome::from_word(&word)),
            coverage: coverage_at(r, 5)?,
            models: tokens.remove(&r.get(0)?).unwrap_or_default(),
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn by_provider(runs: &[Tally], prices: &Prices) -> Vec<ProviderUse> {
    let mut out: BTreeMap<&str, (ProviderUse, BTreeMap<&str, Counts>)> = BTreeMap::new();
    for run in runs {
        let (sum, models) = out.entry(&run.provider).or_default();
        sum.runs += 1;
        match run.coverage {
            _ if run.open => sum.open += 1,
            Coverage::Partial => sum.partial += 1,
            // One that failed before its start used nothing.
            Coverage::Unknown if run.started => sum.uncounted += 1,
            Coverage::Unknown | Coverage::Complete => {}
        }
        for used in &run.models {
            let id = &used.cli_model_id;
            let known = (!providers::is_local(&run.provider))
                .then(|| prices.of_cli_model(id))
                .flatten();
            let name = known.map_or_else(|| prices::without_effort(id), |m| &m.name);
            *models.entry(name).or_default() += used.counts;
        }
    }
    let mut out: Vec<ProviderUse> = out
        .into_iter()
        .map(|(provider, (mut sum, models))| {
            sum.provider = provider.to_string();
            sum.models = models
                .into_iter()
                .map(|(model, counts)| ModelTokens {
                    model: model.to_string(),
                    counts,
                })
                .collect();
            sum.models
                .sort_by_key(|m| std::cmp::Reverse(m.counts.total()));
            sum
        })
        .collect();
    out.sort_by_key(|p| provider_rank(&p.provider));
    out
}

fn comparison(runs: &[Tally], with: &Model, prices: &Prices) -> Comparison {
    let models: Vec<Vec<ModelUse<'_>>> = (runs.iter())
        .map(|run| {
            run.models
                .iter()
                .map(|m| ModelUse {
                    cli_model_id: &m.cli_model_id,
                    local: providers::is_local(&run.provider),
                    counts: m.counts,
                    largest_prompt: m.largest_prompt,
                })
                .collect()
        })
        .collect();
    let used = runs.iter().zip(&models).map(|(run, models)| Used {
        outcome: run.outcome,
        coverage: run.coverage,
        models,
    });
    let (estimate, left_out) = compare::compare(used, with, prices);
    Comparison {
        with: with.into(),
        choices: prices.models().iter().map(Choice::from).collect(),
        rates_from: prices.read_on,
        estimate,
        left_out,
    }
}

fn page(
    tx: &Tx<'_>,
    cfg: &Config,
    span: &Covered,
    provider: Option<&str>,
    before: Option<Cursor>,
) -> Result<Page, StoreError> {
    let (last_at, last_id) = before.map_or((span.now.as_millisecond(), i64::MAX), |c| {
        (c.at.as_millisecond(), c.id)
    });
    let mut stmt = tx.conn().prepare(&format!(
        "SELECT a.id, a.source, a.number, a.kind, a.difficulty, a.provider, a.model, a.effort, \
                a.why_json, a.started_at, a.ended_at, a.outcome, a.tokens, {JOB_ENDED}, \
                {PERIOD_TIME}, a.run_id, a.agent_id \
         FROM attempts a \
         WHERE {PERIOD_TIME} >= ?1 AND ({PERIOD_TIME}, a.id) < (?2, ?3) AND {IS_RUN} \
           AND (?4 IS NULL OR a.provider = ?4) \
         ORDER BY {PERIOD_TIME} DESC, a.id DESC LIMIT ?5"
    ))?;
    let limits = params![
        span.records_from().as_millisecond(),
        last_at,
        last_id,
        provider,
        // One more tells whether there is another page.
        PAGE as i64 + 1
    ];
    let rows = stmt.query_map(limits, |r| {
        let outcome: Option<String> = r.get(11)?;
        let model: String = r.get(6)?;
        let run = Run {
            id: r.get(0)?,
            source: Source::from_word(&r.get::<_, String>(1)?),
            job: None,
            step: None,
            number: r.get(2)?,
            kind: r.get(3)?,
            difficulty: r.get(4)?,
            provider: r.get(5)?,
            model: (cfg.models.get(&model)).map_or(model, |m| m.name.clone()),
            effort: r.get(7)?,
            why: serde_json::from_str(&r.get::<_, String>(8)?).unwrap_or_default(),
            started_at: maybe_time_at(r, 9)?,
            ended_at: maybe_time_at(r, 10)?,
            open: outcome.is_none() && !r.get::<_, bool>(13)?,
            outcome: outcome.and_then(|word| Outcome::from_word(&word)),
            counted: coverage_at(r, 12)?,
            tokens: None,
        };
        let cursor = Cursor {
            at: time_at(r, 14)?,
            id: run.id,
        };
        let owner: (Option<i64>, Option<i64>) = (r.get(15)?, r.get(16)?);
        Ok((run, cursor, owner))
    })?;
    let mut rows: Vec<_> = rows.collect::<Result<_, _>>()?;
    let more = rows.len() > PAGE;
    rows.truncate(PAGE);
    let next = rows.last().filter(|_| more).map(|(_, cursor, _)| *cursor);
    let mut runs = Vec::with_capacity(rows.len());
    for (mut run, _, (run_id, agent_id)) in rows {
        (run.job, run.step) = names(tx, run_id, agent_id)?;
        if run.counted != Coverage::Unknown {
            run.tokens = Some(tokens_of(tx, run.id)?);
        }
        runs.push(run);
    }
    Ok(Page { runs, next })
}

fn tokens_of(tx: &Tx<'_>, id: i64) -> Result<Counts, StoreError> {
    let mut stmt = tx.conn().prepare_cached(
        "SELECT input, cache_read, cache_write, cache_write_long, output \
         FROM attempt_tokens WHERE attempt_id = ?1",
    )?;
    let mut sum = Counts::default();
    for counts in stmt.query_map([id], |r| counts_at(r, 0))? {
        sum += counts?;
    }
    Ok(sum)
}

/// What the live card calls the job and the step of an agent.
fn names(
    tx: &Tx<'_>,
    run: Option<i64>,
    agent: Option<i64>,
) -> Result<(Option<String>, Option<String>), StoreError> {
    let some = |name: Option<String>| name.filter(|n| !n.is_empty());
    let mut stmt = tx.conn().prepare_cached(
        "SELECT (SELECT name FROM run_task WHERE run_id = ?1), \
                (SELECT name FROM agent_groups WHERE run_id = ?1), \
                COALESCE((SELECT json_extract(plan_json, '$.one_shot') FROM swarms \
                          WHERE run_id = ?1), 0)",
    )?;
    let (name, group, one_shot) = stmt.query_row([run], |r| {
        Ok((some(r.get(0)?), some(r.get(1)?), r.get::<_, bool>(2)?))
    })?;
    // `agent_run` names its only agent, and maybe the job that others share.
    if one_shot {
        return Ok((group, name));
    }
    let mut stmt = tx.conn().prepare_cached(
        "SELECT t.step, t.item, g.step, COALESCE(w.title, '') FROM agents g \
         LEFT JOIN swarm_tasks t ON t.run_id = g.run_id AND t.agent_id = g.id \
         LEFT JOIN agent_work w ON w.agent_id = g.id \
         WHERE g.id = ?1 AND g.role = 'worker'",
    )?;
    let step = stmt
        .query_row([agent], |r| {
            let text = |column| r.get::<_, Option<String>>(column);
            Ok(match (text(0)?, text(1)?) {
                (Some(step), Some(item)) => task_title(&step, &item),
                _ => step_title(&r.get::<_, String>(2)?, &r.get::<_, String>(3)?),
            })
        })
        .optional()?;
    Ok((name, step))
}

/// The five counts in the columns from `first` on. No count is below zero.
pub(super) fn counts_at(row: &Row<'_>, first: usize) -> rusqlite::Result<Counts> {
    let count = |i| Ok::<_, rusqlite::Error>(row.get::<_, i64>(first + i)?.max(0) as u64);
    Ok(Counts {
        input: count(0)?,
        cache_read: count(1)?,
        cache_write: count(2)?,
        cache_write_long: count(3)?,
        output: count(4)?,
    })
}

pub(super) fn coverage_at(row: &Row<'_>, column: usize) -> rusqlite::Result<Coverage> {
    let word: String = row.get(column)?;
    Ok(Coverage::from_word(&word).unwrap_or_default())
}

fn time_at(row: &Row<'_>, column: usize) -> rusqlite::Result<Timestamp> {
    let ms: i64 = row.get(column)?;
    Timestamp::from_millisecond(ms)
        .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(column, ms))
}

fn maybe_time_at(row: &Row<'_>, column: usize) -> rusqlite::Result<Option<Timestamp>> {
    match row.get::<_, Option<i64>>(column)? {
        Some(_) => time_at(row, column).map(Some),
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests;

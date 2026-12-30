use super::*;
use crate::config::DEFAULT_YAML;
use crate::pace::Assignment;
use crate::pace::why::{Cause, Pace as WhyPace, Reason};
use crate::runner::tokens::Tokens;
use crate::stats::record::{AttemptId, NewAttempt, Owner, Starter};
use jiff::tz::TimeZone;
use std::path::Path;

fn at(text: &str) -> Timestamp {
    text.parse().unwrap()
}

/// Bratislava, without the time zones of this computer.
fn local(text: &str) -> Zoned {
    at(text).to_zoned(TimeZone::posix("CET-1CEST,M3.5.0,M10.5.0/3").unwrap())
}

const NOW: &str = "2026-12-29T14:30:30Z";

fn mins(n: i64) -> SignedDuration {
    SignedDuration::from_mins(n)
}

/// So many minutes before [`NOW`].
fn ago(minutes: i64) -> Timestamp {
    at(NOW) - mins(minutes)
}

fn config() -> Config {
    Config::from_yaml(DEFAULT_YAML, "default").unwrap()
}

/// A database and what a test puts in it.
struct Data(Store);

impl Data {
    fn new() -> Self {
        Self(Store::open_memory().unwrap())
    }

    fn write<T>(&self, f: impl FnOnce(&Tx<'_>) -> T) -> T {
        (self.0).write_tx(|tx| Ok::<_, StoreError>(f(tx))).unwrap()
    }

    fn sql(&self, sql: &str, params: impl rusqlite::Params) {
        self.write(|tx| tx.conn().execute(sql, params).unwrap());
    }

    /// A run with one worker, whose ID is that of the run times ten.
    fn run(&self, id: i64, name: &str, title: &str) {
        self.sql("INSERT INTO runs(id, created_at) VALUES (?1, 0)", [id]);
        self.sql(
            "INSERT INTO run_task(run_id, project, name) VALUES (?1, '/code/shop', ?2)",
            params![id, name],
        );
        self.worker(id, id * 10, "1");
        self.sql(
            "INSERT INTO agent_work(agent_id, title) VALUES (?1, ?2)",
            params![id * 10, title],
        );
    }

    fn worker(&self, run: i64, agent: i64, step: &str) {
        self.sql(
            "INSERT INTO agents(id, run_id, step, model, origin, token_hash, role) \
             VALUES (?1, ?2, ?3, '', '', ?1, 'worker')",
            params![agent, run, step],
        );
    }

    fn swarm(&self, id: i64, name: &str, state: &str, plan: &str) {
        self.run(id, name, "");
        self.sql(
            "INSERT INTO swarms(run_id, goal, project, plan_json, weekly_share, state, \
             progress_at, started_at) VALUES (?1, '', '/code/shop', ?3, 10, ?2, 0, 0)",
            params![id, state, plan],
        );
    }

    fn task(&self, run: i64, agent: i64, step: &str, item: &str) {
        self.sql(
            "INSERT INTO swarm_tasks(run_id, step, round, item, agent_id, state) \
             VALUES (?1, ?2, 1, ?3, ?4, 'running')",
            params![run, step, item, agent],
        );
    }

    /// Any row, chosen `minutes` ago.
    fn choose(&self, owner: Owner, number: u32, model: &str, why: Why, minutes: i64) -> AttemptId {
        let cfg = config();
        let m = &cfg.models[model];
        let chosen = Assignment {
            kind: "review".into(),
            difficulty: "medium".into(),
            cell: String::new(),
            model: model.into(),
            cli_model_id: m.cli_model_id.clone(),
            effort: "medium".into(),
            wrapper: String::new(),
            provider: m.provider.clone(),
            reason: String::new(),
            warning: String::new(),
            fallback: false,
            unavailable: false,
            why,
        };
        let new = NewAttempt {
            owner,
            number,
            chosen: &chosen,
            at: ago(minutes),
        };
        self.write(|tx| record::create(tx, &cfg.usage, &new))
            .unwrap()
    }

    /// A swarm row of run 1 that started when it was chosen.
    fn started(&self, model: &str, minutes: i64) -> AttemptId {
        let owner = Owner::Swarm { run: 1, agent: 10 };
        let id = self.choose(owner, 1, model, Why::default(), minutes);
        self.write(|tx| record::start(tx, id, ago(minutes)));
        id
    }

    fn end(&self, id: AttemptId, outcome: Outcome, minutes: i64) {
        self.write(|tx| record::end(tx, id, outcome, ago(minutes)));
    }

    fn save(&self, id: AttemptId, tokens: &Tokens, minutes: i64) {
        self.write(|tx| record::save_tokens(tx, id, tokens, ago(minutes)));
    }

    fn read(&self, provider: &str, taken: Timestamp, login: &str, windows: &[Window]) {
        let mut reading = Reading {
            provider: provider.into(),
            taken_at: taken,
            status: ReadingStatus::Ok,
            err: String::new(),
            windows: windows.to_vec(),
            credits: Vec::new(),
            available_credits: 0,
            plan: String::new(),
            newer_err: String::new(),
            login: login.into(),
        };
        if windows.is_empty() {
            reading.status = ReadingStatus::Failed;
        }
        self.0.save_reading(&reading).unwrap();
    }

    fn sample(&self, minutes: i64, running: i64, queued: i64, capacity: i64) {
        self.sql(
            "INSERT INTO swarm_pressure(minute, running, pending, queued, capacity) \
             VALUES (?1, ?2, ?3, ?3, ?4)",
            params![
                ago(minutes).as_second().div_euclid(60),
                running,
                queued,
                capacity
            ],
        );
    }

    fn report(&self, period: Period) -> Report {
        self.report_at(period, NOW)
    }

    fn report_at(&self, period: Period, now: &str) -> Report {
        report(&self.0, &config(), period, None, 1, &local(now)).unwrap()
    }
}

fn window(quota: &str, account: &str, used: f64, read_at: Timestamp, resets: &str) -> Window {
    let five_hour = quota == QUOTA_FIVE_HOUR;
    Window {
        quota: quota.into(),
        account: account.into(),
        used_pct: used,
        resets_at: at(resets),
        length: SignedDuration::from_hours(if five_hour { 5 } else { 168 }),
        read_at,
        ok: true,
        active: true,
    }
}

fn counts(input: u64, cache_read: u64, cache_write_long: u64, output: u64) -> Counts {
    Counts {
        input,
        cache_read,
        cache_write: 0,
        cache_write_long,
        output,
    }
}

fn complete(model: &str, counts: Counts) -> Tokens {
    Tokens::complete(BTreeMap::from([(model.to_string(), counts)]))
}

fn line<'a>(report: &'a Report, provider: &str, account: &str) -> &'a [Point] {
    let limit = report.limits.iter().find(|l| l.provider == provider);
    let line = limit.unwrap().lines.iter().find(|l| l.account == account);
    &line.unwrap().points
}

fn joined(points: &[Point]) -> Vec<bool> {
    points.iter().map(|p| p.joined).collect()
}

const RESET: &str = "2027-01-02T00:00:00Z";

/// A good weekly reading of Codex.
fn weekly(data: &Data, taken: Timestamp, used: f64) {
    let w = window("weekly", "", used, taken, RESET);
    data.read("codex", taken, "", &[w]);
}

#[test]
fn each_period_has_its_buckets_and_days_of_23_and_25_hours_are_one() {
    let data = Data::new();
    let hour = data.report(Period::Hour).buckets;
    assert_eq!(hour.len(), 60);
    assert_eq!(hour[0], at("2026-12-29T13:31:00Z"));
    assert_eq!(hour[59], at("2026-12-29T14:30:00Z"));
    let day = data.report(Period::Day).buckets;
    assert_eq!(day.len(), 24);
    assert_eq!(day[23], at("2026-12-29T14:00:00Z"));
    assert_eq!(data.report(Period::Month).buckets.len(), 30);

    // The clocks change on 29 March and on 25 October.
    for (now, first, last, hours) in [
        (
            "2026-03-31T10:00:00Z",
            "2026-03-24T23:00:00Z",
            "2026-03-30T22:00:00Z",
            23,
        ),
        (
            "2026-10-27T10:00:00Z",
            "2026-10-20T22:00:00Z",
            "2026-10-26T23:00:00Z",
            25,
        ),
    ] {
        let days = data.report_at(Period::Week, now).buckets;
        assert_eq!((days.len(), days[0], days[6]), (7, at(first), at(last)));
        let changed: Vec<i64> = (days.windows(2))
            .map(|d| d[1].duration_since(d[0]).as_hours())
            .filter(|h| *h != 24)
            .collect();
        assert_eq!(changed, [hours], "{now}");
    }

    // West of UTC it can still be the day before.
    let new_york = TimeZone::posix("EST5EDT,M3.2.0,M11.1.0").unwrap();
    let evening = at("2027-01-01T03:30:00Z").to_zoned(new_york);
    let seen = report(&data.0, &config(), Period::Week, None, 1, &evening).unwrap();
    assert_eq!(seen.buckets[6], at("2026-12-31T05:00:00Z"));
}

#[test]
fn a_minute_nobody_sampled_is_a_gap_and_zero_is_zero() {
    let data = Data::new();
    data.sample(0, 3, 1, 8);
    data.sample(2, 0, 0, 8);
    let agents = data.report(Period::Hour).agents;
    let of = |running, waiting, slots| {
        Some(Agents {
            running,
            waiting,
            slots,
        })
    };
    assert_eq!(agents[57..], [of(0, 0, 8), None, of(3, 1, 8)]);
    assert!(agents[..57].iter().all(Option::is_none));
}

#[test]
fn a_longer_bucket_shows_the_peaks_under_the_highest_limit() {
    let data = Data::new();
    data.sample(20, 8, 0, 8);
    data.sample(10, 2, 5, 4);
    let day = data.report(Period::Day).agents;
    let peaks = Agents {
        running: 8,
        waiting: 5,
        slots: 8,
    };
    assert_eq!(day[23], Some(peaks));
}

#[test]
fn a_failed_reading_leaves_a_gap_where_nothing_better_was_read() {
    let data = Data::new();
    weekly(&data, ago(30), 10.0);
    weekly(&data, ago(25), 11.0);
    data.read("codex", ago(20), "", &[]);
    weekly(&data, ago(15), 12.0);
    let report = data.report(Period::Hour);
    let points = line(&report, "codex", "");
    assert_eq!(joined(points), [false, true, false]);
    // One bucket holds them all in the view of a day.
    let day = data.report(Period::Day);
    let used: Vec<f64> = line(&day, "codex", "").iter().map(|p| p.used).collect();
    assert_eq!(used, [12.0]);
}

#[test]
fn a_day_with_many_failed_readings_stays_one_line_in_a_week() {
    let data = Data::new();
    // Every 15 minutes for four days, and every fourth fails.
    for i in (0..4 * 96).rev() {
        if i % 4 == 0 {
            data.read("codex", ago(i * 15), "", &[]);
        } else {
            weekly(&data, ago(i * 15), 50.0 - i as f64 / 10.0);
        }
    }
    let week = data.report(Period::Week);
    let points = line(&week, "codex", "");
    assert_eq!(points.len(), 5);
    assert_eq!(joined(points), [false, true, true, true, true]);
}

#[test]
fn a_long_time_without_readings_breaks_the_line() {
    let data = Data::new();
    for minutes in [600, 540, 300, 290] {
        weekly(&data, ago(minutes), 20.0);
    }
    let day = data.report(Period::Day);
    assert_eq!(joined(line(&day, "codex", "")), [false, true, false]);
}

#[test]
fn a_reset_is_marked_and_another_login_breaks_the_line() {
    let data = Data::new();
    let read = |minutes, used, resets, login: &str| {
        let w = window("weekly", "", used, ago(minutes), resets);
        data.read("claude", ago(minutes), login, &[w]);
    };
    read(50, 80.0, "2026-12-29T13:50:00Z", "a");
    read(35, 1.0, "2027-01-05T13:50:00Z", "");
    read(20, 2.0, "2027-01-05T13:50:10Z", "a");
    read(10, 60.0, RESET, "b");
    let hour = data.report(Period::Hour);
    let points = line(&hour, "claude", "");
    assert_eq!(joined(points), [false, true, true, false]);
    let resets: Vec<bool> = points.iter().map(|p| p.reset).collect();
    assert_eq!(resets, [false, true, false, false]);
    // A bucket keeps both marks, also when more readings follow.
    let day = data.report(Period::Day);
    let points = line(&day, "claude", "");
    let marks: Vec<_> = points.iter().map(|p| (p.used, p.joined, p.reset)).collect();
    assert_eq!(marks, [(1.0, false, true), (60.0, false, false)]);
}

#[test]
fn a_reset_of_one_login_is_not_one_of_the_next() {
    let data = Data::new();
    let read = |minutes, used, resets, login: &str| {
        let w = window("weekly", "", used, ago(minutes), resets);
        data.read("claude", ago(minutes), login, &[w]);
    };
    read(29, 80.0, "2026-12-29T14:05:00Z", "a");
    read(20, 1.0, "2027-01-05T14:05:00Z", "a");
    let mark = || line(&data.report(Period::Day), "claude", "")[0].reset;
    assert!(mark());
    read(10, 60.0, RESET, "b");
    assert!(!mark());
}

#[test]
fn a_quota_that_nobody_uses_is_not_reset_all_the_time() {
    let data = Data::new();
    for (minutes, resets) in [(30, "2027-01-05T14:00:00Z"), (10, "2027-01-05T14:20:00Z")] {
        let w = window("weekly", "", 0.0, ago(minutes), resets);
        data.read("codex", ago(minutes), "", &[w]);
    }
    let hour = data.report(Period::Hour);
    assert!(line(&hour, "codex", "").iter().all(|p| !p.reset));
}

#[test]
fn each_account_has_its_own_line_and_pace() {
    let data = Data::new();
    for minutes in [40, 30, 20] {
        let taken = ago(minutes);
        let home = window("weekly", "home", 70.0, taken, "2026-12-30T14:00:00Z");
        let mut work = window("weekly", "work", 10.0, taken, "2027-01-04T14:00:00Z");
        work.active = false;
        let burst = |used| window(QUOTA_FIVE_HOUR, "home", used, taken, "2026-12-29T16:00:00Z");
        let five_hour = burst(if minutes == 30 { 91.26 } else { 40.0 });
        data.read("claude", taken, "", &[home, work, five_hour]);
    }
    let hour = data.report(Period::Hour);
    let (home, work) = (line(&hour, "claude", "home"), line(&hour, "claude", "work"));
    assert!(home.iter().all(|p| p.used == 70.0 && !p.reset));
    assert!(work.iter().all(|p| p.used == 10.0 && !p.reset));
    // Six of seven days are over for one and one for the other, and 10% is the reserve.
    assert!((home[0].pace - 77.0).abs() < 0.5, "{}", home[0].pace);
    assert!((work[0].pace - 12.7).abs() < 0.5, "{}", work[0].pace);
    let peak = hour.limits[0].five_hour_peak.as_ref().unwrap();
    assert_eq!(
        (&*peak.account, peak.used, peak.at),
        ("home", 91.3, ago(30))
    );
}

#[test]
fn a_provider_without_a_reading_is_named() {
    let report = Data::new().report(Period::Day);
    let named: Vec<_> = (report.limits.iter())
        .map(|l| (l.provider.as_str(), l.lines.len()))
        .collect();
    assert_eq!(named, [("claude", 0), ("codex", 0), ("antigravity", 0)]);
}

#[test]
fn a_provider_that_is_off_shows_only_what_it_used() {
    let data = Data::new();
    let off = config().with_missing(["claude", "codex"].map(String::from).into());
    let named = || {
        let seen = report(&data.0, &off, Period::Day, None, 1, &local(NOW)).unwrap();
        let names = seen.limits.into_iter().map(|l| l.provider);
        names.collect::<Vec<_>>()
    };
    data.read("codex", ago(30), "", &[]);
    // Read in the period, but measured long before it.
    let old = window("weekly", "", 20.0, ago(3000), RESET);
    data.read("claude", ago(20), "", &[old]);
    assert_eq!(named(), ["antigravity"]);
    weekly(&data, ago(10), 30.0);
    assert_eq!(named(), ["codex", "antigravity"]);
}

#[test]
fn a_row_is_open_only_while_its_job_is() {
    let data = Data::new();
    data.swarm(1, "Audit", "stopped", "{}");
    data.started("sol", 30);
    let work = data.report(Period::Hour).work.unwrap();
    let run = &work.page.runs[0];
    assert_eq!((run.open, run.outcome, run.tokens), (false, None, None));
    assert_eq!(
        (work.providers[0].open, work.providers[0].uncounted),
        (0, 1)
    );

    data.sql("UPDATE swarms SET state = 'paused'", []);
    let work = data.report(Period::Hour).work.unwrap();
    assert!(work.page.runs[0].open);
    assert_eq!(
        (work.providers[0].open, work.providers[0].uncounted),
        (1, 0)
    );
}

#[test]
fn a_period_beyond_the_retention_time_names_the_boundary() {
    let data = Data::new();
    data.swarm(1, "Audit", "running", "{}");
    data.started("sol", 60);
    // Kept only because nobody has deleted it yet.
    data.started("sol", 60 * 24 * 10);
    let mut cfg = config();
    cfg.usage.keep_days = 7;
    let read = |period| report(&data.0, &cfg, period, None, 1, &local(NOW)).unwrap();
    let month = read(Period::Month);
    assert_eq!(month.kept_from, Some(ago(60 * 24 * 7)));
    assert_eq!(month.work.unwrap().page.runs.len(), 1);
    assert_eq!(read(Period::Week).kept_from, None);
}

#[test]
fn what_is_not_a_run_is_not_counted_and_a_failed_start_is() {
    let data = Data::new();
    data.swarm(1, "Audit", "running", "{}");
    let owner = Owner::Swarm { run: 1, agent: 10 };
    let choose = |owner| data.choose(owner, 1, "sol", Why::default(), 5);
    choose(Owner::Plan { run: 1, agent: 10 });
    choose(owner);
    data.end(choose(owner), Outcome::Refused, 5);
    data.end(choose(owner), Outcome::Failed, 5);
    let work = data.report(Period::Hour).work.unwrap();
    assert_eq!(work.page.runs.len(), 1);
    let run = &work.page.runs[0];
    assert_eq!((run.outcome, run.started_at), (Some(Outcome::Failed), None));
    // It used nothing, so no count is missing.
    let codex = &work.providers[0];
    assert_eq!((codex.runs, codex.open, codex.uncounted), (1, 0, 0));
}

#[test]
fn failed_runs_count_in_tokens_and_are_left_out_of_the_comparison() {
    let data = Data::new();
    data.swarm(1, "Audit", "running", "{}");
    let used = counts(100_000, 900_000, 0, 20_000);
    let done = data.started("sol", 40);
    data.save(done, &complete("gpt-6.2-sol", used), 30);
    data.end(done, Outcome::Done, 30);
    let failed = data.started("helium", 20);
    data.save(failed, &complete("gemini-helium-medium", used), 10);
    data.end(failed, Outcome::Failed, 10);
    data.started("opus", 1);

    let work = data.report(Period::Hour).work.unwrap();
    let models: Vec<_> = (work.providers.iter())
        .flat_map(|p| p.models.iter().map(|m| (m.model.as_str(), m.counts)))
        .collect();
    assert_eq!(models, [("GPT-6.2 Sol", used), ("Gemini Helium", used)]);
    let estimate = work.comparison.estimate.unwrap();
    assert_eq!(
        (estimate.saved, estimate.extra, estimate.runs),
        (122_500, 0, 1)
    );
    let left_out = &work.comparison.left_out;
    assert_eq!((left_out.runs, left_out.tokens), (2, used.total()));

    // Buckets, providers and comparison tell of the same runs and tokens.
    let runs: usize = work.started.iter().map(|s| s.runs).sum();
    assert_eq!(runs, work.providers.iter().map(|p| p.runs).sum::<usize>());
    assert_eq!(runs, estimate.runs + left_out.runs);
    let tokens: u64 = work.started.iter().map(|s| s.tokens).sum();
    assert_eq!(tokens, models.iter().map(|(_, c)| c.total()).sum::<u64>());
    assert_eq!(tokens, used.total() + left_out.tokens);
}

#[test]
fn the_saved_comparison_model_is_used() {
    let data = Data::new();
    let with = |data: &Data| data.report(Period::Hour).work.unwrap().comparison.with.id;
    assert_eq!(with(&data), "opus");
    data.write(|tx| record::set_comparison_model(tx, "astra").unwrap());
    assert_eq!(with(&data), "astra");
}

#[test]
fn more_pages_only_add_runs_until_all_that_are_counted_are_listed() {
    let data = Data::new();
    data.swarm(1, "Audit", "running", "{}");
    // All start at the edge of the period, where a later answer would lose them.
    for i in 0..121 {
        data.started(if i == 60 { "opus" } else { "sol" }, 59);
    }
    let read = |pages, now| {
        let codex = Some("codex");
        let seen = report(&data.0, &config(), Period::Hour, codex, pages, &local(now)).unwrap();
        let work = seen.work.unwrap();
        // The totals do not follow the filter.
        let runs: usize = work.started.iter().map(|s| s.runs).sum();
        assert_eq!(runs, work.providers.iter().map(|p| p.runs).sum::<usize>());
        assert!(work.page.runs.iter().all(|r| r.provider == "codex"));
        let ids: Vec<i64> = work.page.runs.iter().map(|r| r.id).collect();
        assert!(ids.windows(2).all(|pair| pair[0] > pair[1]));
        (runs, ids, work.page.more)
    };
    let (runs, all, more) = read(3, NOW);
    assert_eq!((runs, all.len(), more), (121, 120, false));
    for (pages, listed) in [(0, 50), (1, 50), (2, 100)] {
        let (_, ids, more) = read(pages, NOW);
        assert_eq!((ids.as_slice(), more), (&all[..listed], true), "{pages}");
    }
    // Two minutes later they are gone from the sums and the list alike.
    assert_eq!(read(3, "2026-12-29T14:32:30Z"), (0, vec![], false));
}

#[test]
fn the_job_of_a_run_that_ended_is_not_looked_up() {
    let data = Data::new();
    data.swarm(1, "Audit", "running", "{}");
    let id = data.started("sol", 30);
    data.end(id, Outcome::Done, 20);
    // From here on, whoever reads the state of a swarm fails.
    data.sql("ALTER TABLE swarms RENAME TO real_swarms", []);
    data.sql(
        "CREATE VIEW swarms AS SELECT run_id, plan_json, \
         abs(run_id - 9223372036854775807 - 2) AS state FROM real_swarms",
        [],
    );
    let read = || report(&data.0, &config(), Period::Hour, None, 1, &local(NOW));
    let run = &read().unwrap().work.unwrap().page.runs[0];
    assert_eq!((run.open, run.outcome), (false, Some(Outcome::Done)));
    data.started("sol", 10);
    assert!(read().is_err());
}

/// The steps with which SQLite answers a query.
fn steps(data: &Data, sql: &str) -> String {
    data.write(|tx| {
        let sql = format!("EXPLAIN QUERY PLAN {sql}");
        let mut stmt = tx.conn().prepare(&sql).unwrap();
        let mut rows = stmt.raw_query();
        let mut steps = String::new();
        while let Some(row) = rows.next().unwrap() {
            steps += &(row.get::<_, String>(3).unwrap() + "\n");
        }
        steps
    })
}

#[test]
fn the_queries_of_runs_read_only_the_period_and_sort_nothing() {
    let data = Data::new();
    for sql in [page_sql(), model_rows_sql()] {
        let steps = steps(&data, &sql);
        assert!(
            steps.contains("INDEX attempts_period (<expr>>? AND <expr><?)"),
            "{steps}"
        );
        assert!(!steps.contains("TEMP B-TREE"), "{steps}");
    }
}

#[test]
fn a_database_without_the_tables_still_shows_agents_and_limits() {
    let data = Data::new();
    data.sample(0, 3, 1, 8);
    weekly(&data, ago(5), 10.0);
    data.sql("DROP TABLE attempt_tokens", []);
    data.sql("DROP TABLE attempts", []);
    data.sql("DROP TABLE reading_logins", []);
    let report = data.report(Period::Hour);
    assert_eq!(report.work, None);
    assert!(report.agents[59].is_some());
    assert_eq!(line(&report, "codex", "").len(), 1);

    data.sql("DROP TABLE swarm_pressure", []);
    assert!(data.report(Period::Hour).agents.iter().all(Option::is_none));
}

/// An afternoon with every state that the app has to draw. All of it is invented.
fn example() -> Data {
    let data = Data::new();
    for i in 0..22 * 60 {
        // Nobody sampled in two of the hours.
        if !(300..420).contains(&i) {
            data.sample(i, (i / 45) % 7, (i / 130) % 3, if i > 600 { 6 } else { 8 });
        }
    }
    for i in (0..90).rev() {
        let (taken, used) = (ago(i * 15), 60.0 - i as f64 / 3.0);
        // Codex cannot be read for some hours, and is reset later.
        if (40..60).contains(&i) {
            data.read("codex", taken, "", &[]);
        } else if i < 12 {
            let w = window(
                "weekly",
                "",
                (12 - i) as f64 / 2.0,
                taken,
                "2027-01-05T11:45:00Z",
            );
            data.read("codex", taken, "", &[w]);
        } else {
            let w = window("weekly", "", used + 25.0, taken, "2026-12-29T11:40:00Z");
            data.read("codex", taken, "", &[w]);
        }
        let burst = 20.0 + ((i * 7) % 60) as f64;
        let claude = [
            window("weekly", "home", used, taken, "2027-01-01T08:00:00Z"),
            window("weekly", "work", used / 4.0, taken, "2027-01-04T16:00:00Z"),
            window(
                QUOTA_FIVE_HOUR,
                "home",
                burst,
                taken,
                "2026-12-29T17:00:00Z",
            ),
        ];
        let login = if i > 70 { "first" } else { "second" };
        data.read("claude", taken, login, &claude);
    }

    data.swarm(1, "Audit the login", "running", "{}");
    data.task(1, 10, "check", "src/login.rs");
    data.worker(1, 11, "find");
    data.task(1, 11, "find_bugs", "");
    data.swarm(2, "Find the slow query", "done", r#"{"one_shot": true}"#);
    data.sql(
        "INSERT INTO agent_groups(run_id, starter, name) VALUES (2, 's', 'Checkout research')",
        [],
    );
    data.swarm(3, "Tidy the tests", "stopped", "{}");
    data.task(3, 30, "tidy", "");
    data.run(4, "Fix the login redirect", "Write the test");

    let because = |cause, passed: &[(&str, Reason)]| {
        let mut why = Why {
            cause,
            pace: WhyPace::new(1.4, -6.5),
            ..Why::default()
        };
        for (provider, reason) in passed {
            why.pass_over(provider, *reason);
        }
        why
    };
    let until = Some(at("2027-01-01T08:00:00Z"));
    let run = |owner, number, model, why, minutes| {
        let id = data.choose(owner, number, model, why, minutes);
        data.write(|tx| record::start(tx, id, ago(minutes)));
        id
    };
    let finish = |id, outcome, tokens: Tokens, minutes| {
        data.save(id, &tokens, minutes);
        data.end(id, outcome, minutes);
    };
    let (find, check) = (
        Owner::Swarm { run: 1, agent: 11 },
        Owner::Swarm { run: 1, agent: 10 },
    );
    // The first try runs out of time, the second one is accepted.
    let id = run(find, 1, "opus", because(Cause::Priority, &[]), 1210);
    let part = BTreeMap::from([(
        "claude-opus-5-6".to_string(),
        counts(12, 38_000, 2_100, 240),
    )]);
    finish(id, Outcome::TimedOut, Tokens::partial(part), 1150);
    let why = because(
        Cause::MostUnused,
        &[("codex", Reason::AheadOfPace { points: 4.5 })],
    );
    let id = run(find, 2, "opus", why, 1148);
    let both = BTreeMap::from([
        (
            "claude-opus-5-6".to_string(),
            counts(40, 910_000, 96_000, 14_200),
        ),
        ("claude-haiku-5-5".to_string(), counts(5_200, 0, 0, 310)),
    ]);
    let largest = BTreeMap::from([
        ("claude-opus-5-6".to_string(), 128_000),
        ("claude-haiku-5-5".to_string(), 5_200),
    ]);
    let both = Tokens::complete(both).with_largest_prompts(largest);
    finish(id, Outcome::Done, both, 1110);
    let why = because(
        Cause::OnlyOption,
        &[
            ("claude", Reason::FoundIt),
            ("codex", Reason::AtLimit { until }),
        ],
    );
    let id = run(check, 1, "neon", why, 400);
    let used = complete("gemini-4-neon-xhigh", counts(64_000, 410_000, 0, 9_100));
    finish(id, Outcome::Done, used, 380);
    let id = run(check, 2, "astra", because(Cause::Rotation, &[]), 200);
    let used = complete("gpt-6.3-astra", counts(52_000, 330_000, 0, 21_000));
    finish(id, Outcome::Done, used, 170);
    // Its answer had the wrong form.
    let id = run(check, 3, "helium", because(Cause::Chooser, &[]), 150);
    let used = complete("gemini-helium-high", counts(31_000, 120_000, 0, 4_000));
    finish(id, Outcome::Failed, used, 140);
    let id = data.choose(check, 4, "sol", because(Cause::MostUnused, &[]), 120);
    data.end(id, Outcome::Failed, 120);
    let id = run(check, 5, "sol", because(Cause::FirstChoice, &[]), 6);
    data.save(id, &Tokens::default(), 5);

    let one = Owner::Swarm { run: 2, agent: 20 };
    let id = run(one, 1, "sol", because(Cause::MostUnused, &[]), 90);
    let used = complete("gpt-6.2-sol", counts(100_000, 900_000, 0, 20_000));
    finish(id, Outcome::Done, used, 80);
    // The engine is gone, and nobody saw how this one ended.
    let tidy = Owner::Swarm { run: 3, agent: 30 };
    run(tidy, 1, "sol", because(Cause::UsageUnknown, &[]), 75);

    // The advisor answered with a model that this version does not know.
    data.sql(
        "INSERT INTO advise_jobs(id, job_key, run_id, requester, model, state, question, \
         evidence, created_at) VALUES (1, 'k', 1, 11, 'fable', 'done', '', '', 0)",
        [],
    );
    let ask = Owner::Advice {
        job: 1,
        run: Some(1),
        asker: Some(11),
    };
    let id = run(ask, 1, "fable", because(Cause::OnlyOption, &[]), 1130);
    let used = complete("claude-fable-6", counts(30, 0, 41_000, 2_600));
    finish(id, Outcome::Done, used, 1125);

    let plan = Owner::Plan { run: 4, agent: 40 };
    data.choose(plan, 1, "sonnet", because(Cause::MostUnused, &[]), 50);
    let id = data.write(|tx| record::start_planned(tx, 40, Starter::Native, ago(48)));
    data.end(id.unwrap(), Outcome::Done, 30);
    data
}

#[test]
fn the_example_for_the_app_is_what_the_code_gives() {
    let report = example().report(Period::Day);
    let mut json = serde_json::to_string_pretty(&report).unwrap();
    json.push('\n');
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/stats/report.json");
    if std::env::var_os("SWARMYARD_WRITE_FIXTURES").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &json).unwrap();
    }
    let saved = std::fs::read_to_string(&path).unwrap_or_default();
    assert!(
        saved == json,
        "write it again: SWARMYARD_WRITE_FIXTURES=1 cargo test --lib stats::report"
    );
    let words = json.to_lowercase();
    for money in ["usd", "dollar", "currency", "price", "cost", "$", "€"] {
        assert!(!words.contains(money), "{money}");
    }
}

#[test]
fn a_known_largest_prompt_reaches_the_comparison() {
    let data = Data::new();
    data.swarm(1, "Audit", "running", "{}");
    let id = "claude-haiku-5-5";
    for largest in [100_000, 100_001] {
        let used = complete(id, counts(1_000, 1_000_000, 0, 2_000));
        let used = used.with_largest_prompts(BTreeMap::from([(id.to_string(), largest)]));
        let run = data.started("haiku", 5);
        data.save(run, &used, 4);
        data.end(run, Outcome::Done, 4);
    }
    let estimate = data.report(Period::Hour).work.unwrap().comparison.estimate;
    let estimate = estimate.unwrap();
    assert_eq!(
        (estimate.saved, estimate.maybe_higher),
        (58_225 + 47_125, 0)
    );
}

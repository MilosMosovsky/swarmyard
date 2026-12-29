//! Machine-wide slot demand. No task, project, message or provider identifiers.
use super::store::slot_counts;
use crate::config::UsageConfig;
use crate::store::{Store, StoreError, Tx};
use jiff::Timestamp;
use rusqlite::params;
use serde::Serialize;

const DAY: i64 = 1440;
const KEEP_DAYS: u32 = 30;

fn minute(now: Timestamp) -> i64 {
    now.as_second().div_euclid(60)
}

pub(crate) fn oldest(now: Timestamp, days: u32) -> i64 {
    minute(now) + 1 - DAY * i64::from(days.min(KEEP_DAYS))
}

#[derive(Default)]
pub struct Sampler {
    sampled: Option<i64>,
    retry_at: Option<i64>,
}

impl Sampler {
    pub fn due(&self, now: Timestamp) -> bool {
        self.sampled != Some(minute(now))
            && self
                .retry_at
                .is_none_or(|at| !(1..=10).contains(&(at - now.as_second())))
    }

    pub fn observe(&mut self, store: &Store, now: Timestamp, log: &UsageConfig, limit: usize) {
        let bucket = minute(now);
        if !log.enabled || !self.due(now) {
            return;
        }
        match record(store, now, log.days(), limit) {
            Ok(()) => {
                self.sampled = Some(bucket);
                self.retry_at = None;
            }
            Err(e) => {
                self.retry_at = Some(now.as_second() + 10);
                eprintln!("swarmyard: missed pressure sample: {e}");
            }
        }
    }
}

fn record(store: &Store, now: Timestamp, days: u32, limit: usize) -> Result<(), StoreError> {
    store.write_tx(|tx| {
        let db = tx.conn();
        let bucket = minute(now);
        // Engines can wake together. The first reading owns this minute.
        if db
            .prepare_cached("SELECT 1 FROM swarm_pressure WHERE minute=?1")?
            .exists([bucket])?
        {
            return Ok(());
        }
        let counts = slot_counts(tx, now)?;
        let running: i64 = counts.values().map(|c| c.running).sum();
        let pending: i64 = counts.values().map(|c| c.pending).sum();
        let queued: i64 = counts.values().map(|c| c.queued).sum();
        db.execute(
            "INSERT INTO swarm_pressure(minute,running,pending,queued,capacity)
                    VALUES (?1,?2,?3,?4,?5)",
            params![bucket, running, pending, queued, limit as i64],
        )?;
        db.execute(
            "DELETE FROM swarm_pressure WHERE minute < ?1",
            [oldest(now, days)],
        )?;
        Ok(())
    })
}

/// The slots of this computer in one minute.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) struct Sample {
    pub at: Timestamp,
    pub running: i64,
    /// Steps that could start and wait for a free slot.
    pub queued: i64,
    pub capacity: i64,
}

/// What was sampled from `from` to `until`, oldest first. A minute in which nobody
/// looked has no entry.
pub(crate) fn samples(
    tx: &Tx<'_>,
    from: Timestamp,
    until: Timestamp,
) -> Result<Vec<Sample>, StoreError> {
    let mut stmt = tx.conn().prepare(
        "SELECT minute, running, queued, capacity FROM swarm_pressure
         WHERE minute BETWEEN ?1 AND ?2 ORDER BY minute",
    )?;
    let rows = stmt.query_map([minute(from), minute(until)], |r| {
        let row = (r.get::<_, i64>(0)?, r.get(1)?, r.get(2)?, r.get(3)?);
        Ok(row)
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (minute, running, queued, capacity) = row?;
        // No engine writes a minute that is not a time.
        if let Ok(at) = Timestamp::from_second(minute.saturating_mul(60)) {
            out.push(Sample {
                at,
                running,
                queued,
                capacity,
            });
        }
    }
    Ok(out)
}

#[derive(Debug, Default, PartialEq, Eq, Clone, Copy, Serialize)]
pub struct History {
    pub active: i64,
    pub full_queue: i64,
    pub peak: i64,
    pub peak_queue: i64,
    pub span_minutes: i64,
}

/// At most a week under the current limit. Don't mix in older settings, sleeping
/// time, idle minutes, or minutes where nothing was ready to start.
pub fn history(
    store: &Store,
    now: Timestamp,
    log: &UsageConfig,
    limit: usize,
) -> Result<History, StoreError> {
    if !log.enabled {
        return Ok(History::default());
    }
    store.view(|tx| {
        let mut stmt = tx.conn().prepare_cached(
            "SELECT COUNT(*), COALESCE(SUM(running>=capacity AND queued>0),0),
                    COALESCE(MAX(running),0), COALESCE(MAX(queued),0), COALESCE(MAX(minute)-MIN(minute),0)
             FROM swarm_pressure WHERE minute BETWEEN ?1 AND ?2 AND (running>0 OR queued>0)
             AND minute > COALESCE((SELECT MAX(minute) FROM swarm_pressure
                WHERE minute BETWEEN ?1 AND ?2 AND capacity != ?3), ?1-1)",
        )?;
        Ok(stmt.query_row(
            params![oldest(now, log.days().min(7)), minute(now), limit as i64],
            |row| {
                Ok(History {
                    active: row.get(0)?,
                    full_queue: row.get(1)?,
                    peak: row.get(2)?,
                    peak_queue: row.get(3)?,
                    span_minutes: row.get(4)?,
                })
            },
        )?)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::SignedDuration;

    #[test]
    fn one_sample_per_minute_no_backfill_and_history_controls_apply() {
        let db = Store::open_memory().unwrap();
        let now: Timestamp = "2026-01-01T10:00:00Z".parse().unwrap();
        let mut log = UsageConfig::default();
        let mut sampler = Sampler::default();
        let rows = || {
            db.view::<_, _, StoreError>(|tx| {
                Ok(tx.conn().query_row(
                    "SELECT COUNT(*), SUM(capacity) FROM swarm_pressure",
                    [],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<i64>>(1)?)),
                )?)
            })
            .unwrap()
        };
        sampler.observe(&db, now, &log, 8);
        Sampler::default().observe(&db, now + SignedDuration::from_secs(30), &log, 9);
        assert_eq!(rows(), (1, Some(8)));
        sampler.observe(
            &db,
            now + SignedDuration::from_hours(720) - SignedDuration::from_secs(60),
            &log,
            10,
        );
        assert_eq!(rows(), (2, Some(18)));
        let at = now + SignedDuration::from_hours(720);
        sampler.observe(&db, at, &log, 12);
        assert_eq!(rows(), (2, Some(22)));
        log.enabled = false;
        sampler.observe(&db, at + SignedDuration::from_secs(60), &log, 15);
        assert_eq!(rows(), (2, Some(22)));
        crate::usage::prune(
            &db,
            at + SignedDuration::from_hours(24) - SignedDuration::from_secs(60),
            1,
        )
        .unwrap();
        assert_eq!(rows(), (1, Some(12)));
        crate::usage::clear(&db).unwrap();
        assert_eq!(rows(), (0, None));
    }

    #[test]
    fn advice_uses_only_recent_active_minutes_since_last_limit_change() {
        let db = Store::open_memory().unwrap();
        let now: Timestamp = "2026-01-09T10:00:00Z".parse().unwrap();
        let log = UsageConfig::default();
        db.write_tx::<_, _, StoreError>(|tx| {
            tx.conn().execute(
                "INSERT INTO swarm_pressure VALUES (?1-6,8,2,2,8),(?1-5,6,0,0,6),
                (?1-4,0,5,0,8),(?1-3,8,4,3,8),(?1-2,3,1,1,8),(?1-1,0,0,0,8),(?1+1,8,4,4,8)",
                [minute(now)],
            )?;
            Ok(())
        })
        .unwrap();
        assert_eq!(
            history(&db, now, &log, 8).unwrap(),
            History {
                active: 2,
                full_queue: 1,
                peak: 8,
                peak_queue: 3,
                span_minutes: 1
            }
        );
        assert_eq!(history(&db, now, &log, 4).unwrap(), History::default());
        assert_eq!(
            history(&db, now + SignedDuration::from_hours(169), &log, 8).unwrap(),
            History::default()
        );
    }
}

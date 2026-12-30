//! SQLite schema and transactions for pacing and the hub.

use crate::provider::{Credit, Reading, ReadingStatus, Window};
use jiff::{SignedDuration, Timestamp};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Row, Transaction, TransactionBehavior, params,
};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex, TryLockError};
use std::time::{Duration, Instant};
use thiserror::Error;

pub const SCHEMA_VERSION: i32 = 1;
pub const SCHEMA_SQL: &str = include_str!("schema.sql");
pub const SWARM_SCHEMA_SQL: &str = include_str!("swarm.sql");
pub const USAGE_SCHEMA_SQL: &str = include_str!("usage.sql");
pub const LIVE_SCHEMA_SQL: &str = include_str!("live.sql");
pub const STATE_SCHEMA_SQL: &str = include_str!("state.sql");
pub const STATS_SCHEMA_SQL: &str = include_str!("stats.sql");

const BUSY_TIMEOUT: Duration = Duration::from_millis(10_000);
const MAX_READER_POOL: usize = 8;
/// How often `write_tx_within` looks whether another thread is done.
const WRITER_TURN: Duration = Duration::from_millis(5);

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("sqlite error: {0}")]
    Sql(#[from] rusqlite::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("database schema version {found}, need {expected}")]
    SchemaVersion { found: i32, expected: i32 },
    #[error("the database gave up the whole transaction, so nothing of it was saved")]
    Lost,
    #[error("{0}")]
    Invalid(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Pending {
    pub provider: String,
    pub quota: String,
    pub pct: f64,
    pub created_at: Timestamp,
    pub model: String,
    pub cell: String,
}

/// Thread-safe handle to the Swarmyard SQLite database.
#[derive(Clone)]
pub struct Store {
    inner: Arc<StoreInner>,
}

struct StoreInner {
    path: PathBuf,
    writer: Mutex<Writer>,
    readers: Mutex<Vec<Connection>>,
    in_memory: bool,
    /// How long a statement waits for another process's lock.
    busy_timeout: Duration,
}

/// The one connection of a store that writes. SQLite itself refuses every commit
/// on it but the one at the end of [`Writer::run`]. Some failures, such as a full
/// disk, end the whole transaction; whoever passes over one would otherwise save
/// each later write on its own.
struct Writer {
    conn: Connection,
    may_commit: Arc<AtomicBool>,
    /// The transaction is over before its end, whatever was begun after it.
    lost: Arc<AtomicBool>,
}

impl Writer {
    fn new(mut conn: Connection) -> Result<Self, StoreError> {
        let may_commit = Arc::new(AtomicBool::new(false));
        let lost = Arc::new(AtomicBool::new(false));
        let (allowed, refused) = (Arc::clone(&may_commit), Arc::clone(&lost));
        conn.commit_hook(Some(move || {
            let refuse = !allowed.load(Relaxed);
            refused.fetch_or(refuse, Relaxed);
            refuse
        }))?;
        let ended = Arc::clone(&lost);
        conn.rollback_hook(Some(move || ended.store(true, Relaxed)))?;
        Ok(Self {
            conn,
            may_commit,
            lost,
        })
    }

    /// Runs `f` in `tx`, a transaction of this connection that just began. Rolls
    /// back when `f` fails, and also when a failure that `f` passed over took the
    /// transaction with it. That one is told first: whatever `f` says went wrong
    /// may only follow from it.
    fn run<F, T, E>(&self, tx: Transaction<'_>, f: F) -> Result<T, E>
    where
        F: FnOnce(&Tx<'_>) -> Result<T, E>,
        E: From<StoreError>,
    {
        self.lost.store(false, Relaxed);
        let res = f(&Tx::new(&tx));
        if self.lost.load(Relaxed) {
            return Err(StoreError::Lost.into());
        }
        let res = res?;
        self.may_commit.store(true, Relaxed);
        let committed = tx.commit();
        self.may_commit.store(false, Relaxed);
        committed.map_err(StoreError::from)?;
        Ok(res)
    }
}

impl Store {
    /// Open (or create and initialize) the database at `path` with 0600 permissions.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let path = path.as_ref();
        if path == Path::new(":memory:") {
            return Self::open_memory();
        }
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            create_dir_all_private(parent)?;
        }
        secure_database(path, true)?;

        let abs = absolutize(path)?;
        let mut conn = open_rw_conn(&abs, BUSY_TIMEOUT)?;

        let version = read_user_version(&conn)?;
        if !(0..=SCHEMA_VERSION).contains(&version) {
            return Err(StoreError::SchemaVersion {
                found: version,
                expected: SCHEMA_VERSION,
            });
        }
        if version == 0 {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let current = read_user_version(&tx)?;
            if current == 0 {
                tx.execute_batch(SCHEMA_SQL)?;
            } else if current != SCHEMA_VERSION {
                return Err(StoreError::SchemaVersion {
                    found: current,
                    expected: SCHEMA_VERSION,
                });
            }
            tx.commit()?;
        }
        ensure_added_schema(&mut conn)?;

        Ok(Self {
            inner: Arc::new(StoreInner {
                path: abs,
                writer: Mutex::new(Writer::new(conn)?),
                readers: Mutex::new(Vec::new()),
                in_memory: false,
                busy_timeout: BUSY_TIMEOUT,
            }),
        })
    }

    /// Open an isolated in-memory database (suitable for tests).
    pub fn open_memory() -> Result<Self, StoreError> {
        let mut conn = Connection::open_in_memory()?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.execute_batch(SCHEMA_SQL)?;
        ensure_added_schema(&mut conn)?;
        Ok(Self {
            inner: Arc::new(StoreInner {
                path: PathBuf::from(":memory:"),
                writer: Mutex::new(Writer::new(conn)?),
                readers: Mutex::new(Vec::new()),
                in_memory: true,
                busy_timeout: BUSY_TIMEOUT,
            }),
        })
    }

    /// Open an existing prepared database without creating or migrating it.
    pub fn open_existing(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        Self::open_existing_with_wait(path, BUSY_TIMEOUT)
    }

    /// Like `open_existing`, but each statement waits at most `wait` for another
    /// process's lock. Hooks use it to fail open inside the host's hook timeout.
    pub fn open_existing_with_wait(
        path: impl AsRef<Path>,
        wait: Duration,
    ) -> Result<Self, StoreError> {
        let path = path.as_ref();
        secure_database(path, false)?;
        let abs = absolutize(path)?;
        let conn = open_rw_conn(&abs, wait)?;
        check_version(&conn)?;
        Ok(Self {
            inner: Arc::new(StoreInner {
                path: abs,
                writer: Mutex::new(Writer::new(conn)?),
                readers: Mutex::new(Vec::new()),
                in_memory: false,
                busy_timeout: wait,
            }),
        })
    }

    /// Open an existing prepared database in read-only mode.
    /// Open for reading without creating or changing anything on disk. A missing
    /// database, or one whose schema was never applied, reads as empty.
    pub fn open_read_only_or_empty(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let path = path.as_ref();
        if path == Path::new(":memory:") {
            return Self::open_memory();
        }
        match std::fs::symlink_metadata(path) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Self::open_memory(),
            Err(e) => return Err(StoreError::Io(e)),
            Ok(meta) => require_regular_file(path, &meta)?,
        }
        match Self::open_read_only(path) {
            Err(StoreError::SchemaVersion { found: 0, .. }) => Self::open_memory(),
            other => other,
        }
    }

    pub fn open_read_only(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let abs = absolutize(path.as_ref())?;
        let conn = open_ro_conn(&abs, BUSY_TIMEOUT)?;
        check_version(&conn)?;
        Ok(Self {
            inner: Arc::new(StoreInner {
                path: abs,
                writer: Mutex::new(Writer::new(conn)?),
                readers: Mutex::new(Vec::new()),
                in_memory: false,
                busy_timeout: BUSY_TIMEOUT,
            }),
        })
    }

    pub fn path(&self) -> &Path {
        &self.inner.path
    }

    pub fn save_reading(&self, reading: &Reading) -> Result<i64, StoreError> {
        self.write_tx(|tx| {
            let conn = tx.conn();
            conn.execute(
                "INSERT INTO readings(provider, taken_at, status, err, available_credits) VALUES (?1,?2,?3,?4,?5)",
                params![
                    reading.provider,
                    to_ms(reading.taken_at),
                    reading.status.as_str(),
                    reading.err,
                    reading.available_credits,
                ],
            )?;
            let id = conn.last_insert_rowid();
            for w in &reading.windows {
                conn.execute(
                    "INSERT INTO windows(reading_id, quota, account, used_pct, resets_at, length_ms, read_at, ok, active) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                    params![
                        id,
                        w.quota,
                        w.account,
                        w.used_pct,
                        to_ms(w.resets_at),
                        w.length.as_millis() as i64,
                        to_ms(w.read_at),
                        i32::from(w.ok),
                        i32::from(w.active),
                    ],
                )?;
            }
            for c in &reading.credits {
                conn.execute(
                    "INSERT INTO credits(reading_id, credit_id, status, expires_at) VALUES (?1,?2,?3,?4)",
                    params![id, c.id, c.status, to_ms(c.expires_at)],
                )?;
            }
            if !reading.login.is_empty() {
                conn.execute(
                    "INSERT INTO reading_logins(reading_id, login) VALUES (?1, ?2)",
                    params![id, reading.login],
                )?;
            }
            if !reading.plan.is_empty() {
                conn.execute(
                    "INSERT INTO reading_plans(reading_id, plan) VALUES (?1, ?2)",
                    params![id, reading.plan],
                )?;
                if !crate::providers::reports_login(&reading.provider) {
                    conn.execute(
                        "INSERT INTO provider_plans(provider, plan) VALUES (?1, ?2) \
                         ON CONFLICT(provider) DO UPDATE SET plan = excluded.plan",
                        params![reading.provider, reading.plan],
                    )?;
                }
            }
            if reading.status == ReadingStatus::Ok {
                conn.execute(
                    "DELETE FROM pending WHERE provider = ?1 AND created_at <= ?2",
                    params![reading.provider, to_ms(reading.taken_at)],
                )?;
            }
            Ok(id)
        })
    }

    pub fn count_readings(&self, provider: &str) -> Result<BTreeMap<String, i64>, StoreError> {
        self.view(|tx| {
            let mut stmt = tx.conn().prepare(
                "SELECT status, COUNT(*) FROM readings WHERE provider = ?1 GROUP BY status",
            )?;
            let mut rows = stmt.query(params![provider])?;
            let mut out = BTreeMap::new();
            while let Some(row) = rows.next()? {
                let status: String = row.get(0)?;
                let count: i64 = row.get(1)?;
                out.insert(status, count);
            }
            Ok(out)
        })
    }

    /// Run `f` in an immediate write transaction that serializes concurrent writers.
    /// All that `f` writes is saved, or nothing, also when it passes over a failure.
    pub fn write_tx<F, T, E>(&self, f: F) -> Result<T, E>
    where
        F: FnOnce(&Tx<'_>) -> Result<T, E>,
        E: From<StoreError>,
    {
        let writer = self.inner.writer.lock().unwrap_or_else(|e| e.into_inner());
        let tx = Transaction::new_unchecked(&writer.conn, TransactionBehavior::Immediate)
            .map_err(StoreError::from)?;
        writer.run(tx, f)
    }

    /// Like `write_tx`, but gives up when it cannot begin within `wait`, whether
    /// another process or another thread holds it up.
    pub fn write_tx_within<F, T, E>(&self, wait: Duration, f: F) -> Result<T, E>
    where
        F: FnOnce(&Tx<'_>) -> Result<T, E>,
        E: From<StoreError>,
    {
        let deadline = Instant::now() + wait;
        let writer = loop {
            match self.inner.writer.try_lock() {
                Ok(writer) => break writer,
                Err(TryLockError::Poisoned(e)) => break e.into_inner(),
                Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(WRITER_TURN);
                }
                Err(TryLockError::WouldBlock) => {
                    return Err(StoreError::Invalid("another write takes too long".into()).into());
                }
            }
        };
        let conn = &writer.conn;
        let usual = self.inner.busy_timeout;
        let left = deadline.saturating_duration_since(Instant::now());
        conn.busy_timeout(left.min(usual))
            .map_err(StoreError::from)?;
        // Only the beginning waits for others.
        let begun = Transaction::new_unchecked(conn, TransactionBehavior::Immediate);
        conn.busy_timeout(usual).map_err(StoreError::from)?;
        let tx = begun.map_err(StoreError::from)?;
        writer.run(tx, f)
    }

    /// Run read-only `f` on one state of the database, however many statements it
    /// has. Nothing it does stays, also when it fails or panics.
    pub fn read_tx<F, T, E>(&self, f: F) -> Result<T, E>
    where
        F: FnOnce(&Tx<'_>) -> Result<T, E>,
        E: From<StoreError>,
    {
        self.view(|tx| {
            // Rolls back when it is dropped.
            let snapshot = tx
                .conn()
                .unchecked_transaction()
                .map_err(StoreError::from)?;
            f(&Tx::new(&snapshot))
        })
    }

    /// Run read-only `f` without taking the write lock.
    pub fn view<F, T, E>(&self, f: F) -> Result<T, E>
    where
        F: FnOnce(&Tx<'_>) -> Result<T, E>,
        E: From<StoreError>,
    {
        if self.inner.in_memory {
            let writer = self.inner.writer.lock().unwrap_or_else(|e| e.into_inner());
            return f(&Tx::new(&writer.conn));
        }
        let conn = {
            let mut pool = self.inner.readers.lock().unwrap_or_else(|e| e.into_inner());
            pool.pop()
        };
        let conn = match conn {
            Some(c) => c,
            None => open_ro_conn(&self.inner.path, self.inner.busy_timeout).map_err(E::from)?,
        };
        let guard = ReaderGuard {
            pool: &self.inner.readers,
            conn: Some(conn),
        };
        f(&Tx::new(guard.conn.as_ref().expect("reader connection")))
    }

    pub fn claim_notification(&self, key: &str, at: Timestamp) -> Result<bool, StoreError> {
        self.write_tx(|tx| {
            let n = tx.conn().execute(
                "INSERT OR IGNORE INTO notifications(key, sent_at) VALUES (?1, ?2)",
                params![key, to_ms(at)],
            )?;
            Ok(n == 1)
        })
    }

    /// Whether `claim_notification` had this key before.
    pub fn is_claimed(&self, key: &str) -> Result<bool, StoreError> {
        Ok(self.claimed_at(key)?.is_some())
    }

    /// When `claim_notification` first had this key.
    pub fn claimed_at(&self, key: &str) -> Result<Option<Timestamp>, StoreError> {
        let found = "SELECT sent_at FROM notifications WHERE key = ?1";
        let at = self.view(|tx| {
            let row = tx.conn().query_row(found, params![key], |row| row.get(0));
            Ok::<_, StoreError>(row.optional()?)
        })?;
        at.map(from_ms).transpose()
    }

    pub fn release_notification(&self, key: &str) -> Result<(), StoreError> {
        self.write_tx(|tx| {
            tx.conn()
                .execute("DELETE FROM notifications WHERE key = ?1", params![key])?;
            Ok(())
        })
    }
}

struct ReaderGuard<'a> {
    pool: &'a Mutex<Vec<Connection>>,
    conn: Option<Connection>,
}

impl Drop for ReaderGuard<'_> {
    fn drop(&mut self) {
        // One that is still inside a transaction would show the next reader old data.
        if let Some(conn) = self.conn.take().filter(Connection::is_autocommit) {
            let mut pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
            if pool.len() < MAX_READER_POOL {
                pool.push(conn);
            }
        }
    }
}

/// Scoped SQLite connection handle passed to `write_tx` and `view` closures.
pub struct Tx<'a> {
    conn: &'a Connection,
}

impl<'a> Tx<'a> {
    pub fn new(conn: &'a Connection) -> Self {
        Self { conn }
    }

    pub fn conn(&self) -> &Connection {
        self.conn
    }

    pub fn latest_readings(&self) -> Result<BTreeMap<String, Reading>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, provider, taken_at, status, err, available_credits FROM readings r \
             WHERE id = (SELECT id FROM readings r2 WHERE r2.provider = r.provider ORDER BY taken_at DESC, id DESC LIMIT 1)",
        )?;
        let mut rows = stmt.query([])?;
        let mut found: Vec<(i64, Reading)> = Vec::new();
        while let Some(row) = rows.next()? {
            let id: i64 = row.get(0)?;
            let provider: String = row.get(1)?;
            let taken: i64 = row.get(2)?;
            let status_str: String = row.get(3)?;
            let err: String = row.get(4)?;
            let available_credits: i64 = row.get(5)?;
            let status = ReadingStatus::from_str(&status_str).map_err(StoreError::Invalid)?;
            found.push((
                id,
                Reading {
                    provider,
                    taken_at: from_ms(taken)?,
                    status,
                    err,
                    windows: Vec::new(),
                    credits: Vec::new(),
                    available_credits,
                    newer_err: String::new(),
                    login: String::new(),
                    plan: String::new(),
                },
            ));
        }
        drop(rows);
        drop(stmt);

        let has_reading_logins = has_table(self.conn, "reading_logins")?;
        let has_reading_plans = has_table(self.conn, "reading_plans")?;
        let has_provider_plans = has_table(self.conn, "provider_plans")?;
        let mut out = BTreeMap::new();
        for (mut id, mut r) in found {
            r.login = if has_reading_logins {
                self.conn
                    .query_row(
                        "SELECT login FROM reading_logins WHERE reading_id = ?1",
                        params![id],
                        |row| row.get(0),
                    )
                    .optional()?
                    .unwrap_or_default()
            } else {
                String::new()
            };
            if r.status == ReadingStatus::Failed {
                let last: Option<(i64, i64, i64)> = if !r.login.is_empty() && has_reading_logins {
                    self.conn
                        .query_row(
                            // Never the usage of another login.
                            "SELECT id, taken_at, available_credits FROM readings \
                             WHERE provider = ?1 AND status = ?2 AND \
                               (SELECT login FROM reading_logins WHERE reading_id = readings.id) = ?3 \
                             ORDER BY taken_at DESC, id DESC LIMIT 1",
                            params![r.provider, ReadingStatus::Ok.as_str(), r.login],
                            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                        )
                        .optional()?
                } else if !crate::providers::reports_login(&r.provider) && r.login.is_empty() {
                    self.conn
                        .query_row(
                            "SELECT id, taken_at, available_credits FROM readings \
                             WHERE provider = ?1 AND status = ?2 \
                             ORDER BY taken_at DESC, id DESC LIMIT 1",
                            params![r.provider, ReadingStatus::Ok.as_str()],
                            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                        )
                        .optional()?
                        // A login that is no longer known may be another one.
                        .filter(|&(id, _, _)| {
                            !has_reading_logins || !has_login(self.conn, id).unwrap_or(true)
                        })
                } else {
                    None
                };
                if let Some((last_id, taken, avail_credits)) = last {
                    id = last_id;
                    r = Reading {
                        provider: r.provider,
                        taken_at: from_ms(taken)?,
                        status: ReadingStatus::Ok,
                        err: String::new(),
                        windows: Vec::new(),
                        credits: Vec::new(),
                        available_credits: avail_credits,
                        newer_err: r.err,
                        login: r.login,
                        plan: String::new(),
                    };
                }
            }
            r.windows = windows_of(self.conn, id)?;
            r.credits = credits_of(self.conn, id)?;
            r.plan = if has_reading_plans {
                self.conn
                    .query_row(
                        "SELECT plan FROM reading_plans WHERE reading_id = ?1",
                        params![id],
                        |row| row.get(0),
                    )
                    .optional()?
                    .unwrap_or_default()
            } else {
                String::new()
            };
            if r.plan.is_empty()
                && r.status == ReadingStatus::Ok
                && !crate::providers::reports_login(&r.provider)
                && r.login.is_empty()
                && has_provider_plans
            {
                r.plan = self
                    .conn
                    .query_row(
                        "SELECT plan FROM provider_plans WHERE provider = ?1",
                        params![r.provider],
                        |row| row.get(0),
                    )
                    .optional()?
                    .unwrap_or_default();
            }
            out.insert(r.provider.clone(), r);
        }
        Ok(out)
    }

    /// Successful readings taken at or after `since`, oldest first, with their windows.
    pub fn readings_since(&self, since: Timestamp) -> Result<Vec<Reading>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, provider, taken_at, available_credits FROM readings \
             WHERE status = ?1 AND taken_at >= ?2 ORDER BY taken_at, id",
        )?;
        let rows: Vec<(i64, String, i64, i64)> = stmt
            .query_map(params![ReadingStatus::Ok.as_str(), to_ms(since)], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?
            .collect::<Result<_, _>>()?;
        let mut out = Vec::with_capacity(rows.len());
        for (id, provider, taken, available_credits) in rows {
            out.push(Reading {
                provider,
                taken_at: from_ms(taken)?,
                status: ReadingStatus::Ok,
                err: String::new(),
                windows: windows_of(self.conn, id)?,
                credits: Vec::new(),
                available_credits,
                newer_err: String::new(),
                login: String::new(),
                plan: String::new(),
            });
        }
        Ok(out)
    }

    /// Every reading of `provider` taken from `from` to `until`, also the failed ones,
    /// oldest first, with its windows and the login it names. In one query, for graphs.
    pub(crate) fn readings_between(
        &self,
        provider: &str,
        from: Timestamp,
        until: Timestamp,
    ) -> Result<Vec<Reading>, StoreError> {
        let sql = readings_between_sql(has_table(self.conn, "reading_logins")?);
        let mut stmt = self.conn.prepare(&sql)?;
        let mut rows = stmt.query(params![provider, to_ms(from), to_ms(until)])?;
        let mut out: Vec<Reading> = Vec::new();
        let mut last = None;
        while let Some(row) = rows.next()? {
            let id: i64 = row.get(0)?;
            if last != Some(id) {
                last = Some(id);
                let status: String = row.get(3)?;
                out.push(Reading {
                    provider: row.get(1)?,
                    taken_at: from_ms(row.get(2)?)?,
                    status: ReadingStatus::from_str(&status).map_err(StoreError::Invalid)?,
                    err: String::new(),
                    windows: Vec::new(),
                    credits: Vec::new(),
                    available_credits: 0,
                    newer_err: String::new(),
                    login: row.get(4)?,
                    plan: String::new(),
                });
            }
            if row.get(5)?
                && let Some(reading) = out.last_mut()
            {
                reading.windows.push(window_at(row, 6)?);
            }
        }
        Ok(out)
    }

    pub fn pending(&self) -> Result<Vec<Pending>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT provider, quota, pct, created_at, model, cell FROM pending ORDER BY id",
        )?;
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            let created: i64 = row.get(3)?;
            out.push(Pending {
                provider: row.get(0)?,
                quota: row.get(1)?,
                pct: row.get(2)?,
                created_at: from_ms(created)?,
                model: row.get(4)?,
                cell: row.get(5)?,
            });
        }
        Ok(out)
    }

    pub fn add_pending(&self, p: &Pending) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO pending(provider, quota, pct, created_at, model, cell) VALUES (?1,?2,?3,?4,?5,?6)",
            params![p.provider, p.quota, p.pct, to_ms(p.created_at), p.model, p.cell],
        )?;
        Ok(())
    }

    pub fn cursor(&self, cell: &str) -> Result<Option<String>, StoreError> {
        self.conn
            .query_row(
                "SELECT model FROM cursors WHERE cell = ?1",
                params![cell],
                |row| row.get(0),
            )
            .optional()
            .map_err(StoreError::from)
    }

    pub fn set_cursor(&self, cell: &str, model: &str) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO cursors(cell, model) VALUES (?1, ?2) ON CONFLICT(cell) DO UPDATE SET model = excluded.model",
            params![cell, model],
        )?;
        Ok(())
    }
}

/// Returns `SWARMYARD_DB` or `~/.local/state/swarmyard/swarmyard.db`.
pub fn default_db_path() -> PathBuf {
    if let Ok(p) = std::env::var(crate::DB_ENV)
        && !p.is_empty()
    {
        return PathBuf::from(p);
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    home_db_path(&home)
}

pub fn home_db_path(home: &Path) -> PathBuf {
    home.join(".local")
        .join("state")
        .join(crate::APP_NAME)
        .join("swarmyard.db")
}

fn open_rw_conn(path: &Path, busy: Duration) -> Result<Connection, StoreError> {
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(path, flags)?;
    conn.busy_timeout(busy)?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    Ok(conn)
}

fn open_ro_conn(path: &Path, busy: Duration) -> Result<Connection, StoreError> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(path, flags)?;
    conn.busy_timeout(busy)?;
    Ok(conn)
}

fn read_user_version(conn: &Connection) -> Result<i32, StoreError> {
    conn.pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(StoreError::from)
}

fn check_version(conn: &Connection) -> Result<(), StoreError> {
    let found = read_user_version(conn)?;
    if found != SCHEMA_VERSION {
        return Err(StoreError::SchemaVersion {
            found,
            expected: SCHEMA_VERSION,
        });
    }
    Ok(())
}

const ADDED_SQL: [&str; 5] = [
    SWARM_SCHEMA_SQL,
    USAGE_SCHEMA_SQL,
    LIVE_SCHEMA_SQL,
    STATE_SCHEMA_SQL,
    STATS_SCHEMA_SQL,
];

/// The tables or indexes a script creates, so that no list of them can fall behind.
fn created(kind: &'static str, sql: &'static str) -> impl Iterator<Item = &'static str> {
    sql.split(match kind {
        "index" => "CREATE INDEX IF NOT EXISTS ",
        _ => "CREATE TABLE IF NOT EXISTS ",
    })
    .skip(1)
    .filter_map(|rest| rest.split([' ', '(']).next())
}

fn has_login(conn: &Connection, reading: i64) -> Result<bool, StoreError> {
    let mut stmt = conn.prepare("SELECT 1 FROM reading_logins WHERE reading_id = ?1")?;
    stmt.exists([reading]).map_err(StoreError::from)
}

fn has_table(conn: &Connection, name: &str) -> Result<bool, StoreError> {
    let mut stmt =
        conn.prepare("SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = ?1")?;
    stmt.exists([name]).map_err(StoreError::from)
}

fn has_advice_note(conn: &Connection) -> Result<bool, StoreError> {
    let mut column =
        conn.prepare("SELECT 1 FROM pragma_table_info('advise_jobs') WHERE name = 'note'")?;
    column.exists([]).map_err(StoreError::from)
}

/// The tables, indexes and columns that came after version 1. They are added without
/// raising `user_version`, so an older Swarmyard can still open the file.
fn ensure_added_schema(conn: &mut Connection) -> Result<(), StoreError> {
    let complete = {
        let mut exists =
            conn.prepare("SELECT 1 FROM sqlite_schema WHERE type = ?1 AND name = ?2")?;
        let mut complete = true;
        for kind in ["table", "index"] {
            for name in ADDED_SQL.iter().flat_map(|sql| created(kind, sql)) {
                complete &= exists.exists([kind, name])?;
            }
        }
        complete && has_advice_note(conn)?
    };
    if !complete {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for sql in ADDED_SQL {
            tx.execute_batch(sql)?;
        }
        // Asked again under the lock: another process may have added it just now.
        if !has_advice_note(&tx)? {
            tx.execute_batch("ALTER TABLE advise_jobs ADD COLUMN note TEXT NOT NULL DEFAULT ''")?;
        }
        tx.commit()?;
    }
    Ok(())
}

fn absolutize(path: &Path) -> Result<PathBuf, StoreError> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(std::env::current_dir()?.join(path))
    }
}

/// The index `readings_provider_taken` finds and orders these rows, so the time it
/// takes does not grow with the history.
fn readings_between_sql(with_logins: bool) -> String {
    let (login, logins) = if with_logins {
        (
            "COALESCE(l.login, '')",
            "LEFT JOIN reading_logins l ON l.reading_id = r.id",
        )
    } else {
        ("''", "")
    };
    format!(
        "SELECT r.id, r.provider, r.taken_at, r.status, {login}, w.reading_id IS NOT NULL, \
                w.quota, w.account, w.used_pct, w.resets_at, w.length_ms, w.read_at, w.ok, w.active \
         FROM readings r {logins} LEFT JOIN windows w ON w.reading_id = r.id \
         WHERE r.provider = ?1 AND r.taken_at BETWEEN ?2 AND ?3 \
         ORDER BY r.taken_at, r.id, w.rowid"
    )
}

fn windows_of(conn: &Connection, id: i64) -> Result<Vec<Window>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT quota, account, used_pct, resets_at, length_ms, read_at, ok, active \
         FROM windows WHERE reading_id = ?1 ORDER BY rowid",
    )?;
    let mut rows = stmt.query(params![id])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.push(window_at(row, 0)?);
    }
    Ok(out)
}

/// The window in the columns from `first` on, in the order of [`windows_of`].
fn window_at(row: &Row<'_>, first: usize) -> Result<Window, StoreError> {
    let ok: i32 = row.get(first + 6)?;
    let active: i32 = row.get(first + 7)?;
    Ok(Window {
        quota: row.get(first)?,
        account: row.get(first + 1)?,
        used_pct: row.get(first + 2)?,
        resets_at: from_ms(row.get(first + 3)?)?,
        length: SignedDuration::from_millis(row.get(first + 4)?),
        read_at: from_ms(row.get(first + 5)?)?,
        ok: ok == 1,
        active: active == 1,
    })
}

fn credits_of(conn: &Connection, id: i64) -> Result<Vec<Credit>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT credit_id, status, expires_at FROM credits WHERE reading_id = ?1 ORDER BY rowid",
    )?;
    let mut rows = stmt.query(params![id])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let exp: i64 = row.get(2)?;
        out.push(Credit {
            id: row.get(0)?,
            status: row.get(1)?,
            expires_at: from_ms(exp)?,
        });
    }
    Ok(out)
}

fn to_ms(t: Timestamp) -> i64 {
    t.as_millisecond()
}

fn from_ms(v: i64) -> Result<Timestamp, StoreError> {
    Timestamp::from_millisecond(v)
        .map_err(|e| StoreError::Invalid(format!("invalid timestamp ms {v}: {e}")))
}

#[cfg(unix)]
fn create_dir_all_private(dir: &Path) -> Result<(), StoreError> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    Ok(())
}

#[cfg(not(unix))]
fn create_dir_all_private(dir: &Path) -> Result<(), StoreError> {
    std::fs::create_dir_all(dir)?;
    Ok(())
}

#[cfg(unix)]
fn secure_database(path: &Path, create: bool) -> Result<(), StoreError> {
    use std::ffi::CString;
    use std::fs::OpenOptions;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    if create {
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
        {
            Ok(_file) => {}
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(StoreError::Io(e)),
        }
    }

    for suffix in ["", "-wal", "-shm", "-journal"] {
        let mut file = OsString::from(path.as_os_str());
        file.push(suffix);
        let file_path = PathBuf::from(&file);
        let meta = match std::fs::symlink_metadata(&file_path) {
            Ok(m) => m,
            Err(e) if !suffix.is_empty() && e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(StoreError::Io(e)),
        };
        require_regular_file(&file_path, &meta)?;
        if meta.permissions().mode() & 0o777 == 0o600 {
            continue;
        }
        let c_path = CString::new(file.as_bytes()).map_err(|_| {
            StoreError::Invalid(format!(
                "{}: interior NUL byte in path",
                file_path.display()
            ))
        })?;
        let rc = unsafe {
            libc::fchmodat(
                libc::AT_FDCWD,
                c_path.as_ptr(),
                0o600,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            if !suffix.is_empty() && err.kind() == ErrorKind::NotFound {
                continue;
            }
            return Err(StoreError::Io(err));
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn secure_database(path: &Path, create: bool) -> Result<(), StoreError> {
    use std::fs::OpenOptions;
    if create {
        match OpenOptions::new().write(true).create_new(true).open(path) {
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(StoreError::Io(e)),
        }
    }
    let meta = std::fs::symlink_metadata(path)?;
    require_regular_file(path, &meta)
}

fn require_regular_file(path: &Path, meta: &std::fs::Metadata) -> Result<(), StoreError> {
    if meta.file_type().is_file() {
        return Ok(());
    }
    Err(StoreError::Invalid(format!(
        "{}: expected a regular database file",
        path.display()
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;
    use tempfile::TempDir;

    fn t0() -> Timestamp {
        "2026-12-07T12:00:00Z".parse().unwrap()
    }

    fn week() -> SignedDuration {
        SignedDuration::from_hours(7 * 24)
    }

    fn open_temp() -> (TempDir, Store) {
        let dir = TempDir::new().unwrap();
        let s = Store::open(dir.path().join("swarmyard.db")).unwrap();
        (dir, s)
    }

    #[test]
    fn readings_for_graphs_are_found_and_ordered_by_the_index() {
        let store = Store::open_memory().unwrap();
        for with_logins in [true, false] {
            let sql = format!("EXPLAIN QUERY PLAN {}", readings_between_sql(with_logins));
            let steps = store
                .read_tx(|tx| {
                    let mut stmt = tx.conn().prepare(&sql)?;
                    let mut rows = stmt.raw_query();
                    let mut steps = String::new();
                    while let Some(row) = rows.next()? {
                        steps += &(row.get::<_, String>(3)? + "\n");
                    }
                    Ok::<_, StoreError>(steps)
                })
                .unwrap();
            let range = "readings_provider_taken (provider=? AND taken_at>? AND taken_at<?)";
            assert!(steps.contains(range), "{steps}");
            assert!(!steps.contains("TEMP B-TREE"), "{steps}");
        }
    }

    #[test]
    fn bounded_wait_gives_up_on_a_held_lock() {
        let (dir, _s) = open_temp();
        let path = dir.path().join("swarmyard.db");
        let holder = rusqlite::Connection::open(&path).unwrap();
        holder.execute_batch("BEGIN IMMEDIATE").unwrap();

        let hook = Store::open_existing_with_wait(&path, Duration::from_millis(100)).unwrap();
        let started = std::time::Instant::now();
        let res = hook.write_tx(|tx| {
            tx.conn()
                .execute("INSERT INTO cursors(cell, model) VALUES ('c', 'm')", [])
                .map_err(StoreError::from)
        });
        assert!(res.is_err(), "write should fail while the lock is held");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
        holder.execute_batch("ROLLBACK").unwrap();
    }

    #[test]
    fn a_short_write_gives_up_on_a_lock_of_another_process_or_thread() {
        let (dir, s) = open_temp();
        let wait = Duration::from_millis(250);
        let write = || s.write_tx_within::<_, _, StoreError>(wait, |tx| tx.set_cursor("c", "m"));
        let gives_up = || {
            let started = Instant::now();
            assert!(write().is_err());
            // Far below the usual 10 seconds, with room for a busy computer.
            assert!(started.elapsed() < Duration::from_secs(4));
        };
        let holder = Connection::open(dir.path().join("swarmyard.db")).unwrap();
        holder.execute_batch("BEGIN IMMEDIATE").unwrap();
        gives_up();
        holder.execute_batch("ROLLBACK").unwrap();
        let writer = s.inner.writer.lock().unwrap();
        gives_up();
        drop(writer);
        write().unwrap();
        // Other writes wait as long as before.
        let usual: i64 = (s.inner.writer.lock().unwrap().conn)
            .query_row("PRAGMA busy_timeout", [], |r| r.get(0))
            .unwrap();
        assert_eq!(usual as u128, BUSY_TIMEOUT.as_millis());
    }

    #[test]
    fn a_read_transaction_sees_one_state_and_leaves_the_reader_usable() {
        let (_dir, s) = open_temp();
        for s in [&s, &Store::open_memory().unwrap()] {
            let set = |v: &str| s.write_tx::<_, _, StoreError>(|tx| tx.set_cursor("c", v));
            set("1").unwrap();
            let failed = s.read_tx::<_, (), StoreError>(|tx| {
                tx.cursor("c")?;
                Err(StoreError::Invalid("a section failed".into()))
            });
            assert!(failed.is_err());
            set("2").unwrap();
            let seen = s.read_tx::<_, _, StoreError>(|tx| tx.cursor("c")).unwrap();
            assert_eq!(seen.as_deref(), Some("2"));
        }
        s.read_tx::<_, _, StoreError>(|tx| {
            assert_eq!(tx.cursor("c")?.as_deref(), Some("2"));
            s.write_tx::<_, _, StoreError>(|tx| tx.set_cursor("c", "3"))?;
            assert_eq!(tx.cursor("c")?.as_deref(), Some("2"));
            Ok(())
        })
        .unwrap();
        // A transaction that somebody left open never reaches the next reader.
        s.view::<_, _, StoreError>(|tx| {
            tx.conn().execute_batch("BEGIN")?;
            tx.cursor("c")?;
            Ok(())
        })
        .unwrap();
        s.write_tx::<_, _, StoreError>(|tx| tx.set_cursor("c", "4"))
            .unwrap();
        let seen = s.view::<_, _, StoreError>(|tx| tx.cursor("c")).unwrap();
        assert_eq!(seen.as_deref(), Some("4"));
    }

    #[test]
    fn latest_reading_keeps_every_account_window() {
        let (_dir, s) = open_temp();
        let old = Reading {
            provider: "claude".to_string(),
            taken_at: t0().checked_sub(SignedDuration::from_hours(1)).unwrap(),
            status: ReadingStatus::Ok,
            err: String::new(),
            windows: vec![Window {
                quota: "weekly".to_string(),
                account: "a".to_string(),
                used_pct: 1.0,
                resets_at: t0(),
                length: week(),
                read_at: t0(),
                ok: true,
                active: false,
            }],
            credits: vec![],
            available_credits: 0,
            newer_err: String::new(),
            login: String::new(),
            plan: String::new(),
        };
        let resets = [
            t0().checked_add(SignedDuration::from_hours(29)).unwrap(),
            t0().checked_add(SignedDuration::from_hours(53)).unwrap(),
            t0().checked_add(SignedDuration::from_hours(136)).unwrap(),
        ];
        let mut latest = Reading {
            provider: "claude".to_string(),
            taken_at: t0(),
            status: ReadingStatus::Ok,
            err: String::new(),
            windows: vec![],
            credits: vec![],
            available_credits: 0,
            newer_err: String::new(),
            login: String::new(),
            plan: String::new(),
        };
        for (i, &r) in resets.iter().enumerate() {
            latest.windows.push(Window {
                quota: "weekly".to_string(),
                account: i.to_string(),
                used_pct: (i * 40) as f64,
                resets_at: r,
                length: week(),
                read_at: t0().checked_sub(SignedDuration::from_mins(5)).unwrap(),
                ok: true,
                active: false,
            });
        }
        let codex = Reading {
            provider: "codex".to_string(),
            taken_at: t0(),
            status: ReadingStatus::Ok,
            err: String::new(),
            windows: vec![],
            credits: vec![Credit {
                id: "c1".to_string(),
                status: "available".to_string(),
                expires_at: t0().checked_add(SignedDuration::from_hours(120)).unwrap(),
            }],
            available_credits: 2,
            newer_err: String::new(),
            login: String::new(),
            plan: String::new(),
        };
        for r in [&old, &latest, &codex] {
            s.save_reading(r).unwrap();
        }
        let got: BTreeMap<String, Reading> = s
            .view::<_, _, StoreError>(|tx| tx.latest_readings())
            .unwrap();
        let cl = &got["claude"];
        assert_eq!(cl.windows.len(), 3);
        for (i, w) in cl.windows.iter().enumerate() {
            assert_eq!(w.resets_at, resets[i]);
            assert_eq!(w.used_pct, (i * 40) as f64);
            assert_eq!(w.length, week());
        }
        let cx = &got["codex"];
        assert_eq!(cx.available_credits, 2);
        assert_eq!(cx.credits.len(), 1);
        assert_eq!(
            cx.credits[0].expires_at,
            t0().checked_add(SignedDuration::from_hours(120)).unwrap()
        );
    }

    #[test]
    fn pending_before_newest_reading_is_excluded() {
        let (_dir, s) = open_temp();
        let add = |at: Timestamp| {
            s.write_tx::<_, _, StoreError>(|tx| {
                tx.add_pending(&Pending {
                    provider: "codex".to_string(),
                    quota: "weekly".to_string(),
                    pct: 0.5,
                    created_at: at,
                    model: "sol".to_string(),
                    cell: "implementation/medium".to_string(),
                })
            })
            .unwrap();
        };
        add(t0().checked_sub(SignedDuration::from_mins(10)).unwrap());
        s.save_reading(&Reading {
            provider: "codex".to_string(),
            taken_at: t0(),
            status: ReadingStatus::Ok,
            err: String::new(),
            windows: vec![],
            credits: vec![],
            available_credits: 0,
            newer_err: String::new(),
            login: String::new(),
            plan: String::new(),
        })
        .unwrap();
        let after = t0().checked_add(SignedDuration::from_mins(10)).unwrap();
        add(after);
        // A failed read does not cover pending usage.
        s.save_reading(&Reading {
            provider: "codex".to_string(),
            taken_at: t0().checked_add(SignedDuration::from_mins(20)).unwrap(),
            status: ReadingStatus::Failed,
            err: "timeout".to_string(),
            windows: vec![],
            credits: vec![],
            available_credits: 0,
            newer_err: String::new(),
            login: String::new(),
            plan: String::new(),
        })
        .unwrap();
        let got: Vec<Pending> = s.view::<_, _, StoreError>(|tx| tx.pending()).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].created_at, after);
    }

    #[test]
    fn concurrent_cursor_advances_serialize() {
        let (_dir, s) = open_temp();
        let n = 8usize;
        let handles: Vec<_> = (0..n)
            .map(|_| {
                let s = s.clone();
                thread::spawn(move || {
                    s.write_tx::<_, _, StoreError>(|tx| {
                        let cur = tx.cursor("review/medium")?;
                        let next: usize = cur.as_deref().and_then(|v| v.parse().ok()).unwrap_or(0);
                        thread::sleep(Duration::from_millis(1));
                        tx.set_cursor("review/medium", &(next + 1).to_string())
                    })
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap().unwrap();
        }
        let final_cur: Option<String> = s
            .view::<_, _, StoreError>(|tx| tx.cursor("review/medium"))
            .unwrap();
        assert_eq!(final_cur.as_deref(), Some("8"));
    }

    #[test]
    fn an_older_advice_table_gets_the_note_and_older_copies_still_use_it() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("old.db");
        let add = "INSERT INTO advise_jobs(job_key, model, state, question, evidence, created_at) \
                   VALUES (?1, 'opus', 'done', 'q', 'e', 1)";
        {
            // The table as 0.5.0 made it.
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(SCHEMA_SQL).unwrap();
            conn.execute_batch(
                "DROP TABLE advise_jobs; CREATE TABLE advise_jobs (
                   id INTEGER PRIMARY KEY, job_key TEXT NOT NULL UNIQUE,
                   run_id INTEGER REFERENCES runs(id), requester INTEGER REFERENCES agents(id),
                   model TEXT NOT NULL, cli_model_id TEXT NOT NULL DEFAULT '',
                   effort TEXT NOT NULL DEFAULT '', wrapper TEXT NOT NULL DEFAULT '',
                   provider TEXT NOT NULL DEFAULT '',
                   state TEXT NOT NULL CHECK (state IN ('queued', 'running', 'done', 'failed')),
                   question TEXT NOT NULL, rationale TEXT NOT NULL DEFAULT '',
                   evidence TEXT NOT NULL, answer TEXT, error TEXT, created_at INTEGER NOT NULL,
                   started_at INTEGER, finished_at INTEGER, worker_pid INTEGER)",
            )
            .unwrap();
            conn.execute(add, ["before"]).unwrap();
        }

        for _ in 0..2 {
            let s = Store::open(&path).unwrap();
            let (version, note): (i32, String) = s
                .view::<_, _, StoreError>(|tx| {
                    let note = tx.conn().query_row(
                        "SELECT note FROM advise_jobs WHERE job_key = 'before'",
                        [],
                        |r| r.get(0),
                    )?;
                    Ok((read_user_version(tx.conn())?, note))
                })
                .unwrap();
            assert_eq!((version, note.as_str()), (SCHEMA_VERSION, ""));
        }

        // An older copy names its columns, so the new one changes nothing for it.
        let conn = Connection::open(&path).unwrap();
        check_version(&conn).unwrap();
        conn.execute(add, ["after"]).unwrap();
        let rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM advise_jobs WHERE note = ''",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rows, 2);
    }

    #[test]
    fn notification_claimed_once_and_can_be_released() {
        let (_dir, s) = open_temp();
        assert!(s.claim_notification("codex|c1|redeem", t0()).unwrap());
        assert!(
            !s.claim_notification(
                "codex|c1|redeem",
                t0().checked_add(SignedDuration::from_mins(1)).unwrap()
            )
            .unwrap()
        );
        s.release_notification("codex|c1|redeem").unwrap();
        assert!(s.claim_notification("codex|c1|redeem", t0()).unwrap());
    }

    #[test]
    fn v1_schema_reopen_keeps_rows_and_checks_version() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("swarmyard.db");
        let s = Store::open(&path).unwrap();

        // Check all consolidated v1 tables and PRAGMA user_version.
        let (ver, tables): (i32, i64) = s
            .view::<_, _, StoreError>(|tx| {
                let v = read_user_version(tx.conn())?;
                let t: i64 = tx.conn().query_row(
                    "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'table' AND name IN \
                     ('readings', 'windows', 'credits', 'pending', 'cursors', 'notifications', \
                      'runs', 'agents', 'native_bindings', 'messages', 'deliveries', 'advise_jobs')",
                    [],
                    |r| r.get(0),
                )?;
                Ok((v, t))
            })
            .unwrap();
        assert_eq!(ver, SCHEMA_VERSION);
        assert_eq!(tables, 12);

        s.save_reading(&Reading {
            provider: "claude".to_string(),
            taken_at: t0(),
            status: ReadingStatus::Ok,
            err: String::new(),
            windows: vec![
                Window {
                    quota: "weekly".to_string(),
                    account: "1".to_string(),
                    used_pct: 42.0,
                    resets_at: t0(),
                    length: week(),
                    read_at: t0(),
                    ok: true,
                    active: true,
                },
                Window {
                    quota: "weekly".to_string(),
                    account: "2".to_string(),
                    used_pct: 17.0,
                    resets_at: t0(),
                    length: week(),
                    read_at: t0(),
                    ok: true,
                    active: false,
                },
            ],
            credits: vec![],
            available_credits: 0,
            newer_err: String::new(),
            login: String::new(),
            plan: String::new(),
        })
        .unwrap();
        s.write_tx::<_, _, StoreError>(|tx| {
            tx.add_pending(&Pending {
                provider: "codex".to_string(),
                quota: "weekly".to_string(),
                pct: 0.5,
                created_at: Timestamp::UNIX_EPOCH,
                model: "sol".to_string(),
                cell: "implementation/medium".to_string(),
            })?;
            tx.set_cursor("implementation/medium", "sol")
        })
        .unwrap();
        assert!(s.claim_notification("notice-1", t0()).unwrap());
        drop(s);

        let reopened = Store::open(&path).unwrap();
        let (got, pending, cur) = reopened
            .view::<_, _, StoreError>(|tx| {
                Ok((
                    tx.latest_readings()?,
                    tx.pending()?,
                    tx.cursor("implementation/medium")?,
                ))
            })
            .unwrap();
        let w = &got["claude"].windows;
        assert_eq!(w.len(), 2);
        assert!(w[0].active && !w[1].active);
        assert_eq!(w[0].used_pct, 42.0);
        assert_eq!(w[1].used_pct, 17.0);
        assert_eq!(pending.len(), 1);
        assert_eq!(cur.as_deref(), Some("sol"));
        assert!(!reopened.claim_notification("notice-1", t0()).unwrap());

        // Read-only and open_existing work on prepared v1 DB.
        let ro = Store::open_read_only(&path).unwrap();
        let ro_cur = ro
            .view::<_, _, StoreError>(|tx| tx.cursor("implementation/medium"))
            .unwrap();
        assert_eq!(ro_cur.as_deref(), Some("sol"));
        drop(ro);

        let ex = Store::open_existing(&path).unwrap();
        assert_eq!(
            ex.view::<_, _, StoreError>(|tx| tx.cursor("implementation/medium"))
                .unwrap()
                .as_deref(),
            Some("sol")
        );
        drop(ex);

        // A database from a newer binary must be refused.
        reopened
            .write_tx::<_, _, StoreError>(|tx| {
                tx.conn().pragma_update(None, "user_version", 99)?;
                Ok(())
            })
            .unwrap();
        drop(reopened);

        assert!(matches!(
            Store::open(&path),
            Err(StoreError::SchemaVersion {
                found: 99,
                expected: 1
            })
        ));
        assert!(matches!(
            Store::open_existing(&path),
            Err(StoreError::SchemaVersion {
                found: 99,
                expected: 1
            })
        ));
        assert!(matches!(
            Store::open_read_only(&path),
            Err(StoreError::SchemaVersion {
                found: 99,
                expected: 1
            })
        ));

        // open_existing fails on missing file.
        assert!(Store::open_existing(dir.path().join("missing.db")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn private_database_and_existing_sidecars() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new().unwrap();
        let parent = dir.path().join("state");
        let path = parent.join("swarmyard.db");
        let s = Store::open(&path).unwrap();
        // Trigger WAL/SHM creation.
        s.claim_notification("init", t0()).unwrap();

        let assert_mode = |p: &Path, want: u32| {
            let meta = std::fs::metadata(p).unwrap();
            assert_eq!(
                meta.permissions().mode() & 0o777,
                want,
                "{} mode {:o} != {:o}",
                p.display(),
                meta.permissions().mode() & 0o777,
                want
            );
        };

        assert_mode(&parent, 0o700);
        assert_mode(&path, 0o600);

        for suffix in ["", "-wal", "-shm"] {
            let mut f = OsString::from(path.as_os_str());
            f.push(suffix);
            let fp = PathBuf::from(f);
            if fp.exists() {
                std::fs::set_permissions(&fp, std::fs::Permissions::from_mode(0o644)).unwrap();
            }
        }
        let reopened = Store::open(&path).unwrap();
        for suffix in ["", "-wal", "-shm"] {
            let mut f = OsString::from(path.as_os_str());
            f.push(suffix);
            let fp = PathBuf::from(f);
            if fp.exists() {
                assert_mode(&fp, 0o600);
            }
        }
        drop(reopened);
        drop(s);

        // Symlink as DB path is rejected.
        let link = dir.path().join("link.db");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(Store::open(&link).is_err());
    }

    #[test]
    fn failed_read_keeps_the_last_known_reading() {
        let (_dir, s) = open_temp();
        let readings = [
            Reading {
                provider: "codex".to_string(),
                taken_at: t0().checked_sub(SignedDuration::from_hours(50)).unwrap(),
                status: ReadingStatus::Ok,
                err: String::new(),
                windows: vec![Window {
                    quota: "weekly".to_string(),
                    account: String::new(),
                    used_pct: 42.0,
                    resets_at: t0().checked_add(SignedDuration::from_hours(1)).unwrap(),
                    length: week(),
                    read_at: t0().checked_sub(SignedDuration::from_hours(50)).unwrap(),
                    ok: true,
                    active: false,
                }],
                credits: vec![],
                available_credits: 1,
                newer_err: String::new(),
                login: String::new(),
                plan: String::new(),
            },
            Reading {
                provider: "codex".to_string(),
                taken_at: t0().checked_sub(SignedDuration::from_hours(1)).unwrap(),
                status: ReadingStatus::Failed,
                err: "first".to_string(),
                windows: vec![],
                credits: vec![],
                available_credits: 0,
                newer_err: String::new(),
                login: String::new(),
                plan: String::new(),
            },
            Reading {
                provider: "codex".to_string(),
                taken_at: t0(),
                status: ReadingStatus::Failed,
                err: "second".to_string(),
                windows: vec![],
                credits: vec![],
                available_credits: 0,
                newer_err: String::new(),
                login: String::new(),
                plan: String::new(),
            },
            Reading {
                provider: "claude".to_string(),
                taken_at: t0(),
                status: ReadingStatus::Failed,
                err: "never worked".to_string(),
                windows: vec![],
                credits: vec![],
                available_credits: 0,
                newer_err: String::new(),
                login: String::new(),
                plan: String::new(),
            },
            Reading {
                provider: "antigravity".to_string(),
                taken_at: t0().checked_sub(SignedDuration::from_hours(1)).unwrap(),
                status: ReadingStatus::Ok,
                err: String::new(),
                windows: vec![],
                credits: vec![],
                available_credits: 0,
                newer_err: String::new(),
                login: String::new(),
                plan: String::new(),
            },
            Reading {
                provider: "antigravity".to_string(),
                taken_at: t0(),
                status: ReadingStatus::Unavailable,
                err: "not installed".to_string(),
                windows: vec![],
                credits: vec![],
                available_credits: 0,
                newer_err: String::new(),
                login: String::new(),
                plan: String::new(),
            },
        ];
        for r in &readings {
            s.save_reading(r).unwrap();
        }
        let counts = s.count_readings("codex").unwrap();
        assert_eq!(counts.get("ok"), Some(&1));
        assert_eq!(counts.get("failed"), Some(&2));

        let got = s
            .view::<_, _, StoreError>(|tx| tx.latest_readings())
            .unwrap();
        let cx = &got["codex"];
        assert_eq!(cx.status, ReadingStatus::Ok);
        assert_eq!(cx.newer_err, "second");
        assert_eq!(
            cx.taken_at,
            t0().checked_sub(SignedDuration::from_hours(50)).unwrap()
        );
        assert_eq!(cx.windows.len(), 1);
        assert_eq!(cx.windows[0].used_pct, 42.0);
        assert_eq!(cx.available_credits, 1);

        let cl = &got["claude"];
        assert_eq!(cl.status, ReadingStatus::Failed);
        assert_eq!(cl.err, "never worked");

        let ag = &got["antigravity"];
        assert_eq!(ag.status, ReadingStatus::Unavailable);
    }

    #[test]
    fn open_memory_isolated_and_home_db_path() {
        let s = Store::open_memory().unwrap();
        s.write_tx::<_, _, StoreError>(|tx| tx.set_cursor("a/b", "opus"))
            .unwrap();
        assert_eq!(
            s.view::<_, _, StoreError>(|tx| tx.cursor("a/b"))
                .unwrap()
                .as_deref(),
            Some("opus")
        );
        assert_eq!(
            home_db_path(Path::new("/tmp/fakehome")),
            PathBuf::from("/tmp/fakehome/.local/state/swarmyard/swarmyard.db")
        );
    }

    #[test]
    fn any_one_missing_table_or_index_is_added_to_an_existing_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("swarmyard.db");
        drop(Store::open(&path).unwrap());
        let all = |kind| ADDED_SQL.iter().flat_map(move |sql| created(kind, sql));
        let names: Vec<_> = (all("table").map(|n| ("table", n)))
            .chain(all("index").map(|n| ("index", n)))
            .collect();
        for known in [
            ("table", "swarms"),
            ("table", "run_task"),
            ("index", "run_task_name"),
        ] {
            assert!(names.contains(&known), "{names:?}");
        }
        for (kind, name) in names {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(&format!("PRAGMA foreign_keys = OFF; DROP {kind} {name};"))
                .unwrap();
            drop(conn);
            drop(Store::open(&path).unwrap());
            let conn = Connection::open(&path).unwrap();
            let sql = "SELECT 1 FROM sqlite_schema WHERE name = ?1";
            assert!(conn.prepare(sql).unwrap().exists([name]).unwrap(), "{name}");
            assert_eq!(read_user_version(&conn).unwrap(), SCHEMA_VERSION);
        }
    }

    #[test]
    fn v1_swarm_tables_keep_user_version_and_older_reader_works() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("swarmyard.db");

        // Simulate an older v1 database that only ran SCHEMA_SQL (no swarm tables yet).
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(SCHEMA_SQL).unwrap();
            conn.pragma_update(None, "user_version", SCHEMA_VERSION)
                .unwrap();
            conn.execute(
                "INSERT INTO cursors(cell, model) VALUES (?1, ?2)",
                params!["old/key", "claude"],
            )
            .unwrap();
        }

        // Opening via current Store adds swarm tables idempotently while keeping user_version = 1.
        let store = Store::open(&db_path).unwrap();
        let ver: i32 = store
            .view::<_, _, StoreError>(|tx| {
                tx.conn()
                    .pragma_query_value(None, "user_version", |row| row.get(0))
                    .map_err(StoreError::from)
            })
            .unwrap();
        assert_eq!(ver, SCHEMA_VERSION);

        let has_swarm_tables: (i64, i64) = store
            .view::<_, _, StoreError>(|tx| {
                let s: i64 = tx.conn().query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'swarms'",
                    [],
                    |row| row.get(0),
                )?;
                let t: i64 = tx.conn().query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'swarm_tasks'",
                    [],
                    |row| row.get(0),
                )?;
                Ok((s, t))
            })
            .unwrap();
        assert_eq!(has_swarm_tables, (1, 1));

        // An older reader checking user_version == 1 and reading existing tables still works.
        let ro = Store::open_read_only(&db_path).unwrap();
        let cursor = ro
            .view::<_, _, StoreError>(|tx| tx.cursor("old/key"))
            .unwrap();
        assert_eq!(cursor.as_deref(), Some("claude"));

        // Older v1 reader without swarm tables opened read-only via open_read_only works.
        let old_only = dir.path().join("old_only.db");
        {
            let conn = Connection::open(&old_only).unwrap();
            conn.execute_batch(SCHEMA_SQL).unwrap();
            conn.pragma_update(None, "user_version", SCHEMA_VERSION)
                .unwrap();
        }
        let ro_old = Store::open_read_only(&old_only).unwrap();
        let ver_old: i32 = ro_old
            .view::<_, _, StoreError>(|tx| {
                tx.conn()
                    .pragma_query_value(None, "user_version", |row| row.get(0))
                    .map_err(StoreError::from)
            })
            .unwrap();
        assert_eq!(ver_old, SCHEMA_VERSION);
    }

    #[test]
    fn a_failed_read_falls_back_only_to_the_same_login() {
        let (_dir, s) = open_temp();
        let save = |mins: i64, login: &str, ok: bool| {
            s.save_reading(&Reading {
                provider: "claude".into(),
                taken_at: t0() + SignedDuration::from_mins(mins),
                status: match ok {
                    true => ReadingStatus::Ok,
                    false => ReadingStatus::Failed,
                },
                err: String::new(),
                windows: vec![],
                credits: vec![],
                available_credits: 0,
                newer_err: String::new(),
                login: login.into(),
                plan: String::new(),
            })
            .unwrap();
            let r = s.view(|tx| tx.latest_readings()).unwrap()["claude"].clone();
            let age = r.taken_at.duration_since(t0()).as_mins();
            (r.status == ReadingStatus::Ok).then_some((age, r.login))
        };
        assert_eq!(save(0, "", true), Some((0, String::new())));
        // Nobody knows whose the first one is.
        assert_eq!(save(1, "a", false), None);
        assert_eq!(save(2, "a", true), Some((2, "a".into())));
        assert_eq!(save(3, "b", true), Some((3, "b".into())));
        assert_eq!(save(4, "a", false), Some((2, "a".into())));
        assert_eq!(save(5, "c", false), None);
        // An unknown Claude login must not inherit another login's usage.
        assert_eq!(save(6, "", false), None);
    }

    #[test]
    fn non_login_providers_fall_back_with_empty_login() {
        let (_dir, s) = open_temp();
        for provider in ["codex", "antigravity", "grok"] {
            s.save_reading(&Reading {
                provider: provider.into(),
                taken_at: t0(),
                status: ReadingStatus::Ok,
                err: String::new(),
                windows: vec![],
                credits: vec![],
                available_credits: 0,
                newer_err: String::new(),
                login: String::new(),
                plan: "pro".into(),
            })
            .unwrap();
            s.save_reading(&Reading {
                provider: provider.into(),
                taken_at: t0() + SignedDuration::from_mins(1),
                status: ReadingStatus::Failed,
                err: "boom".into(),
                windows: vec![],
                credits: vec![],
                available_credits: 0,
                newer_err: String::new(),
                login: String::new(),
                plan: String::new(),
            })
            .unwrap();
            let r = s.view(|tx| tx.latest_readings()).unwrap()[provider].clone();
            assert_eq!(r.status, ReadingStatus::Ok, "{provider}");
            assert_eq!(r.newer_err, "boom", "{provider}");
            assert_eq!(r.plan, "pro", "{provider}");
        }
    }

    #[test]
    fn plan_never_comes_from_another_login() {
        let (_dir, s) = open_temp();
        let save = |mins: i64, login: &str, ok: bool, plan: &str| {
            s.save_reading(&Reading {
                provider: "claude".into(),
                taken_at: t0() + SignedDuration::from_mins(mins),
                status: match ok {
                    true => ReadingStatus::Ok,
                    false => ReadingStatus::Failed,
                },
                err: String::new(),
                windows: vec![],
                credits: vec![],
                available_credits: 0,
                newer_err: String::new(),
                login: login.into(),
                plan: plan.into(),
            })
            .unwrap();
            s.view(|tx| tx.latest_readings()).unwrap()["claude"].clone()
        };
        assert_eq!(
            save(0, "a", true, "default_claude_max_20x").plan,
            "default_claude_max_20x"
        );
        assert_eq!(save(1, "b", true, "").plan, "");
        assert_eq!(save(2, "b", false, "").plan, "");
        assert_eq!(save(3, "", true, "").plan, "");
        assert_eq!(save(4, "", false, "").plan, "");
        assert_eq!(
            save(5, "b", true, "default_claude_pro").plan,
            "default_claude_pro"
        );
        let back_to_a = save(6, "a", false, "");
        assert_eq!(back_to_a.status, ReadingStatus::Ok);
        assert_eq!(back_to_a.plan, "default_claude_max_20x");
    }

    #[test]
    fn read_only_older_db_without_login_or_plan_tables_works() {
        let dir = TempDir::new().unwrap();
        let db = dir.path().join("old.db");
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute_batch(SCHEMA_SQL).unwrap();
            for (provider, mins, status, err) in [
                ("claude", 0_i64, "ok", ""),
                ("claude", 1, "failed", "timeout"),
                ("codex", 0, "ok", ""),
                ("codex", 1, "failed", "timeout"),
            ] {
                conn.execute(
                    "INSERT INTO readings(provider, taken_at, status, err, available_credits) \
                     VALUES (?1, ?2, ?3, ?4, 0)",
                    params![
                        provider,
                        to_ms(t0() + SignedDuration::from_mins(mins)),
                        status,
                        err
                    ],
                )
                .unwrap();
            }
        }
        let ro = Store::open_read_only(&db).unwrap();
        let readings = ro.view(|tx| tx.latest_readings()).unwrap();
        assert_eq!(readings["claude"].status, ReadingStatus::Failed);
        assert_eq!(readings["claude"].login, "");
        assert_eq!(readings["claude"].plan, "");
        assert_eq!(readings["codex"].status, ReadingStatus::Ok);
        assert_eq!(readings["codex"].newer_err, "timeout");
        assert_eq!(readings["codex"].login, "");
        assert_eq!(readings["codex"].plan, "");

        // With provider_plans present (and still no reading_logins/reading_plans),
        // Codex may use it, while Claude must not guess another login's plan.
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE provider_plans (provider TEXT PRIMARY KEY, plan TEXT NOT NULL);
             INSERT INTO provider_plans(provider, plan) VALUES ('codex', 'plus'), ('claude', 'max');",
        )
        .unwrap();
        drop(conn);
        let ro = Store::open_read_only(&db).unwrap();
        let readings = ro.view(|tx| tx.latest_readings()).unwrap();
        assert_eq!(readings["codex"].plan, "plus");
        assert_eq!(readings["claude"].plan, "");
    }

    #[test]
    fn a_codex_login_is_optional_but_never_mixed_up() {
        let (_dir, s) = open_temp();
        let save = |mins: i64, login: &str, ok: bool| {
            s.save_reading(&Reading {
                provider: "codex".into(),
                taken_at: t0() + SignedDuration::from_mins(mins),
                status: match ok {
                    true => ReadingStatus::Ok,
                    false => ReadingStatus::Failed,
                },
                err: String::new(),
                windows: vec![],
                credits: vec![],
                available_credits: 0,
                newer_err: String::new(),
                login: login.into(),
                plan: if ok { "pro".into() } else { String::new() },
            })
            .unwrap();
            let r = s.view(|tx| tx.latest_readings()).unwrap()["codex"].clone();
            (r.status == ReadingStatus::Ok).then(|| r.taken_at.duration_since(t0()).as_mins())
        };
        assert_eq!(save(0, "", true), Some(0));
        assert_eq!(save(1, "", false), Some(0));
        assert_eq!(save(2, "a", true), Some(2));
        assert_eq!(save(3, "a", false), Some(2));
        assert_eq!(save(4, "b", false), None);
        // Signed out: neither the usage nor the plan of the last login.
        assert_eq!(save(5, "", false), None);
        let signed_out = s.view(|tx| tx.latest_readings()).unwrap()["codex"].clone();
        assert_eq!(signed_out.plan, "");
    }
}

//! SQLite schema and transactions for pacing and the hub.

use crate::provider::{Credit, Reading, ReadingStatus, Window};
use jiff::{SignedDuration, Timestamp};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use thiserror::Error;

pub const SCHEMA_VERSION: i32 = 1;
pub const SCHEMA_SQL: &str = include_str!("schema.sql");

const BUSY_TIMEOUT: Duration = Duration::from_millis(10_000);
const MAX_READER_POOL: usize = 8;

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("sqlite error: {0}")]
    Sql(#[from] rusqlite::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("database schema version {found}, need {expected}")]
    SchemaVersion { found: i32, expected: i32 },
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

/// Thread-safe handle to the Paceyard SQLite database.
#[derive(Clone)]
pub struct Store {
    inner: Arc<StoreInner>,
}

struct StoreInner {
    path: PathBuf,
    writer: Mutex<Connection>,
    readers: Mutex<Vec<Connection>>,
    in_memory: bool,
    /// How long a statement waits for another process's lock.
    busy_timeout: Duration,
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

        Ok(Self {
            inner: Arc::new(StoreInner {
                path: abs,
                writer: Mutex::new(conn),
                readers: Mutex::new(Vec::new()),
                in_memory: false,
                busy_timeout: BUSY_TIMEOUT,
            }),
        })
    }

    /// Open an isolated in-memory database (suitable for tests).
    pub fn open_memory() -> Result<Self, StoreError> {
        let conn = Connection::open_in_memory()?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.execute_batch(SCHEMA_SQL)?;
        Ok(Self {
            inner: Arc::new(StoreInner {
                path: PathBuf::from(":memory:"),
                writer: Mutex::new(conn),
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
                writer: Mutex::new(conn),
                readers: Mutex::new(Vec::new()),
                in_memory: false,
                busy_timeout: wait,
            }),
        })
    }

    /// Open an existing prepared database in read-only mode.
    pub fn open_read_only(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let abs = absolutize(path.as_ref())?;
        let conn = open_ro_conn(&abs, BUSY_TIMEOUT)?;
        check_version(&conn)?;
        Ok(Self {
            inner: Arc::new(StoreInner {
                path: abs,
                writer: Mutex::new(conn),
                readers: Mutex::new(Vec::new()),
                in_memory: false,
                busy_timeout: BUSY_TIMEOUT,
            }),
        })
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
    pub fn write_tx<F, T, E>(&self, f: F) -> Result<T, E>
    where
        F: FnOnce(&Tx<'_>) -> Result<T, E>,
        E: From<StoreError>,
    {
        let mut conn = self.inner.writer.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(StoreError::from)?;
        let res = f(&Tx::new(&tx))?;
        tx.commit().map_err(StoreError::from)?;
        Ok(res)
    }

    /// Run read-only `f` without taking the write lock.
    pub fn view<F, T, E>(&self, f: F) -> Result<T, E>
    where
        F: FnOnce(&Tx<'_>) -> Result<T, E>,
        E: From<StoreError>,
    {
        if self.inner.in_memory {
            let conn = self.inner.writer.lock().unwrap_or_else(|e| e.into_inner());
            return f(&Tx::new(&conn));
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
        if let Some(conn) = self.conn.take() {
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
                },
            ));
        }
        drop(rows);
        drop(stmt);

        let mut out = BTreeMap::new();
        for (mut id, mut r) in found {
            if r.status == ReadingStatus::Failed {
                let last: Option<(i64, i64, i64)> = self
                    .conn
                    .query_row(
                        "SELECT id, taken_at, available_credits FROM readings \
                         WHERE provider = ?1 AND status = ?2 ORDER BY taken_at DESC, id DESC LIMIT 1",
                        params![r.provider, ReadingStatus::Ok.as_str()],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                    .optional()?;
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
                    };
                }
            }
            r.windows = windows_of(self.conn, id)?;
            r.credits = credits_of(self.conn, id)?;
            out.insert(r.provider.clone(), r);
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

/// Returns `PACEYARD_DB` or `~/.local/state/paceyard/paceyard.db`.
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
        .join("paceyard.db")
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

fn absolutize(path: &Path) -> Result<PathBuf, StoreError> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(std::env::current_dir()?.join(path))
    }
}

fn windows_of(conn: &Connection, id: i64) -> Result<Vec<Window>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT quota, account, used_pct, resets_at, length_ms, read_at, ok, active \
         FROM windows WHERE reading_id = ?1 ORDER BY rowid",
    )?;
    let mut rows = stmt.query(params![id])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let resets: i64 = row.get(3)?;
        let length_ms: i64 = row.get(4)?;
        let read_at: i64 = row.get(5)?;
        let ok: i32 = row.get(6)?;
        let active: i32 = row.get(7)?;
        out.push(Window {
            quota: row.get(0)?,
            account: row.get(1)?,
            used_pct: row.get(2)?,
            resets_at: from_ms(resets)?,
            length: SignedDuration::from_millis(length_ms),
            read_at: from_ms(read_at)?,
            ok: ok == 1,
            active: active == 1,
        });
    }
    Ok(out)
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
        if !meta.file_type().is_file() {
            return Err(StoreError::Invalid(format!(
                "{}: expected a regular database file",
                file_path.display()
            )));
        }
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
    if !meta.file_type().is_file() {
        return Err(StoreError::Invalid(format!(
            "{}: expected a regular database file",
            path.display()
        )));
    }
    Ok(())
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
        let s = Store::open(dir.path().join("paceyard.db")).unwrap();
        (dir, s)
    }

    #[test]
    fn bounded_wait_gives_up_on_a_held_lock() {
        let (dir, _s) = open_temp();
        let path = dir.path().join("paceyard.db");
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
        let path = dir.path().join("paceyard.db");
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
        let path = parent.join("paceyard.db");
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
            PathBuf::from("/tmp/fakehome/.local/state/paceyard/paceyard.db")
        );
    }
}

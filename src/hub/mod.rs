//! Run identity, agent capability tokens, native bindings, and mailboxes.

pub mod audit;
pub mod messages;

pub use audit::{AgentSummary, RunAudit, RunSummary};
pub use messages::{
    ALL, MAX_AGENT_POSTS, MAX_BODY_BYTES, MAX_PAIR_POSTS, MAX_RUN_POSTS, MESSAGE_NOTICE, Message,
    envelope, post_advice_tx,
};

use crate::live;
use crate::stats::Outcome;
use crate::stats::record::{self, OpenRows, Starter};
use crate::store::{Store, StoreError, Tx};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use jiff::Timestamp;
use rand::TryRng;
use rand::rngs::SysRng;
use rusqlite::{OptionalExtension, params};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::Metadata;
use std::sync::Arc;
use thiserror::Error;

pub const JOIN_TOOL: &str = "join";
pub const COORDINATOR: &str = "coord";
pub const ADVISOR_ROLE: &str = "advisor";

pub(crate) const SELECT_AGENT: &str = "\
    SELECT a.id, a.run_id, a.step, a.role, a.model, a.origin, a.cli_model_id, \
           COALESCE(r.workspace_root, ''), COALESCE(r.workspace_identity, ''), \
           r.closed_at IS NOT NULL \
    FROM agents a JOIN runs r ON r.id = a.run_id";

const BINDING_JOIN: &str = " JOIN native_bindings b ON b.agent_id = a.id WHERE r.closed_at IS NULL AND b.session = ?1 AND b.native_agent = ?2";

#[derive(Debug, Error)]
pub enum HubError {
    #[error("invalid agent token")]
    InvalidToken,
    #[error("run is closed")]
    RunClosed,
    #[error("native agent is not bound to an open run")]
    NoBinding,
    #[error("native agent is already bound to another open-run agent")]
    BindingInUse,
    #[error("coordinator token required")]
    NotCoord,
    #[error("swarm runs are closed by the swarm engine, not run_close")]
    SwarmRun,
    #[error("message body exceeds {MAX_BODY_BYTES} bytes")]
    BodyLimit,
    #[error("agent has posted {MAX_AGENT_POSTS} messages")]
    AgentLimit,
    #[error("run has reached {MAX_RUN_POSTS} messages")]
    RunLimit,
    #[error("pair has exchanged {MAX_PAIR_POSTS} messages since the coordinator last posted")]
    PairLimit,
    #[error("no such recipient in this run")]
    Recipient,
    #[error("reply target is outside the sender's mailbox and outbox")]
    InvalidReply,
    #[error("{0}")]
    AdvisorLimit(String),
    #[error("{0}")]
    InvalidArg(String),
    #[error("store error: {0}")]
    Store(#[from] StoreError),
}

/// MCP `join` argument observed by the Claude PostToolUse hook.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct JoinInput {
    #[schemars(description = "the agent token returned by plan")]
    pub token: String,
}

/// Model and origin recorded for an agent when creating a run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Participant {
    pub cli_model_id: String,
    pub model: String,
    pub origin: String,
}

/// Credentials returned once when a run is created (`step_tokens` aligns with `steps`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunCredentials {
    pub run_id: i64,
    pub coordinator_token: String,
    pub step_tokens: Vec<String>,
}

/// Authenticated mailbox handle returned by `Hub::resolve` or `Hub::lookup`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Agent {
    pub id: i64,
    pub run_id: i64,
    pub step: String,
    pub role: String,
    pub participant: Participant,
    pub workspace: String,
    pub workspace_identity: String,
}

impl Agent {
    pub fn id(&self) -> i64 {
        self.id
    }
    pub fn run_id(&self) -> i64 {
        self.run_id
    }
    pub fn step(&self) -> &str {
        &self.step
    }
    pub fn role(&self) -> &str {
        &self.role
    }
    pub fn model(&self) -> &str {
        &self.participant.model
    }
    pub fn origin(&self) -> &str {
        &self.participant.origin
    }
    pub fn cli_model_id(&self) -> &str {
        &self.participant.cli_model_id
    }
    pub fn workspace(&self) -> &str {
        &self.workspace
    }
    pub fn workspace_identity(&self) -> &str {
        &self.workspace_identity
    }
}

/// Who started the process that an event of an agent comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartedBy {
    /// `exec` or the engine, which keep the agent's row in Stats themselves.
    Swarmyard,
    /// The session that asked for the plan. Only its own events tell about the
    /// agent, so they keep its row.
    Session,
}

impl StartedBy {
    /// `token` as in the environment of that process: Swarmyard gives one to each
    /// worker that it starts.
    pub fn of(token: &str) -> Self {
        if token.is_empty() {
            Self::Session
        } else {
            Self::Swarmyard
        }
    }
}

/// Identifies the directory behind an open handle across processes (`dev:ino`).
pub fn directory_identity(meta: &Metadata) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        format!("{}:{}", meta.dev(), meta.ino())
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        String::new()
    }
}

pub(crate) fn add_agent(
    tx: &Tx<'_>,
    run_id: i64,
    step: &str,
    role: &str,
    p: &Participant,
) -> Result<String, StoreError> {
    let (_id, token) = insert_agent_row(tx, run_id, step, role, p)?;
    Ok(token)
}

fn generate_agent_token() -> Result<(String, [u8; 32]), StoreError> {
    let mut random = [0u8; 32];
    SysRng
        .try_fill_bytes(&mut random)
        .map_err(|e| StoreError::Invalid(format!("generate token: {e}")))?;
    let token = URL_SAFE_NO_PAD.encode(random);
    let hash: [u8; 32] = Sha256::digest(token.as_bytes()).into();
    Ok((token, hash))
}

fn insert_agent_row(
    tx: &Tx<'_>,
    run_id: i64,
    step: &str,
    role: &str,
    p: &Participant,
) -> Result<(i64, String), StoreError> {
    let (token, hash) = generate_agent_token()?;
    let id: i64 = tx.conn().query_row(
        "INSERT INTO agents(run_id, step, model, origin, token_hash, role, cli_model_id) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) RETURNING id",
        params![
            run_id,
            step,
            p.model,
            p.origin,
            hash.as_slice(),
            role,
            p.cli_model_id
        ],
        |row| row.get(0),
    )?;
    Ok((id, token))
}

/// Adds a worker to an open run. Returns its ID and token.
pub(crate) fn add_worker_tx(
    tx: &Tx<'_>,
    run_id: i64,
    step: &str,
    p: &Participant,
) -> Result<(i64, String), HubError> {
    require_open_run(tx, run_id)?;
    Ok(insert_agent_row(tx, run_id, step, "worker", p)?)
}

/// Makes a worker somebody else: a new token and model, and the messages of the
/// run are delivered again.
pub(crate) fn retoken_agent_tx(
    tx: &Tx<'_>,
    agent_id: i64,
    p: &Participant,
) -> Result<String, HubError> {
    let run_id = (tx.conn())
        .query_row("SELECT run_id FROM agents WHERE id = ?1", [agent_id], |r| {
            r.get(0)
        })
        .map_err(StoreError::from)?;
    require_open_run(tx, run_id)?;
    let (token, hash) = generate_agent_token()?;
    tx.conn()
        .execute(
            "UPDATE agents SET model = ?1, origin = ?2, cli_model_id = ?3, token_hash = ?4, \
                               last_seen = NULL \
             WHERE id = ?5",
            params![p.model, p.origin, p.cli_model_id, hash.as_slice(), agent_id],
        )
        .map_err(StoreError::from)?;
    // The session of the old worker must not get the messages of the new one.
    for table in ["deliveries", "native_bindings"] {
        tx.conn()
            .execute(
                &format!("DELETE FROM {table} WHERE agent_id = ?1"),
                [agent_id],
            )
            .map_err(StoreError::from)?;
    }
    Ok(token)
}

/// Closes a run. Closing it again keeps the first time.
pub(crate) fn close_run_tx(tx: &Tx<'_>, run_id: i64, now: Timestamp) -> Result<(), HubError> {
    tx.conn()
        .execute(
            "UPDATE runs SET closed_at = COALESCE(closed_at, ?1) WHERE id = ?2",
            params![now.as_millisecond(), run_id],
        )
        .map_err(StoreError::from)?;
    Ok(())
}

/// For a stopped swarm that goes on.
pub(crate) fn reopen_run_tx(tx: &Tx<'_>, run_id: i64) -> Result<(), StoreError> {
    tx.conn()
        .execute("UPDATE runs SET closed_at = NULL WHERE id = ?1", [run_id])?;
    Ok(())
}

/// Adds a run and its mailboxes for an explicit workspace path inside a write tx.
pub fn create_run_for_workspace_tx(
    tx: &Tx<'_>,
    now: Timestamp,
    workspace: &std::path::Path,
    coordinator: &Participant,
    steps: &[Participant],
) -> Result<RunCredentials, HubError> {
    let root = std::fs::canonicalize(workspace)
        .map_err(|e| HubError::InvalidArg(format!("resolve workspace: {e}")))?;
    let info = std::fs::metadata(&root)
        .map_err(|e| HubError::InvalidArg(format!("identify workspace: {e}")))?;
    if !info.is_dir() {
        return Err(HubError::InvalidArg(format!(
            "workspace is not a directory: {}",
            root.display()
        )));
    }
    let root_str = root.to_string_lossy();
    let identity = directory_identity(&info);

    let run_id: i64 = tx
        .conn()
        .query_row(
            "INSERT INTO runs(created_at, workspace_root, workspace_identity) \
             VALUES (?1, ?2, ?3) RETURNING id",
            params![now.as_millisecond(), root_str.as_ref(), identity],
            |row| row.get(0),
        )
        .map_err(|e| HubError::InvalidArg(format!("insert run: {e}")))?;

    let coordinator_token = add_agent(tx, run_id, COORDINATOR, COORDINATOR, coordinator)
        .map_err(|e| HubError::InvalidArg(format!("add coordinator: {e}")))?;

    let mut step_tokens = Vec::with_capacity(steps.len());
    for (i, p) in steps.iter().enumerate() {
        let step = (i + 1).to_string();
        let token = add_agent(tx, run_id, &step, "worker", p)
            .map_err(|e| HubError::InvalidArg(format!("add step {step}: {e}")))?;
        step_tokens.push(token);
    }

    Ok(RunCredentials {
        run_id,
        coordinator_token,
        step_tokens,
    })
}

/// Adds a run and its mailboxes inside an existing write transaction.
pub fn create_run_tx(
    tx: &Tx<'_>,
    now: Timestamp,
    coordinator: &Participant,
    steps: &[Participant],
) -> Result<RunCredentials, HubError> {
    let cwd =
        std::env::current_dir().map_err(|e| HubError::InvalidArg(format!("get workspace: {e}")))?;
    create_run_for_workspace_tx(tx, now, &cwd, coordinator, steps)
}

pub(crate) fn scan_agent_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<(Agent, bool)> {
    let agent = Agent {
        id: row.get(0)?,
        run_id: row.get(1)?,
        step: row.get(2)?,
        role: row.get(3)?,
        participant: Participant {
            model: row.get(4)?,
            origin: row.get(5)?,
            cli_model_id: row.get(6)?,
        },
        workspace: row.get(7)?,
        workspace_identity: row.get(8)?,
    };
    let closed: bool = row.get(9)?;
    Ok((agent, closed))
}

pub(crate) fn agent_by_token(tx: &Tx<'_>, token: &str) -> Result<(Agent, bool), HubError> {
    let hash = Sha256::digest(token.as_bytes());
    let sql = format!("{SELECT_AGENT} WHERE a.token_hash = ?1");
    let found = tx
        .conn()
        .query_row(&sql, params![hash.as_slice()], scan_agent_row)
        .optional()
        .map_err(StoreError::from)?;
    found.ok_or(HubError::InvalidToken)
}

pub(crate) fn require_open_run(tx: &Tx<'_>, run_id: i64) -> Result<(), HubError> {
    let closed: bool = tx
        .conn()
        .query_row(
            "SELECT closed_at IS NOT NULL FROM runs WHERE id = ?1",
            params![run_id],
            |row| row.get(0),
        )
        .map_err(StoreError::from)?;
    if closed {
        return Err(HubError::RunClosed);
    }
    Ok(())
}

/// Second opinions for all agents of one run.
pub(crate) const ADVICE_PER_RUN: i64 = 10;
/// Second opinions in an hour for all sessions on this computer that are in no run.
pub(crate) const ADVICE_PER_HOUR: i64 = 60;

/// Checks advisor admission limits under an enqueue write lock.
pub fn check_advisor_limit(
    tx: &Tx<'_>,
    agent: Option<&Agent>,
    now: Timestamp,
) -> Result<(), HubError> {
    if let Some(a) = agent
        && a.id != 0
    {
        require_open_run(tx, a.run_id)?;
        let count: i64 = tx
            .conn()
            .query_row(
                "SELECT count(*) FROM advise_jobs WHERE run_id = ?1",
                params![a.run_id],
                |row| row.get(0),
            )
            .map_err(StoreError::from)?;
        let left = messages::remaining_posts(tx, a.run_id)?;
        if left <= 0 {
            return Err(HubError::RunLimit);
        }
        if count >= ADVICE_PER_RUN {
            return Err(HubError::AdvisorLimit(format!(
                "advisor limit: {ADVICE_PER_RUN} jobs per run"
            )));
        }
    } else {
        let cutoff = now.as_millisecond() - 3_600_000;
        let count: i64 = tx
            .conn()
            .query_row(
                "SELECT count(*) FROM advise_jobs WHERE run_id IS NULL AND created_at > ?1",
                params![cutoff],
                |row| row.get(0),
            )
            .map_err(StoreError::from)?;
        if count >= ADVICE_PER_HOUR {
            return Err(HubError::AdvisorLimit(format!(
                "advisor limit: {ADVICE_PER_HOUR} jobs per hour outside a run"
            )));
        }
    }
    Ok(())
}

#[derive(Clone)]
enum HubBackend {
    Store(Store),
    #[cfg(test)]
    Test(Arc<test_support::TestDb>),
}

impl HubBackend {
    fn write_tx<F, T, E>(&self, f: F) -> Result<T, E>
    where
        F: FnOnce(&Tx<'_>) -> Result<T, E>,
        E: From<StoreError>,
    {
        match self {
            Self::Store(s) => s.write_tx(f),
            #[cfg(test)]
            Self::Test(db) => db.write_tx(f),
        }
    }

    fn view<F, T, E>(&self, f: F) -> Result<T, E>
    where
        F: FnOnce(&Tx<'_>) -> Result<T, E>,
        E: From<StoreError>,
    {
        match self {
            Self::Store(s) => s.view(f),
            #[cfg(test)]
            Self::Test(db) => db.view(f),
        }
    }
}

#[derive(Clone)]
pub struct Hub {
    backend: HubBackend,
    now: Arc<dyn Fn() -> Timestamp + Send + Sync>,
}

impl Hub {
    pub fn new(store: Store, now: Arc<dyn Fn() -> Timestamp + Send + Sync>) -> Self {
        Self {
            backend: HubBackend::Store(store),
            now,
        }
    }

    pub fn with_system_clock(store: Store) -> Self {
        Self::new(store, Arc::new(Timestamp::now))
    }

    pub fn store(&self) -> &Store {
        match &self.backend {
            HubBackend::Store(s) => s,
            #[cfg(test)]
            HubBackend::Test(_) => panic!("Hub::store() called on test-only in-memory Hub"),
        }
    }

    pub fn now(&self) -> Timestamp {
        (self.now)()
    }

    pub(crate) fn write_tx<F, T, E>(&self, f: F) -> Result<T, E>
    where
        F: FnOnce(&Tx<'_>) -> Result<T, E>,
        E: From<StoreError>,
    {
        self.backend.write_tx(f)
    }

    pub(crate) fn view<F, T, E>(&self, f: F) -> Result<T, E>
    where
        F: FnOnce(&Tx<'_>) -> Result<T, E>,
        E: From<StoreError>,
    {
        self.backend.view(f)
    }

    pub fn create_run(
        &self,
        coordinator: &Participant,
        steps: &[Participant],
    ) -> Result<RunCredentials, HubError> {
        let now = self.now();
        self.write_tx(|tx| create_run_tx(tx, now, coordinator, steps))
    }

    pub fn resolve(&self, token: &str) -> Result<Agent, HubError> {
        self.view(|tx| {
            let (agent, _) = agent_by_token(tx, token)?;
            Ok(agent)
        })
    }

    pub fn bind(
        &self,
        agent: &Agent,
        cli: &str,
        native_session: &str,
        native_agent: &str,
    ) -> Result<(), HubError> {
        if agent.id == 0 || agent.run_id == 0 || cli.is_empty() || native_session.is_empty() {
            return Err(HubError::InvalidArg(
                "bind agent: agent, CLI and native session are required".to_string(),
            ));
        }
        let now = self.now().as_millisecond();
        self.write_tx(|tx| {
            require_open_run(tx, agent.run_id)?;
            let taken_sql = format!(
                "SELECT EXISTS (SELECT 1 FROM agents a JOIN runs r ON r.id = a.run_id \
                 {BINDING_JOIN} AND a.id <> ?3)"
            );
            let taken: bool = tx
                .conn()
                .query_row(
                    &taken_sql,
                    params![native_session, native_agent, agent.id],
                    |row| row.get(0),
                )
                .map_err(StoreError::from)?;
            if taken {
                return Err(HubError::BindingInUse);
            }
            tx.conn()
                .execute(
                    "INSERT INTO native_bindings(agent_id, cli, session, native_agent) \
                     VALUES (?1, ?2, ?3, ?4) \
                     ON CONFLICT(agent_id, cli) DO UPDATE SET \
                       session = excluded.session, native_agent = excluded.native_agent",
                    params![agent.id, cli, native_session, native_agent],
                )
                .map_err(StoreError::from)?;
            saw(tx, agent.id, now)?;
            live::joined(tx, agent.id)?;
            Ok(())
        })
    }

    /// The agent is at work from now on.
    pub fn mark_joined(&self, agent: &Agent, by: StartedBy) -> Result<(), HubError> {
        let now = self.now();
        self.write_tx(|tx| {
            live::joined(tx, agent.id)?;
            if by == StartedBy::Session && require_open_run(tx, agent.run_id).is_ok() {
                record::start_planned(tx, agent.id, Starter::Native, now);
            }
            Ok(())
        })
    }

    /// The agent goes on after its end was noted, as in a session that gets another
    /// message. Called often, so it writes only when there is something to change.
    pub fn mark_resumed(&self, agent: &Agent, by: StartedBy) -> Result<(), HubError> {
        let row = |tx: &Tx<'_>| {
            (by == StartedBy::Session)
                .then(|| record::newest_native(tx, agent.id))
                .flatten()
                .filter(|row| row.ended)
        };
        if !self
            .view(|tx| Ok::<_, HubError>(live::has_ended(tx, agent.id)? || row(tx).is_some()))?
        {
            return Ok(());
        }
        let now = self.now();
        self.write_tx(|tx| {
            live::resumed(tx, agent.id)?;
            if let Some(row) = row(tx) {
                record::start(tx, row.id, now);
            }
            if by == StartedBy::Session {
                // Otherwise the next look finds it forgotten again.
                saw(tx, agent.id, now.as_millisecond())?;
            }
            Ok(())
        })
    }

    /// The agent's turn is over.
    pub fn mark_done(&self, agent: &Agent, by: StartedBy) -> Result<(), HubError> {
        let now = self.now();
        self.write_tx(|tx| {
            live::ended(tx, agent.id, true)?;
            if by == StartedBy::Session
                && let Some(row) = record::newest_native(tx, agent.id)
            {
                // A turn without tools ends again without having gone on before.
                record::start(tx, row.id, now);
                record::end(tx, row.id, Outcome::Done, now);
            }
            Ok(())
        })
    }

    pub fn lookup(
        &self,
        cli: &str,
        native_session: &str,
        native_agent: &str,
    ) -> Result<Agent, HubError> {
        self.view(|tx| {
            let sql = format!("{SELECT_AGENT}{BINDING_JOIN} AND b.cli = ?3");
            let found = tx
                .conn()
                .query_row(
                    &sql,
                    params![native_session, native_agent, cli],
                    scan_agent_row,
                )
                .optional()
                .map_err(StoreError::from)?;
            found.map(|(a, _)| a).ok_or(HubError::NoBinding)
        })
    }

    pub fn can_advise(&self, agent: Option<&Agent>) -> Result<(), HubError> {
        let now = self.now();
        self.view(|tx| check_advisor_limit(tx, agent, now))
    }

    pub fn post(
        &self,
        token: &str,
        to: &str,
        topic: &str,
        body: &str,
        reply_to: Option<i64>,
    ) -> Result<i64, HubError> {
        let now = self.now();
        self.write_tx(|tx| {
            let (from, closed) = agent_by_token(tx, token)?;
            if closed {
                return Err(HubError::RunClosed);
            }
            let recipient = messages::recipient_id(tx, from.run_id, to)?;
            messages::post_tx(tx, now, &from, recipient, topic, body, reply_to)
        })
    }

    /// Sends a message of one of the user's sessions to a run, by its number.
    pub fn post_from_session(
        &self,
        run_id: i64,
        to: &str,
        body: &str,
    ) -> Result<Vec<i64>, HubError> {
        let now = self.now();
        self.write_tx(|tx| messages::post_from_session_tx(tx, now, run_id, to, body))
    }

    /// The newest messages to whoever coordinates the run.
    pub fn to_coordinator(&self, run_id: i64, limit: usize) -> Result<Vec<Message>, HubError> {
        self.view(|tx| messages::to_coordinator(tx, run_id, limit))
    }

    /// The mailbox of an open swarm that this session started. Nobody gave the
    /// session a token for it.
    pub fn started_by(&self, cli: &str, session: &str) -> Result<Agent, HubError> {
        self.view(|tx| {
            let sql = format!(
                "{SELECT_AGENT} JOIN swarms s ON s.run_id = r.id \
                 WHERE s.lead_cli = ?1 AND s.lead_session = ?2 AND a.step = ?3 \
                 AND r.closed_at IS NULL ORDER BY r.id DESC LIMIT 1"
            );
            let found = (tx.conn())
                .query_row(&sql, params![cli, session, COORDINATOR], scan_agent_row)
                .optional()
                .map_err(StoreError::from)?;
            found.map(|(a, _)| a).ok_or(HubError::NoBinding)
        })
    }

    pub fn inbox(&self, token: &str, after_id: i64, limit: i64) -> Result<Vec<Message>, HubError> {
        if after_id < 0 || limit < 0 {
            return Err(HubError::InvalidArg(
                "inbox cursor and limit must be nonnegative".to_string(),
            ));
        }
        let limit = if limit == 0 { MAX_RUN_POSTS } else { limit };
        self.view(|tx| {
            let (agent, _) = agent_by_token(tx, token)?;
            messages::inbox_tx(tx, agent.id, after_id, limit, false)
        })
    }

    pub fn deliver<F>(&self, agent: &Agent, send: F) -> Result<(), HubError>
    where
        F: FnOnce(&[Message]) -> Result<(), String>,
    {
        if agent.id == 0 || agent.run_id == 0 {
            return Err(HubError::InvalidArg(
                "deliver messages: agent is required".to_string(),
            ));
        }
        let batch = self.view(|tx| {
            require_open_run(tx, agent.run_id)?;
            messages::inbox_tx(tx, agent.id, 0, MAX_RUN_POSTS, true)
        })?;
        if batch.is_empty() {
            return Ok(());
        }
        send(&batch).map_err(|e| HubError::InvalidArg(format!("send messages: {e}")))?;
        let now = self.now().as_millisecond();
        self.write_tx(|tx| {
            for m in &batch {
                tx.conn()
                    .execute(
                        "INSERT INTO deliveries(message_id, agent_id, delivered_at) \
                         VALUES (?1, ?2, ?3) ON CONFLICT DO NOTHING",
                        params![m.id, agent.id, now],
                    )
                    .map_err(StoreError::from)?;
            }
            saw(tx, agent.id, now)?;
            Ok(())
        })
    }

    /// Runs with each collection: removes old messages, and ends the rows in Stats
    /// of native agents that nobody heard from any more.
    pub fn expire(&self) -> Result<(), HubError> {
        let now = self.now();
        let cutoff = now.as_millisecond() - 7 * 24 * 3_600_000;
        self.write_tx(|tx| {
            for (run, last_sign) in live::forgotten_native_runs(tx, now).unwrap_or_default() {
                record::end_open(
                    tx,
                    OpenRows::Native { run },
                    Outcome::Interrupted,
                    last_sign,
                );
            }
            tx.conn()
                .execute(
                    "UPDATE messages SET expired = 1, topic = '', body = '' \
                     WHERE expired = 0 AND created_at <= ?1",
                    params![cutoff],
                )
                .map_err(StoreError::from)?;
            Ok(())
        })
    }

    pub fn close(&self, coordinator_token: &str) -> Result<BTreeMap<String, i64>, HubError> {
        let now = self.now();
        self.write_tx(|tx| {
            let (agent, _) = agent_by_token(tx, coordinator_token)?;
            if agent.role != COORDINATOR {
                return Err(HubError::NotCoord);
            }
            if is_swarm_run(tx, agent.run_id)? {
                return Err(HubError::SwarmRun);
            }
            let counts = messages::unread_counts(tx, agent.run_id)?;
            close_run_tx(tx, agent.run_id, now)?;
            // The live card takes them for done too.
            let native = OpenRows::Native { run: agent.run_id };
            record::end_open(tx, native, Outcome::Done, now);
            Ok(counts)
        })
    }

    pub fn runs(&self) -> Result<Vec<RunSummary>, HubError> {
        self.view(audit::runs_tx)
    }

    pub fn show(&self, id: i64) -> Result<RunAudit, HubError> {
        self.view(|tx| audit::show_tx(tx, id))
    }
}

/// The last sign of life of an agent.
fn saw(tx: &Tx<'_>, agent_id: i64, at_ms: i64) -> Result<(), StoreError> {
    let sql = "UPDATE agents SET last_seen = ?1 WHERE id = ?2";
    tx.conn().execute(sql, params![at_ms, agent_id])?;
    Ok(())
}

fn is_swarm_run(tx: &Tx<'_>, run_id: i64) -> Result<bool, StoreError> {
    let has_table: bool = tx.conn().query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'swarms')",
        [],
        |row| row.get(0),
    )?;
    if !has_table {
        return Ok(false);
    }
    tx.conn()
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM swarms WHERE run_id = ?1)",
            params![run_id],
            |row| row.get(0),
        )
        .map_err(StoreError::from)
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use crate::store::{
        LIVE_SCHEMA_SQL, SCHEMA_SQL, STATS_SCHEMA_SQL, SWARM_SCHEMA_SQL, USAGE_SCHEMA_SQL,
    };
    use rusqlite::Connection;
    use std::path::Path;
    use std::sync::Mutex;

    pub(crate) struct TestDb {
        writer: Mutex<Connection>,
        reader_path: Option<std::path::PathBuf>,
    }

    impl TestDb {
        pub(crate) fn open_memory() -> Arc<Self> {
            let conn = Connection::open_in_memory().expect("open in-memory sqlite");
            conn.execute_batch("PRAGMA foreign_keys = ON;")
                .expect("enable foreign keys");
            conn.execute_batch(SCHEMA_SQL).expect("apply schema");
            conn.execute_batch(SWARM_SCHEMA_SQL)
                .expect("apply swarm schema");
            conn.execute_batch(USAGE_SCHEMA_SQL)
                .expect("apply usage schema");
            conn.execute_batch(LIVE_SCHEMA_SQL)
                .expect("apply live schema");
            conn.execute_batch(STATS_SCHEMA_SQL)
                .expect("apply stats schema");
            Arc::new(Self {
                writer: Mutex::new(conn),
                reader_path: None,
            })
        }

        pub(crate) fn open_file(path: &Path) -> Arc<Self> {
            let conn = Connection::open(path).expect("open file sqlite");
            conn.execute_batch(
                "PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 10000;",
            )
            .expect("configure sqlite");
            conn.execute_batch(SCHEMA_SQL).expect("apply schema");
            conn.execute_batch(SWARM_SCHEMA_SQL)
                .expect("apply swarm schema");
            conn.execute_batch(USAGE_SCHEMA_SQL)
                .expect("apply usage schema");
            conn.execute_batch(LIVE_SCHEMA_SQL)
                .expect("apply live schema");
            conn.execute_batch(STATS_SCHEMA_SQL)
                .expect("apply stats schema");
            Arc::new(Self {
                writer: Mutex::new(conn),
                reader_path: Some(path.to_path_buf()),
            })
        }

        pub(crate) fn write_tx<F, T, E>(&self, f: F) -> Result<T, E>
        where
            F: FnOnce(&Tx<'_>) -> Result<T, E>,
            E: From<StoreError>,
        {
            let conn = self.writer.lock().expect("lock writer");
            conn.execute_batch("BEGIN IMMEDIATE")
                .map_err(StoreError::from)?;
            let tx = Tx::new(&conn);
            match f(&tx) {
                Ok(val) => {
                    conn.execute_batch("COMMIT").map_err(StoreError::from)?;
                    Ok(val)
                }
                Err(err) => {
                    let _ = conn.execute_batch("ROLLBACK");
                    Err(err)
                }
            }
        }

        pub(crate) fn view<F, T, E>(&self, f: F) -> Result<T, E>
        where
            F: FnOnce(&Tx<'_>) -> Result<T, E>,
            E: From<StoreError>,
        {
            if let Some(path) = &self.reader_path {
                let conn = Connection::open(path).map_err(StoreError::from)?;
                conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 10000;")
                    .map_err(StoreError::from)?;
                let tx = Tx::new(&conn);
                f(&tx)
            } else {
                let conn = self.writer.lock().expect("lock reader");
                let tx = Tx::new(&conn);
                f(&tx)
            }
        }
    }

    /// A row of `attempts`.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) struct Attempt {
        pub(crate) source: String,
        pub(crate) agent: Option<i64>,
        pub(crate) number: i64,
        pub(crate) kind: String,
        /// Unix ms.
        pub(crate) started: Option<i64>,
        pub(crate) ended: Option<i64>,
        pub(crate) outcome: String,
        pub(crate) tokens: String,
    }

    pub(crate) fn attempts(tx: &Tx<'_>) -> Result<Vec<Attempt>, StoreError> {
        let mut stmt = tx.conn().prepare(
            "SELECT source, agent_id, number, kind, started_at, ended_at, \
             COALESCE(outcome, ''), tokens FROM attempts ORDER BY id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(Attempt {
                source: r.get(0)?,
                agent: r.get(1)?,
                number: r.get(2)?,
                kind: r.get(3)?,
                started: r.get(4)?,
                ended: r.get(5)?,
                outcome: r.get(6)?,
                tokens: r.get(7)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Gives the agent the row that a plan or the engine gives it.
    pub(crate) fn add_attempt(tx: &Tx<'_>, owner: record::Owner) -> record::AttemptId {
        let chosen: crate::pace::Assignment = serde_json::from_value(serde_json::json!({
            "kind": "docs", "difficulty": "low", "cell": "", "model": "m", "cli_model_id": "m",
            "effort": "low", "wrapper": "", "provider": "claude", "reason": "",
        }))
        .unwrap();
        let new = record::NewAttempt {
            owner,
            number: 1,
            chosen: &chosen,
            at: Timestamp::now(),
        };
        record::create(tx, &Default::default(), &new).unwrap()
    }

    impl Hub {
        pub(crate) fn new_test(
            db: Arc<TestDb>,
            now: Arc<dyn Fn() -> Timestamp + Send + Sync>,
        ) -> Self {
            Self {
                backend: HubBackend::Test(db),
                now,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{TestDb, add_attempt, attempts};
    use super::*;
    use std::collections::HashSet;
    use std::sync::Mutex;

    fn test_time() -> Timestamp {
        "2026-12-10T12:00:00Z".parse().unwrap()
    }

    fn test_hub() -> Hub {
        let db = TestDb::open_memory();
        Hub::new_test(db, Arc::new(test_time))
    }

    fn create_run(h: &Hub, workers: usize) -> RunCredentials {
        let steps = vec![
            Participant {
                cli_model_id: String::new(),
                model: "sol".to_string(),
                origin: "openai".to_string(),
            };
            workers
        ];
        h.create_run(
            &Participant {
                cli_model_id: String::new(),
                model: "opus".to_string(),
                origin: "anthropic".to_string(),
            },
            &steps,
        )
        .expect("create_run")
    }

    fn post_msg(h: &Hub, token: &str, to: &str) -> i64 {
        h.post(token, to, "test", "message", None).expect("post")
    }

    fn receive_msgs(h: &Hub, a: &Agent) -> Result<Vec<Message>, HubError> {
        let mut got = Vec::new();
        h.deliver(a, |batch| {
            got = batch.to_vec();
            Ok(())
        })?;
        Ok(got)
    }

    #[test]
    fn run_tokens_are_stored_only_as_hashes() {
        let h = test_hub();
        let run = create_run(&h, 2);
        let mut seen = HashSet::new();
        let cases = [
            (
                &run.coordinator_token,
                COORDINATOR,
                COORDINATOR,
                "opus",
                "anthropic",
            ),
            (&run.step_tokens[0], "1", "worker", "sol", "openai"),
            (&run.step_tokens[1], "2", "worker", "sol", "openai"),
        ];
        for (token, step, role, model, origin) in cases {
            let raw = URL_SAFE_NO_PAD
                .decode(token)
                .expect("valid base64url token");
            assert_eq!(raw.len(), 32);
            assert!(seen.insert(token.clone()), "duplicate token");

            let a = h.resolve(token).expect("resolve");
            assert_eq!(a.run_id(), run.run_id);
            assert_eq!(a.step(), step);
            assert_eq!(a.role(), role);
            assert_eq!(a.model(), model);
            assert_eq!(a.origin(), origin);

            let (stored, kind): (Vec<u8>, String) = h
                .view(|tx| {
                    tx.conn()
                        .query_row(
                            "SELECT token_hash, typeof(token_hash) FROM agents WHERE id = ?1",
                            params![a.id()],
                            |row| Ok((row.get(0)?, row.get(1)?)),
                        )
                        .map_err(StoreError::from)
                })
                .expect("query token_hash");
            let hash = Sha256::digest(token.as_bytes());
            assert_eq!(kind, "blob");
            assert_eq!(stored.as_slice(), hash.as_slice());
            assert_ne!(stored, raw);
        }

        assert!(matches!(h.resolve("invalid"), Err(HubError::InvalidToken)));
    }

    #[test]
    fn native_binding_is_unique_while_run_is_open() {
        let h = test_hub();
        let first = create_run(&h, 1);
        let second = create_run(&h, 1);
        let a = h.resolve(&first.step_tokens[0]).unwrap();
        let b = h.resolve(&second.step_tokens[0]).unwrap();

        for _ in 0..2 {
            h.bind(&a, "claude", "session", "agent").unwrap();
        }
        assert_eq!(h.lookup("claude", "session", "agent").unwrap(), a);
        assert!(matches!(
            h.lookup("agy", "session", "agent"),
            Err(HubError::NoBinding)
        ));
        assert!(matches!(
            h.bind(&b, "agy", "session", "agent"),
            Err(HubError::BindingInUse)
        ));

        h.close(&first.coordinator_token).unwrap();
        assert!(matches!(
            h.lookup("claude", "session", "agent"),
            Err(HubError::NoBinding)
        ));
        assert!(matches!(
            h.bind(&a, "claude", "new-session", "agent"),
            Err(HubError::RunClosed)
        ));
        h.bind(&b, "agy", "session", "agent").unwrap();
        assert_eq!(h.lookup("agy", "session", "agent").unwrap(), b);
    }

    #[test]
    fn close_reports_unread_and_rejects_posts() {
        let h = test_hub();
        let run = create_run(&h, 3);
        post_msg(&h, &run.step_tokens[0], ALL);
        post_msg(&h, &run.coordinator_token, "2");
        post_msg(&h, &run.step_tokens[2], "2");

        assert!(matches!(
            h.close(&run.step_tokens[0]),
            Err(HubError::NotCoord)
        ));
        let a3 = h.resolve(&run.step_tokens[2]).unwrap();
        let got = receive_msgs(&h, &a3).unwrap();
        assert_eq!(got.len(), 1);

        let want = BTreeMap::from([
            (COORDINATOR.to_string(), 1),
            ("1".to_string(), 0),
            ("2".to_string(), 3),
            ("3".to_string(), 0),
        ]);
        for _ in 0..2 {
            assert_eq!(h.close(&run.coordinator_token).unwrap(), want);
        }
        for token in [&run.coordinator_token, &run.step_tokens[0]] {
            assert!(matches!(
                h.post(token, "2", "test", "too late", None),
                Err(HubError::RunClosed)
            ));
        }
        let replay = h.inbox(&run.step_tokens[1], 0, 0).unwrap();
        assert_eq!(replay.len(), 3);
    }

    #[test]
    fn runs_and_show_audit() {
        let h = test_hub();
        let run = create_run(&h, 1);
        let msg_id = post_msg(&h, &run.coordinator_token, "1");

        let runs = h.runs().unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].id, run.run_id);
        assert!(runs[0].closed.is_none());

        let audit = h.show(run.run_id).unwrap();
        assert_eq!(audit.summary.id, run.run_id);
        assert_eq!(audit.agents.len(), 2);
        assert_eq!(audit.agents[0].step, COORDINATOR);
        assert_eq!(audit.agents[0].unread, 0);
        assert_eq!(audit.agents[1].step, "1");
        assert_eq!(audit.agents[1].unread, 1);
        assert_eq!(audit.messages.len(), 1);
        assert_eq!(audit.messages[0].id, msg_id);
    }

    /// A run whose steps have the rows of a plan, and a clock to turn.
    fn planned(steps: usize) -> (Hub, RunCredentials, Arc<Mutex<Timestamp>>) {
        let clock = Arc::new(Mutex::new(Timestamp::now()));
        let turned = Arc::clone(&clock);
        let now = Arc::new(move || *turned.lock().unwrap());
        let h = Hub::new(Store::open_memory().unwrap(), now);
        let run = create_run(&h, steps);
        for token in &run.step_tokens {
            let agent = h.resolve(token).unwrap();
            let owner = record::Owner::Plan {
                run: agent.run_id,
                agent: agent.id,
            };
            h.write_tx(|tx| {
                add_attempt(tx, owner);
                Ok::<_, HubError>(())
            })
            .unwrap();
        }
        (h, run, clock)
    }

    /// Source, start and end in seconds after `zero`, and outcome of each row.
    fn rows(h: &Hub, zero: Timestamp) -> Vec<(String, Option<i64>, Option<i64>, String)> {
        let after = |ms: Option<i64>| ms.map(|ms| (ms - zero.as_millisecond()) / 1000);
        let found = h.view(|tx| Ok::<_, HubError>(attempts(tx)?)).unwrap();
        (found.into_iter())
            .map(|a| (a.source, after(a.started), after(a.ended), a.outcome))
            .collect()
    }

    fn is(
        source: &str,
        start: Option<i64>,
        end: Option<i64>,
        outcome: &str,
    ) -> (String, Option<i64>, Option<i64>, String) {
        (source.into(), start, end, outcome.into())
    }

    #[test]
    fn a_native_agent_is_one_row_from_its_first_join_to_its_last_end() {
        let (h, run, clock) = planned(2);
        let zero = h.now();
        let at = |secs: i64| {
            *clock.lock().unwrap() = zero + jiff::SignedDuration::from_secs(secs);
        };
        let agent = h.resolve(&run.step_tokens[0]).unwrap();
        let never = is("plan", None, None, "");
        assert_eq!(rows(&h, zero), [never.clone(), never.clone()]);

        at(1);
        h.mark_joined(&agent, StartedBy::Session).unwrap();
        at(2);
        h.mark_joined(&agent, StartedBy::Session).unwrap();
        h.mark_resumed(&agent, StartedBy::Session).unwrap();
        assert_eq!(
            rows(&h, zero),
            [is("native", Some(1), None, ""), never.clone()]
        );
        at(3);
        h.mark_done(&agent, StartedBy::Session).unwrap();
        assert_eq!(rows(&h, zero)[0], is("native", Some(1), Some(3), "done"));
        at(4);
        h.mark_resumed(&agent, StartedBy::Session).unwrap();
        assert_eq!(rows(&h, zero)[0], is("native", Some(1), None, ""));
        at(5);
        h.mark_done(&agent, StartedBy::Session).unwrap();
        // Another turn without a tool in between.
        at(6);
        h.mark_done(&agent, StartedBy::Session).unwrap();
        assert_eq!(
            rows(&h, zero),
            [is("native", Some(1), Some(6), "done"), never]
        );
        let tokens = h.view(|tx| Ok::<_, HubError>(attempts(tx)?)).unwrap();
        assert_eq!(tokens[0].tokens, "unknown", "uncounted, not zero");
    }

    #[test]
    fn closing_a_run_ends_its_open_native_rows_and_no_others() {
        let (h, run, _) = planned(4);
        let (other, zero) = (create_run(&h, 1), h.now());
        let agents: Vec<Agent> = (run.step_tokens.iter().chain(&other.step_tokens))
            .map(|t| h.resolve(t).unwrap())
            .collect();
        h.write_tx(|tx| {
            add_attempt(
                tx,
                record::Owner::Plan {
                    run: other.run_id,
                    agent: agents[4].id,
                },
            );
            Ok::<_, HubError>(())
        })
        .unwrap();
        for agent in [&agents[0], &agents[1], &agents[4]] {
            h.mark_joined(agent, StartedBy::Session).unwrap();
        }
        h.mark_done(&agents[1], StartedBy::Session).unwrap();
        h.write_tx(|tx| {
            record::start_planned(tx, agents[2].id, Starter::Exec, zero);
            Ok::<_, HubError>(())
        })
        .unwrap();
        h.close(&run.coordinator_token).unwrap();
        // Too late to start.
        h.mark_joined(&agents[3], StartedBy::Session).unwrap();
        assert_eq!(
            rows(&h, zero),
            [
                is("native", Some(0), Some(0), "done"),
                is("native", Some(0), Some(0), "done"),
                is("exec", Some(0), None, ""),
                is("plan", None, None, ""),
                is("native", Some(0), None, ""),
            ]
        );
    }

    #[test]
    fn a_native_agent_that_nobody_hears_from_is_interrupted_until_it_goes_on() {
        let (h, run, clock) = planned(2);
        let zero = h.now();
        let agents = [0, 1].map(|i| h.resolve(&run.step_tokens[i]).unwrap());
        h.mark_joined(&agents[0], StartedBy::Session).unwrap();
        h.write_tx(|tx| {
            live::joined(tx, agents[1].id)?;
            record::start_planned(tx, agents[1].id, Starter::Exec, zero);
            Ok::<_, HubError>(())
        })
        .unwrap();
        let exec = is("exec", Some(0), None, "");
        let hour = |n: i64| {
            *clock.lock().unwrap() = zero + jiff::SignedDuration::from_hours(n);
        };
        hour(2);
        h.expire().unwrap();
        assert_eq!(
            rows(&h, zero),
            [is("native", Some(0), None, ""), exec.clone()]
        );
        hour(4);
        h.expire().unwrap();
        let [native, other] = &rows(&h, zero)[..] else {
            panic!("two rows");
        };
        assert_eq!((native.3.as_str(), other), ("interrupted", &exec));
        assert!(
            native.2.unwrap() < 60,
            "it ended when it last did something"
        );
        h.mark_resumed(&agents[0], StartedBy::Session).unwrap();
        assert_eq!(rows(&h, zero)[0], is("native", Some(0), None, ""));
        h.expire().unwrap();
        assert_eq!(rows(&h, zero)[0], is("native", Some(0), None, ""));
        h.mark_done(&agents[0], StartedBy::Session).unwrap();
        assert_eq!(
            rows(&h, zero)[0],
            is("native", Some(0), Some(4 * 3600), "done")
        );
    }

    #[test]
    fn a_native_agent_that_goes_on_is_seen_although_its_end_was_not_recorded() {
        let (h, run, clock) = planned(1);
        let zero = h.now();
        let agent = h.resolve(&run.step_tokens[0]).unwrap();
        h.mark_joined(&agent, StartedBy::Session).unwrap();
        let sql = |sql: &str| {
            h.write_tx(|tx| Ok::<_, StoreError>(tx.conn().execute_batch(sql)?))
                .unwrap();
        };
        sql("CREATE TRIGGER broken BEFORE UPDATE ON attempts \
             BEGIN SELECT RAISE(ABORT, 'broken'); END");
        h.mark_done(&agent, StartedBy::Session).unwrap();
        sql("DROP TRIGGER broken");
        let open = is("native", Some(0), None, "");
        assert_eq!(rows(&h, zero), std::slice::from_ref(&open));
        *clock.lock().unwrap() = zero + jiff::SignedDuration::from_hours(4);
        h.mark_resumed(&agent, StartedBy::Session).unwrap();
        h.expire().unwrap();
        assert_eq!(rows(&h, zero), [open]);
    }

    #[test]
    fn a_worker_of_a_swarm_can_be_replaced_and_only_the_engine_closes_its_run() {
        let part = |model: &str, origin: &str| Participant {
            cli_model_id: model.to_string(),
            model: model.to_string(),
            origin: origin.to_string(),
        };
        let db = TestDb::open_memory();
        let h = Hub::new_test(Arc::clone(&db), Arc::new(test_time));
        let dir = tempfile::tempdir().unwrap();
        let ws = std::fs::canonicalize(dir.path()).unwrap();
        let swarm = "INSERT INTO swarms(run_id, goal, project, plan_json, weekly_share, state, \
                                        progress_at, started_at) \
                     VALUES (?1, 'g', 'p', '{}', 10, 'running', 1, 1)";
        let (run, (id, old)) = h
            .write_tx(|tx| {
                let lead = Participant::default();
                let run = create_run_for_workspace_tx(tx, test_time(), &ws, &lead, &[])?;
                tx.conn()
                    .execute(swarm, [run.run_id])
                    .map_err(StoreError::from)?;
                let worker = add_worker_tx(tx, run.run_id, "step", &part("first", "openai"))?;
                Ok::<_, HubError>((run, worker))
            })
            .unwrap();
        let sent = h
            .post(&run.coordinator_token, "step", "brief", "hello", None)
            .unwrap();
        let first = receive_msgs(&h, &h.resolve(&old).unwrap()).unwrap();
        assert_eq!(first.len(), 1);

        // The second worker is somebody else and gets the message as well.
        let new = h
            .write_tx(|tx| retoken_agent_tx(tx, id, &part("second", "anthropic")))
            .unwrap();
        assert!(matches!(h.resolve(&old), Err(HubError::InvalidToken)));
        let agent = h.resolve(&new).unwrap();
        assert_eq!((agent.model(), agent.origin()), ("second", "anthropic"));
        assert_eq!(receive_msgs(&h, &agent).unwrap()[0].id, sent);

        assert!(matches!(
            h.close(&run.coordinator_token),
            Err(HubError::SwarmRun)
        ));
        h.write_tx(|tx| close_run_tx(tx, run.run_id, test_time()))
            .unwrap();
        let late = h.write_tx(|tx| add_worker_tx(tx, run.run_id, "late", &part("x", "openai")));
        assert!(matches!(late, Err(HubError::RunClosed)));
        let late = h.write_tx(|tx| retoken_agent_tx(tx, id, &part("x", "openai")));
        assert!(matches!(late, Err(HubError::RunClosed)));
    }
}

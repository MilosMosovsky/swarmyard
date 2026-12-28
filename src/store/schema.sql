-- Swarmyard SQLite schema (version 1).

-- One row per provider read attempt.
CREATE TABLE IF NOT EXISTS readings (
  id                INTEGER PRIMARY KEY,
  provider          TEXT    NOT NULL,
  taken_at          INTEGER NOT NULL, -- unix ms
  status            TEXT    NOT NULL CHECK (status IN ('ok', 'failed', 'unavailable')),
  err               TEXT    NOT NULL DEFAULT '',
  available_credits INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS readings_provider_taken ON readings(provider, taken_at, id);

CREATE TABLE IF NOT EXISTS windows (
  reading_id INTEGER NOT NULL REFERENCES readings(id) ON DELETE CASCADE,
  quota      TEXT    NOT NULL,
  account    TEXT    NOT NULL,
  used_pct   REAL    NOT NULL,
  resets_at  INTEGER NOT NULL, -- unix ms
  length_ms  INTEGER NOT NULL,
  read_at    INTEGER NOT NULL, -- unix ms, when the provider measured it
  ok         INTEGER NOT NULL,
  active     INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS windows_reading ON windows(reading_id);

CREATE TABLE IF NOT EXISTS credits (
  reading_id INTEGER NOT NULL REFERENCES readings(id) ON DELETE CASCADE,
  credit_id  TEXT    NOT NULL,
  status     TEXT    NOT NULL,
  expires_at INTEGER NOT NULL -- unix ms
);
CREATE INDEX IF NOT EXISTS credits_reading ON credits(reading_id);

-- Estimated usage of planned steps, counted until the provider's next successful reading.
CREATE TABLE IF NOT EXISTS pending (
  id         INTEGER PRIMARY KEY,
  provider   TEXT    NOT NULL,
  quota      TEXT    NOT NULL,
  pct        REAL    NOT NULL,
  created_at INTEGER NOT NULL, -- unix ms
  model      TEXT    NOT NULL,
  cell       TEXT    NOT NULL
);
CREATE INDEX IF NOT EXISTS pending_provider_created ON pending(provider, created_at);

-- Last model picked per routing cell, for even rotation within a band.
CREATE TABLE IF NOT EXISTS cursors (
  cell  TEXT PRIMARY KEY,
  model TEXT NOT NULL
);

-- Notifications already sent, keyed by provider, credit, kind, and window.
CREATE TABLE IF NOT EXISTS notifications (
  key     TEXT    PRIMARY KEY,
  sent_at INTEGER NOT NULL -- unix ms
);

-- Hub runs, agents, native bindings, mailboxes, and detached advisor jobs.
CREATE TABLE IF NOT EXISTS runs (
  id                 INTEGER PRIMARY KEY,
  created_at         INTEGER NOT NULL, -- unix ms
  closed_at          INTEGER,          -- unix ms
  workspace_root     TEXT,
  workspace_identity TEXT
);

CREATE TABLE IF NOT EXISTS agents (
  id           INTEGER PRIMARY KEY,
  run_id       INTEGER NOT NULL REFERENCES runs(id),
  step         TEXT    NOT NULL,
  model        TEXT    NOT NULL,
  origin       TEXT    NOT NULL,
  cli_model_id TEXT    NOT NULL DEFAULT '',
  token_hash   BLOB    NOT NULL UNIQUE,
  role         TEXT    NOT NULL CHECK (role IN ('coord', 'worker', 'advisor')),
  last_seen    INTEGER, -- unix ms
  UNIQUE (run_id, step)
);

CREATE TABLE IF NOT EXISTS native_bindings (
  agent_id     INTEGER NOT NULL REFERENCES agents(id),
  cli          TEXT    NOT NULL,
  session      TEXT    NOT NULL,
  native_agent TEXT    NOT NULL,
  PRIMARY KEY (agent_id, cli)
);
CREATE INDEX IF NOT EXISTS native_binding_lookup ON native_bindings(session, native_agent);

CREATE TABLE IF NOT EXISTS messages (
  id         INTEGER PRIMARY KEY AUTOINCREMENT, -- keep replay cursors valid after purges
  run_id     INTEGER NOT NULL REFERENCES runs(id),
  from_agent INTEGER NOT NULL REFERENCES agents(id),
  to_agent   INTEGER REFERENCES agents(id),     -- NULL means all
  topic      TEXT    NOT NULL,
  body       TEXT    NOT NULL,
  reply_to   INTEGER REFERENCES messages(id) ON DELETE SET NULL,
  created_at INTEGER NOT NULL,                  -- unix ms
  expired    INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS messages_run_id ON messages(run_id, id);

CREATE TABLE IF NOT EXISTS deliveries (
  message_id   INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
  agent_id     INTEGER NOT NULL REFERENCES agents(id),
  delivered_at INTEGER NOT NULL, -- unix ms
  PRIMARY KEY (message_id, agent_id)
);
CREATE INDEX IF NOT EXISTS deliveries_agent_message ON deliveries(agent_id, message_id);

CREATE TABLE IF NOT EXISTS advise_jobs (
  id           INTEGER PRIMARY KEY,
  job_key      TEXT    NOT NULL UNIQUE,
  run_id       INTEGER REFERENCES runs(id),
  requester    INTEGER REFERENCES agents(id),
  model        TEXT    NOT NULL,
  cli_model_id TEXT    NOT NULL DEFAULT '',
  effort       TEXT    NOT NULL DEFAULT '',
  wrapper      TEXT    NOT NULL DEFAULT '',
  provider     TEXT    NOT NULL DEFAULT '',
  state        TEXT    NOT NULL CHECK (state IN ('queued', 'running', 'done', 'failed')),
  question     TEXT    NOT NULL,
  rationale    TEXT    NOT NULL DEFAULT '',
  evidence     TEXT    NOT NULL,
  answer       TEXT,
  error        TEXT,
  created_at   INTEGER NOT NULL, -- unix ms
  started_at   INTEGER,          -- unix ms
  finished_at  INTEGER,          -- unix ms
  worker_pid   INTEGER,
  note         TEXT    NOT NULL DEFAULT '' -- said with the answer
);
CREATE INDEX IF NOT EXISTS advise_jobs_limit ON advise_jobs(run_id, created_at);
CREATE INDEX IF NOT EXISTS advise_jobs_standalone ON advise_jobs(created_at) WHERE run_id IS NULL;

PRAGMA user_version = 1;

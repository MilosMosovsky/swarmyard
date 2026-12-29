-- Swarmyard Swarm. Applied to every database without raising user_version, so an
-- older Swarmyard can still open it. Times are unix ms.

CREATE TABLE IF NOT EXISTS swarms (
  run_id           INTEGER PRIMARY KEY REFERENCES runs(id),
  goal             TEXT    NOT NULL,
  project          TEXT    NOT NULL,
  plan_json        TEXT    NOT NULL,
  weekly_share     REAL    NOT NULL,
  search_path      TEXT    NOT NULL DEFAULT '',  -- PATH of whoever started it
  lead_cli         TEXT    NOT NULL DEFAULT '',
  lead_session     TEXT    NOT NULL DEFAULT '',
  snapshot_json    TEXT,                         -- NULL while it is set up and after the cleanup
  branch           TEXT    NOT NULL DEFAULT '',  -- of a swarm that edits
  tested           TEXT    NOT NULL DEFAULT '',  -- what the checks said about that branch
  state            TEXT    NOT NULL CHECK (state IN ('running', 'paused', 'done', 'failed', 'stopped')),
  stop_requested   INTEGER NOT NULL DEFAULT 0,
  why              TEXT    NOT NULL DEFAULT '',
  resume_at        INTEGER,
  awake_ms         INTEGER NOT NULL DEFAULT 0,
  starts           INTEGER NOT NULL DEFAULT 0,   -- engine starts since the last progress
  progress_at      INTEGER NOT NULL,
  usage_json       TEXT    NOT NULL DEFAULT '{}', -- windows of each provider at the start
  spent_json       TEXT    NOT NULL DEFAULT '{}', -- estimated weekly percent by provider
  change           INTEGER NOT NULL DEFAULT 1,   -- grows with everything a view shows
  result_path      TEXT    NOT NULL DEFAULT '',
  result_md        TEXT    NOT NULL DEFAULT '',
  started_at       INTEGER NOT NULL,
  finished_at      INTEGER,
  delivered_at     INTEGER,                      -- the starting session was told
  opened_at        INTEGER                       -- the user opened the result
);

CREATE TABLE IF NOT EXISTS swarm_tasks (
  id               INTEGER PRIMARY KEY,
  run_id           INTEGER NOT NULL REFERENCES swarms(run_id),
  step             TEXT    NOT NULL,
  round            INTEGER NOT NULL,
  item             TEXT    NOT NULL DEFAULT '',  -- a variant or the key of a list item
  item_json        TEXT    NOT NULL DEFAULT '',
  agent_id         INTEGER REFERENCES agents(id),
  state            TEXT    NOT NULL CHECK (state IN ('waiting', 'running', 'done', 'failed', 'skipped', 'conflict')),
  attempt          INTEGER NOT NULL DEFAULT 0,
  worktree         TEXT    NOT NULL DEFAULT '',
  commit_id        TEXT    NOT NULL DEFAULT '',  -- its changes; with an output while it runs, they wait for the merge
  conflicts        INTEGER NOT NULL DEFAULT 0,   -- how often they could not be merged
  left_out         TEXT    NOT NULL DEFAULT '[]', -- files it wrote that are not in the commit
  process_json     TEXT,                         -- process group of a running worker
  output           TEXT    NOT NULL DEFAULT '',
  error            TEXT    NOT NULL DEFAULT '',
  UNIQUE (run_id, step, round, item)
);

-- Swarms that start nothing new and pause once their running workers are done.
CREATE TABLE IF NOT EXISTS swarm_pauses (
  run_id INTEGER PRIMARY KEY REFERENCES swarms(run_id)
);

-- Tries that ran out of time. A task's last try did if its number is here.
CREATE TABLE IF NOT EXISTS swarm_timeouts (
  task_id INTEGER NOT NULL REFERENCES swarm_tasks(id) ON DELETE CASCADE,
  attempt INTEGER NOT NULL,
  PRIMARY KEY (task_id, attempt)
);

-- Swarms with steps that could start, but every agent of this Mac is at work.
CREATE TABLE IF NOT EXISTS swarm_queue (
  run_id INTEGER PRIMARY KEY REFERENCES swarms(run_id),
  wants  INTEGER NOT NULL,                       -- agents it could start now
  since  INTEGER NOT NULL,                       -- it got one, or began to wait
  seen   INTEGER NOT NULL                        -- its engine still waits
);

-- Effective limits at start, absent for swarms created by older versions.
CREATE TABLE IF NOT EXISTS swarm_limits (
  run_id           INTEGER PRIMARY KEY REFERENCES swarms(run_id) ON DELETE CASCADE,
  limits_json      TEXT NOT NULL
);

-- The check that runs on the merged result, while one does.
CREATE TABLE IF NOT EXISTS swarm_checks (
  run_id INTEGER PRIMARY KEY REFERENCES swarms(run_id),
  number INTEGER NOT NULL,                       -- from 1
  total  INTEGER NOT NULL
);

-- One observation per wall-clock minute, shared by every engine and the tray.
CREATE TABLE IF NOT EXISTS swarm_pressure (
  minute INTEGER PRIMARY KEY,                    -- Unix minutes, UTC
  running INTEGER NOT NULL,
  pending INTEGER NOT NULL,                      -- all unfinished steps still waiting
  queued INTEGER NOT NULL,                       -- subset ready for a slot
  capacity INTEGER NOT NULL
);

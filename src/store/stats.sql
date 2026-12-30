-- Every try to run an agent, with its reason, outcome and token counts, for
-- Stats and the live card. Applied to every database without raising
-- user_version, so an older Swarmyard can still open it. Times are unix ms.
-- No CHECK lists: an existing table would refuse a word that a later version
-- adds. Written only by src/stats/record.rs.

CREATE TABLE IF NOT EXISTS attempts (
  id           INTEGER PRIMARY KEY AUTOINCREMENT, -- never reused, so late tokens find no other row
  source       TEXT    NOT NULL,                  -- swarm, exec, native or advice; plan until one starts it
  run_id       INTEGER,
  agent_id     INTEGER,                           -- for advice, the agent that asked
  advice_id    INTEGER UNIQUE REFERENCES advise_jobs(id) ON DELETE CASCADE,
  number       INTEGER NOT NULL,                  -- shown as "Try 2", not a key
  kind         TEXT    NOT NULL,
  difficulty   TEXT    NOT NULL,
  provider     TEXT    NOT NULL,
  model        TEXT    NOT NULL,                  -- its name in the config
  cli_model_id TEXT    NOT NULL,
  effort       TEXT    NOT NULL,
  why_json     TEXT    NOT NULL,                  -- `Why` of src/pace/why.rs
  chosen_at    INTEGER NOT NULL,
  started_at   INTEGER,                           -- only once a worker really started
  ended_at     INTEGER,
  outcome      TEXT,                              -- NULL while open
  tokens       TEXT    NOT NULL DEFAULT 'unknown', -- unknown, partial or complete
  tokens_at    INTEGER                            -- the last save
);
CREATE INDEX IF NOT EXISTS attempts_period ON attempts(COALESCE(started_at, chosen_at));
CREATE INDEX IF NOT EXISTS attempts_agent ON attempts(agent_id);
CREATE INDEX IF NOT EXISTS attempts_run ON attempts(run_id);

-- No token is in two of the five counts.
CREATE TABLE IF NOT EXISTS attempt_tokens (
  attempt_id       INTEGER NOT NULL REFERENCES attempts(id) ON DELETE CASCADE,
  model_id         TEXT    NOT NULL,
  input            INTEGER NOT NULL, -- without cached input
  cache_read       INTEGER NOT NULL,
  cache_write      INTEGER NOT NULL, -- kept for less than one hour
  cache_write_long INTEGER NOT NULL, -- kept for one hour or more
  output           INTEGER NOT NULL, -- with reasoning
  largest_prompt   INTEGER,          -- of one request, cached tokens included; NULL when not known
  PRIMARY KEY (attempt_id, model_id)
);

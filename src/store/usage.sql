-- Records of the tool calls of Swarmyard's own MCP server. Applied to every
-- database without raising user_version, so an older Swarmyard can still open
-- it. Times are unix ms. What was asked and answered is in `call_texts`, only
-- while the user keeps texts (`usage.text`), and never a token.

CREATE TABLE IF NOT EXISTS tool_calls (
  id          INTEGER PRIMARY KEY,
  at          INTEGER NOT NULL,
  tool        TEXT    NOT NULL,
  cli         TEXT    NOT NULL DEFAULT '',  -- claude, codex or antigravity, else empty
  project     TEXT    NOT NULL DEFAULT '',  -- folder of the session
  run_id      INTEGER,                      -- run or swarm of the call
  ok          INTEGER NOT NULL,
  error_kind  TEXT    NOT NULL DEFAULT '',  -- a word from a fixed list
  duration_ms INTEGER NOT NULL DEFAULT 0,
  op          TEXT    NOT NULL DEFAULT ''   -- config_change: which kind of change
);
CREATE INDEX IF NOT EXISTS tool_calls_at ON tool_calls(at);

-- What `plan` chose for each step of a call.
CREATE TABLE IF NOT EXISTS tool_call_picks (
  call_id    INTEGER NOT NULL REFERENCES tool_calls(id) ON DELETE CASCADE,
  kind       TEXT    NOT NULL,
  difficulty TEXT    NOT NULL,
  model      TEXT    NOT NULL,
  provider   TEXT    NOT NULL
);
CREATE INDEX IF NOT EXISTS tool_call_picks_call ON tool_call_picks(call_id);

-- The subscription each provider last named, such as `pro`.
CREATE TABLE IF NOT EXISTS provider_plans (
  provider TEXT PRIMARY KEY,
  plan     TEXT NOT NULL
);

-- What a call asked and answered, as JSON, without tokens. Only while the user
-- keeps texts.
CREATE TABLE IF NOT EXISTS call_texts (
  call_id  INTEGER PRIMARY KEY REFERENCES tool_calls(id) ON DELETE CASCADE,
  request  TEXT NOT NULL DEFAULT '',
  answer   TEXT NOT NULL DEFAULT '',
  error    TEXT NOT NULL DEFAULT ''
);

-- Task kinds a call named that the config did not have.
CREATE TABLE IF NOT EXISTS call_unknown_kinds (
  call_id INTEGER NOT NULL REFERENCES tool_calls(id) ON DELETE CASCADE,
  kind    TEXT    NOT NULL
);
CREATE INDEX IF NOT EXISTS call_unknown_kinds_call ON call_unknown_kinds(call_id);

-- Whose usage a reading is, as a hash. Without a row nobody knows.
CREATE TABLE IF NOT EXISTS reading_logins (
  reading_id INTEGER PRIMARY KEY REFERENCES readings(id) ON DELETE CASCADE,
  login      TEXT    NOT NULL
);

-- The subscription named by one reading, so a plan never bleeds across logins.
CREATE TABLE IF NOT EXISTS reading_plans (
  reading_id INTEGER PRIMARY KEY REFERENCES readings(id) ON DELETE CASCADE,
  plan       TEXT    NOT NULL
);

-- One row per refused account request. Never store account or request details.
-- A NULL retry_after_s means the server supplied no usable wait.
CREATE TABLE IF NOT EXISTS usage_refusals (
  provider      TEXT NOT NULL,
  at            INTEGER NOT NULL,
  source        TEXT NOT NULL,
  retry_after_s INTEGER,
  retry_at      INTEGER NOT NULL,
  request_limit INTEGER,
  requests_remaining INTEGER,
  requests_reset INTEGER
);

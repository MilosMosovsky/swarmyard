-- Records of the tool calls of Swarmyard's own MCP server. Applied to every
-- database without raising user_version, so an older Swarmyard can still open
-- it. Times are unix ms. Never what was asked or answered: no arguments, no
-- prompts, no results, no error texts.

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

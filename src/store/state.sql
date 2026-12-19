-- What the app remembers between starts: the mode that is on for now and what
-- it last told the user. Applied to every database without raising
-- user_version, so an older Swarmyard can still open it.

CREATE TABLE IF NOT EXISTS app_state (
  key   TEXT PRIMARY KEY,
  value TEXT NOT NULL -- JSON
);

-- What each agent of a run does and when it was at work, for the app's live
-- card. Applied to every database without raising user_version, so an older
-- Swarmyard can still open it. Times are unix ms.

CREATE TABLE IF NOT EXISTS agent_work (
  agent_id   INTEGER PRIMARY KEY REFERENCES agents(id),
  title      TEXT    NOT NULL DEFAULT '', -- what it does, in a few words
  effort     TEXT    NOT NULL DEFAULT '',
  began_at   INTEGER,                     -- NULL until it joins
  ended_at   INTEGER,                     -- NULL while it works, and when nobody can tell
  ok         INTEGER
);

-- What a run or swarm is called and which project it is for, as its starter said.
CREATE TABLE IF NOT EXISTS run_task (
  run_id     INTEGER PRIMARY KEY REFERENCES runs(id),
  project    TEXT    NOT NULL,            -- absolute path of the project folder
  name       TEXT    NOT NULL
);
CREATE INDEX IF NOT EXISTS run_task_name ON run_task(project, name);

-- Agents that were started one by one for the same job, which the card shows as one.
CREATE TABLE IF NOT EXISTS agent_groups (
  run_id     INTEGER PRIMARY KEY REFERENCES runs(id),
  starter    TEXT    NOT NULL,            -- the tools server of the session that started it
  name       TEXT    NOT NULL
);
CREATE INDEX IF NOT EXISTS agent_groups_job ON agent_groups(starter, name);

-- The card reads every second, so it finds open runs without looking at all of them.
CREATE INDEX IF NOT EXISTS runs_closed ON runs(closed_at);

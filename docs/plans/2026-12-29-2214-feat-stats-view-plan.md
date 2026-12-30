---
title: Stats View - Plan
type: feat
date: 2026-12-29
artifact_contract: ce-unified-plan/v1
product_contract_source: ce-plan-bootstrap
execution: code
---

# Stats View - Plan

## Goal Capsule

- **Objective:** A Swarmyard user can see in the app how much work ran, how close each provider is to its limits, which tokens were used, whether model choices were worth it, and why a run went to its provider.
- **Means:** One local record per attempt, read by a new Stats tab and by the live card (KTD1, KTD10).
- **Authority:** Requirements win on behavior, KTDs on mechanism. The repository's `CONTRIBUTING.md` applies to both.
- **Execution profile:** One pull request with a commit per unit. Units with separate files can be built in parallel.
- **Stop conditions:** Stop and ask if a unit would change which model a step gets, raise `user_version`, store prompt or answer text, or send data off the computer.
- **Shipping:** The coordinator opens the pull request. Merging with a new version number publishes a release, so the maintainer decides that.

---

## Product Contract

### Summary

A Stats tab shows running and waiting agents, provider limits and pace, tokens, and an estimate against one comparison model. Every run explains why it went to its provider. The live card shows the tokens of each swarm. All data stays on this computer.

### Problem Frame

Swarmyard starts hundreds of agents a day over several subscriptions. The app shows the current state but not the history. When a provider the user did not expect gets work, only the database and the source explain it. Token use of workers is not recorded at all, because workers keep no session logs.

### Key Decisions

- **One comparison model that the user picks, Opus at first** (session-settled: user-approved — chosen over the model of the session that asked: easier to understand, and it can change without losing history). Governs R7, R8.
- **"Worth X tokens", never money** (session-settled: user-approved — chosen over a price: subscriptions are not billed per token). Governs R8.
- **Token history starts with this version** (session-settled: user-approved — chosen over filling in old runs: their counts were never saved). Governs R10.
- **The reason of each run is in scope** (session-settled: user-approved — chosen over the ticket's scope alone: it answers the question that started this work). Governs R9.

### Requirements

**View**

- R1. Stats offers four periods: last hour by minute, last day by hour, last 7 days and last 30 days by day, in local time.
- R2. A graph shows running agents and agents that wait for a free slot, for swarms and `agent_run`, with the slot limit. It says that it is sampled once a minute and leaves out planned, native and advisor runs.
- R3. A graph per provider shows its main long quota against the pace line, with one line per account. A note names the highest 5-hour use in the period.
- R4. Tokens are shown by provider and model, with input, cached and output apart.
- R5. A run counts in the period in which it started, in every section except the sampled graphs.
- R6. Missing data is a gap or a named absence, never zero. A provider without counts is named, and so is a period that reaches beyond the retention time.

**Comparison**

- R7. The user picks the comparison model in Stats, and the choice survives a restart.
- R8. Saved, extra and net are shown as tokens of that model and marked as an estimate. The unit is input tokens of that model, so one run's number never depends on other runs. The estimate covers finished runs whose every model has complete counts and a known price. Stats also shows how many runs and known tokens it leaves out.

**Runs and live card**

- R9. Each run shows one short reason for its provider and, when opened, the providers that were passed over and why. Rows name their swarm or job and step, can be filtered by provider, and earlier runs can be loaded.
- R10. Token counts are saved per attempt and model. A second try, a restart, a resume or a repeated save never counts tokens twice or loses spent ones.
- R11. The live card shows the tokens of each swarm or group, including failed and repeated attempts. It says when the number is incomplete, still to come or not available.

**Data**

- R12. Only counts, times, identifiers and typed reasons are stored.
- R13. The existing switch, retention, clear and export for usage records cover the new data. Quota readings keep their own rules, and Stats says so.
- R14. Routing decisions do not change.
- R15. Older app and command versions can still open the database, and a missing Stats table never fails a run, a report or an export.

### Acceptance Examples

- AE1. **Covers R9.** Claude has priority and a checker verifies Claude's finding. When it runs on Gemini, its reason says that it checks Claude's findings.
- AE2. **Covers R10, R11.** A Claude worker times out after 40K input tokens and the second try completes with 100K tokens. The swarm shows 140K tokens as "at least", because the first count is partial.
- AE3. **Covers R6.** A Codex worker is stopped. Stats names the run as uncounted and adds no zero.
- AE4. **Covers R8.** One run each on Sol, Opus and Astra uses 100K input, 900K cached and 20K output tokens. Against Opus this gives 122,500 input tokens saved, 245,000 extra and a net extra of 122,500. Adding more Opus runs changes none of the three.
- AE5. **Covers R8.** A run is rejected because its answer has the wrong form. Its tokens count under Tokens but not in the comparison.
- AE6. **Covers R13.** Usage records are cleared while a worker runs. Its late counts do not appear on any later run.

### Success Criteria

- For one real swarm, the numbers in Stats match the counts in the output of its workers.
- On a day with 300 runs, a user finds one run that went to an unexpected provider and reads the reason without leaving the app.

### Scope Boundaries

- No advice about cheaper subscriptions, no web dashboard and no analytics service.
- No change to routing, priorities or limits.
- No filling in of runs from before this version.
- Considered and not built: price history with start dates. The one known change concerns a count that `agy` does not report. Revisit when a price changes for a counted kind.
- Considered and not built: keeping the highest value of each minute in `swarm_pressure`. The slot advice uses the same table and would change. Revisit when short bursts matter to users.
- Considered and not built: a wide layout for Stats. Revisit when users ask for more detail than 408 px holds.

---

## Planning Contract

### Key Technical Decisions

- KTD1. **One `attempts` table holds swarm, `agent_run`, planned and advisor runs, with `attempt_tokens` beside it.** Separate tables per kind would need the same totals in several queries. Answers of `agent_pick` and of plans without a run are not stored.
- KTD2. **`attempts.id` uses `AUTOINCREMENT`.** With a plain key, SQLite can reuse an id after a clear, and late tokens would land on another run.
- KTD3. **A token save replaces all rows of its attempt inside a savepoint.** Live and final output can name a model differently, so an upsert per model could keep both. Without the savepoint, a failed insert after the delete commits the loss. Partial never replaces complete.
- KTD4. **Tokens and outcome are written at different moments.** Tokens are saved as soon as the worker ends. The outcome is written with the existing task transition, because a finished answer can still fail its form check or its merge.
- KTD5. **`started_at` is set only after a worker really started.** The time that assigns a row to a period is `started_at`, else `chosen_at`, because neither moves. Retention uses the same time. Planned and refused rows are not runs. A failure before the start that costs a try is shown as "failed before start".
- KTD6. **Workers offer their counts through a method with a default on `RunningWorker`.** Counts then survive timeout, stop and failure, which the end value drops today. The reader takes counts from drained output even when it ignores the answer, and publishes them before it signals the end. The engine collects them on every way out, and keeps the last partial counts if the worker does not end in time.
- KTD7. **The engine saves live counts for all changed workers in one short transaction, at most every 5 seconds.** Every `agent_run` has its own engine process, so 20 of them can write at once.
- KTD8. **`Why` is a typed value built where the choice is made and carried on `Assignment`.** It is made of closed enums, numbers and times, without free text. It separates the user's priority from a configured first choice, and a fast model from tie rotation. Providers ruled out before the choice are carried along as typed exclusions: from `src/swarm/budget.rs` and `preferred` per task, and from the advisor's candidate filter. Working them out again later could give another answer.
- KTD9. **`src/stats/record.rs` is the only writer, and it never returns an error to routing or running code.** Live saves wait at most 250 ms for a lock. Hooks save in the same write as the live card, which waits up to 400 ms, as before Stats. When SQLite ends the caller's whole transaction, as on a full disk, that transaction fails like after any other failed write. The chosen comparison model is saved in `app_state` through the same file.
- KTD10. **The agents graph reads only `swarm_pressure`, and the limits graph takes used share and pace line of one account from the same reading with the pace functions of `src/pace/mod.rs`.** A second way to count agents or measure pace would give a second truth. Accounts are not pooled in the graph, because a pooled reading has no single used share. A bucket whose readings all failed, readings missing for longer than the provider's stale time, or a known login change breaks the line. A failed reading beside a good one in the same bucket does not, because many readings fail and the next one works. A bucket longer than a minute shows the peak of running and of waiting agents, with its highest slot limit.
- KTD11. **The comparison divides price differences by the input price of the comparison model.** A rate per run can flip the sign of the net. A blended rate per period lets unrelated runs change the result.
- KTD12. **Prices live in `config/prices.json` with one date and are matched by exact model ID, after the effort suffix of an `agy` model is removed.** The file lists the full IDs that the CLIs report, not only aliases. An unknown ID is named as "no price". Cache writes without a listed price count as ordinary input. Models that cost more from a prompt length on list that length and the higher prices. If the largest prompt of a run is over it, the higher prices apply to all tokens of that model in the run. This can overstate what the model cost, but never what a smaller model saved. The comparison model follows the same rule with its own limit. That can overstate a saving, but only against a model that has such a limit, which Opus does not. If the largest prompt is unknown and the whole input is over the limit, base prices apply and the report counts the run as one that may cost more.
- KTD13. **A report reads everything inside one read transaction, through a new reader in `src/store/mod.rs` that always rolls back.** `Store::view` starts none, so sections could disagree. A hand-written `BEGIN` could return an open transaction to the pool.
- KTD14. **Every stored model ID is bounded in length and characters.** A local model's ID can be a file path, so it is replaced by the model's name in the config.
- KTD15. **Each way of running owns the life of its own rows.** The engine owns swarm rows, `exec` owns its row by ID from the spawn to the exit, advisor jobs own theirs, and hooks touch only native rows. Hooks also fire inside workers that Swarmyard started, and would end or reopen the wrong row.
- KTD16. **Cache writes are counted in two kinds, short and long.** In the captured Claude runs, every write was the one-hour kind, which costs 2 times the input price instead of 1.25 times.

### High-Level Technical Design

```mermaid
flowchart TB
  Choice[Routing choice] -->|Why| Record[stats/record.rs]
  Worker[Worker output] -->|counts| Engine[Swarm engine]
  Engine --> Record
  Exec[exec, planned and advisor runs] --> Record
  Record --> DB[(attempts and attempt_tokens)]
  Pressure[(swarm_pressure)] --> Report[stats/report.rs]
  Readings[(readings and windows)] --> Report
  DB --> Report
  Prices[config/prices.json] --> Report
  Report --> Tab[Stats tab]
  DB --> Card[Live card]
```

```mermaid
stateDiagram-v2
  [*] --> chosen
  chosen --> refused: worker did not start
  chosen --> failed: failed before start, costs a try
  chosen --> running: worker started
  running --> done: answer and changes accepted
  running --> failed: error, wrong form or conflict
  running --> timed_out
  running --> stopped
  running --> interrupted: engine died
  done --> running: native agent resumed
```

**Tables**

| `attempts` | Meaning |
|---|---|
| `id` | Key, never reused |
| `source` | `swarm`, `exec`, `native` or `advice`; `plan` until one of them starts it |
| `run_id`, `agent_id` | Owner; for advice, the asking agent |
| `advice_id` | Unique, cascades with `advise_jobs` |
| `number` | Shown as "Try 2"; not a key |
| `kind`, `difficulty`, `provider`, `model`, `cli_model_id`, `effort` | What was chosen |
| `why_json` | Typed reason |
| `chosen_at`, `started_at`, `ended_at` | Unix ms |
| `outcome` | Empty while open, else a state above |
| `tokens`, `tokens_at` | `unknown`, `partial` or `complete`, and the last save |

| `attempt_tokens` | Meaning |
|---|---|
| `attempt_id`, `model_id` | Key; cascades with the attempt |
| `input` | Uncached input only |
| `cache_read`, `cache_write`, `cache_write_long`, `output` | Output includes reasoning; long writes are kept for one hour or more |
| `largest_prompt` | The most input of one request: uncached, cache reads and all cache writes. Empty when unknown, never 0 |

Indexes cover the period time of KTD5, `agent_id` and `run_id`. The tables carry no `CHECK` lists, because an existing table would refuse a word that a later version adds.

**Counts per provider**

| CLI | During the run | At the end |
|---|---|---|
| Claude | Message usage, once per message ID; partial, its output count is far too low | Sum of `modelUsage`, long writes from `usage`; complete |
| Codex | None | `turn.completed` usage, cached taken out of input |
| `agy` | Sum of step usage; partial | Result usage; complete |
| Grok | None | `_meta.usage` if sent; the flat fields of the recorded runs are partial, so such runs are not compared |
| OpenCode | None | Last step only; always partial, all zeros are unknown |

The largest prompt comes from the message usage of Claude and the step usage of `agy`. It is known only if the requests that the result holds beyond those are together not larger. Codex, Grok and OpenCode do not report single requests, so it stays empty.

**Measured on 29 December 2026** with Claude Code 2.1.358, Codex 0.180.0 and `agy` 1.6.5, one finished and one stopped run each:

- Claude repeats a message's usage. Its result covers the whole run, and the listed prices reproduce its reported cost exactly.
- Codex input includes cached tokens. A stopped run reports nothing.
- `agy` steps add up to the result, and output includes thinking.

**Comparison:** for a token row, `v(x)` is its five counts times the five prices of model `x`, the higher ones after a long prompt (KTD12). Saved is the sum of the positive differences `v(comparison) - v(ran)`, divided by the base input price of the comparison model. Extra is the same the other way round, and net is saved minus extra.

### Assumptions

- Whole-run totals cannot show which tokens belong to a request over a long-prompt limit, so one such request prices the whole row higher. For runs that do not tell their largest prompt, the info text says for how many a higher price may apply.
- Pace lines in the past use today's reserve, because older settings were not saved.
- Prices were read from the providers' pages on 29 December 2026.

### Risks & Dependencies

- **CLI output can change with an update.** A run without the expected fields becomes uncounted, never zero.
- **Lock waits with many workers.** U6 measures 20 engines at once.
- **An 0.8.5 engine or advisor can work on the same database.** Its runs have no rows. Open rows whose job has ended elsewhere are shown as ended and uncounted.
- **Four tabs in a 408 px window.** U10 checks the real app window with badge and dot.

---

## Implementation Units

| Unit | Title | Files | Depends on |
|---|---|---|---|
| U1 | Real output samples | `tests/fixtures/runner/usage/` | - |
| U2 | Tables, types and recorder | `src/store/`, `src/stats/`, `src/pace/why.rs`, `src/usage.rs` | U1 |
| U3 | Typed reasons | `src/pace/select.rs`, `src/swarm/budget.rs` | U2 |
| U4 | Token readers | `src/runner/` | U1, U2 |
| U5 | Planned, native and advisor runs | `src/server/`, `src/advisor/`, `src/hub/`, `src/live.rs`, `src/cli/` | U3, U4 |
| U6 | Engine | `src/swarm/` | U3, U4 |
| U7 | Prices and comparison | `config/prices.json`, `src/stats/` | U2 |
| U8 | Report | `src/stats/report.rs`, `src/pace/mod.rs` | U2, U7 |
| U9 | Live card | `src/live.rs`, `desktop/` | U5, U6 |
| U10 | Stats tab | `desktop/` | U8, U9 |
| U11 | Docs and real check | `docs/`, `CHANGELOG.md`, `SECURITY.md` | all |

### U1. Real output samples

- **Goal:** Know the exact usage fields each installed CLI sends.
- **Requirements:** R6, R10
- **Dependencies:** none
- **Files:** `tests/fixtures/runner/usage/*.jsonl`
- **Approach:** Capture at the point where the worker reads the CLI's output, because `exec` does not pass streams through. Keep only event types, IDs replaced by invented ones, model IDs and counts. Replace all text, paths and arguments. Grok and OpenCode keep their existing fixtures and are marked as not measured.
- **Test expectation:** none -- the samples are the input of U4's tests.
- **Verification:** No sample contains a prompt, answer, path, account or real ID.

### U2. Tables, types and recorder

- **Goal:** Store attempts and tokens safely, under the existing record controls.
- **Requirements:** R7, R10, R12, R13, R15
- **Dependencies:** U1
- **Files:** `src/store/stats.sql`, `src/store/mod.rs`, `src/stats/mod.rs`, `src/stats/record.rs`, `src/runner/tokens.rs`, `src/runner/mod.rs`, `src/pace/why.rs`, `src/pace/mod.rs`, `src/pace/select.rs`, `src/config.rs`, `src/lib.rs`, `src/usage.rs`, `src/usage/export.rs`, `src/cli/usage.rs`, and the `Assignment` constructors in `src/server/mod.rs`, `src/advisor/jobs.rs` and `src/runner/advisor.rs`
- **Approach:** Follow KTD1 to KTD5, KTD9 and KTD13 to KTD16. Define `Why`, `Tokens` and the recorder functions that U3 to U6 call, so those units share finished types. With recording off, no new row is written and open rows are still finished.
- **Patterns to follow:** `src/store/usage.sql` and `ensure_added_schema` for tables; `src/swarm/pressure.rs` for retention.
- **Test scenarios:**
  - An existing database without the tables gains them, and `user_version` stays 1.
  - A database opened with `open_existing` without the tables: every recorder call and the export succeed.
  - Deleting an old `advise_jobs` row removes its attempt and tokens.
  - A clear followed by a new attempt and a late save for the old one leaves the new one without tokens. Covers AE6.
  - A failing insert during a token save keeps the previous counts.
  - A partial save after a complete one changes nothing.
  - A model ID with spaces, a slash or 500 characters is not stored as given.
  - A locked database delays a live save by at most 250 ms, and the caller goes on.
  - A planned row that never started is removed after the retention time.
  - A reader that fails inside the read transaction leaves the next reader usable.
  - Recording off: no new row, and an open row can still end.
- **Verification:** Clear, retention and export cover both tables.

### U3. Typed reasons

- **Goal:** Every assignment carries a true `Why`.
- **Requirements:** R9, R14
- **Dependencies:** U2
- **Files:** `src/pace/select.rs`, `src/swarm/budget.rs`, `src/swarm/plan.rs`, `src/server/plan.rs`, `src/advisor/request.rs`, `src/server/advisor.rs`, tests in the same files
- **Approach:** Build the cause at each return of `pick` and inside `next_eligible`, per KTD8. Use `priority::raised` to recognise the user's priority. `Budget::standing` gives a typed exclusion for each of its branches. Carry a named provider, "cheapest", an active mode, the chooser's result and the advisor's filters. Leave the English `reason` text unchanged.
- **Test scenarios:**
  - All existing routing tests pass without changes.
  - Priority on Claude and a win by Claude gives the priority cause; a win by another provider does not.
  - A configured first choice gives its own cause.
  - Two models within the speed tie: the second turn gives tie rotation.
  - A step with one option never names the chooser.
  - Provider at its limit, only reserve left, 5-hour window at 70%, swarm share used, cannot edit, unread usage and all ahead of pace each give their own reason.
  - A request for Codex alone says that it was asked for.
  - An advisor that skipped the caller's company says so, also after the fallback.
- **Verification:** No test had to change its expected model.

### U4. Token readers

- **Goal:** Turn each CLI's output into the five counts.
- **Requirements:** R6, R10
- **Dependencies:** U1, U2
- **Files:** `src/runner/tokens.rs`, `src/runner/worker.rs`, `src/runner/acp.rs`
- **Approach:** Extend `Reader` and the ACP session per the table above and KTD6. Read counts also from error results and from output that arrives after a timeout or stop.
- **Test scenarios:**
  - Each U1 sample gives its expected counts.
  - A Claude message repeated three times counts once.
  - A Claude result with two models gives two rows.
  - A Claude worker cut off after two messages keeps partial counts.
  - A usage event that is still buffered at a timeout is counted.
  - A stopped Codex worker gives no counts. Covers AE3.
  - A Grok session with two prompts adds both.
  - OpenCode zeros are unknown.
- **Verification:** Existing worker tests pass unchanged.

### U5. Planned, native and advisor runs

- **Goal:** Record runs that are not swarm tasks.
- **Requirements:** R9, R10, R14
- **Dependencies:** U3, U4
- **Files:** `src/server/plan.rs`, `src/server/advisor.rs`, `src/advisor/request.rs`, `src/advisor/jobs.rs`, `src/hub/mod.rs`, `src/live.rs`, `src/push.rs`, `src/runner/mod.rs`, `src/runner/agy.rs`, `src/runner/advisor.rs`, `src/cli/exec.rs`, `src/cli/advisor.rs`
- **Approach:** Follow KTD15. Create the row with the plan or advice. Hooks start, end and reopen native rows only, and closing a run ends open native rows. `exec` starts its row after the spawn and keeps its ID until the end. A second `exec` opens a new row with `create_again`, which copies only the kind, difficulty and reason from the agent's earlier row, because the step was chosen once. Without an earlier row, as after a clear, kind and difficulty stay empty and the reason is not recorded. Codex advice gets `--json`; its answer still comes from the output file. Native rows without activity end as interrupted by the staleness rule of `src/live.rs`.
- **Test scenarios:**
  - A planned step that never starts is no run.
  - Joining twice starts once.
  - A native agent that ends, resumes and ends again is one row with the last end.
  - Closing a run ends its open native rows.
  - A Stop hook inside an `exec` or swarm worker changes no row.
  - A second `exec` gives a second row and leaves the first unchanged.
  - Finished, failed, lost and timed-out advice each end correctly.
  - The output that `exec` passes to its caller is byte for byte the same as before.
- **Verification:** Native agents show as uncounted, never as zero.

### U6. Engine

- **Goal:** Record every swarm and `agent_run` attempt with its reason, counts and outcome.
- **Requirements:** R9, R10, R14
- **Dependencies:** U3, U4
- **Files:** `src/swarm/engine.rs`, `src/swarm/store.rs`, `src/swarm/hold.rs`, `src/swarm/tests.rs`, `src/swarm/tests/`
- **Approach:**
  1. Write the row with `begin_attempt`, and set its start after the worker started.
  2. Add the task's typed exclusions from U3, and the finder, the provider that failed and one that did not start.
  3. Save live counts per KTD7 and final counts before the answer is checked, also for stopped and overdue workers.
  4. Set the outcome with the task transition, including merge conflicts and recovery after a kill.
- **Test scenarios:**
  - Covers AE1. A check of Claude's finding with priority on Claude names the finder.
  - Covers AE2. A timeout and a second try give two rows, and both token sums stay.
  - Covers AE5. An answer in the wrong form ends as failed and keeps its tokens.
  - A merge conflict ends the attempt as failed, and the redo is a new row.
  - A refused start that is taken back is no run and costs no try. A failed preparation and a local start failure still cost one, as today.
  - A worker that answers and then fails its form check is failed, whatever a hook reported before.
  - Two tasks of one group keep different reasons.
  - Stop and resume, and a killed engine, keep saved counts and open a new row.
  - A database error while recording does not change the swarm's result.
- **Verification:** With 20 engines at once, no engine turn or hook waits longer than 250 ms for Stats.

### U7. Prices and comparison

- **Goal:** Compute saved, extra and net honestly.
- **Requirements:** R7, R8
- **Dependencies:** U2
- **Files:** `config/prices.json`, `src/stats/prices.rs`, `src/stats/compare.rs`
- **Approach:** Follow KTD11 and KTD12. A test keeps prices and default models together, so a new default model without a price fails it.
- **Test scenarios:**
  - Covers AE4 with exact numbers.
  - One mostly cached Haiku run and one output-heavy Astra run keep the sign of the real difference.
  - Five more Opus runs change none of the three numbers.
  - A run with one priced and one unpriced model is left out once, as a whole.
  - `gemini-helium-medium` uses the price of `gemini-helium`.
  - The captured Haiku run costs what Claude reported.
  - A Haiku run whose largest prompt is 100,000 tokens has base prices, and one token more gives the higher ones.
  - A Codex run whose whole input is over the limit has base prices and is counted as one that may cost more.
  - An unknown largest prompt with a whole input under the limit is not counted so.
  - A Claude result with unseen requests that could hold a larger prompt leaves the largest prompt unknown.
  - Only the comparison model ran: saved, extra and net are 0.
  - Nothing comparable gives no result, not 0.
  - An unknown model ID is left out and named.
  - A dated model ID that is not listed is not matched to a similar one.
- **Verification:** No currency appears in any type that the app receives.

### U8. Report

- **Goal:** Answer one period with one consistent report.
- **Requirements:** R1 to R9, R15
- **Dependencies:** U2, U7
- **Files:** `src/stats/report.rs`, `src/pace/mod.rs`, `src/swarm/pressure.rs`, `src/store/mod.rs`
- **Approach:** Follow KTD5, KTD10 and KTD13. Read readings, windows and logins with one joined query for each provider. Return the newest runs by period time and ID, as many pages as are open, in the same snapshot as the report and with an optional provider. Take swarm, job and step names from their own tables when reading.
- **Test scenarios:**
  - Days of 23 and 25 hours give one bucket each.
  - A minute without a sample is a gap, and a sampled 0 is 0.
  - A quota reset inside a bucket is marked, and a login change breaks the line.
  - Two accounts with different resets give two lines without jumps.
  - A failed reading between two good ones leaves a gap when its bucket has no good one.
  - A day with 25 percent failed readings stays one line in the 7-day view.
  - An open row whose swarm has ended is shown as ended and uncounted.
  - Retention of 7 days: the 30-day view names the boundary.
  - Failed runs count in Tokens and in the left-out numbers of the comparison.
  - 120 runs with equal start times appear once each over three pages.
  - Missing tables give a report with agents and limits only.
- **Verification:** The totals of buckets, models and compared plus left-out runs agree.

### U9. Live card

- **Goal:** Show the tokens of each swarm or group while it works.
- **Requirements:** R11
- **Dependencies:** U5, U6
- **Files:** `src/live.rs`, `src/stats/so_far.rs`, `desktop/src/live.rs`, `desktop/dist/live.js`, `desktop/dist/dock.js`, `desktop/dist/projects.js`, `desktop/dist/shared.js`
- **Approach:** Sum all attempts of every run in the group before failed or replaced ones are hidden from the card. Show the number, "at least" the number, "Counted at end", or nothing when no count can come.
  - An open native row, and an open Codex row of `exec`, promise no count: native agents never have one, and Codex has one only if the caller passed `--json`, which the row does not say. A count that comes is shown.
  - Advice that a worker asked for counts for the swarm of that worker.
  - A swarm or planned run that is started again under the same name in the same project keeps the tokens of the earlier ones, also when they are no longer on the card. The pause that starts a new job of `agent_run` also starts a new number here. Runs that began more than a day before the last start are not added, because the card reads every second and a name can have a long history.
  - A number is exact only when the group has ended and the tries that are counted in full are as many as the tries that were made. The engine counts those of a swarm and `advise_jobs` holds the advice. Nobody counts the tries of a planned step, so the number of a planned run always says "at least".
- **Test scenarios:**
  - Covers AE2. A hidden failed run still adds its tokens.
  - A swarm with only a running Codex worker shows "Counted at end".
  - A group of three jobs adds up, also when a planned run was started again.
  - Recording off, or only a stopped Codex worker: no number and no promise of one.
- **Verification:** The number grows without reopening the card.

### U10. Stats tab

- **Goal:** Make the report readable at a glance.
- **Requirements:** R1 to R9
- **Dependencies:** U8, U9
- **Files:** `desktop/src/stats_view.rs`, `desktop/src/commands.rs`, `desktop/src/main.rs`, `desktop/src/popup.rs`, `desktop/build.rs`, `desktop/capabilities/popup.json`, `desktop/dist/stats.js`, `desktop/dist/stats.css`, `desktop/dist/index.html`, `desktop/dist/popup.js`, `desktop/dist/popup.css`, `scripts/check-stats.py`
- **Approach:** Add Stats as the last tab. Order: period, comparison, agents, limits, tokens, runs. Reuse the existing SVG, dialog, history and theme parts. `render()` and `editPage()` treat an unknown tab as Config, so both need a Stats branch. So do `outdated()`, `popupHidden()` and the Escape key, which first closes an opened run.
- **Execution note:** Judge it from screenshots in both themes, light and dark, and in the real app.
- **Test scenarios:**
  - Every command the page calls is allowed for the popup window.
  - Empty, partial, recording off and failed states each say what is missing.
  - Gaps break the line, and a single point is visible.
  - Period, model picker and run rows work by keyboard and keep focus through a refresh.
  - Four tabs stay on one line with badge and dot.
  - "Show earlier runs" adds rows without repeating any.
  - The chosen comparison model is still chosen after a restart, and an unknown stored one falls back to Opus.
  - A provider filter keeps working with "Show earlier runs".
- **Verification:** With 300 runs in a day, a reader finds one unexpected run and its reason.

### U11. Docs and real check

- **Goal:** Prove the numbers and tell users what is stored.
- **Requirements:** R6, R12, R13
- **Dependencies:** all
- **Files:** `docs/configuration.md`, `docs/reference.md`, `SECURITY.md`, `CHANGELOG.md`, `.claude/skills/update-models/SKILL.md`
- **Approach:** Say which runs have no counts: native agents, Codex through `exec` without `--json`, Claude through `exec` with text output, and stopped Codex runs. Add prices to the model update steps.
- **Test expectation:** none -- documentation; the check below is manual.
- **Verification:** One real swarm with at least two providers matches the workers' own counts by hand.

---

## Verification Contract

- `cargo test`, `cargo clippy --all-targets` and `cargo fmt --check` pass for the workspace, including the desktop crate.
- `scripts/check-usage.py` and `scripts/check-stats.py` pass.
- No existing routing test changes its expected model (R14).
- A database from version 0.8.5 opens in the new build, and the 0.8.5 command opens it again afterwards (R15).
- The built app shows Stats with real data in both themes, light and dark.
- Two providers that did not write the code review the full change.

## Definition of Done

- R1 to R15 hold, and AE1 to AE6 have tests.
- U11's comparison by hand is written into the pull request, with what was not measured.
- No prompt, answer, path or account data is in the new fixtures, the two new tables or their export, with text export on or off.
- Abandoned attempts and unused code are removed from the change.

## Appendix

**Sources for counts and prices:** [Claude cost tracking](https://code.claude.com/docs/en/agent-sdk/cost-tracking), [Codex JSONL output](https://github.com/openai/codex/blob/main/codex-rs/exec/src/event_processor_with_jsonl_output.rs), [Antigravity headless](https://antigravity.google/docs/cli/headless/), [Anthropic prices](https://platform.claude.com/docs/en/about-claude/pricing), [OpenAI prices](https://developers.openai.com/api/docs/pricing), [Gemini prices](https://ai.google.dev/gemini-api/docs/pricing), [xAI models](https://docs.x.ai/docs/models).

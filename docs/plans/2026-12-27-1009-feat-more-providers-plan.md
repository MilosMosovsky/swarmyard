---
title: More Providers Beside the Main Three - Plan
type: feat
date: 2026-12-27
artifact_contract: ce-unified-plan/v1
product_contract_source: ce-plan-bootstrap
execution: code
---

# More Providers Beside the Main Three - Plan

## Goal Capsule

- **Objective:** People get work done with every supported coding tool they already have, and Claude, Codex and Gemini stay first whenever they are there.
- **Means:** One list of providers, one ACP connection for the new ones, and a backup rank below the main providers at each level (KTD1, KTD2, KTD4).
- **Authority:** Requirements decide behavior. KTDs decide mechanism within them. `AGENTS.md` and `CONTRIBUTING.md` decide how the project works.
- **Execution profile:** Two pull requests, one per release. PR1 is detection plus Grok. PR2 is OpenCode with local models.
- **Stop conditions:** Stop and ask when U3 shows that Grok cannot take a private tool server or a read-only sandbox through ACP, or when a step would need a permission-bypass flag, a paid API key, or a copy of a sign-in file.
- **Who finishes:** The implementer opens each pull request. Merging, releasing and installing need the maintainer's word each time.

---

## Product Contract

### Summary

Swarmyard finds the coding tools on the computer, offers the supported ones during setup and in a popup, and gives them work behind Claude, Codex and Gemini. Grok comes first. OpenCode with models from Ollama and LM Studio follows in the next release.

### Problem Frame

Swarmyard knows exactly three providers. Somebody with only one of them has little to route between, and somebody who also pays for Grok cannot use it.
It also says nothing about the tools it ignores, so a missing provider looks like a detection fault.
The names of the three providers are repeated in about 40 source files, so each further provider costs a large change.

### Requirements

**Detection**

- R1. Swarmyard looks for Claude Code, Codex, Antigravity, Grok, OpenCode, Cursor, Copilot and Kimi, and shows each one it finds as ready, not signed in, or not supported yet.
- R2. Only a program on the search path or in a usual install folder counts as found. A copy inside another app does not.

**Rotation**

- R3. Claude, Codex and Gemini are the main providers and are chosen first whenever they are installed, switched on and within their pace.
- R4. Any other provider the user added gets work at the level asked for when no main provider at that level is within its pace, or none is available.
- R5. The priority star, a named provider and a named model work for an added provider as they do for a main one.
- R6. For a user who adds nothing, every pick stays what it is today.

**Setup and popup**

- R7. Setup lists each detected, supported and signed-in provider, already ticked, and adds the ticked ones on Finish. It says so when no main provider is there.
- R8. When an update brings support for a tool the user has, or the user installs a supported tool later, a popup offers to add it. Nothing is added without a click.
- R9. "No" is remembered for good. "Not now" asks again when the app next starts.

**Money and safety**

- R10. A provider with a quota gets automatic work only while its remaining quota can be read, and stops at the limits that apply to the main providers.
- R11. An added provider never uses a paid API key, also when the user names it.
- R12. A worker of an added provider changes no project file, unless its step edits files, and then only in its own worktree.

**Local models**

- R13. Local models get only light, read-only work, also when no main provider is installed.
- R14. OpenCode runs only models served on this computer.
- R15. The user picks which local model Swarmyard uses. Models that cannot chat are not offered.

### Key Decisions

- **Main providers first, others as backup.** (session-settled: user-directed — chosen over an equal share by quota: the user wants Claude, Codex and Gemini as the main ones when detected) Governs R3, R4, R6.
- **Ask before adding.** (session-settled: user-approved — chosen over adding by itself after an update: the user's code would go to another company) Governs R7, R8, R9.
- **Detect more than is supported.** (session-settled: user-approved — chosen over building Cursor, Copilot and Kimi now: nobody has said which accounts can be tested) Governs R1.
- **Local models stay on small work.** (session-settled: user-approved — chosen over full use when a main provider is missing: weak results and unreliable file edits) Governs R13.
- **No paid keys.** (session-settled: user-approved — chosen over allowing every model OpenCode can reach: surprise bills) Governs R10, R11, R14.

### Key Flows

- F1. A new user without all main providers
  - **Trigger:** Setup opens on a computer with Codex and Grok.
  - **Steps:** Setup shows both, Grok ticked as a backup. The user presses Finish. Grok is added.
  - **Outcome:** Work goes to Codex, and to Grok when Codex runs ahead of its pace.
  - **Covered by:** R1, R3, R4, R7
- F2. An existing user updates
  - **Trigger:** The app starts in a version that supports Grok, and Grok is installed and signed in.
  - **Steps:** A popup names Grok, its models and what changes. The user presses Add.
  - **Outcome:** The settings gain Grok in one change that one undo takes back.
  - **Covered by:** R6, R8, R9

### Acceptance Examples

- AE1. **Covers R3, R4.** Given Claude, Codex and Gemini within pace and Grok added, when a standard step is planned, then a main provider gets it.
- AE2. **Covers R4.** Given every main model at the standard level ahead of pace and Grok within pace, when a standard step is planned, then Grok gets it before a main frontier model does.
- AE3. **Covers R10.** Given Grok added without a readable quota and every main provider at its limit, when a step is planned, then Grok does not get it, and the answer says that Grok can be asked for by name.
- AE4. **Covers R8, R9.** Given the user pressed "No" for Grok, when the app is updated again, then the popup does not return.
- AE5. **Covers R13.** Given only a local model is available, when a research step is planned, then Swarmyard says no provider can do it.
- AE6. **Covers R15.** Given LM Studio holds only an embedding model, when it is detected, then no local model is offered.

### Success Criteria

- On the maintainer's Mac, a swarm with Grok starred finishes a read-only step and an editing step, and the usage view shows Grok's weekly quota.
- With no provider added, the routing tests of the previous release pass unchanged.

### Scope Boundaries

**Not part of this work**

- Changing how Claude, Codex or Antigravity are started, read or chosen.
- Borrowing the Grok program inside OpenBot, or copying any sign-in file.
- An equal share between main and other providers.

**Considered and not built**

- A limit of one local worker at a time. Ollama and LM Studio queue requests themselves, and a slow computer is noticed at once. Reports of memory trouble would change this.
- Swarmyard starting Ollama or LM Studio. A stopped server shows as not ready, which the user can fix.

#### Deferred to Follow-Up Work

- Running Cursor, Copilot and Kimi, once the maintainer names the accounts to test with.
- Starting Swarmyard from inside Grok or OpenCode: skills, hooks and session mail for them as coordinators.
- Grok as advisor or as the model that helps the router choose.
- Counting Grok in the live output number.
- Notarizing the Mac app.

---

## Planning Contract

### Key Technical Decisions

- KTD1. **One list of providers owns every fixed fact.** A new `src/providers.rs` holds, per provider: name, product, company, program, rank (main, backup, local), default quota, efforts, wrapper, whether it is supported, and whether it can edit files. `PROVIDER_ORDER`, `command_of`, `product_name`, `provider_origin`, `default_wrapper` and `can_edit` read from it. The project's rule of one owner per concept asks for this, and it makes the second release small.
- KTD2. **ACP is the connection for the new providers.** Grok's `GROK_CONFIG` overlay drops tool servers, so a headless `grok -p` run could reach Swarmyard's mailbox only through the user's own files. ACP takes tool servers per session, sends permission requests to the caller, and OpenCode speaks it too. ACP has no answer schema, which is fine: swarm prompts already state the JSON form and `src/swarm/answer.rs` checks the text. A bake-off was not needed, because the overlay limit decides it and the choice stays inside one runner.
- KTD3. **A small ACP client of our own.** Workers run on plain threads with a line reader, and only a handful of messages are needed: initialize, new session, set model and effort, prompt, permission answer, cancel. An async library would bring a second process model into `src/runner`.
- KTD4. **Backup is a rank computed at run time, not a setting.** In `level_entries`, a backup model gets a weight between its own level and the next one: main 50, 30, 10 and backup 40, 20, 5. A local model gets 35, in the light level only. The bands in `src/pace/select.rs` then give AE1 and AE2. When every model is ahead of pace, today's comparison looks at main models first, and at backups only when no main model has a known usage. Lists the user pinned for a task keep their own order.
- KTD5. **An unread backup never gets automatic work.** `pick` falls back to the first listed model when no usage is known, so backups are left out of that fallback, and the answer says that they can be asked for by name. A star is not a request by name, so a starred backup follows the same rule. In a swarm an unread backup counts as unusable, not as worth waiting for.
- KTD6. **Grok's quota comes from `grok usage --json`, and its answer separates two cases.** An account that pays by API key is blocked, also by name (R11). Any other account whose quota cannot be read, such as one a team manages, is blocked for automatic work only (R10). Orca uses the same command. Swarmyard never reads `auth.json`.
- KTD7. **Added providers live in a catalog of their own.** A new `config/more-providers.yaml` holds the models and level entries of Grok. `config/default.yaml` stays as it is. People without their own settings file read that default, and even a switched-off Grok in it would add "unavailable" notes to every plan and break R6. One settings change, `AddProvider`, copies the catalog's entries into the user's file, and creates the file first when there is none.
- KTD8. **A provider that is listed but not supported must not stop Swarmyard.** Today `require_adapters` refuses the whole file. From PR1 on, a provider that is in the list of KTD1 without a runner is ignored, with a note, and its models are taken out of every list: levels, pinned tasks, advisor and chooser. A name that is not in the list stays an error, so a typing mistake still shows. This lets PR1 read files written by PR2.
- KTD9. **The command is updated before the settings change.** Versions up to 0.3.2 refuse a file with Grok in it, and the app and the command can be on different versions. Setup and popup add a provider through one function. It first checks that the installed `swarmyard` command supports that very provider. An older one is updated the way the app already installs it, and a Homebrew copy gets the upgrade command to run instead of a changed file.
- KTD10. **Grok workers do not load other tools' hooks and servers.** Grok reads Claude's and Cursor's hooks and tool servers by default. A worker starts with `GROK_CLAUDE_HOOKS_ENABLED`, `GROK_CLAUDE_MCPS_ENABLED` and the Cursor equivalents off. Otherwise Swarmyard's own Claude hooks would run in it under the wrong identity.

### High-Level Technical Design

How a step finds its model at one level:

```mermaid
flowchart TB
  S[Step at a level] --> N{Provider or model named, or starred?}
  N -->|yes| A[That one, up to its limit]
  N -->|no| M{Main model at this level within pace?}
  M -->|yes| MM[Main provider]
  M -->|no| B{Backup with a readable quota within pace?}
  B -->|yes| BB[Grok]
  B -->|no| L{Light, read-only step and a local model added?}
  L -->|yes| LL[Local model]
  L -->|no| H{Next higher level?}
  H -->|yes| M
  H -->|no| F[Today's rule: least ahead of pace, or a clear error]
```

What the user sees for a tool:

```mermaid
stateDiagram-v2
  [*] --> NotFound
  NotFound --> NotSupported: found, no runner yet
  NotFound --> NotSignedIn: found, no account
  NotFound --> Ready: found, signed in
  NotSignedIn --> Ready: user signs in
  Ready --> Added: ticked in setup, or Add
  Ready --> Declined: No
  Added --> Off: switched off in settings
  Off --> Added: switched on
```

One worker over ACP:

```mermaid
sequenceDiagram
  participant W as Swarmyard worker
  participant G as grok agent stdio
  participant M as Swarmyard mailbox
  W->>G: start in the sandbox, without paid keys
  W->>G: initialize, new session with the mailbox server
  G->>M: connect with the worker's token
  W->>G: set model and effort, send prompt
  G->>W: permission request
  W->>G: allow only planned checks and edits in its worktree
  G->>W: text updates, then the end reason
  W->>W: check the answer, end the process group
```

### System-Wide Impact

- **Settings file:** gains a provider name that versions up to 0.3.2 refuse (KTD8, KTD9).
- **Privacy:** an added provider receives prompts and project files. The popup and the README name the company.
- **Agents:** `plan`, `agent_pick`, `agent_run`, `swarm_start`, `status` and `config_change` accept the new names. Their descriptions and the installed skills list providers and need the update that `swarmyard sync` brings.
- **Weekly outlook:** Grok counts as a further way to keep access. A local model does not, because it cannot stand in for real work.

### Risks & Dependencies

| Risk or dependency | What the plan does |
|---|---|
| Sessions started before 0.2.16 do not hand over to a newer command and would refuse the changed file. | The changelog and the popup say to restart old sessions. |
| Grok's own command-line tool must be installed and signed in on the test Mac. Today it exists only inside OpenBot. | Needed before U3 can be proven. U1 and U2 can start without it. |
| `grok usage --json` works only on newer versions and through Grok's background service. | U4 checks it with the real account first. Without it, Grok stays available by name only (R10). |
| Grok's sandbox blocks the network of commands only on Linux, and lets a worker write to `~/.grok` and temporary folders. | `SECURITY.md` says so. Permission answers are an extra filter, not a replacement for the sandbox. |
| Grok, OpenCode and ACP change often. | Set a minimum version per tool. An older one shows as "update needed" in place of ready. |
| OpenCode 1 and 2 use different settings for providers and permissions. The test Mac has 1.19.3. | PR2 supports version 1 and shows version 2 as not supported yet, unless both can be proven. |
| Grok's documented model prices and scores come mostly from its maker and reviews. | Levels are chosen with the rules in `.claude/skills/update-models/SKILL.md`, not from this plan. |

### Open Questions

None of these stops the work.

- Which Grok models go in which level? Start with Grok 4.7 at standard and at frontier with its highest effort. Add a light model only if the scores support it. The maintainer confirms the table in the pull request.
- Does Grok need the project folder trusted before a headless ACP session? U3 finds out. If so, setup tells the user once and never trusts a folder by itself.

### Measured with Grok 1.0.116

Small jobs in throwaway folders on macOS, 2026-12-27. Where these differ from a KTD or unit above, these count.

- **Quota (KTD6, U4):** done on `main` in 0.3.5 (`src/provider/grok.rs`), as a monitor that gives Grok no work. `grok usage --json` fails in this version. Over ACP, `_x.ai/billing` answers with `creditUsagePercent`, the weekly period with its end, and the plan. `_x.ai/account/usage` is unknown to this version.
- **Read-only sandbox (U3):** a shell write and an edit in the project folder were both refused. In a project under `/private/tmp` both worked, because the sandbox leaves temporary folders writable. Worktrees must not be there.
- **Workspace sandbox (U3):** an edit inside the folder worked. An edit and a shell write outside it were refused.
- **Permission requests (U3):** Grok asks before mailbox tools, edits and commands that change something, once the worker has a home folder of its own and the user's saved approvals no longer apply. It adds `is_background` to every command. `dontAsk` has no effect over ACP. A refused request ends the turn as `cancelled` with the category `PermissionRejected`, and calls sent together with it are dropped, so the worker sends one more prompt and goes on. The sandbox stays the barrier for what Grok does without asking.
- **Private tool server (U3):** a server named `swarmyard` was not started, with Claude's and Cursor's servers switched off. The same one named `swarmyard_worker` was started, and two jobs called its tool and finished, one read-only and one editing. The cause of the name problem is not known, so the name must stay different and a test must fix it.
- **An error seen once:** a job ended with "403 permission-denied" from the Grok API and code -32603. The same call worked twice later. A worker must report it as failed with that reason.
- **Other servers (KTD10):** with Claude's and Cursor's servers off, Grok still set up about eight others, seemingly from plugins. Switch those off too.

### Measured with OpenCode 1.19.3

Real tool, no internet access, a stand-in model server on `127.0.0.1`. These facts win over the units.

- **No download:** `@ai-sdk/openai-compatible` is built in. A session on a local server needs no package.
- **Project settings win over `OPENCODE_CONFIG_CONTENT`.** A project's `opencode.json` and `.opencode/agent/build.md` gave the worker commands, edits, files outside the folder, a tool server and another prompt, also with an empty home folder. Its paid provider was not asked.
- **What closes it:** a `HOME` of the worker's own, no `XDG_*` and no other `OPENCODE_*` from the parent, `--pure`, `OPENCODE_DISABLE_PROJECT_CONFIG=1`, and settings with `enabled_providers` of our one provider and `permission` `{"*":"deny", read, glob, grep, list and the mailbox tools: "allow"}`. Then the model is offered only these tools, and a read outside the folder is refused. The session lists exactly one model, which the worker checks before the prompt.
- **Also off:** `OPENCODE_DISABLE_AUTOUPDATE`, `_MODELS_FETCH`, `_LSP_DOWNLOAD`, `_DEFAULT_PLUGINS`, `_CLAUDE_CODE` and `_EXTERNAL_SKILLS`.
- **Refused tools** end as a failed tool call, and the turn goes on. No permission request came.
- **Mailbox:** a session server named `swarmyard_worker` is offered as `swarmyard_worker_join`, with one underscore.
- **A stopped model server** gives no error at all: OpenCode retries silently. The worker has to look at the server before the start and during the turn.
- **Not measured:** a job on a real model. The test Mac has only an embedding model in Ollama and none in LM Studio.

### Sources & Research

- Router: `src/pace/select.rs` (`pick`, bands by weight), `src/config.rs` (`level_entries`, `TIER_WEIGHTS`, `installed_cell`, `require_adapters`).
- Runner: `src/runner/worker.rs` (`Cli`, `WorkerSpec`, `Watch`), `src/runner/mod.rs` (`PAID_API_ENV`).
- Popup and setup: `src/model_updates.rs`, `desktop/src/model_offer.rs`, `desktop/src/onboarding.rs`, `desktop/dist/live.js`, `desktop/dist/onboarding.js`.
- Grok's guide, installed with it under `~/.grok/docs/user-guide`: configuration, headless mode, agent mode, sandbox, permissions. Online: [headless and scripting](https://docs.x.ai/build/cli/headless-scripting).
- [Orca](https://github.com/stablyai/orca) (MIT): quota from `grok usage --json`, detection through a list of commands. [T3 Code](https://github.com/pingdotgg/t3code) (MIT): one module per provider, ACP for others. Code may be adapted with credit.
- [OpenBot](https://github.com/openbot-hub/openbot) finds Ollama at `127.0.0.1:11434` and LM Studio at `127.0.0.1:1234`. Its license is noncommercial, so take no code from it.
- OpenCode: [configuration](https://opencode.ai/docs/config/) and [policies](https://opencode.ai/docs/policies/).

---

## Implementation Units

### PR1: Detection and Grok

Waits on: nothing.

### U1. One list of providers

- **Goal:** Every fixed fact about a provider has one owner, and an unknown provider no longer breaks the settings.
- **Requirements:** R3, R6; KTD1, KTD8
- **Dependencies:** None
- **Files:** `src/providers.rs` (new, with its tests), `src/lib.rs`, `src/config.rs`, `src/installed.rs`, `src/provider/mod.rs`, `src/swarm/budget.rs`, `src/runner/worker.rs`, `src/cli/mod.rs`, `desktop/src/config_view.rs`, `desktop/dist/shared.js`
- **Approach:** Move facts, not behavior. The app's pages get the list from the app instead of keeping their own `providers` array. Code that truly differs per tool, such as start arguments, stays a match on the tool.
- **Execution note:** Keep the existing routing tests unchanged as the proof that nothing moved.
- **Test scenarios:**
  - The three main providers keep their names, order, programs, quotas, efforts and wrappers.
  - A settings file with a listed but unsupported provider loads, routes without it, and the note names it and its models.
  - The same models in a level, a pinned task, the advisor and the chooser are left out everywhere, and nothing panics.
  - A misspelled provider name is still an error.
  - A misspelled switch of a known provider is still an error.
- **Verification:** All existing tests pass without edits to their expectations, except the one that required the refusal KTD8 removes.

### U2. Find the tools

- **Goal:** Swarmyard can say for each known tool whether it is ready, not signed in, too old or not supported yet.
- **Requirements:** R1, R2
- **Dependencies:** U1
- **Files:** `src/installed.rs`, `src/detect.rs` (new, with its tests), `src/cli/status.rs`, `docs/reference.md`
- **Approach:** Extend the usual folders with `.grok/bin` and `.opencode/bin`. Ready means that a supported tool was found and signed in. When its quota cannot be read, the state says that it works by name only. Tools without support are only looked up, never started.
- **Patterns to follow:** `find_command` and `completed` in `src/installed.rs`.
- **Test scenarios:**
  - A runnable `grok` in `.grok/bin` is found, and one inside an app's support folder is not.
  - `cursor-agent` present gives "not supported yet", and the program is not started.
  - A supported tool whose reading says "not signed in" gives that state.
  - A supported tool below its minimum version gives "update needed".
- **Verification:** `swarmyard status` lists the found tools with their state.

### U3. Run a worker over ACP

- **Goal:** A Grok worker does a read-only step and an editing step under Swarmyard's rules.
- **Requirements:** R11, R12; KTD2, KTD3, KTD10
- **Dependencies:** U1
- **Files:** `src/runner/acp.rs` (new, with its tests), `src/runner/worker.rs`, `src/runner/mod.rs`, `src/runner/lockdown.rs`, `tests/fixtures/runner/` (recorded sessions), `SECURITY.md`
- **Approach:**
  1. Add Grok to `Cli`, with a two-way connection beside the existing one-way output readers.
  2. Start `grok agent stdio` with sandbox `read-only`, or `workspace` for an editing step, without automatic updates and without subagents. Name the permission mode that asks, because the user's own Grok settings may approve everything.
  3. Remove `XAI_API_KEY` and `GROK_CODE_XAI_API_KEY` with the other paid keys.
  4. Pass only the mailbox server for the session, with the tools a worker may use.
  5. Answer permission requests: allow a command only when it is exactly one of the swarm's checks, and an edit only when its resolved path is inside the worktree. Refuse everything else. A job outside a swarm has no checks, so it runs no command that needs permission. Never start with always-approve.
- **Execution note:** Prove the private tool server, the sandbox and the permission requests with the real tool first. Record those sessions as fixtures, then build against them. If one of the three fails, stop as the Goal Capsule says.
- **Test scenarios:**
  - A recorded read-only session gives the final text, and the worker ends as done.
  - A permission request for a command that is not a planned check is refused, and the run goes on.
  - An edit outside the worktree is refused, also through `..` or a symbolic link.
  - A planned check with another command appended is refused.
  - With always-approve in the user's Grok settings, the worker still asks.
  - An error message, an early exit and a cancelled turn each end as failed with a readable reason.
  - Stopping or timing out sends cancel and leaves no process behind.
  - The token never appears in arguments, output or the stored result.
  - With `XAI_API_KEY` set in the parent, the worker does not get it.
- **Verification:** With the real tool, one read-only and one editing swarm step finish, and a file outside the worktree is unchanged after a prompt that asks to write it.

### U4. Read Grok's quota

- **Goal:** Grok's weekly use, reset time and account state are readings like those of the main providers.
- **Requirements:** R10, R11; KTD6
- **Dependencies:** U1
- **Files:** `src/provider/grok.rs` (new, with its tests), `src/provider/mod.rs`, `src/cli/mod.rs`, `src/cli/collect.rs`, `src/swarm/budget.rs`, `tests/fixtures/`
- **Approach:** Follow the reader for Antigravity: run the command with a time limit and turn its JSON into windows. Keep the period the account reports, weekly or monthly. The swarm's weekly share is scaled to a longer period.
- **Execution note:** Capture one real answer first, remove personal data from it, and use it as the fixture.
- **Test scenarios:**
  - A plan answer gives one window with percent used, length and reset time.
  - "Not signed in", "managed by your team" and an unknown answer each give a reading that is not Ok, with a reason a person understands.
  - An API-key account is told apart from these and blocks Grok, also by name.
  - A monthly quota of a swarm stops at the same share of a week as a weekly one.
  - A command that hangs ends at the time limit.
  - Percent values outside 0 to 100 are clamped.
- **Verification:** `swarmyard collect` stores a Grok reading that matches what `/usage` shows inside Grok.

### U5. Backup rank and Grok's models

- **Goal:** The router uses added providers behind the main ones, and never by accident.
- **Requirements:** R3, R4, R5, R6, R10; KTD4, KTD5, KTD7
- **Dependencies:** U1, U4
- **Files:** `src/config.rs`, `src/pace/select.rs`, `src/priority.rs`, `src/config_edit.rs`, `src/config_edit/tests.rs`, `src/swarm/budget.rs`, `src/outlook.rs`, `config/more-providers.yaml` (new), `src/model_updates.rs`
- **Approach:** Add the rank weights where level entries are built. Add the `AddProvider` change, also for the chat tool `config_change`, so that people without the Mac app can ask for it. Let the list of new models look in the catalog too, so a later Grok model can be offered to people who added Grok, and to nobody else. Keep Grok out of the automatic advisor list, which is taken from the frontier level, and out of the chooser.
- **Test scenarios:**
  - Covers AE1. Main within pace, Grok within pace: a main model is chosen.
  - Covers AE2. Main standard models ahead of pace: Grok is chosen before a main frontier model.
  - Covers AE3. Grok unread, main at their limits: no pick, and the message says how to ask for Grok.
  - Everything ahead of pace: a main model is chosen, also when Grok is less far ahead.
  - Grok starred but unread: it gets no automatic work.
  - Main providers used up for a swarm and Grok unread: the swarm stops with a reason and does not wait.
  - Only Grok installed, added and readable: every task kind gets it except images.
  - Grok starred: it goes first until its reserve. Star removed: it is a backup again.
  - A named Grok model runs although main providers are within pace.
  - `AddProvider` on a file with own comments, own levels and pinned lists keeps them, and one undo restores the file exactly. Without a file before, undo leaves the default settings, as for every other change.
  - Someone without a settings file sees no change in routing or in the reasons given after the update.
  - The automatic advisor list does not contain Grok.
- **Verification:** The previous release's routing tests pass unchanged, and a trial on a copy of a real database shows the order of AE1 and AE2.

### U6. Grok in every way to start work

- **Goal:** A coordinator that is given Grok by `plan` or `agent_pick` can start it, and the tools explain it.
- **Requirements:** R5
- **Dependencies:** U3, U5
- **Files:** `src/cli/exec.rs`, `src/runner/args.rs`, `src/config.rs`, `src/server/plan.rs`, `src/server/mod.rs`, `src/server/swarm.rs`, `src/server/agent/`, `src/guard.rs`, `skills/swarmyard/SKILL.md`, `skills/swarm/SKILL.md`, `docs/reference.md`
- **Approach:** Add the wrapper `grok-wrapper`: `swarmyard exec -- grok` runs the worker of U3 and prints its answer, so Grok is started in one way only. It takes an effort and whether the step edits, and refuses other options. Update the provider names in tool descriptions and in the installed instructions.
- **Test scenarios:**
  - `exec -- grok` with a valid token runs the assigned model and prints its answer.
  - An option that is not on the list, such as `--always-approve`, is refused before anything starts.
  - `agent_run` with model `grok` runs Grok, and gives a clear reason when Grok is not added.
  - The instruction text for each coordinator names the new wrapper once.
- **Verification:** One job through `agent_run`, one through a planned step and one swarm step each finish on Grok.

### U7. Setup, popup and settings screens

- **Goal:** People see what was found and add it with one click.
- **Requirements:** R1, R5, R7, R8, R9; KTD7, KTD9
- **Dependencies:** U2, U5, U6
- **Files:** `desktop/src/provider_offer.rs` (new, with its tests), `desktop/src/model_offer.rs`, `desktop/src/onboarding.rs`, `desktop/src/live.rs`, `desktop/src/commands.rs`, `desktop/src/config_view.rs`, `desktop/src/tray.rs`, `desktop/build.rs`, `desktop/capabilities/`, `desktop/dist/onboarding.js`, `desktop/dist/live.js`, `desktop/dist/popup.js`, `desktop/dist/models.js`, `desktop/dist/shared.js`, `README.md`, `docs/configuration.md`, `CHANGELOG.md`
- **Approach:**
  1. Setup gets a "Main" and an "Also found" group. Finish adds the ticked ones and remembers the unticked ones as answered.
  2. The popup uses the card for new models, with Add, Not now and No. It names the company that receives the work.
  3. The look that already runs in `desktop/src/tray.rs` also covers tools installed later.
  4. Finish and Add use the one function of KTD9.
  5. Config → Providers shows every found tool with its state.
- **Patterns to follow:** `first`, `accept`, `close` and `remember` in `desktop/src/model_offer.rs`. No coloured left borders.
- **Test scenarios:**
  - Covers F1. Codex and Grok ready: setup shows Grok ticked under "Also found", and Finish adds it.
  - Grok unticked in setup: the popup does not ask later.
  - No main provider: setup says so and still finishes with Grok alone.
  - Covers F2 / AE4. Update with Grok ready shows the popup. "No" keeps it away for good, and "Not now" brings it back at the next start.
  - Grok found but not signed in: no popup, and Providers says what to do.
  - An older command that can be replaced is updated before the file changes. One from Homebrew leaves the file untouched and shows the command to run.
  - A new model and a new provider at once: one card at a time.
- **Verification:** Setup, popup and Providers are looked at in light and dark, by keyboard and at the smallest window size, in the real Mac app. The copy gets the deslop pass that the project asks for.

### PR2: OpenCode with local models

Waits on: PR1, merged and released. PR1 has to be with users first, because its settings reader is what lets their other sessions accept a file from PR2 (KTD8), and the maintainer asked for Grok as a release of its own.

### U8. Run local models through OpenCode

- **Goal:** A light, read-only step runs on a model served on this computer.
- **Requirements:** R11, R12, R14; KTD2
- **Dependencies:** U3
- **Files:** `src/runner/acp.rs`, `src/runner/opencode.rs` (new, with its tests), `src/runner/worker.rs`, `src/runner/mod.rs`, `tests/fixtures/runner/`, `SECURITY.md`
- **Approach:** Start `opencode acp` with settings from `OPENCODE_CONFIG_CONTENT`: only the one local server, no other provider, and edits, commands and web access denied. Remove provider keys from the environment. Accept only a parsed loopback address or `localhost`, without a user name in it, and follow no redirects.
- **Execution note:** Check with the real tool that neither the project's `opencode.json`, nor the user's own OpenCode settings, plugins and saved sign-ins, nor its free cloud models can be used. If one can, give the worker a settings folder of its own. If that does not close it, stop and ask.
- **Test scenarios:**
  - A recorded session on a local model gives the final text.
  - A request to edit or to run a command is refused.
  - A server address on another computer is refused before start, and so is `127.0.0.1.example.com`.
  - A project file or a user setting that enables a paid provider does not make it usable.
  - An editing step is refused with a clear reason.
  - A stopped local server ends as failed with a sentence that names the server.
- **Verification:** One triage job finishes on Ollama and one on LM Studio, with the network to other providers unused.

### U9. Find, add and route local models

- **Goal:** Local models can be found, chosen and used for small work.
- **Requirements:** R4, R8, R13, R14, R15; KTD4
- **Dependencies:** U5, U7, U8
- **Files:** `src/provider/local.rs` (new, with its tests), `src/detect.rs`, `src/pace/mod.rs`, `src/pace/select.rs`, `src/swarm/budget.rs`, `src/config.rs`, `src/config_edit.rs`, `src/outlook.rs`, `desktop/src/provider_offer.rs`, `desktop/src/onboarding.rs`, `desktop/dist/onboarding.js`, `desktop/dist/live.js`, `desktop/dist/models.js`, `README.md`, `docs/configuration.md`, `CHANGELOG.md`
- **Approach:** Ask both local servers for their models with a short time limit. Add a provider state for "no quota": free to use while its server answers. The swarm budget needs the same state, because it now waits for a weekly reading and counts a weekly share. Leave local models out in `installed_cell` when it steps down from a higher level, and out of every editing request, also outside swarms. Keep local models out of stand-ins for higher levels, editing steps, the advisor and the weekly outlook.
- **Test scenarios:**
  - Covers AE5. Only a local model: a triage step runs on it, and a research step is refused with a reason.
  - Covers AE6. Only an embedding model: nothing is offered.
  - Main and Grok ahead of pace: a light read-only step goes to the local model, and a light editing step does not, neither in a swarm nor through `agent_run`.
  - A swarm with a triage step uses the local model and does not wait for a quota reading.
  - The server stops: the next plan skips the local model and says why.
  - Several models: the popup asks which one, and no answer adds none.
  - The weekly outlook is the same with and without a local model.
- **Verification:** On the maintainer's Mac, a triage job goes to a local model when the others are switched off, and comes back to a main provider when they are on.

---

## Verification Contract

| Gate | Command or check | Applies to |
|---|---|---|
| Format | `cargo fmt --all --check` | All units |
| Lint | `cargo clippy --workspace --all-targets --locked -- -D warnings`, also with the Rust version GitHub uses | All units |
| Tests | `cargo test --workspace --locked` | All units |
| Settings trial | `try_the_updates` on a copy of a real settings file, plus `AddProvider` and undo | U5, U7, U9 |
| Routing trial | Plans on a copy of a real database, with nothing added, Grok added, and Grok starred | U5, U9 |
| Real tools | The proofs named in each unit, with the real Grok and OpenCode | U3, U4, U6, U8, U9 |
| Mac app | Setup, popup and Providers in the built app, light and dark | U7, U9 |
| Old version | The 0.3.2 command next to the new app: Add must not leave a file it cannot read | U7 |

Real tools use the maintainer's quota, so keep each proof to one small job.

---

## Definition of Done

- Every requirement for the release has a passing test or a recorded check in the pull request.
- With nothing added, picks are the same as in the release before.
- No new flag bypasses permissions, no sign-in file is read or copied, and no paid key reaches a worker.
- `README.md`, `docs/`, `SECURITY.md`, `CHANGELOG.md` and the installed skills name the new providers and which company receives the work.
- The pull request says what could not be tested.
- Abandoned attempts and unused code are removed from the diff.

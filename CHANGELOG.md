# Changelog

## Unreleased

## 0.2.3

### Added

- **Check for updates** at the bottom of the app's window, for the app and the command.

### Fixed

- The live card knows when an agent of Claude Code is done: its turn ended and it waits for no work of its own. Before, such an agent showed as running until its run was closed. This needs two more hooks: choose **Update** on the app's **Swarm** page, or run `swarmyard sync`.
- A run where nobody has worked for ten minutes leaves the card.

## 0.2.1

### Fixed

- After a restart of the computer, the live card no longer shows agents from before it as running.
- The live card no longer opens and closes every second while the pointer is somewhere else.
- The live card opens by itself when work starts, when an agent joins or ends, and when everything is done. It no longer opens for a pause.

## 0.2.0

### Changed

- **Paceyard is now Swarmyard.** The command, the MCP server, the skill, the settings folder (`~/.config/swarmyard`), the data folder (`~/.local/state/swarmyard`) and the environment variables (`SWARMYARD_*`) have the new name. To move: run `paceyard uninstall` and `claude mcp remove -s user paceyard`, copy the two folders to their new names, rename `paceyard.db` to `swarmyard.db`, then run `swarmyard install` and `claude mcp add -s user swarmyard -- swarmyard serve`. Change the name in your scheduled `collect` job, and restart open sessions.

- Pacing now ranks eligible models (and all-ahead fallbacks) by **needed speed** instead of fixed rotation across the whole band: models within `0.10` of the highest needed speed share cursor turns and chooser picks, and batch pending lowers speed step by step so large batches spread automatically. Added `speed` to assignment reasons, `swarmyard status`, and the MCP `status` output.

- Workers started with `swarmyard exec` now get only what they need. This can change what an existing call does:
  - They lose your other MCP servers, hooks and plugins, and cannot start agents of their own. Only Swarmyard's mailbox stays. `agy` has no switch for hooks and plugins, so there only the servers' tools and the agents are refused.
  - **Claude** gets an explicit tool list. Without `--tools`, that is `Read`, `Grep` and `Glob`, the edit tools with `--permission-mode acceptEdits`, and whatever `--allowedTools` names. Without `--permission-mode`, it is `dontAsk` instead of your own setting. For web research, name `WebSearch` and `WebFetch`.
  - **Claude** runs commands only in its sandbox, which has no network. If the sandbox is not available, the worker does not start.
  - **Codex** ignores your `config.toml` and your saved command rules, and a trusted project's own MCP servers do not start.
  - **agy** always runs in its sandbox, without a shared server, and its file tool can no longer write to your home folder. `--mode auto` is refused.
- Every worker gets the project's `AGENTS.md`, or else its `CLAUDE.md`, as part of the prompt (at most 32 KB), because the locked-down CLIs no longer read it themselves.
- Workers no longer inherit `GIT_*` variables or the variables that connect a program to the Claude session it was started from.
- Git commands for `agy` worktrees run no hooks and no filters. With Git LFS, files appear there as pointers.

- The 5-hour windows of Codex and Antigravity are now read, where the plan has one, and shown and counted like Claude's. A limit Codex calls reached counts as full.
- `swarmyard sync` and `swarmyard uninstall` stop when a settings file was changed while they ran, instead of overwriting the change.

### Added

- **Ready-made downloads and automatic updates.** One line installs the command and the app. Both update themselves from signed GitHub releases; `swarmyard update` does it at once, and `app: {auto_update: false}` turns it off.
- **Setup on the first page.** The app opens by itself the first time, shows the coding agents it found and connects them with one click. If only the app is installed, this also puts the signed `swarmyard` command in `~/.local/bin`.
- **Swarms.** Ask for one in Claude Code, Codex or Antigravity, and an engine works through the plan in the background with agents from all three: several angles, checks by another provider, repeats until nothing new turns up, and code changes on a local branch. See [docs/swarms.md](docs/swarms.md).
- "Just swarm it" at the end of a request starts a swarm, and so does "zerg it". "Nuke it" counts as a hint, because it can also mean "delete it". Talking about the phrase does not.
- **A menu bar app for macOS** with usage, settings and swarms, and a live card that shows the agents as they join.
- One line for all providers together: whether they last at today's rate, or when none would be left.
- `swarmyard sync` checks and updates the setup of every CLI it finds.

- Change settings by talking. Four tools for your own session: `config_show`, `config_change`, `config_undo` and `usage`. They use the same editor as the app, so comments are kept and every change can be undone. Turning on paid usage or putting a premium model into a task is not possible through them. Workers, advisors and swarm tasks never get them. The `swarmyard` skill tells the agent when to use them.
- Settings for second opinions: an `advisor` block in the config (`enabled`, `premium`, and `models` to switch single models off). `advise` now answers with a sentence when the advisor is off or no advisor is left. A config without the block behaves as before.
- Usage records: every MCP tool call is recorded in the local database (tool, CLI, project, ok or failed, duration, and what `plan` chose), never what was asked. Kept 90 days, off with `usage: {enabled: false}`, shown by `swarmyard usage [--days N] [--json] [--clear]` and by the app, which can also delete them. The database format only gains tables, so an older `swarmyard` still opens it.
- One-time backup of all six global CLI instruction files (plus deduplicated symlink targets) into `<state>/originals/` before the first `swarmyard install` or `swarmyard sync`, `swarmyard uninstall --reset-instructions` (saving replaced files into `<state>/before-reset-<time>/` first), and `install::originals_status`.
- Building blocks for swarms: one safe way to call git, shared supervision of worker processes, and one interface for workers of all three CLIs.

## 0.1.0

Initial open-source release of `paceyard`.

### Added

- Straight-line quota pacing across Claude Code, OpenAI Codex CLI, and Google Antigravity (`agy`) with band weights, cursor rotation, pending estimates, and optional `agy` chooser tie-breaking.
- Read-only Claude Code OAuth usage reader (macOS Keychain and `.credentials.json`, supporting multiple `CLAUDE_CONFIG_DIR` accounts), Codex `app-server` rate-limit and reset-credit reader, and `agy usage --json` reader.
- Stdio MCP server (`paceyard serve`) with per-process `ToolMode` visibility (`Full`, `Worker`, `Empty`) exposing `plan`, `status`, `join`, `post`, `inbox`, `run_close`, `advise`, and `advice`.
- SQLite-backed run mailboxes with SHA-256 hashed capability tokens, `PostToolUse` push delivery (`paceyard hook`), and `PreToolUse` spawn guard (`paceyard guard`).
- Confined, tool-less cross-origin advisor runner (`advise` / `advice`, `paceyard advise-run`, `paceyard advise-worker`) with `cap-std` workspace evidence snapshotting and credential filename filtering.
- Worker launcher (`paceyard exec`) and Codex hook trust cache (`paceyard install-codex-trust`).
- Atomic installer (`paceyard install`) with `--dry-run` diff preview, timestamped backups, and rollback on failure.
- CLI commands for usage collection (`collect`), pace status (`status`), reset credit redemption (`redeem`), and run auditing (`runs`, `show`).

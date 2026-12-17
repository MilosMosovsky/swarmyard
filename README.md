<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/icon-dark.svg">
  <img alt="paceyard" src="assets/icon.svg" width="96" height="96">
</picture>

# paceyard

Paces AI coding subscriptions across Claude Code, Codex CLI, and Antigravity, picks the model for each step, and passes messages between agents.

[![License: MIT](https://img.shields.io/badge/license-MIT-2F55B7)](LICENSE)

[Why](#why) ·
[Install](#install) ·
[Quick start](#quick-start) ·
[Configuration](#configuration) ·
[MCP tools](#mcp-tools) ·
[Commands](#commands) ·
[Safety](#safety)

</div>

## Why

When you run Claude Code, Codex CLI, and Antigravity side by side, each subscription has its own weekly limits. Without pacing, one provider runs dry early in the week while the others sit idle.

`paceyard` reads usage from each provider, compares it to a straight-line pace toward its next reset, and tells the coordinating agent which model, effort level, and wrapper to use for every step of a job. Agents in the same run can also pass messages through a local SQLite mailbox and ask a cross-origin frontier model for a tool-less second opinion.

## Install

### Homebrew

```sh
brew install MilosMosovsky/tap/paceyard
```

### Install script

```sh
curl -fsSL https://raw.githubusercontent.com/MilosMosovsky/paceyard/main/scripts/install.sh | sh
```

### Cargo

```sh
cargo install --git https://github.com/MilosMosovsky/paceyard
```

### Set up hooks, skills, and config

paceyard works with its built-in routing config until you write your own (see [Configuration](#configuration)).

Preview what `paceyard install` will change, then apply it:

```sh
paceyard install --dry-run
paceyard install
```

`paceyard install` backs up every existing file it modifies as `<file>.<UTC-timestamp>.<random>.bak` and restores earlier files (and removes newly created links) if any step fails. Under `$HOME` (override with `--home DIR`), it merges:

- `~/.claude/skills/paceyard/SKILL.md` and `~/.claude/settings.json` (`PreToolUse` guard hook and `PostToolUse` mailbox push hook).
- `~/.agents/INSTRUCTIONS.md` — the single shared file where `paceyard install` adds or updates the `<!-- paceyard dispatch -->` section.
- If `~/.gemini` exists: `~/.gemini/skills/paceyard/SKILL.md`, `~/.gemini/config/mcp_config.json` (`paceyard serve`), `~/.gemini/config/hooks.json` (`paceyard-guard`), and `~/.gemini/antigravity-cli/settings.json` (`mcp(paceyard/*)` permission).
- If `~/.codex` exists: `~/.codex/skills/paceyard/SKILL.md`, `~/.codex/hooks.json` (`PreToolUse` guard hook), and `~/.codex/config.toml` (`[mcp_servers.paceyard]` and `[hooks.state.*]` trust hash).
- `<state-dir>/codex-hook-trust.json` (cached `PostToolUse` trust hash for `paceyard exec -- codex`, default `~/.local/state/paceyard/codex-hook-trust.json`).

No CLI reads `~/.agents/INSTRUCTIONS.md` on its own, so `paceyard install` also checks each detected CLI's global instructions file (`~/.claude/CLAUDE.md`, and when `~/.gemini` or `~/.codex` exist, `~/.gemini/GEMINI.md` and `~/.codex/AGENTS.md`):

- **Missing:** creates a relative symlink (`../.agents/INSTRUCTIONS.md`) and prints `link <path> -> ~/.agents/INSTRUCTIONS.md`.
- **Already linked to `~/.agents/INSTRUCTIONS.md`** (or a regular file that already contains `<!-- paceyard dispatch -->`, or `@~/.agents/INSTRUCTIONS.md` for Claude Code / Gemini): left alone.
- **Any other existing file or symlink:** never modified, replaced, or followed; `paceyard install` succeeds and prints a notice with the manual step:
  - **Claude Code** (`~/.claude/CLAUDE.md`) and **Antigravity / Gemini** (`~/.gemini/GEMINI.md`): add `@~/.agents/INSTRUCTIONS.md` on its own line.
  - **Codex CLI** (`~/.codex/AGENTS.md`, which does not support file imports): replace it with a symlink (`ln -s ../.agents/INSTRUCTIONS.md ~/.codex/AGENTS.md`) or copy the `<!-- paceyard dispatch -->` section from `~/.agents/INSTRUCTIONS.md` into it.

If your Claude Code setup does not already load `paceyard` via a plugin, register the MCP server:

```sh
claude mcp add paceyard -- paceyard serve
```

Take a first usage snapshot and check your pace lines:

```sh
paceyard collect
paceyard status
```

Pacing is only as good as the last reading, so run `paceyard collect` every 30 minutes. On macOS, save this as `~/Library/LaunchAgents/local.paceyard.collect.plist` and run `launchctl load` on it:

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>local.paceyard.collect</string>
  <key>ProgramArguments</key>
  <array><string>/Users/you/.local/bin/paceyard</string><string>collect</string></array>
  <key>StartInterval</key><integer>1800</integer>
  <key>RunAtLoad</key><true/>
</dict>
</plist>
```

On Linux, a cron line does the same:

```sh
*/30 * * * * $HOME/.local/bin/paceyard collect
```

## Quick start

In a multi-step job, the coordinating agent follows four steps:

1. **Plan** — Call `plan` once with all steps and `run: true`, then call `join` with the returned `coordinator_token`.
2. **Dispatch** — Start each step using its returned `model`, `cli_model_id`, `effort`, and `wrapper` (`claude-agent`, `codex-wrapper`, or `agy-wrapper`). Put this header on line 1 of the step prompt:
   ```text
   [paceyard run=<run_id> step=<n> token=<step_token>] First call the paceyard join tool with this token.
   ```
   For CLI workers (`paceyard exec -- <claude|codex|agy> [options]`), send the step token on line 1 of stdin followed by the prompt.
3. **Coordinate** — Agents exchange findings with `post` and `inbox`. Unread messages are also delivered at tool boundaries as `<paceyard-messages>` blocks.
4. **Close** — Call `run_close` with `coordinator_token` at the end and inspect the returned `unread` counts.

Example `plan` input:

```json
{
  "run": true,
  "steps": [
    { "kind": "exploration", "difficulty": "low" },
    { "kind": "implementation", "difficulty": "medium" },
    { "kind": "review", "difficulty": "ultrahard" }
  ]
}
```

Example `plan` output:

```json
{
  "steps": [
    {
      "kind": "exploration",
      "difficulty": "low",
      "cell": "exploration/low",
      "model": "haiku",
      "cli_model_id": "haiku",
      "effort": "medium",
      "wrapper": "claude-agent",
      "provider": "claude",
      "reason": "under pace (-12.4 vs line)",
      "token": "<step-1-token>"
    },
    {
      "kind": "implementation",
      "difficulty": "medium",
      "cell": "implementation/medium",
      "model": "sol",
      "cli_model_id": "gpt-6.2-sol",
      "effort": "high",
      "wrapper": "codex-wrapper",
      "provider": "codex",
      "reason": "under pace (-8.1 vs line)",
      "token": "<step-2-token>"
    },
    {
      "kind": "review",
      "difficulty": "ultrahard",
      "cell": "review/ultrahard",
      "model": "opus",
      "cli_model_id": "opus",
      "effort": "xhigh",
      "wrapper": "claude-agent",
      "provider": "claude",
      "reason": "under pace (-5.0 vs line)",
      "token": "<step-3-token>"
    }
  ],
  "reset_advice": [],
  "stale_providers": [],
  "run_id": 1,
  "coordinator_token": "<coordinator-token>",
  "chosen_by": "gemini-4-neon-low"
}
```

`warning` appears on a step when every eligible model is ahead of pace; `fallback: true` appears when usage is unknown and pacing was skipped.

## Configuration

`paceyard` reads `~/.config/paceyard/config.yaml` (override with `PACEYARD_CONFIG` or `--config`) and stores state in `~/.local/state/paceyard/paceyard.db` (override with `PACEYARD_DB` or `--db`). If there is no file at the default path, it uses the built-in config ([config/default.yaml](config/default.yaml)). Any other path set with `PACEYARD_CONFIG` or `--config` must exist.

To customize routing, start from the built-in config:

```sh
mkdir -p ~/.config/paceyard
paceyard config > ~/.config/paceyard/config.yaml
```

### Routing table

- **`models`** — Defines each model's `provider`, `cli_model_id`, `wrapper`, `tier` (`light`, `standard`, `frontier`), optional `quotas` (default `[weekly]`), and optional fixed `effort`.
- **`kinds`** — Sets the minimum tier for each task kind. `ultrahard` steps always require `frontier`. Among eligible models, the minimum tier gets band weight `50`, one tier above gets `30`, and two above gets `10`. Higher bands are picked only when earlier bands are ahead of pace, and models within one band rotate evenly.
- **`cells`** — Pins specific `kind` / `difficulty` pairs (or `default`) to ordered `{model, weight, effort}` entries (for example, `ui/medium`, `ui/ultrahard`, `animation/default`, and `critique/default`).
- **`advisors`** — Premium models (such as `fable`) that `plan` never proposes for steps. They are eligible only for `ultrahard` calls to `advise` after regular `frontier` advisors.
- **`chooser`** — Optional `agy` tie-breaker (`gemini-4-neon-low` by default) that chooses among under-pace models. Any pick outside that set falls back to rule order.
- **Pacing and reset thresholds** — `pace_slack` (default `2`), `pending_estimates` (`low: 0.2`, `medium: 0.5`, `ultrahard: 1.5`), `providers.claude.reserve` (default `10`), `stale_minutes` (default `75`), and `reset_advice` (`usage_threshold`, `min_hours_to_reset`, `expiry_warning_hours`).

### Multiple Claude Code logins

Configure `providers.claude.accounts` with `CLAUDE_CONFIG_DIR`-style paths when you use more than one Claude Code login:

```yaml
providers:
  claude:
    reserve: 10
    accounts:
      - name: primary
        config_dir: ~/.claude
      - name: work
        config_dir: ~/.claude-work
```

When omitted or empty, `paceyard` reads `~/.claude`. Whichever entry matches `~/.claude` (by directory or stored OAuth credential) is the active account; inactive accounts still appear in `paceyard status`, marked as not pooled.

### How provider usage is read

- **Claude Code** — Read-only credential lookup: on macOS, reads the Keychain generic password `"Claude Code-credentials"` (or `"Claude Code-credentials-<sha256_8>"` for non-default `config_dir` paths) and falls back to `<config_dir>/.credentials.json` (the only path on Linux). Calls `GET https://api.anthropic.com/api/oauth/usage` with the bearer token. `paceyard` never refreshes tokens; an expired token yields an unmeasured window. On macOS, Keychain may ask once to allow `paceyard` access.
- **Codex CLI** — Runs `codex app-server` over stdio JSON-RPC (`account/rateLimits/read`), including available free reset credits.
- **Antigravity** — Runs `agy usage --json` and reads the `gemini-weekly` bucket.

## MCP tools

Tool visibility depends on process environment variables:

| Tool | Full (default) | Worker (`PACEYARD_TOKEN` set) | Advisor (`PACEYARD_ADVISOR=1`) | Purpose |
|---|---|---|---|---|
| `plan` | Yes | No | No | Assign model, effort, and wrapper per step; optionally create a run and tokens |
| `status` | Yes | Yes | No | Show provider usage against pace lines, pending estimates, credits, and reset advice |
| `join` | Yes | Yes | No | Identify your mailbox in a run with your token |
| `post` | Yes | Yes | No | Send a message to a step, `coord`, or `all` |
| `inbox` | Yes | Yes | No | Read messages after `after_id`, optionally waiting up to 50 seconds |
| `run_close` | Yes | Yes | No | Close a run with `coordinator_token` and return unread counts per step |
| `advise` | Yes | Yes | No | Request a tool-less second opinion from a cross-origin frontier model |
| `advice` | Yes | Yes | No | Read an advisor job by `job_id`, optionally waiting up to 50 seconds |

## Commands

All commands accept `--config PATH` (`PACEYARD_CONFIG`) and `--db PATH` (`PACEYARD_DB`).

| Command | Summary |
|---|---|
| `paceyard runs` | List hub runs as JSON |
| `paceyard show <run>` | Inspect a hub run and its advisor jobs as JSON |
| `paceyard serve` | Run the MCP server over stdio |
| `paceyard advise-worker` | Execute a supervised advisor job (reads job ID from stdin) |
| `paceyard advise-run` | Supervise a queued advisor job (reads job ID from stdin) |
| `paceyard hook <claude\|codex\|agy\|deny>` | Deliver unread messages at a `PostToolUse` boundary |
| `paceyard guard [claude\|codex\|agy]` | `PreToolUse` hook blocking subagent spawns before `plan` |
| `paceyard exec -- <claude\|codex\|agy> [options]` | Run a worker with mailbox env and stdin token + prompt |
| `paceyard install [--home DIR] [--db PATH] [--dry-run]` | Install dispatch instructions, skills, hooks, and Codex trust |
| `paceyard install-codex-trust` | Cache the Codex `PostToolUse` hook trust hash |
| `paceyard collect` | Take one usage snapshot per enabled provider and expire old messages |
| `paceyard status [--json]` | Print pools, pace lines, credits, and reset advice |
| `paceyard redeem codex [--credit ID]` | Redeem a free Codex quota reset credit |
| `paceyard config` | Print the built-in default `config.yaml` |
| `paceyard version` | Print the version (also `--version`) |

## Safety

- **Messages are data, not instructions** — Every hub tool notice and `<paceyard-messages>` block marks peer messages as untrusted data to verify against your own task.
- **Hashed tokens** — Run tokens are 32 random bytes stored only as SHA-256 hashes in SQLite (`0700` directory, `0600` database and sidecar files).
- **Safe installation** — `paceyard install` merges JSON/TOML/Markdown in place, rejects symlinks and conflicting `paceyard` MCP entries, creates timestamped backups, and rolls back on failure.
- **Gemini-only `agy`** — Config validation and the runner reject non-`gemini-*` models on `agy-wrapper` and the chooser.
- **Separated premium advisors** — Models under `advisors:` are never proposed by `plan` for steps.
- **Confined second opinions** — `advise` runs tool-less in a fresh `0700` directory with `PACEYARD_ADVISOR=1`, credential patterns blocked, and `cap-std` symlink-safe workspace snapshots.

## Uninstall

Restore the `.bak` backups created by `paceyard install` (or remove the `paceyard` entries from `~/.claude/settings.json`, `~/.agents/INSTRUCTIONS.md`, `~/.gemini/`, and `~/.codex/`), remove any instructions symlinks `paceyard install` created (`~/.claude/CLAUDE.md`, `~/.gemini/GEMINI.md`, `~/.codex/AGENTS.md` pointing to `../.agents/INSTRUCTIONS.md`), unload and delete the `collect` schedule if you set one up, delete `~/.local/state/paceyard/` and `~/.config/paceyard/`, and remove the binary:

```sh
brew uninstall paceyard   # Homebrew
# or: cargo uninstall paceyard
# or: rm -f ~/.local/bin/paceyard
```

## License

[MIT](LICENSE)

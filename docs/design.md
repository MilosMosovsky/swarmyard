# Swarmyard Rust Port Design

Swarmyard is a single-binary CLI + stdio MCP server (`swarmyard`) split into a reusable library crate (`swarmyard`) and thin `src/main.rs` binary so a future Tauri desktop app can embed the library directly. All names, MCP server IDs, hooks, skills, and env vars use `swarmyard` (`SWARMYARD_TOKEN`, `SWARMYARD_ADVISOR`, `SWARMYARD_DB`, `SWARMYARD_CONFIG`).

## Go → Rust Module Map

| Go package / file | Rust module | Notes |
|---|---|---|
| `internal/config` | `src/config.rs` | YAML config loader, `claude.accounts`, `ConfigReloader` |
| `internal/pace` | `src/pace/{mod,select}.rs` | Straight-line pace, needed speed, cell bands, cursors, pending |
| `internal/store` | `src/store/{mod.rs,schema.sql}` | Unified v1 SQLite schema, `rusqlite` WAL writer + reader pool |
| `internal/chooser` | `src/chooser.rs` | `agy -p` JSON-schema chooser with `SWARMYARD_ADVISOR=1` |
| `internal/provider` | `src/provider/mod.rs` | `Reading`, `Window`, `Credit`, `Limited`, `ProviderReader` |
| — | `src/provider/fallback.rs` | Shared CLI-first policy (`cli_then_raw`), redirect-free HTTP helpers, HTTP 429 hint parsing |
| `internal/provider/claude` | `src/provider/claude.rs` | `claude` `get_usage` over stdio; read-only OAuth usage fallback on retryable CLI failure |
| `internal/provider/codex` | `src/provider/codex.rs` | `codex app-server` JSON-RPC (`read`, `redeem`, `hook_hash`); read-only `wham/usage` fallback on retryable `read` failure |
| `internal/provider/antigravity` | `src/provider/antigravity.rs` | `agy usage --json` Gemini weekly/5h bucket reader (CLI only) |
| — | `src/provider/grok.rs` | `grok agent stdio` account and billing reader (CLI only) |
| `internal/advice` | `src/advice/{mod,notify}.rs` | Free reset advice + macOS `terminal-notifier` / `osascript` |
| `internal/hub` | `src/hub/{mod,messages,audit}.rs` | Run tokens (SHA-256), bindings, mailboxes, audit queries |
| `internal/advisor` | `src/advisor/{mod,request,jobs,evidence,audit}.rs` | Cross-origin candidate cell, `cap-std` evidence snapshot, jobs |
| `internal/server` | `src/server/{mod,plan,hub,advisor}.rs` | `rmcp` stdio MCP server (`SwarmyardServer`) |
| `internal/guard` | `src/guard.rs` | `PreToolUse` hook guard (`claude`, `codex`, `agy`) |
| `internal/install` + `skills` | `src/install/*.rs`, `src/skills.rs` | Atomic installer + backups/rollback + `skills/swarmyard/SKILL.md` |
| `internal/runner` | `src/runner/{mod,args,codex,agy,agystream,advisor}.rs` | Worker & toolless advisor launchers |
| `internal/push` | `src/push.rs` | `PostToolUse` mailbox delivery (`<swarmyard-messages>`) |
| `cmd/model-pacer/*` | `src/cli/*.rs` + `src/main.rs` | `CliEnv` + subcommands split per unit |

## Crate Choices

- `rmcp` (`server`, `macros`, `schemars`, `transport-io`, `default-features = false`): Official Rust MCP SDK without `chrono` (`RUSTSEC-2026-0543`).
- `schemars` (`derive`, `jiff02`): JSON Schema 2020-12 generation for MCP tool input/output types.
- `tokio` (`full`): Async runtime required by `rmcp`, `reqwest`, concurrent provider collection, and `inbox`/`advice` long-polling.
- `rusqlite` (`bundled`): In-process SQLite 3 with WAL, `BEGIN IMMEDIATE`, `RETURNING`, and zero external `libsqlite3` version drift.
- `reqwest` (`json`, default `rustls`): Update checks, local model servers, and read-only raw usage endpoint fallbacks when the Claude Code or Codex CLI check fails.
- `jiff` (`serde`): Active timezone-aware timestamps (`Timestamp`, `SignedDuration`, system TZ formatting) replacing unmaintained `chrono`.
- `serde`, `serde_json` (`raw_value`), `serde_yaml_ng`, `toml`: Config YAML, Codex TOML verification, and order/raw-preserving JSON edits.
- `cap-std`: Capability-based `Dir` handles matching Go's `os.Root` for symlink-safe evidence snapshotting and config installation.
- `clap` (`derive`), `thiserror`, `regex`, `sha2`, `base64`, `rand`, `uuid`, `libc`: CLI parsing, typed errors, matchers, crypto tokens, process groups (`setpgid`/`setsid`/`killpg`/`fchmodat`).

## Per-Process `rmcp` Tool Set

`SwarmyardServer` implements `rmcp::ServerHandler` directly (`get_info`, `list_tools`, `call_tool`) rather than `#[tool_router]`:
- `#[tool]` requires static literal descriptions, whereas `plan`'s description embeds startup `cfg.kind_names()`.
- Per-process tool visibility is enforced in both `list_tools` and `call_tool` by `ToolMode`:
  - `ToolMode::Empty` (`SWARMYARD_ADVISOR=1`): `get_info` omits `tools` capability, `list_tools` returns empty `ListToolsResult`, `call_tool` rejects all calls.
  - `ToolMode::Worker` (`SWARMYARD_TOKEN` non-empty): exposes `status`, `join`, `post`, `inbox`, `run_close`, `advise`, `advice`; omits and rejects `plan`.
  - `ToolMode::Full`: exposes all eight tools including `plan`.
- Tool execution errors return `Ok(CallToolResult::error(vec![Content::text(err)]))` (matching Go's `IsError: true`), while unknown/disallowed tools return `Err(McpError::invalid_params(...))` or `method_not_found`. Successful tool outputs populate both `structured_content` and JSON `content` via `CallToolResult::structured`.

## Database Schema Rationale

`src/store/schema.sql` consolidates Go's v1–v5 schema directly at `PRAGMA user_version = 1` with no legacy migration path. WAL mode + `foreign_keys = ON` + `busy_timeout = 10000` match Go's concurrency model. `Store` keeps a `Mutex<Connection>` writer (`TransactionBehavior::Immediate` inside `write_tx`) and a pool of read-only connections for `view` so concurrent `status` and `inbox` polls never block on writers. `secureDatabase` enforces `0700` state dir and `0600` regular-file permissions (`O_NOFOLLOW` / `fchmodat`) across DB and `-wal`/`-shm`/`-journal` sidecars before SQLite opens them.

## Config Format

Keep YAML at `~/.config/swarmyard/config.yaml` (`SWARMYARD_CONFIG` overrides). YAML preserves inline flow maps/lists for compact routing tables (`config/default.yaml`). `providers.claude.accounts` adds optional `{name, config_dir}` entries (`CLAUDE_CONFIG_DIR` style); empty/omitted reads `CLAUDE_CONFIG_DIR` or `~/.claude`. Active account is whichever account's canonical `config_dir` or signed-in account matches the default login. `ClaudeReader` asks the CLI first (Claude Code renews its own sign-in) and reads credentials read-only only when falling back to the raw OAuth usage endpoint after a retryable CLI failure. Tokens are never stored, refreshed, or logged.

## Provider Usage Reading and Fallback

`src/provider/fallback.rs` provides `cli_then_raw`, which every provider with a fallback calls through `ProviderReader::read_with_limits(allow_raw)`. The CLI always runs first. Only a `CliFailure::Retryable` triggers the raw endpoint, and only when `allow_raw` is `true`. `CliFailure::Final` (signed-out, API-key account, or Claude login change) never calls the raw endpoint. HTTP helpers disable redirects, time out after 30 s, cap responses at 1 MiB, mark header values sensitive, and omit tokens, account IDs, headers, URLs, and bodies from errors.

- **Claude Code (`src/provider/claude.rs`)** — Runs `claude -p` `get_usage` over stdio with API-key and backend override variables stripped and `CLAUDE_CONFIG_DIR` set only for non-default folders. A signed-out answer (`rate_limits_available: false`) returns unmeasured without fallback. On retryable CLI failure with an unchanged login hash (read from `.claude.json` and checked before and after CLI and raw calls), calls `GET https://api.anthropic.com/api/oauth/usage` with `anthropic-beta: oauth-2025-04-20` and a bearer token read read-only from macOS Keychain (`Claude Code-credentials`, or `Claude Code-credentials-<first 8 hex of sha256(config_dir)>` for non-default dirs; 5 s timeout, 256 KiB cap) or `<config_dir>/.credentials.json` (regular file, 256 KiB cap). Expired tokens are skipped. `refreshToken` is never read. Multi-account reads hash each account's `<id>:<active>` pair and fail with an empty hash if the default active login changes mid-check.
- **Codex (`src/provider/codex.rs`)** — Runs `codex app-server` `account/rateLimits/read`. RPC errors indicating signed-out or API-key auth are `CliFailure::Final`. On retryable failure, calls `GET https://chatgpt.com/backend-api/wham/usage` with `tokens.access_token` (and `ChatGPT-Account-Id: <tokens.account_id>` when present) read read-only from `$CODEX_HOME/auth.json` or `~/.codex/auth.json` (1 MiB cap). API-key auth modes (`apikey`/`api_key`/`api-key`, or non-empty `OPENAI_API_KEY` without `auth_mode`) and missing tokens skip the raw call. `refresh_token` is never read. Reset credits are mapped only when present in the raw payload; `redeem` and `hook_hash` remain CLI-only.
- **Antigravity (`src/provider/antigravity.rs`)** — CLI only (`agy usage --json`). Reads `gemini-weekly` and optional `gemini-5h`. No raw fallback because the internal endpoint, headers, and keyring/file token schema are unconfirmed.
- **Grok (`src/provider/grok.rs`)** — CLI only (`grok agent stdio`). Queries `_x.ai/auth/info` and `_x.ai/billing`. No raw fallback because xAI documents no subscription usage endpoint or confirmed `auth.json`/team-check contract; never opens Grok's sign-in file.
- **OpenCode (`src/provider/local.rs`)** — Probes loopback Ollama/LM Studio servers for model availability only. No quota and no raw usage endpoint.

### Raw refusal cooldown (`src/usage_turn.rs`)

HTTP 429 responses from a raw endpoint are returned as `Limited` hints (including on partial multi-account Claude successes) and saved in `usage_refusals` when local logging is enabled. `Turn` tracks `raw_until` and `raw_refusals` separately from the CLI schedule: a refused raw request sets `allow_raw = false` until `raw_until` but never delays CLI checks. `Retry-After` is clamped between 10 minutes and 24 hours; without it, backoff doubles from 15 minutes to 30 and caps at 60 minutes. When `requests_remaining == 0` with `requests_reset`, `raw_until` is at least `min(requests_reset, now + 24 h)`. Cooldown state clears only after a good reading with no active raw wait.

### Last good reading reuse (`src/store/mod.rs`, `src/pace/mod.rs`)

When a reading fails, `Store` reuses the latest `Ok` reading only when the provider matches: for Claude (`providers::reports_login("claude") == true`), the stored `reading_logins.login` hash must match the failed reading's hash (empty hashes never reuse a reading). Codex hashes the account and user in `auth.json`; a failed reading without a hash reuses the latest `Ok` reading only when that one has none either. Antigravity and Grok have no hash, so their latest `Ok` reading is reused. In `src/pace/mod.rs`, `LAST_READING_LASTS` caps failed-reading staleness at 24 hours so swarms reuse a last good reading for up to 24 hours while newer reads fail, then wait for a new one.

## Pacing

`swarmyard` tracks both straight-line `ahead` (percentage points relative to the straight pace line) for eligibility and **needed speed** (`(target - used - pending) / time until reset`, divided by `target / window length`) for ranking models:

- `1.0` means steady use from now until reset hits the target exactly; below `1.0` is ahead of pace. For example, `80%` remaining with `3` of `7` days left is `1.87x` normal speed.
- Within a quota's pooled accounts, `swarmyard` uses fresh accounts over stale ones and takes the best pooled account (lowest `ahead`, highest `speed`). For a model with multiple quotas, it uses the most constrained quota (highest `ahead`, lowest `speed`).
- Within the highest eligible weight band, the model with the highest needed speed wins. Models within `0.10` of the top speed count as tied: they rotate by cursor, and only those tied models are sent to the optional AI chooser (single-candidate steps skip the chooser).
- As each step in a batch is assigned, its `pending_estimates` is added immediately so later steps see the lower speed and spread across providers automatically.
- When every model in a cell is ahead of pace, `swarmyard` picks the one with the highest needed speed and keeps the `warning` showing when its quota frees up.

## Implementation Split (5 Disjoint Units)

### U1: `config` + `pace` + `store` + `chooser`
- **Owns:** `src/config.rs`, `src/pace/{mod,select}.rs`, `src/store/{mod.rs,schema.sql}`, `src/chooser.rs`.
- **Port from `ref/`:**
  - Code: `ref/internal/config/config.go`, `ref/internal/pace/{pace,select}.go`, `ref/internal/store/store.go`, `ref/internal/chooser/chooser.go`.
  - Tests: `ref/internal/config/config_test.go`, `ref/internal/pace/select_test.go`, `ref/internal/store/store_test.go`, `ref/internal/chooser/chooser_test.go` (drop Go v1–v4 migration tests; add `claude.accounts` validation + v1 schema checks).
- **Fixtures:** None (uses `config/default.yaml` + inline YAML).
- **Depends on:** `crate::provider::{Reading, Window, Credit, ReadingStatus, QUOTA_WEEKLY}`, `crate::ADVISOR_ENV`.

### U2: Providers (`claude`, `codex`, `antigravity`) + `advice` + `collect`/`status`/`redeem`
- **Owns:** `src/provider/{mod,claude,codex,antigravity}.rs`, `src/advice/{mod,notify}.rs`, `src/cli/{collect,status,redeem}.rs`.
- **Port from `ref/`:**
  - Code: `ref/internal/provider/provider.go`, `ref/internal/provider/claude/claude.go` (replace `cswap` subprocess with macOS Keychain `"Claude Code-credentials[-<sha256_8>]"` + `<dir>/.credentials.json` + `GET https://api.anthropic.com/api/oauth/usage` with `anthropic-beta: oauth-2025-04-20`, parsing `five_hour`, `seven_day`, `seven_day_*`), `ref/internal/provider/codex/codex.go`, `ref/internal/provider/antigravity/antigravity.go`, `ref/internal/advice/{advice,notify}.go`, `ref/cmd/model-pacer/{collect,status,redeem}.go`.
  - Tests: `ref/internal/provider/{claude/claude_test.go,codex/codex_test.go,antigravity/antigravity_test.go}`, `ref/internal/advice/advice_test.go`, `ref/cmd/model-pacer/{collect_test.go,redeem_test.go}`.
- **Fixtures:** Copy `ref/testdata/codex-ratelimits.json` -> `tests/fixtures/codex-ratelimits.json`; replace `ref/testdata/cswap-list.json` with synthetic `/api/oauth/usage` + `.credentials.json` fixtures covering expired tokens, active matching, `five_hour`, `seven_day`, and scoped `seven_day_*`.
- **Depends on:** `config::{Config, ClaudeAccount, ResetAdviceConfig}`, `store::Store`, `pace::assess`, `server::{status, fixed_config}`, `hub::Hub`, `cli::CliEnv`.

### U3: MCP Server (`plan`, `hub`, `advisor`, `serve`)
- **Owns:** `src/hub/{mod,messages,audit}.rs`, `src/advisor/{mod,request,jobs,evidence,audit}.rs`, `src/server/{mod,plan,hub,advisor}.rs`, `src/cli/serve.rs`.
- **Port from `ref/`:**
  - Code: `ref/internal/hub/{hub,messages,audit}.go`, `ref/internal/advisor/{request,jobs,evidence,audit}.go`, `ref/internal/server/{server,hub,advisor}.go`, `ref/cmd/model-pacer/serve.go`.
  - Tests: `ref/internal/hub/{hub,messages}_test.go`, `ref/internal/advisor/{request,jobs}_test.go`, `ref/internal/server/{server,hub,advisor}_test.go`, `ref/cmd/model-pacer/serve_test.go`.
  - *Note:* In `hub::envelope`, explicitly escape `<`, `>`, `&` as `\u003c`, `\u003e`, `\u0026` after `serde_json` serialization (`serde_json` does not escape HTML by default).
- **Fixtures:** None (uses `config/default.yaml`).
- **Depends on:** `config::*`, `pace::*`, `store::{Store, Tx, Pending}`, `chooser::Chooser`, `advice::{Advice, evaluate}`, `provider::{Reading, Credit}`, `cli::CliEnv`.

### U4: `guard` + `install` + `skills`
- **Owns:** `src/guard.rs`, `src/install/{mod,hooks,codex,agy,json,diff}.rs`, `src/skills.rs`, `skills/swarmyard/SKILL.md`, `src/cli/{guard,install}.rs`.
- **Port from `ref/`:**
  - Code: `ref/internal/guard/guard.go`, `ref/internal/install/{install,hooks,codex,agy,json,diff}.go`, `ref/skills/{skills.go,model-pacer/SKILL.md}`, `ref/cmd/model-pacer/{guard,install}.go`.
  - Tests: `ref/internal/guard/{guard_test.go,review_test.go}`, `ref/internal/install/{codex_test.go,rollback_test.go}`, `ref/cmd/model-pacer/{guard_test.go,install_test.go}`.
- **Fixtures:** Copy `ref/testdata/guard/{agy-child.json,agy-spawn.json,agy-transcript.jsonl,codex-spawn.json,codex-transcript.jsonl}` -> `tests/fixtures/guard/` (preserve external transcript schemas; test `swarmyard` / `swarmyard_swarmyard` alongside legacy server aliases if retained).
- **Depends on:** `runner::{hook_command, shell_command, codex_hook_hash, Runner, CODEX_SESSION_CONFIG}`, `cli::CliEnv`, `TOKEN_ENV`, `ADVISOR_ENV`.

### U5: `runner` + `push` + remaining CLI commands
- **Owns:** `src/runner/{mod,args,codex,agy,agystream,advisor}.rs`, `src/push.rs`, `src/cli/{mod,exec,hook,advisor,audit}.rs`.
- **Port from `ref/`:**
  - Code: `ref/internal/runner/{runner,args,codex,agy,agystream,advisor}.go`, `ref/internal/push/hook.go`, `ref/cmd/model-pacer/{main,exec,hook,advisor,audit}.go`.
  - Tests: `ref/internal/runner/{runner,args,advisor}_test.go`, `ref/cmd/model-pacer/{exec,hook,advisor,audit}_test.go`.
- **Fixtures:** Copy and rebrand `model-pacer`/`PACER_*`/`MODEL_PACER_*` -> `swarmyard`/`SWARMYARD_*` from `ref/testdata/hooks/*` -> `tests/fixtures/hooks/` and `ref/internal/runner/testdata/*` -> `tests/fixtures/runner/`.
- **Depends on:** `config::*`, `store::Store`, `pace::Assignment`, `hub::{Hub, Agent, Participant, envelope}`, `advisor::{Jobs, JobAudit}`, `server::{Deps, hub_tool_names, fixed_config}`, `advice::DesktopNotifier`, `provider::{claude::ClaudeReader, codex::CodexClient, antigravity::AntigravityReader}`, `guard::host_online`, `skills::{SKILL_PATH, swarmyard_skill}`, `cli::{collect, status, redeem, serve, guard, install}::run`.

# Changelog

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

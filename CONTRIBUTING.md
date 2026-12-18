# Contributing

Thanks for helping. `swarmyard` is a single Rust binary and library crate. Changes that keep it small, direct, and well-tested are easy to merge.

## Ground rules

- Keep every concept under one canonical owner; avoid duplicate logic or parallel configuration paths.
- Check every claim, path, flag, and schema against the code and tests.
- Never include real credentials, OAuth tokens, account names, personal emails, or local user home paths in issues, PRs, fixtures, or tests.

## Build and test

```sh
cargo build
cargo test
cargo clippy --all-targets
cargo fmt --check
```

## Pull requests

Keep pull requests focused, explain the why, and ensure `cargo test` and `cargo clippy --all-targets` pass cleanly before opening a PR.

## Releases

Update `CHANGELOG.md` before tagging `vX.Y.Z`.

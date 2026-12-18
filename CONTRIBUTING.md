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

1. Set the version in `Cargo.toml`, `desktop/Cargo.toml` and `desktop/tauri.conf.json` (a test compares them), and give it a section in `CHANGELOG.md`, which becomes the release notes.
2. When main is green, push the tag `vX.Y.Z`. The release workflow runs all checks again, builds, signs and publishes. Installed copies update themselves from it.

Start the workflow by hand to build and sign everything without publishing.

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

## New models

The skill [`update-models`](.claude/skills/update-models/SKILL.md) looks for new models, re-evaluates all defaults, suggests changes to the task groups, and prepares the pull request. It also says how the defaults and the list of updates for users belong together.

## Releases

1. Set the version in the workspace's `Cargo.toml`, and give it a section in `CHANGELOG.md`, which becomes the release notes.
2. If `config/default.yaml` changed, copy it to `tests/fixtures/configs/v<version>.yaml`. Never change or remove the older ones: the tests load the config of every release, because users have those files.
3. Push it to main. The release workflow sees a version that is not published yet, runs all checks, builds, signs, checks the signatures, publishes and creates the tag `vX.Y.Z`. Installed copies update themselves from it.

A push that keeps the version publishes nothing. If a release fails, push the fix: the version is still unpublished, so it tries again.

Start the workflow by hand to build and sign everything without publishing.

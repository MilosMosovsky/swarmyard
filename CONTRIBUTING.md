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
3. Push it to main. The release workflow runs the tests on every push to main. When `Cargo.toml` holds a version that is not published yet, it also builds all four targets in parallel, joins and bundles the macOS app, packages and signs the release files, checks the signatures, publishes the release, and creates the tag `vX.Y.Z`. Installed copies update themselves from it.

A push that keeps an already-published version runs the tests at once and publishes nothing. Pushes with an unpublished version wait for each other, so a push during a release waits too, and then only runs the tests if that release succeeded. If a single job fails because of a runner or network issue, choose **Re-run failed jobs** on the workflow run: GitHub keeps the finished artifacts from the other jobs and repeats only what failed. Do not retry a run whose version a later run has published: it would build it again, and then refuse to publish. If a release fails because of a code or config bug, push the fix: the version is still unpublished, so the next push tries again.

Start the workflow by hand to run the checks, builds, signing, and signature check on its own queue and upload the release files and notes as a downloadable artifact without publishing a release or creating a tag.

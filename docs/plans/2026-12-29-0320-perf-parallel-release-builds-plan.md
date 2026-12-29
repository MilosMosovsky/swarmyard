---
title: Parallel release builds - Plan
type: perf
date: 2026-12-29
artifact_contract: ce-unified-plan/v1
product_contract_source: ce-plan-bootstrap
execution: code
---

# Parallel release builds - Plan

## Goal Capsule

- **Objective:** A fix merged to main reaches users in about half an hour instead of two hours, and one failed machine does not cost the whole release.
- **Means:** One matrix job per target with its own cache (KTD1), then a short packaging job and a short signing job (KTD3, KTD4).
- **Authority:** Requirements win over technical decisions, and technical decisions win over unit details.
- **Execution profile:** One pull request. The work is workflow and packaging configuration, so prove it with a trial release before the merge.
- **Stop conditions:** Stop and ask if a trial release differs from v0.8.0 in file names, archive layout or signature format, or if the plan would need paid runners.
- **Finishing:** The implementer opens the pull request. Merging it publishes a release only if main then holds an unpublished version.

---

## Product Contract

### Summary

Split the release into parallel jobs: four builds, the tests, one packaging job and one signing job.
Give each build a dependency cache that later releases reuse.
Publish the same files, with the same names and signatures, as today.

### Problem Frame

Release 0.8.0 took 118 minutes with no time spent waiting for a runner.
One Intel Mac compiled the program for release six times in a row: the app twice and the command-line tool four times.
It then compiled a test build to check the signatures.

| Part of 0.8.0 | Minutes |
|---|---|
| Tests, before the build may start | 14 |
| App for Apple Silicon and Intel | 35 |
| Command-line tool for four targets | 58 |
| Signature check | 9 |
| Setup and upload | 2 |

The release job never had a Rust cache, and the history gives no reason.
The test jobs have one, but it holds debug builds, which a release build cannot use.

A long single job is also fragile.
The first 0.8.1 attempt lost its runner after 89 minutes, and the retry started from zero.
Release 0.8.1 had already waited 66 minutes for 0.8.0, because only one release runs at a time.

### Requirements

**Speed**

- R1. The four targets build at the same time, each in its own job.
- R2. A release build reuses compiled dependencies from an earlier release on main.
- R3. Builds start alongside the tests, not after them.
- R4. A push to main runs the test suite once.

**Safety**

- R5. Nothing is published until all tests, all builds and the signature check have passed.
- R6. Only the signing job can read the signing key.
- R7. Retrying a failed job keeps the finished work of the other jobs in that run.
- R8. A trial release never blocks, replaces or publishes a real release.

**Compatibility**

- R9. A release has the same nine files as v0.8.0, with the same naming pattern and archive layout.
- R10. Installed copies and `scripts/install.sh` accept the new release without any change to them.
- R11. macOS builds stay on GitHub's free Intel runners.

### Key Decisions

- **One matrix job per target, each with its own cache** (session-settled: user-directed — chosen over one long serial job: a small program must not take hours to release). Governs R1, R2.
- **Tests and builds run side by side** (session-settled: user-approved — chosen over tests first: a failing test may waste build time, but every good release is faster). Governs R3, R5.
- **Intel Macs stay** (session-settled: user-approved — chosen over faster Apple Silicon runners: GitHub left those jobs without a machine until they were cancelled). Governs R11.
- **Signing happens in one short final job** (session-settled: user-approved — chosen over signing on the build machines: compile steps never see the key). Governs R6.
- **Trials get their own queue** (session-settled: user-approved — chosen over the shared queue: a waiting trial could replace a waiting release). Governs R8.

### Success Criteria

- The first release without a cache takes at most 35 minutes from the start of its run.
- The next release, with caches, takes at most 20 minutes.
- These are estimates from the 0.8.0 step times, not measurements. U5 records the real numbers.
- GitHub deletes a cache that nobody used for 7 days, and a new Rust version starts a new one. A release after either takes as long as the first.

### Scope Boundaries

- No change to application code, compiler settings or dependencies.
- No new platforms, paid runners or Apple notarization.
- Pushes to main still queue behind a running release. This is considered and not changed: at about half an hour the wait is short, and the queue is what stops two runs from publishing the same version. Reconsider it if releases regularly wait.
- No job time limits. A lost runner already ends the job, and shorter jobs lose less. Reconsider if a job hangs.

#### Deferred to Follow-Up Work

- Publishing Swarmyard through Homebrew. The current step has never published anything: its token is not set, and the tap holds only `agentyard`.
- Making the slow macOS tests faster. They take about 12 minutes on Intel and will become the longest part once builds are cached.

---

## Planning Contract

### Key Technical Decisions

- KTD1. **One matrix with four rows owns all compiling.** The macOS rows build the app and the command-line tool. The Linux rows build only the tool. A failing row does not cancel the others. (session-settled: user-directed — chosen over one serial job: a small program must not take hours to release)
- KTD2. **macOS rows build the tool with plain `cargo`, in the same target folder as the app.** GoReleaser used `cargo zigbuild` for all four targets, so the app and the tool shared nothing. Set `MACOSX_DEPLOYMENT_TARGET` to 11.0 for the whole job, as Tauri already does for the app. Linux rows keep `cargo zigbuild` with the musl targets, which keeps the binaries static.
- KTD3. **Tauri compiles each half, and a separate job joins them.** `tauri build --target universal-apple-darwin` only builds both targets and calls `lipo`, so the halves can come from different machines. Each macOS row uses `--no-bundle`. The packaging job runs `lipo` and then `tauri bundle --target universal-apple-darwin`.
- KTD4. **The app's update archive is made without the key and signed later.** Tauri's updater step stops without a private key, and `--no-sign` might also skip the ad-hoc signature that macOS needs. So the packaging job leaves `createUpdaterArtifacts` off and archives the finished `.app` itself, without macOS metadata files. The signing job signs it with `tauri signer sign --app-version`, which binds the version as Tauri does now.
- KTD5. **A repository script replaces GoReleaser.** Importing finished binaries and merging split builds are both features of the paid GoReleaser Pro. What remains is four archives, a checksum list, two signatures and an upload. `scripts/release-files.sh` already does part of this, so it becomes the only owner of release packaging.
- KTD6. **The signature check runs before anything is uploaded.** The files are local to the signing job, so no draft is needed first. `gh release create` then uploads to a draft and publishes it as its last call. Users never see a partial release.
- KTD7. **Release caches are saved only from main, one per target.** `Swatinem/rust-cache` prunes the project's own crates and falls back to an older cache when the lock file changes. The same save rule applies to the test jobs, because the repository already holds 10.4 GB of caches and pull requests store their own copies. The signature check restores the cache of the Linux tests and never saves one. For that, both jobs need the same `shared-key` and the same `CARGO_*` settings, because the action puts the job name and those variables into the key. Zig's separate cache is turned off: it saves up to 117 MB per run, and the compiled C libraries are in the target folder anyway.
- KTD8. **The release workflow owns testing on main.** `ci.yml` keeps pull requests and the reusable call, and loses its own push trigger. The release workflow always runs the tests, and runs the builds only when a version is due. A push without a new version is still tested. The release queue is set to `queue: max`: by default GitHub keeps only one waiting run and cancels it when another arrives, which would drop both the tests and the release of that push.
- KTD9. **Artifacts of the same run carry files between jobs.** GitHub keeps them when only failed jobs are retried. Uploads may overwrite, so a job that fails after its upload can run again.

### High-Level Technical Design

```mermaid
flowchart TB
  P[Push to main] --> V[version: is this version published?]
  P --> C[checks: Linux and macOS tests]
  V -->|not due| N[no build, no release]
  V -->|due| B
  subgraph B[build: one matrix, four jobs in parallel]
    M1[app and tool, Apple Silicon]
    M2[app and tool, Intel Mac]
    L1[tool, Linux arm64]
    L2[tool, Linux x64]
  end
  B -->|all four done| A[package-app: join, bundle, dmg, app archive]
  A --> S[publish: tool archives, sign, verify]
  C --> S
  S -->|push or tag| R[GitHub release]
  S -->|trial| T[downloadable files only]
```

GitHub lets a job wait for a whole matrix, not for single rows. The slowest of the four builds therefore decides when packaging starts. The two macOS rows are expected to be the slowest.

| Job | Runner | Reads the signing key | Can write releases |
|---|---|---|---|
| version | Linux | no | no |
| checks | Linux and Intel Mac | no | no |
| build (4 rows) | Intel Mac for macOS, Linux x64 for Linux | no | no |
| package-app | Intel Mac | no | no |
| publish | Linux x64 | signing step only | yes |

### Risks & Dependencies

| Risk | Handling |
|---|---|
| The app from joined halves does not start or update | U5 installs the trial app and checks both halves and the ad-hoc signature |
| Uploaded artifacts lose the executable bit | U3 sets it on the tools and U4 on the joined app program. Both are checked in the finished archives |
| A plain `cargo` Mac build needs a newer macOS than the zig build did | U5 compares the minimum version in both halves with v0.8.0 |
| The caches exceed GitHub's 10 GB limit and push each other out | KTD7 limits who saves, and U5 records the sizes after the first release |
| More macOS jobs wait for a runner | One release needs three Macs at once, and R4 removes the fourth |

### Deferred to Implementation

- Whether building the app and the tool in one target folder makes Cargo rebuild shared dependencies because their features differ. The trial log shows it. If it does, build both packages in one Cargo call.
- The exact artifact names and the number of upload steps.

### Sources & Research

- Timings: [release run for 0.8.0](https://github.com/MilosMosovsky/swarmyard/actions/runs/52381678970) and [release run for 0.8.1](https://github.com/MilosMosovsky/swarmyard/actions/runs/52400258127).
- The reason for Intel runners: [pull request 33](https://github.com/MilosMosovsky/swarmyard/pull/33).
- Universal builds in Tauri 2.13.1: `crates/tauri-cli/src/interface/rust/desktop.rs`. Updater signing: `crates/tauri-cli/src/bundle.rs`.
- GoReleaser Pro limits: the `prebuilt` builder and the split and merge pages of its documentation.
- Reader of the release files: `src/update.rs`, which expects `swarmyard` at the root of the archive and two spaces between checksum and name.

---

## Implementation Units

### U1. Test once per push and share caches sensibly

- **Goal:** Main is tested by one workflow, and only main stores test caches.
- **Requirements:** R4, KTD7, KTD8.
- **Dependencies:** none.
- **Files:** `.github/workflows/ci.yml`, `.github/workflows/release.yml`, `README.md`.
- **Approach:**
  1. Bring the branch up to main first. It starts at 0.6.0 and main is at 0.8.1.
  2. Remove the push trigger from `ci.yml`.
  3. Let the `checks` job in `release.yml` run for every trigger, without waiting for `version`.
  4. Save the Rust caches only on main.
  5. Point the README badge at the workflow that now tests main.
- **Test expectation:** none -- workflow configuration. The runs in U5 prove it.
- **Verification:** A pull request runs the tests once and saves no cache.

### U2. Build the four targets in a matrix

- **Goal:** Four parallel jobs produce every compiled file of a release.
- **Requirements:** R1, R2, R3, R11, KTD1, KTD2, KTD3, KTD7, KTD9.
- **Dependencies:** U1.
- **Files:** `.github/workflows/release.yml`.
- **Approach:**
  1. Replace the compile steps of the `release` job with a `build` matrix that needs only `version`.
  2. Give each row its target, its runner and whether it builds the app.
  3. Add the Rust cache with the target in its key.
  4. Install zig and `cargo-zigbuild` only in the Linux rows, with zig's own cache off.
  5. Keep the check that a build changed no tracked file.
  6. Upload the tool, and on macOS also the unbundled app program.
- **Patterns to follow:** the pinned action versions and the `TRIAL` handling in the current `release.yml`.
- **Execution note:** Prove this with a trial run, not with unit tests.
- **Test expectation:** none -- workflow configuration. The trial in U5 proves it.
- **Verification:** A trial run shows four build jobs starting together, and each uploads a program for its own architecture.

### U3. Package and sign without GoReleaser

- **Goal:** One script turns the compiled files into the exact file set of a release.
- **Requirements:** R9, R10, KTD4, KTD5.
- **Dependencies:** none.
- **Files:** `scripts/release-files.sh`, `scripts/release-files-test.sh` (new), `.github/workflows/ci.yml`, `.goreleaser.yaml` (delete), `src/update.rs` (only the signature test).
- **Approach:**
  1. Give the script a folder of compiled files, the version and an output folder.
  2. Make the four tool archives with `LICENSE`, `README.md` and an executable `swarmyard` at the root.
  3. Sign the app archive and write `latest.json` from that signature. The release notes go beside the output folder, and the app's signature file is not kept, so the folder holds only the nine files.
  4. Write `checksums.txt` for the four archives, the app archive and the disk image, then sign it.
  5. Collect everything in one folder, and read that folder in `the_built_release_is_signed`.
  6. Let `the_built_release_is_signed` take another folder and public key from the environment. The script test uses it to check signatures, so there is no second verifier.
  7. Run the script test in the Linux test job, which needs bun for the signing tool.
- **Patterns to follow:** the existing changelog and `latest.json` code in `scripts/release-files.sh`.
- **Execution note:** Write the script test first, with small stand-in files and a throwaway signing key.
- **Test scenarios:** The script test catches wrong names, layout and signatures. It does not catch a broken real binary, which U5 covers.
  - Version 1.2.3 with all inputs produces exactly the nine expected file names.
  - Each tool archive lists `LICENSE`, `README.md` and `swarmyard` at its root, and `swarmyard` is executable even when the input was not.
  - `checksums.txt` has six lines, each a checksum, two spaces and a file name, and every checksum matches its file.
  - Both signatures verify against the throwaway public key.
  - `latest.json` names both macOS platforms with the same address and signature.
  - A missing Linux program makes the script fail and names the missing file.
  - A version without a changelog section makes the script fail, as today.
- **Verification:** The script test passes on Linux and macOS.

### U4. Join the app, verify and publish

- **Goal:** Two short jobs turn the matrix output into a published release or a trial download.
- **Requirements:** R5, R6, R7, R8, KTD3, KTD4, KTD6, KTD9.
- **Dependencies:** U2, U3.
- **Files:** `.github/workflows/release.yml`, `CONTRIBUTING.md`.
- **Approach:**
  1. `package-app` needs `version` and `build`. It downloads both app halves, joins them where Tauri expects the universal program, and makes the result executable, because `lipo` keeps the mode of its inputs. It bundles the app and the disk image, checks the app's signature, archives the app per KTD4, and uploads the archive and the disk image, never the bare `.app` folder.
  2. `publish` needs `version`, `checks`, `build` and `package-app`. The checkout keeps no credentials, and the signing tool is installed before the key is available. It runs the packaging script with the signing key set on that step only.
  3. It runs the existing signature test, using the Linux test cache.
  4. On a push or tag it first refuses to continue if the version's tag already belongs to another commit, as the current workflow does. `gh release create --target` ignores the commit when the tag exists.
  5. It then creates the release for this commit, marked as a prerelease when the version has a suffix. On a trial it uploads the files instead.
  6. Give trial runs a queue name of their own.
  7. Update the release steps in `CONTRIBUTING.md`, including how to retry one failed job.
- **Test scenarios:**
  - A trial run uploads nine files, creates no release and no tag, and does not wait for a running release.
  - With one build job failed, `publish` does not run. Retrying the failed job completes the release without rebuilding the others.
  - With a failing test, `publish` does not run even when all builds pass.
  - A push that keeps a published version runs the tests and no builds.
  - A version whose tag points to another commit fails before anything is uploaded.
- **Verification:** The scenarios hold on real runs. Reading the workflow is enough for the failing-test case, because it is the same `needs` rule.

### U5. Prove it with a trial release

- **Goal:** Evidence that the new release equals the old one and is as fast as planned.
- **Requirements:** R1 to R11 and the Success Criteria.
- **Dependencies:** U1, U2, U3, U4.
- **Files:** none. Record the results in the pull request.
- **Approach:**
  1. Start a trial from the branch and compare its files with v0.8.0: names, archive layout, architectures, static Linux programs and minimum macOS version.
  2. Open the app from the disk image and from the update archive, and check its ad-hoc signature.
  3. Confirm in the log that the signature check restored the Linux test cache.
  4. Record the time of every job. The trial has no caches, so it measures the first release.
  5. After the merge, record the time and cache sizes of the next two releases.
- **Test expectation:** none -- this unit runs checks and changes no files.
- **Verification:** The pull request holds the comparison and the timings, and says which checks wait for the next real release.

---

## Verification Contract

| Gate | Command or evidence | Applies to |
|---|---|---|
| Formatting | `cargo fmt --all --check` | U3 |
| Lints | `cargo clippy --workspace --all-targets --locked -- -D warnings` | U3 |
| Tests | `cargo test --workspace --locked` | U3 |
| Packaging script | `sh scripts/release-files-test.sh` | U3 |
| Workflow syntax | `actionlint` on both workflow files. Version 1.7.12 wrongly rejects `queue`; ignore only that message | U1, U2, U4 |
| Trial release | A run started by hand from the branch, green, with nine files | U2, U4, U5 |
| Speed without caches | Trial run at most 35 minutes, not counting time waiting for a runner | U5 |
| Speed with caches | Second release after the merge at most 20 minutes, not counting time waiting for a runner | U5 |

---

## Definition of Done

- All tests and the trial release pass on the final commit of the branch.
- The trial files match v0.8.0 in every point that U5 lists.
- No step outside the signing step can read the signing key.
- `.goreleaser.yaml` and every mention of GoReleaser in the workflows are gone.
- `CONTRIBUTING.md` describes the new release and how to retry it.
- Leftovers of attempts that did not work are removed from the branch.
- The speed with caches is recorded after the second real release. It cannot be proven before the merge, so it does not block it.

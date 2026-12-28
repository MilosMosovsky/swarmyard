# Single-Subscription Support — Final Implementation Plan

## 1. Design Comparison Against the Codebase

Both submitted designs diagnosed the same core defects, and both contained small claims that did not survive code verification or coordinator measurements.

### Verified Corrections and Trade-offs

| Area | "Smallest Safe Change" | "One Owner" (`src/routing.rs`) | Verified Code Reality & Decision |
|---|---|---|---|
| **Eligibility ownership vs. PR #28** | Patches `installed_cell`, `light_cell`, `select.rs`, `budget.rs`, `chooser.rs` separately. | Consolidates *both* static eligibility and live quota/pacing logic into `src/routing.rs`. | **Keep a static-only single owner (`src/eligibility.rs`).** Open PR #28 also touches `src/config.rs`, `src/swarm/budget.rs`, `src/pace/select.rs`, and `src/swarm/plan.rs`. Putting **static** eligibility (`kind`, `difficulty`, `edits`, `installed`, `enabled`, `image`, fallback) in a new `src/eligibility.rs` enforces one owner without rewriting live pacing or creating large merge conflicts in PR #28. |
| **Default YAML vs. runtime fallback** | Keeps `config/default.yaml` and `config/more-providers.yaml` unchanged; relies entirely on runtime fallback. | Also leaves both YAML files unchanged; adds fallback on `AtLimit`/`ReserveSpent` too. | **Visible fallback in YAML + runtime stand-in for saved configs; strict on `AtLimit`.** `config/default.yaml` adds `neon` and `helium` after `astra` (prioritized) and `opus` in `cells.{ui,animation,critique}.default`. `config/more-providers.yaml` adds `grok-4-7` to `levels.light` and `cells.{ui,animation,critique}.default` (and `config_edit::add_provider_text` appends it to existing pinned cells). Saved configs are never rewritten and fall back at runtime for missing **and** switched-off providers. A pinned list whose enabled models are only at limit still waits (`AtLimit`). |
| **`profiles::with_own_models` trap** | Missed. | Missed. | Verified at `src/profiles.rs`: `.zip([50, 20])` silently truncates models 3 and 4 when `cells.{ui,animation,critique}` have 4 entries. Must switch to `default_pin_weight(idx)` (`50, 20, 18, 17`). |
| **`agy` sandbox flags** | Drops `--sandbox`/`--mode`; adds 3 keys to `agy_settings`. | Proposes `--mode plan` for readers (unmeasured). | **No `--mode` and no `--sandbox` flags.** Measured on real `agy 1.6.4`: `--sandbox --mode accept-edits` causes normal commands to be refused and workers to exit with no answer, and `--mode plan` is unmeasured. Adding `"allowNonWorkspaceAccess": false`, `"enableTerminalSandbox": true`, `"toolPermission": "proceed-in-sandbox"` to `agy_settings` (`src/runner/lockdown.rs:90-92`) protects **both** reading and editing workers. Note: `tests/fixtures/runner/agy.argv` and `src/runner/worker.rs:1636-1638` pin the old `agy_settings` and must be updated with it. |
| **Antigravity generated files** | In-memory `AgySetup` stored on `Watch`, restored before `shared.end()`, plus `Runner::agy` before `worktree_diff`. | Out-of-worktree `.agy.json` manifest read by `Snapshot::collect` and `worktree_diff`. | **Adopt `AgySetup` in memory on `Watch` (+ `Runner::agy`).** Keeping the manifest in memory on `Watch` (never inside the worker's worktree) leaves `Place`, `Snapshot::collect`, and `Engine` untouched, works automatically in subfolder swarms, restores pre-existing `.agents/hooks.json` byte-for-byte when untouched (or strips only `"swarmyard"` and `"swarmyard-no-agents"` if edited by the worker), and converts `WorkerEnd::Done` to `WorkerEnd::Failed` if restore fails so `Snapshot::collect` never runs on leaked files. |
| **Grok sole-provider unread rule** | Skips `unread_backup` when cell has no enabled main provider; keeps `Unavailable` and signed-out refused. | Same, inside `routing::candidates`. | **Verified in `src/provider/grok.rs`:** `grok::signed_in(reading)` already returns `false` for `ReadingStatus::Unavailable` (`ApiKey`, `Missing`), `GrokError::Account` (signed out), and `newer_err` auth regressions, and returns `true` for `Ok`, `Team`, and post-auth transient read failures. Both `pace/select.rs` and `swarm/budget.rs` can reuse `grok::signed_in` directly. |
| **`Runner::check` test fixture trap** | Proposed calling `Config::load_or_builtin` for all providers without noting test fixtures. | Same. | Verified at `src/runner/mod.rs` and `src/cli/exec.rs`: `test_runner()` and `test_exec_claude_dispatches_headless_in_caller_dir` pass a non-existent non-default `tmp.path().join("routing.yaml")`, which `Config::load_or_builtin` intentionally rejects (`src/config.rs`). Those two test helpers must seed `routing.yaml` with `DEFAULT_YAML`. |
| **Advisor fallback & DB schema** | Same-company fallback (including `standard` tier when `frontier` has no other model), `note` column via `ALTER TABLE` (`user_version = 1`), explicit `who: other_company` strict. | Left `standard` fallback as open risk; omitted DB migration details. | **Adopt same-company fallback including `standard` tier, labelled via `advise_jobs.note` (`user_version = 1`).** Explicit `advisor.who: other_company` in YAML (`advisor_who_explicit == true`) stays strict. |
| **Public MCP `AgentPickInput.edits`** | Correctly noted unnecessary once `ANTIGRAVITY.can_edit = true`. | Proposed adding `edits: bool` to `AgentPickInput` and `pace::Step`. | **Do not add `edits` to public MCP `AgentPickInput`.** Once `ANTIGRAVITY.can_edit = true`, all 4 supported providers can edit. `edits: bool` stays internal inside `eligibility::StepNeed` and `PlanStepSpec` (for swarms, `agent_run`, and future non-editing providers). |
| **Claude 10% reserve** | Keep `CLAUDE_DEFAULT_RESERVE = 10.0`. | Flagged as open risk. | **Keep `CLAUDE_DEFAULT_RESERVE = 10.0`** as decided. |

---

## 2. Architecture & Merge Order

The work splits into **5 parallel parts (Wave 1)** with **zero overlapping files**, followed by **2 sequential parts (Wave 2)** that depend on Wave 1. Every part compiles and passes `cargo test` independently and when merged one after another in any order within Wave 1, followed by Part 6 and then Part 7.

```text
Wave 1 (parallel, zero file overlap — merge in any order):
  ├── Part 1: Antigravity sandbox hardening, in-memory cleanup & subfolder read access
  ├── Part 2: Static eligibility owner, visible YAML fallbacks, Grok-only routing & CLI provider add
  ├── Part 3: Early fail-fast refusal in swarms & agent_run
  ├── Part 4: Advisor note storage, hub message labelling & Chooser fixes
  └── Part 5: Desktop app single-provider outlook, wording & controls

Wave 2 (sequential after Wave 1 merges):
  └── Part 6: Flip ANTIGRAVITY.can_edit = true, Advisor same-company fallback & Single-provider test matrix
        └── Part 7: Settings view, MCP tool descriptions, skills, docs & CHANGELOG.md
```

**Why `ANTIGRAVITY.can_edit = true` flips in Part 6 (not Part 1):**
1. Hardening `agy_settings` and proving exact-byte `.agents/` cleanup land and pass tests *before* enabling edits.
2. Flipping `can_edit` breaks 4 existing pinned tests across 4 files (`src/providers.rs:277`, `src/runner/worker.rs:1460`, `src/swarm/budget.rs:416`, `src/swarm/tests/agents.rs:328`). Keeping `can_edit: false` in Wave 1 lets Parts 1–5 have zero file overlap and pass `cargo test` in any merge order; Part 6 then flips the flag and updates all 4 tests together with the single-provider integration matrix.

---

## 3. Wave 1 — Parallel Parts (Zero File Overlap)

### Part 1: Antigravity Sandbox Hardening, In-Memory Cleanup & Subfolder Read Access

- **Files (4):**
  - `src/runner/lockdown.rs`
  - `src/runner/agy.rs`
  - `src/runner/worker.rs`
  - `tests/fixtures/runner/agy.argv`

- **Exact behaviour:**
  1. **Sandbox hardening (`src/runner/lockdown.rs:90-92`):** Update `agy_settings(allow, deny)` to include:
     - `"allowNonWorkspaceAccess": false`
     - `"enableTerminalSandbox": true`
     - `"toolPermission": "proceed-in-sandbox"`
     alongside `"permissions": { "allow": allow, "deny": deny }`. This applies uniformly to both `Access::Read` and `Access::Edit` in `CliWorkers::agy` and to `Runner::agy` (`swarmyard exec -- agy`). Pass **no** `--mode` and **no** `--sandbox` CLI flags.
  2. **Symlink-safe setup and in-memory manifest (`src/runner/agy.rs:238-338`):** Change `configure_agy(binary, dir, refused)` to return `Result<AgySetup, RunnerError>` where `AgySetup` lives strictly in memory (never written into the worktree):
     ```rust
     pub(crate) struct AgySetup {
         dir: PathBuf,
         original_hooks: Option<Vec<u8>>, // exact bytes before Swarmyard touched .agents/hooks.json
         written: BTreeMap<String, Vec<u8>>, // the 4 generated files (repo-relative paths)
         created_dirs: Vec<String>, // only dirs configure_agy created, deepest-first
     }
     ```
     - Before reading or writing anything under `.agents`, open `dir` with `cap_std::fs::Dir::open_ambient_dir` and check `symlink_metadata` on `.agents`, `.agents/hooks.json`, `.agents/plugins`, `.agents/plugins/swarmyard`, and each target file; return `RunnerError::Invalid` refusing to proceed if any is a symlink.
     - Record which directories did not exist before `configure_agy` created them (ordered deepest-first: `.agents/plugins/swarmyard/skills/swarmyard`, `.agents/plugins/swarmyard/skills`, `.agents/plugins/swarmyard`, `.agents/plugins`, `.agents`).
     - Keep failing safely with `AlreadyExists` if `.agents/plugins/swarmyard` already exists in the repo (never overwrite a repo's own plugin).
  3. **Exact restore (`AgySetup::restore(&self) -> Result<(), RunnerError>` in `src/runner/agy.rs`):**
     - Open `self.dir` with `cap_std::fs::Dir`. Refuse if `.agents` or any target path became a symlink during the run (`symlink_metadata`).
     - For `.agents/hooks.json`:
       - Read current bytes. If missing, continue.
       - If `current == self.written[AGY_HOOKS]` (worker did not touch it): restore exact `self.original_hooks` bytes via atomic/0600 write, or `remove_file` if `original_hooks` is `None`.
       - If `current != self.written[AGY_HOOKS]` (worker edited `.agents/hooks.json`): parse as JSON object, remove **only** the `"swarmyard"` and `"swarmyard-no-agents"` top-level keys. If the resulting object is empty **and** `original_hooks.is_none()`, delete the file; otherwise write back the cleaned JSON. If the worker wrote invalid JSON (cannot safely strip Swarmyard's keys), return `Err(...)`.
     - For the 3 plugin files (`plugin.json`, `mcp_config.json`, `skills/swarmyard/SKILL.md`): delete each file if its current bytes equal `self.written[path]` (if missing, ignore `NotFound`; if the worker unexpectedly modified one of our generated plugin files, return `Err(...)` so Swarmyard never silently ships Swarmyard's plugin config onto a user branch).
     - Iterate `self.created_dirs` deepest-first and call non-recursive `remove_dir`, ignoring `NotFound` and `DirectoryNotEmpty` (so pre-existing or worker-created files in `.agents/` are never lost).
  4. **Restore on `Watch` and `Runner::agy`:**
     - `Runner::agy` (`src/runner/agy.rs`): call `setup.restore()` before `worktree_diff` so `swarmyard exec -- agy` also stops emitting diffs for pre-existing `.agents/hooks.json`.
     - `CliWorkers::agy` (`src/runner/worker.rs`): capture `AgySetup` (instead of discarding `_`) and pass it into `Watch` (`agy_setup: Option<AgySetup>` at `:546`).
     - `Watch::run` (`src/runner/worker.rs`): right after `self.group.end(...)` and **before** `*self.shared.end() = Some(end)`, call `setup.restore()`. If `end` is `WorkerEnd::Done` and `restore()` returns `Err(e)`, convert `end` into `WorkerEnd::Failed { reason: format!("could not clean up Antigravity files: {e}") }` so `Engine::end_attempt` skips `Snapshot::collect`. On non-`Done` endings, run best-effort `restore()` so retries or inspected worktrees stay clean.
  5. **Subfolder swarm read permission (`src/runner/worker.rs:431-433`):** When `spec.top != spec.dir`, add `format!("read_file({})", top_display)` to `allow` alongside `--add-dir <top>` (matching `Runner::agy:101-114` and normalized the same way).

- **Edge cases:**
  - Repo already has a tracked `.agents/hooks.json` with custom indentation/comments-free JSON and unrelated keys -> untouched worker run restores exact byte-for-byte original (zero git diff).
  - Repo has `.agents/hooks.json` and the worker adds a new hook key -> restore strips only `"swarmyard"` and `"swarmyard-no-agents"`, keeping both the repo's old keys and the worker's new key.
  - Repo has `.agents/hooks.json` as a symlink to `README.md` -> refused before writing anything.
  - Worker replaces `.agents/hooks.json` with a symlink during execution -> `restore()` refuses and turns `Done` into `Failed`.
  - Subfolder swarm (`spec.top != spec.dir`): `.agents/` is written under `spec.dir` (not `spec.top`), restored under `spec.dir`, and `read_file(<top>)` allows reading repo root files.
  - Repo already has `.agents/tracked.md` -> `created_dirs` does not include `.agents`, so `.agents/tracked.md` is untouched.

- **Tests to write or change:**
  - Update `tests/fixtures/runner/agy.argv` with the 3 new `agy_settings` keys.
  - Update `src/runner/worker.rs:1636-1638` (which previously asserted `allowNonWorkspaceAccess` and `toolPermission` were absent) to assert `"allowNonWorkspaceAccess": false`, `"enableTerminalSandbox": true`, `"toolPermission": "proceed-in-sandbox"`, `"agentMode": "accept-edits"` (see section 7, item 7), and absence of `--mode` and `--sandbox`.
  - Add unit tests in `src/runner/agy.rs` and `src/runner/worker.rs` covering: fresh repo cleanup (zero `.agents/` left), pre-existing `.agents/hooks.json` untouched (byte-identical restore), worker-edited `.agents/hooks.json` (only Swarmyard keys stripped), worker-broken `.agents/hooks.json` (restore error), symlink at `.agents` or `.agents/hooks.json` (refused before write and during restore), pre-existing `.agents/tracked.md` preserved, subfolder `read_file(<top>)` permission present, and `Watch::run` turning `WorkerEnd::Done` into `WorkerEnd::Failed` when restore fails.

- **Must not touch:** `src/providers.rs` (keep `ANTIGRAVITY.can_edit: false` until Part 6), `src/runner/mod.rs`, `src/swarm/*`, `src/config.rs`.

---

### Part 2: Static Eligibility Owner, Visible YAML Fallbacks, Grok-Only Routing & CLI `provider add`

- **Files (16):**
  - `src/eligibility.rs` *(new)*
  - `src/lib.rs`
  - `config/default.yaml`
  - `config/more-providers.yaml`
  - `tests/fixtures/configs/v0.4.4.yaml` *(new — exact copy of updated `config/default.yaml`, adjusted if release version differs)*
  - `src/config.rs`
  - `src/config_edit.rs`
  - `src/config_edit/tests.rs`
  - `src/profiles.rs`
  - `src/priority.rs`
  - `src/pace/select.rs`
  - `src/server/plan.rs`
  - `src/cli/mod.rs`
  - `src/cli/provider.rs` *(new)*
  - `src/runner/mod.rs`
  - `src/cli/exec.rs`

- **Exact behaviour:**
  1. **One static eligibility owner (`src/eligibility.rs`, declared in `src/lib.rs`):**
     - Pure, static-only module (reads only `&Config` and static provider facts in `crate::providers`; **never** touches live quota readings or pacing state, keeping PR #28 conflicts tiny).
     - Exposes:
       - `pub(crate) fn provider_can_run(cfg: &Config, provider: &str, edits: bool) -> bool`: checks `cfg.enabled(provider)` (which already implies `cfg.installed(provider) && enabled == Some(true)`), `Cli::from_provider(provider).is_some()`, and `!edits || can_edit(provider)`.
       - `pub(crate) fn can_edit(provider: &str) -> bool`: `providers::get(provider).is_some_and(|p| p.supported && p.can_edit)`.
       - `pub(crate) fn eligible_cell(cfg: &Config, kind: &str, difficulty: &str, edits: bool) -> Result<Cell, ConfigError>`:
         1. Loads `cfg.listed_cell(kind, difficulty)?`.
         2. Filters `cell.entries` by `provider_can_run(cfg, &m.provider, edits)` (treating **missing** and **switched-off** identically!).
         3. If `cell.entries` is non-empty, returns it (`stand_in: false`).
         4. If `kind == IMAGE_KIND`: never falls back outside image-capable models; returns `ConfigError::Message` dynamically listing the configured providers of `listed.entries` (`"no enabled model here can make images: enable {providers} (or install one)"`, using `product_name`, never hardcoded "Codex or Antigravity").
         5. Otherwise (saved config whose pinned/level entries are all missing or switched off, provided `!cfg.models.is_empty()`): walks `TIERS[..=at].iter().rev()` (`cfg.tier_entries(kind, tier, difficulty)` returns `TIERS[lo..]`, so starting at `at` checks `at..` first and then drops to `light` if needed), filtering each tier's entries by `provider_can_run(cfg, &m.provider, edits)`. Returns the first non-empty result with `stand_in: true`, `source: CellSource::Levels`.
         6. If still empty, returns `ConfigError::Message("no model for {kind:?} can run: every configured provider is missing or switched off")` (or names the edit block when `edits` filtered out the only enabled provider).
       - `pub(crate) fn cheapest_cell(cfg: &Config, kind: &str, difficulty: &str, edits: bool) -> Result<Cell, ConfigError>`:
         1. Validates `kind`/`difficulty` via `cfg.listed_cell(kind, difficulty)?`.
         2. Walks `for tier in TIERS` (`"light"`, `"standard"`, `"frontier"`): takes `cfg.levels[tier]`, filters by `provider_can_run(cfg, &m.provider, edits)` (and for `kind == IMAGE_KIND`, intersects with `listed.entries` model IDs).
         3. Returns the first non-empty tier with `key = format!("cheapest/{kind}/{difficulty}")`, `stand_in: tier != "light"`. (Multi-provider users stop at `light`; Codex-only `image` gets `sol` from `standard`; Grok-only saved configs without Grok in `light` get `grok-4-7` from `standard`; Claude-only/Grok-only `image` returns the dynamic image error.)
       - `pub(crate) fn provider_cell(cfg: &Config, kind: &str, difficulty: &str, provider: &str, edits: bool) -> Result<Cell, ConfigError>`: validates `cfg.provider_problem(provider)` and `!edits || can_edit(provider)` cleanly.
  2. **Visible fallback in `config/default.yaml` & `config/more-providers.yaml`:**
     - `config/default.yaml`: in `cells.ui.default`, `cells.animation.default`, and `cells.critique.default`, add `{model: neon, effort: high}` and `{model: helium, effort: high}` after `astra` (`prioritize: true`) and `opus`:
       ```yaml
       ui:
         default:
           - {model: astra, effort: auto, prioritize: true}
           - {model: opus, effort: auto}
           - {model: neon, effort: high}
           - {model: helium, effort: high}
       ```
       (Same for `animation` and `critique`; keep `grok` **out** of `config/default.yaml`.) Copy `config/default.yaml` to `tests/fixtures/configs/v0.4.4.yaml`.
     - `config/more-providers.yaml`: add `grok-4-7` to `levels.light` (`- {model: grok-4-7, effort: low}`) and add `cells` entries for `ui`, `animation`, `critique` (`default: [{model: grok-4-7, effort: high}]`).
     - `src/config_edit.rs` (`add_provider_text` at `:3239-3260`): after adding the provider and its models/levels, for each `(kind, by_diff)` in `more.cells`, if the user's config already defines that pinned cell (`now_cfg.cells.get(kind).and_then(|m| m.get(diff))` is `Some(existing)`) and none of `existing` already uses the added model, append the catalog `ModelEntry` via `ConfigEdit::SetPins` (preserving single-step `undo` because `apply` writes one backup per top-level edit). Do **not** create new pinned cells in custom configs that never had `ui`/`animation`/`critique` pinned (e.g., `OWN_LEVELS`).
     - `src/profiles.rs:82` (`with_own_models`): replace `.zip([50, 20])` with `.enumerate().map(|(i, m)| Entry { weight: crate::config::default_pin_weight(i), ... })` so 4-model pinned lists are not truncated.
  3. **Minimal surgical changes in `src/config.rs` (for PR #28 cleanliness):**
     - Add `#[serde(skip)] pub(crate) advisor_who_explicit: bool` on `Config`, set to `ra.who.is_some()` inside `from_yaml_with_providers` (`:1357-1380`).
     - Make `default_pin_weight` `pub(crate)`.
     - Delegate `installed_cell` and `light_cell` (and add `cell_for_edits` / `light_cell_for_edits` thin wrappers) to `crate::eligibility`. Keep `cell`, `light_cell`, `provider_cell`, `cell_for` signatures unchanged so callers in PR #28 compile without churn.
     - `allows_paid_usage` (`:2697`): remove `providers::is_main(provider) &&` so `providers.grok.allow_paid_usage: true` takes effect.
     - `provider_of_model_id` (`:2743`): add `("grok-", "grok")`.
     - `provider_problem` (`:1505`): append `"or run `swarmyard provider add grok`"` to the Grok-not-added guidance.
  4. **Minimal surgical changes in `src/pace/select.rs` and `src/server/plan.rs`:**
     - Stand-in warning (`src/pace/select.rs:330`): `"the models chosen for {} are not in use; {} stands in"` (accurate for both missing and switched-off).
     - Pass `input.readings` to `pick`. Compute `let has_main = cell.entries.iter().any(|e| is_main(&cfg.models[&e.model].provider));`. When `!has_main && !is_main(provider)` (Grok is the only enabled provider in the cell):
       - If `st.state == ProviderState::Unavailable` (`ReadingStatus::Unavailable`, e.g., API key or missing CLI): still refused by the `ProviderState::Unavailable` gate right below.
       - If `readings.get(provider).is_none_or(crate::provider::grok::signed_in)` (no reading yet, Team account, or signed-in transient failure): skip the `unread_backup` rejection and record a warning note (`"Grok usage cannot be read ({why}); using it because no other enabled provider can run this step"`).
       - If `readings.get(provider)` exists and `!crate::provider::grok::signed_in(r)` (signed out `GrokError::Account` or `newer_err` auth failure): keep rejecting (`unread = true` -> `PaceError::NoneLeft`).
       - When `has_main` is `true` (multi-provider): behavior is 100% unchanged.
     - Remove the silent `unavailable: true` fallback at `src/pace/select.rs:534-543`: when `avail.is_empty() && !stopped`, always return `Err(PaceError::NoneLeft { cell, why })` (keep `Assignment.unavailable: bool` field as `false` for struct compatibility).
     - `src/server/plan.rs:687` (`priority_state`): if the prioritized backup is the sole enabled provider and `readings.get(provider).is_none_or(grok::signed_in)` (and not `Unavailable`), do not report `priority_state = "unavailable"`.
  5. **CLI `swarmyard provider add <name>` (`src/cli/provider.rs`, wired in `src/cli/mod.rs`):**
     - Supports `swarmyard provider add <name>` (with standard `--config` common flag).
     - Calls `config_edit::apply(&env.config_file(), &ConfigEdit::AddProvider { provider })`.
     - Prints confirmation including the xAI data-flow notice: `"Added {Product} to {path}. Prompts and project files sent to {Product} go to {Company}."` (using `providers::get` product/company names).
     - Refuses unsupported/unknown providers via `config_edit`'s existing validation (exit code 1, nothing written).
  6. **`Runner::check` for all providers (`src/runner/mod.rs:314-319`, `src/cli/exec.rs`):**
     - Remove `if provider == crate::provider::GROK` guard in `Runner::check` so `cfg.provider_problem(provider)` is enforced for Claude, Codex, Antigravity, and Grok alike before `hub.mark_joined`.
     - Seed `tmp.path().join("routing.yaml")` with `crate::config::DEFAULT_YAML` in `test_runner()` (`src/runner/mod.rs:766`) and `test_exec_claude_dispatches_headless_in_caller_dir` (`src/cli/exec.rs:536`).

- **Edge cases:**
  - Saved `v0.4.3` config with only `astra` and `opus` in `ui`/`animation`/`critique`, and Codex+Claude switched off (`enabled: false`): `eligible_cell` transparently falls back to `standard`/`frontier` (`neon`/`helium` or `grok-4-7`) with `stand_in: true`, never writing to the YAML file.
  - Saved config with Codex+Claude enabled, both at 100% quota limit: `eligible_cell` returns `[astra, opus]` (enabled!), and `pace::select` returns `PaceError::AtLimit` (waits, does NOT silently substitute Gemini/Grok on a user-written pinned list).
  - Multi-provider config with Grok added: `astra` (prioritized) still wins `ui`/`animation`/`critique`; `opus` (weight 20) still outranks `neon` (18), `helium` (17), `grok-4-7` (16); in `light`, main light models (weight 50) still outrank `grok-4-7` (backup weight 40), and unread Grok still requires a request by name when any main provider is enabled.
  - Grok-only with `ReadingStatus::Unavailable` (API key): refused everywhere (`PaceError::NoneLeft`), even by name.
  - Grok-only on `image` (normal or `cheapest`): refused with dynamic provider list naming configured image providers, never falling back to `grok-4-7`.
  - Codex-only `cheapest` on `image`: `light` has no image model, walks up to `standard`, picks `sol` (`stand_in: true`).
  - `swarmyard exec` with Claude switched off in `config.yaml`: refused by `Runner::check` before `mark_joined` and before spawning `claude`.

- **Tests to write or change:**
  - New unit tests in `src/eligibility.rs`: 4-provider × `{missing, disabled}` matrix for `eligible_cell`, `cheapest_cell`, `image` strictness, saved-config stand-in vs. `AtLimit` strictness, `advisor_who_explicit` parsing, `allows_paid_usage` on Grok, `provider_of_model_id("grok-4.7")`.
  - Update `src/config.rs` (`image_agents_only_use_models_listed_for_images` for Codex-only `cheapest` -> `sol` and dynamic error).
  - Update `src/config_edit/tests.rs`: `a_profile_gives_design_and_images_their_models` (expects `["astra", "opus", "neon", "helium"]`), `adding_a_provider_keeps_what_the_user_wrote_and_one_undo_takes_it_back` (expects `light: Some("low")` and `OWN_LEVELS` cells still untouched), `a_provider_is_added_to_a_file_of_any_form` (expects `has("light")`, and on `DEFAULT_YAML` expects `grok-4-7` appended to `ui`/`animation`/`critique` with 1-step undo restoring `DEFAULT_YAML`).
  - Update `src/priority.rs` (`an_added_backup_does_not_move_the_star_of_a_main_provider`: test Grok with `light` removed for the "no light model" assertion, plus verify starred Grok picks `grok-4-7` in `exploration` when present in `light`).
  - Update `src/pace/select.rs` (`all_excluded` now returns `Err(PaceError::NoneLeft)`) and `:2116` (`a_backup_alone_does_every_kind_of_task_but_images`: sole unread Grok runs when unseen/Team/signed-in, refuses `Unavailable` and signed-out `GrokError::Account`).
  - Add unit tests in `src/cli/provider.rs` (`swarmyard provider add grok` writes config, prints xAI notice, refuses unsupported providers, idempotent on re-run) and `src/runner/mod.rs` / `src/cli/exec.rs` (`Runner::check` refuses disabled Claude/Codex/Antigravity before `mark_joined`).

- **Must not touch:** `src/providers.rs`, `src/runner/{lockdown,agy,worker}.rs`, `src/swarm/*`, `src/advisor/*`, `src/store/*`, `src/chooser.rs`, `desktop/*`.

---

### Part 3: Early Fail-Fast Refusal in Swarms & `agent_run` (No Endless Pausing)

- **Files (4):**
  - `src/swarm/budget.rs`
  - `src/swarm/plan.rs`
  - `src/swarm/mod.rs`
  - `src/swarm/tests.rs`

- **Exact behaviour:**
  1. **No endless waiting on permanent blocks (`src/swarm/budget.rs:146-160`):** In `Budget::options`, when `free.is_empty()` and `later.is_empty()`, **always** return `Options::Never(...)` joining `used`, `out`, and `unread` (remove the `else { Options::Wait(out) }` branch that looped for 12 hours when all providers were disabled, missing, non-editing, or `Unavailable`).
  2. **Sole-backup unread in `Budget::standing` (`src/swarm/budget.rs:163-179`):**
     - Keep `r.status == ReadingStatus::Unavailable` returning `Standing::Unread(r.err.clone())` (which becomes `Options::Never` when alone) — never bypassed!
     - Compute `has_enabled_main = cell.as_ref().is_ok_and(|c| c.entries.iter().any(|e| crate::providers::is_main(&cfg.models[&e.model].provider) && cfg.enabled(&cfg.models[&e.model].provider)))`.
     - If `!named && let Some(why) = unread`: only return `Standing::Unread(why)` when `has_enabled_main` OR `self.input.readings.get(provider).is_some_and(|r| !crate::provider::grok::signed_in(r))`. Otherwise (sole enabled Grok with no reading yet, Team account, or signed-in transient failure), fall through to `self.by_use(step, provider, cell.as_ref().ok(), true)` so `weekly_share` still bounds the swarm!
     - Use plain-word `Standing::Out(format!("{name} cannot edit files"))` when `step.edits && !can_edit(provider)` (never raw provider slugs).
  3. **Apply edit capability check to ALL steps (`src/swarm/plan.rs:209-219`):** Remove the `if request.one_shot` gate so `Plan::check` verifies every step with `step.edits`: filter `cell.entries` to enabled providers (`cfg.enabled(&m.provider)`), and if none can edit (`can_edit`), refuse with a provider-agnostic message naming the product(s) (e.g., `"step {:?} edits files, but {} cannot edit files"`, which still names `"Antigravity"` while `can_edit == false` so `agents.rs:341` stays green until Part 6!).
  4. **Upfront zero-spend feasibility check at `swarm::start` (`src/swarm/mod.rs:175-204`):**
     - Right after `pace::assess` and **before** `if request.dry_run`, snapshot creation, token creation, or spawning an engine, build a zero-spend `Budget` (`spent: empty`, `usage: empty`, `others: empty`, current `readings` and `state`) and call `budget.options(step)` for every step in `plan.steps`.
     - If any step returns `Options::Never(why)`, return `Err(SwarmError::Invalid(format!("step {:?} cannot run: {why}", step.id)))` immediately.
     - If a step returns `Options::Wait(...)` (e.g., transient `ReadingStatus::Failed`, missing reading before refresh, 5h limit, or weekly limit with reset time), allow start to proceed so `Engine::new` can refresh readings or wait for reset.
     - This single gate automatically covers `swarm_start`, `dry_run`, CLI `swarm start`, saved swarms, and `agent_run`.
  5. **Preserve prior pause reason after 12h timeout (`src/swarm/mod.rs:491-493`):** In `revive_one`, when timing out after 12 hours of inactivity, keep the previous `swarm.why` when non-empty: `format!("nothing happened for 12 hours ({})", swarm.why)`.

- **Edge cases:**
  - `dry_run: true` with an impossible step (all providers disabled, `image` on Claude-only, or Grok API-key `Unavailable`): returns `Err(SwarmError::Invalid(...))` immediately instead of misleadingly printing a dry-run plan that would fail later.
  - Multi-step swarm where step 1 is valid (`research`) and step 2 is impossible (`image` on Claude-only): refused upfront before step 1 runs or creates a git snapshot/worktree.
  - Step whose provider has no reading yet (fresh install before `collect`) or stale reading: `Budget::standing` returns `Standing::Later(None, ...)` -> `Options::Wait`, so `swarm::start` proceeds and `Engine::new` refreshes usage normally.
  - Provider at 100% weekly quota with known reset time: `Options::Wait`, so swarm pauses with `resume_at` as before.
  - Every refusal message uses `product_name(provider)` (capitalized plain words) and never leaks raw internal names (`codex`, `claude`, `antigravity`, `five_hour`, `weekly`, `quota`).

- **Tests to write or change:**
  - Update `src/swarm/budget.rs` (`a_swarm_does_not_wait_for_an_unread_backup`): Grok alone with no reading or Team reading returns `Options::Start({"grok"})` within swarm share; Grok alone with `ReadingStatus::Unavailable` (API key) or signed-out (`GrokError::Account`) returns `Options::Never`; multi-provider with unread Grok still skips Grok automatically.
  - Update `src/swarm/tests.rs` (`reasons_are_in_plain_words`): the `ReadingStatus::Unavailable` (with Claude disabled) case now fails upfront at `start(...)` with `"Codex is not set up"` (still checking zero raw internal words).
  - Add tests in `src/swarm/tests.rs`: upfront `Options::Never` refusal on `dry_run: true` and real start (all providers disabled, Grok API-key `Unavailable`, impossible second step leaves zero worktrees/snapshots/DB rows), and `revive_one` preserving prior `swarm.why` in the 12-hour pause message.

- **Must not touch:** `src/providers.rs`, `src/swarm/tests/agents.rs` (updated in Part 6), `src/swarm/engine.rs`, `src/swarm/git.rs`, `src/config.rs`, `src/pace/select.rs`.

---

### Part 4: Advisor Note Storage, Hub Message Labelling & Chooser Single-Provider Fixes

- **Files (5):**
  - `src/store/schema.sql`
  - `src/store/mod.rs`
  - `src/advisor/jobs.rs`
  - `src/hub/messages.rs`
  - `src/chooser.rs`

- **Exact behaviour:**
  1. **Backwards-compatible `advise_jobs.note` column (`src/store/schema.sql`, `src/store/mod.rs`):**
     - Add `note TEXT NOT NULL DEFAULT ''` to `advise_jobs` in `src/store/schema.sql` (keep `PRAGMA user_version = 1;`).
     - In `ensure_added_tables` (`src/store/mod.rs:584`), check `SELECT 1 FROM pragma_table_info('advise_jobs') WHERE name = 'note'`; if absent, run `ALTER TABLE advise_jobs ADD COLUMN note TEXT NOT NULL DEFAULT ''` inside an `Immediate` transaction. Older Swarmyard binaries can still open the DB safely (they ignore the extra column on `SELECT` and get `DEFAULT ''` on `INSERT`).
  2. **Persist, return, and deliver advisor `note` (`src/advisor/jobs.rs`, `src/hub/messages.rs`):**
     - Add `#[serde(default, skip_serializing_if = "String::is_empty")] pub note: String` to `AdvisorResult` (`src/advisor/jobs.rs:23`) and `pub(crate) note: String` to `ClaimedJob` (`:82`).
     - Add `pub(crate) fn insert_job_with_note(tx, now, p, a, note: &str) -> Result<AdvisorResult, AdvisorError>` storing `note` in `advise_jobs.note` and returning it on the receipt `AdvisorResult`. Keep `insert_job(tx, now, p, a)` delegating to `insert_job_with_note(tx, now, p, a, "")` so `src/advisor/request.rs` compiles unchanged until Part 6 wires it.
     - Update `claim_job_tx` (`RETURNING ..., COALESCE(note, '')`), `lookup_raw_tx` (`SELECT ..., COALESCE(note, '')`), and `complete_job_tx` to pass `&claimed.note` into `post_advice_tx`.
     - Update `post_advice_tx` (`src/hub/messages.rs:260`) to accept `note: &str` and, when `!note.is_empty()`, prepend `format!("{note}\n\n{answer}")` before chunking so hub/swarm workers also see the same-company label in their mailbox.
  3. **Chooser single-provider fixes (`src/chooser.rs`):**
     - `resolved` (`:580`) and `from_config` (`:643`): check `cfg.enabled(&provider)` instead of `cfg.installed(&provider)`, so a switched-off explicitly configured chooser falls back to `auto`/off instead of staying stuck on a disabled provider.
     - `at_limit` (`:610`): look up the model matching `m.matches_cli_model_id(&who.cli_model_id)` (and `m.provider == who.provider`) first before falling back to the first `Tasks` model of `who.provider`, so a chooser checks its own model's quotas.
     - `can_run_on("codex")` (`:551`): on first uncached call, run the existing 2-second-bounded `codex_advisor_available` probe synchronously (all callers run off the desktop UI main thread) and cache the result, preventing Codex-only chooser from flickering off on initial snapshot.

- **Edge cases:**
  - Pre-existing `v0.4.3` SQLite DB without `advise_jobs.note`: `Store::open` adds the column idempotently while keeping `user_version = 1`; existing rows read `note = ""`.
  - Empty `note`: omitted from serialized `AdvisorResult` JSON (`skip_serializing_if`) and does not prepend blank lines to `post_advice_tx` messages (existing cross-company advice format is byte-identical).
  - Non-empty `note` with a very long answer exceeding `MAX_BODY_BYTES`: note is prepended before chunking so it appears on chunk 1 and the truncation receipt stays intact on the final chunk.
  - Explicit `chooser.provider = "claude"` when `providers.claude.enabled = false`: `chooser::from_config` returns `None`, and `chooser::resolved` falls back cleanly to another enabled chooser provider (or `enabled: false` if none).

- **Tests to write or change:**
  - `src/store/mod.rs`: test migrating an old `advise_jobs` table (missing `note`) via `Store::open` preserves `user_version == 1`, adds `note` with `DEFAULT ''`, and is idempotent on second open.
  - `src/advisor/jobs.rs` & `src/hub/messages.rs`: test `insert_job_with_note` -> `lookup_raw_tx` -> `claim_job_tx` -> `complete_job_tx` round-trips `note` on both `AdvisorResult` and delivered mailbox message (and empty `note` omits the field and leaves message body unchanged).
  - `src/chooser.rs`: test disabled explicit chooser falls back / disables (`resolved` & `from_config`), `at_limit` checks the chooser's own model quotas when a provider has multiple models with distinct quotas, and `can_run_on("codex")` does not return a spurious `false` before first probe completes.

- **Must not touch:** `src/advisor/request.rs`, `src/server/advisor.rs`, `src/config.rs`, `src/swarm/*`, `desktop/*`.

---

### Part 5: Desktop App Single-Provider Outlook, Wording & Controls

- **Files (6):**
  - `desktop/src/tray.rs`
  - `desktop/src/config_view.rs`
  - `desktop/dist/popup.js`
  - `desktop/dist/models.js`
  - `desktop/dist/onboarding.js`
  - `desktop/dist/live.js`

- **Exact behaviour:**
  1. **`desktop/src/tray.rs:33,217-219`:** Switch `together(s, &self.reading.forecasts)` to `swarmyard::outlook::all_of(s, &self.reading.forecasts)` so `snapshot.together` (including `next_reset`) is populated for 1-provider users, enabling `"Until reset"` in `burnPicker()`.
  2. **`desktop/src/config_view.rs:205` (`found_chooser`):** Pass `swarmyard::chooser::can_run_on` instead of `|_| true` into `swarmyard::chooser::resolved`, so the popup never claims an unsupported Codex CLI is actively picking.
  3. **`desktop/dist/popup.js`:**
     - `burnPicker` & `modePicker` (`:514-548`): pluralize headings/labels by active plan count (`"Burn"` / `"Mode"` for 1 provider vs `"Burn for all providers"` / `"Mode for all providers"` for 2+).
     - `usageInfo` (`:450-457`): adjust multi-plan wording (`"We warn you if your plan may run out before reset."` when `together.providers.length === 1`).
     - `held` (`:586-596`): do not say `"Other plans preferred"` when only 1 active provider exists; show `"Ahead of pace until ..."` instead.
     - `listRule` (`:1005-1044`): when none of a pinned list's models can work (missing or switched off) and the task is not `image`, show `"{Tier} models stand in until one of these is enabled."` instead of `"No model in this list can work now"`. Keep `"No model in this list can work now"` for `image` or when no provider is enabled at all.
     - `renderHome` (`:1189-1215`) & `renderChooser` (`:1521-1540`): check enabled providers (`p.installed && p.enabled`), not merely `isHere`, when showing Pacer AI and Advisor status/options.
  4. **`desktop/dist/models.js:763-765` (`renderAdvisor`):** Update the 1-provider advisor hint to reflect automatic same-company fallback: when `advisor.who === 'other_company' && advisor.who_explicit`, explain `"Strict other-company mode is set: with one provider, nobody can advise unless you allow another model."`; when not explicit (default), explain `"Prefers another company; with one provider, uses another model on your plan and labels the answer."` (gracefully handles `advisor.who_explicit` being `undefined` until Part 7 sets it).
  5. **`desktop/dist/onboarding.js:322-375`:** In `automaticModels` and `suggestedReason`, allow a sole selected `name_only` provider (Grok Team) to count as available with a note instead of showing `"No models yet"` / `"Not possible yet"` for non-image tasks.
  6. **`desktop/dist/live.js:353-358` (`noticeWords`):** Singularize `"all your plans"` -> `"your plan"` when only 1 provider is active.
  7. **Mandatory final pass:** Run the `deslop` skill on all touched UI/copy before finishing Part 5.

- **Edge cases:**
  - Single-provider user with `weeklyOutlook` in `popup.js:192`: verify `plans.length === 1` branch still renders single-plan forecast cleanly now that `snapshot.together` is `Some(...)`.
  - 2+ provider users see zero wording regressions (`"Burn for all providers"`, `"Other plans preferred"`, multi-plan outlook).
  - 1 provider whose reset is >48h away: `"Until reset"` stays hidden as designed (`reset - now <= 48 * 3600000`).

- **Tests to write or change:**
  - Add unit test in `desktop/src/tray.rs` verifying `Tray::snapshot` populates `together.next_reset` when 1 fresh provider has a forecast.
  - Add unit test in `desktop/src/config_view.rs` verifying `found_chooser` respects `can_run_on` and disabled providers.
  - Verify JS syntax/logic cleanly (existing desktop test suite / `cargo test --workspace`).

- **Must not touch:** Any file in `src/` (core crate), `config/*`, `docs/*`, `skills/*`.

---

## 4. Wave 2 — Sequential Parts (After Wave 1 Merges)

### Part 6 (Sequential A — after Parts 1–5): Enable Antigravity Editing, Advisor Same-Company Fallback & Single-Provider Test Matrix

- **Files (8):**
  - `src/providers.rs`
  - `src/runner/worker.rs` *(test update only)*
  - `src/swarm/budget.rs` *(test update + delegate `can_edit` to `crate::eligibility::can_edit`)*
  - `src/swarm/tests/agents.rs`
  - `src/swarm/tests.rs` *(add `mod single_provider;`)*
  - `src/swarm/tests/single_provider.rs` *(new)*
  - `src/advisor/request.rs`
  - `src/server/advisor.rs`

- **Exact behaviour:**
  1. **Enable Antigravity editing (`src/providers.rs:86`):** Flip `ANTIGRAVITY.can_edit: true` (removing the stale comment). Delegate `src/swarm/budget.rs::can_edit` to `crate::eligibility::can_edit` so one owner remains.
  2. **Advisor same-company fallback, labelled (`src/advisor/request.rs`, `src/server/advisor.rs`):**
     - Update `caller_model` error/schema hint (`src/advisor/request.rs:38,243`) to mention `claude-, gpt-, gemini- or grok-`.
     - Split candidate selection into `primary_cell` (honoring `cfg.advisor.who`) and optional `fallback_cell` (only populated when `cfg.advisor.who == AdvisorWho::OtherCompany && !cfg.advisor_who_explicit`):
       - **Strict explicit mode (`cfg.advisor_who_explicit && who == OtherCompany`):** `fallback_cell = None`. Never falls back to same-company; returns `AdvisorError::NoAdvisor` when no other company is available.
       - **Automatic default mode (`!cfg.advisor_who_explicit && who == OtherCompany`):** Build `fallback_cell` from same-company enabled `is_main` models (`CHOOSER_PROVIDERS`), excluding `same_as_caller`:
         1. First try same-company entries from `ops.advisor_entries(cfg, difficulty)` (this covers `neon` <-> `helium`, `sonnet`/`haiku` -> `opus`, `sol`/`luna` -> `astra`, and `opus` at `ultrahard` -> `fable` if enabled).
         2. If empty **and** `cfg.advisor.automatic` is `true` (e.g., Claude `opus` at `low`/`medium`, Codex `astra` at any difficulty, or `opus` at `ultrahard` without `fable`), fall back to same-company enabled `is_main` models in `cfg.levels["standard"]` (then `"light"` if `"standard"` has none), excluding `same_as_caller` and `ModelUse::OnRequest`, preserving each model's resolved effort for `difficulty`.
         3. Never include Grok (`!is_main`) or `same_as_caller` in either cell; if explicit `advisor.normal`/`last_resort` (`!cfg.advisor.automatic`) is configured, stay strictly within those configured lists.
       - Label text when same-company fallback is used:
         `"Same-company second opinion ({company}): no other company's advisor was available."` (using `providers::get(provider).company`, e.g., `"Anthropic"`, `"OpenAI"`, `"Google"`).
     - In `prepare_with` (`src/advisor/request.rs:185-204`):
       - If `primary_cell` is empty statically, promote `fallback_cell` immediately and set `prepared.note = fallback_note` (`prepared.fallback_cell = None`).
       - Apply the `codex_available` filter to both `cell` and `fallback_cell`; if `codex_available == false` empties `cell`, promote `fallback_cell` and set `prepared.note = fallback_note`.
       - Wire `Prepared::enqueue` (`src/advisor/request.rs`) to call `jobs::insert_job_with_note(tx, now, self, assignment, &self.note)`.
     - In `handle_advise` (`src/server/advisor.rs:51-65`):
       - Try `assign` with `prepared.cell`.
       - If `assign` fails with `PaceError::AtLimit` or `PaceError::NoneLeft` **and** `prepared.fallback_cell` is `Some(fb)`, retry `assign` once with `fb` and attach `prepared.fallback_note` before calling `prepared.enqueue`.
  3. **Single-provider integration test matrix (`src/swarm/tests/single_provider.rs`, registered in `src/swarm/tests.rs`):**
     - Table-driven end-to-end matrix over all 4 providers (`claude`, `codex`, `antigravity`, `grok`) × both single-provider isolation modes (`others missing` and `others disabled` in config), covering:
       - Fresh `config/default.yaml` (plus `AddProvider("grok")` for Grok) AND saved `v0.4.3` config (`tests/fixtures/configs/v0.4.3.yaml`) without rewriting the file!
       - `swarm::start` (`dry_run: true` and real execution) for `implementation` (editing), `review` (read-only), `ui` (pinned), `find` + `verify` (`Verdict` completion on 1 provider).
       - `start_agent` (`best`, `cheapest`, `edits: true`, `edits: false`) verifying branch commits contain user edits and **zero** `.agents/` generated files for Antigravity (including pre-existing `.agents/hooks.json` preserved byte-for-byte!).
       - `image`: succeeds on Codex-only (`sol`, including `cheapest`) and Antigravity-only (`helium`); fails upfront (`SwarmError::Invalid`) on Claude-only and Grok-only.
       - Grok-only unread: succeeds automatically with Team / no-reading-yet (bounded by `weekly_share`); fails upfront on `ReadingStatus::Unavailable` (API key) and signed-out (`GrokError::Account`).
       - All providers missing/disabled: fails upfront with zero worktrees/snapshots/DB rows.

- **Edge cases:**
  - Claude-only `opus` asking `advise` at `low`/`medium` -> gets `sonnet` (same-company label); `sonnet` asking -> gets `opus` (same-company label).
  - Codex-only `astra` asking `advise` at any difficulty -> gets `sol` (same-company label); `sol` asking -> gets `astra`.
  - Antigravity-only `neon` asking `advise` -> gets `helium`; `helium` asking -> gets `neon`.
  - Single-model provider (e.g., Antigravity with only `neon` configured) -> returns `AdvisorError::NoAdvisor` (never self-advises).
  - Explicit `advisor.who: other_company` in YAML -> returns `AdvisorError::NoAdvisor` on any single-provider setup (never falls back to same-company).
  - Multi-provider (Claude + Codex) where Codex is at 100% quota limit -> Claude caller gets `PaceError::AtLimit` on primary, retries same-company fallback, gets `sonnet`/`fable` with the same-company label.
  - Grok-only calling `advise` with `caller_model: "grok-4.7"` -> recognized caller, returns `AdvisorError::NoAdvisor` (never launches Grok as advisor); Grok + Claude calling `advise` with `caller_model: "grok-4.7"` -> gets Claude `opus` cross-company with empty `note`.

- **Tests to write or change:**
  - Update `src/providers.rs` (`antigravity` `can_edit: true`).
  - Update `src/runner/worker.rs` (`what_cannot_work_is_refused_before_anything_starts`: remove `agy` + `Access::Edit` refusal assertion).
  - Update `src/swarm/budget.rs` (`antigravity_gets_no_step_that_edits` -> verify `antigravity` CAN edit, and test `can_edit` refusal on a non-editing provider such as `opencode`).
  - Update `src/swarm/tests/agents.rs` (`an_editing_agent_uses_a_branch_and_refuses_antigravity_only_choices` -> verify Antigravity `gemini`/`neon` editing succeeds on a branch with zero `.agents/` leaks).
  - Add new tests in `src/advisor/request.rs` and `src/server/advisor.rs` covering every advisor case above (all 4 providers, omitted vs. explicit `who: other_company`, `standard` fallback, `codex_available == false`, `AtLimit` live fallback, `grok-` caller ID, `note` populated on receipt/result/mailbox).
  - Add `src/swarm/tests/single_provider.rs` full matrix.

- **Must not touch:** `src/settings.rs`, `src/server/{mod,instructions}.rs`, `docs/*`, `skills/*`, `CHANGELOG.md`, `desktop/*`.

---

### Part 7 (Sequential B — after Part 6): Settings View, MCP Tool Descriptions, Skills, Docs & Changelog

- **Files (11):**
  - `src/settings.rs`
  - `src/settings/tests.rs`
  - `src/server/mod.rs`
  - `src/server/instructions.rs`
  - `skills/swarmyard/SKILL.md`
  - `skills/swarm/SKILL.md`
  - `README.md`
  - `SECURITY.md`
  - `docs/configuration.md`
  - `docs/reference.md`
  - `docs/swarms.md`
  - `CHANGELOG.md`

- **Exact behaviour:**
  1. **`src/settings.rs`:**
     - Add `#[serde(default)] pub who_explicit: bool` to `AdvisorView` (set to `cfg.advisor_who_explicit`), lighting up the strict vs. fallback copy in `desktop/dist/models.js` (Part 5).
     - Update `describe(&Config)` for `Advisor: who may advise` (distinguish default other-company-with-same-company-fallback vs. explicit strict `other_company`).
  2. **MCP tool descriptions & instructions (`src/server/mod.rs`, `src/server/instructions.rs`):**
     - Remove stale claims that Antigravity cannot edit files.
     - Document `advise` same-company fallback (labelled, unless `advisor.who: other_company` is set explicitly) and `grok-` as a valid `caller_model` prefix.
     - Document `swarmyard provider add grok` alongside app setup, and keep xAI data-flow warning clear.
  3. **Skills & Docs (`skills/*/SKILL.md`, `README.md`, `SECURITY.md`, `docs/{configuration,reference,swarms}.md`):**
     - `README.md`: update Antigravity description (handles both reading and editing steps, with generated files kept off branches).
     - `docs/swarms.md`: remove "Antigravity only gets steps that read" / "takes no step that edits files"; document upfront refusal of impossible steps instead of waiting.
     - `docs/reference.md`: remove "Antigravity cannot run editing jobs"; add `swarmyard provider add <name>` CLI reference and `AdvisorResult.note`.
     - `docs/configuration.md`: remove "Grok ignores `allow_paid_usage`"; clarify Grok sole-provider unread/Team behavior vs. multi-provider by-name rule; update default `ui`/`animation`/`critique` pinned list and `more-providers.yaml` (`light` + design pins); document default vs. explicit `advisor.who: other_company`.
     - `SECURITY.md`: document `agy` session `--settings` workspace & terminal sandbox (`allowNonWorkspaceAccess: false`, `enableTerminalSandbox: true`, `toolPermission: "proceed-in-sandbox"`), symlink refusal on `.agents/`, exact cleanup of `.agents/` before branch snapshot, and xAI consent + API-key refusal guarantees.
     - `skills/swarmyard/SKILL.md` and `skills/swarm/SKILL.md`: align with updated `advise`, Antigravity editing, and `swarmyard provider add grok`.
  4. **`CHANGELOG.md`:** Add a clear, user-facing release section (matching the plain-word tone of `0.4.3`–`0.4.1`) covering single-subscription support across Claude, Codex, Antigravity, and Grok, Antigravity editing, same-company labelled advisor fallback, early refusal of impossible steps, and `swarmyard provider add grok`.
  5. **Mandatory final pass:** Run `deslop` on all updated docs, instructions, skills, and changelog copy.

- **Edge cases & tests:**
  - Update `src/settings/tests.rs` (verify `AdvisorView.who_explicit` is `false` on `DEFAULT_YAML` and `true` when `advisor: { who: other_company }` is written explicitly; keep `settings_are_said_in_plain_words` passing).
  - Run `cargo test --workspace` to verify any doc/instruction/schema tests pass cleanly.

- **Must not touch:** Routing, runner, swarm engine, advisor execution, or store code.

---

## 5. Safety & Security Review Checklist

A reviewer must verify each rule individually before merging:

1. **No writes outside the worker's copy (`agy`):** `agy_settings` in `src/runner/lockdown.rs` unconditionally emits `"agentMode": "accept-edits"`, `"allowNonWorkspaceAccess": false`, `"enableTerminalSandbox": true`, and `"toolPermission": "proceed-in-sandbox"` for **both** reading and editing workers (`CliWorkers::agy` and `Runner::agy`), and never passes `--mode` or `--sandbox`.
2. **No symlink traversal on `.agents/`:** `configure_agy` and `AgySetup::restore` open `dir` with `cap_std::fs::Dir` and verify via `symlink_metadata` that `.agents`, `.agents/hooks.json`, `.agents/plugins`, `.agents/plugins/swarmyard`, and every target file are not symlinks before reading, writing, or deleting.
3. **No worker-tamperable manifest:** `AgySetup` is held strictly in memory on `Watch` (and on the stack in `Runner::agy`), never written as a file inside the worker's checkout.
4. **No leaked generated files on branches:** `AgySetup::restore` runs in `Watch::run` *before* `*self.shared.end() = Some(end)`. If `restore()` fails on `WorkerEnd::Done`, the ending becomes `WorkerEnd::Failed`, guaranteeing `Engine::end_attempt` never runs `Snapshot::collect` with Swarmyard's `.agents/` files present.
5. **No lost user files in `.agents/`:**
   - Pre-existing `.agents/hooks.json` untouched by the worker is restored to its exact pre-run bytes.
   - Pre-existing `.agents/hooks.json` modified by the worker has **only** the `"swarmyard"` and `"swarmyard-no-agents"` keys removed; user and worker keys stay intact.
   - Pre-existing `.agents/plugins/swarmyard` causes `configure_agy` to fail safely (`AlreadyExists`) rather than overwrite.
   - Directory cleanup only calls non-recursive `remove_dir` on directories `configure_agy` itself created (deepest-first), ignoring `DirectoryNotEmpty`.
6. **Consent for xAI / Grok:** `grok` remains absent from `config/default.yaml`. Adding Grok happens only by explicit user action (Desktop app or `swarmyard provider add grok`), which prints the xAI data-flow disclosure ("Prompts and project files sent to Grok go to xAI").
7. **No accidental xAI API-key billing:** Sole-provider unread Grok fallback **never** bypasses `ReadingStatus::Unavailable` (API key or missing CLI) or `!grok::signed_in(r)` (signed out or auth regression in `newer_err`). `acp.rs` continues to enforce `_x.ai/auth/info` (`check_worker_account`) before opening any Grok session, even when no prior reading exists.
8. **No silent rewriting of saved configs:** Runtime stand-in fallback for missing and switched-off providers never writes to `~/.config/swarmyard/config.yaml`. Every `config/default.yaml` change keeps all existing `tests/fixtures/configs/v0.1.0.yaml`–`v0.4.3.yaml` loading cleanly with zero unknown settings.
9. **Explicit cross-company advisor boundary honored:** When a user explicitly writes `advisor.who: other_company` (`advisor_who_explicit == true`), Swarmyard never falls back to a same-company model. When fallback *does* occur (default omitted `who`), the answer is always labelled on both `AdvisorResult.note` and hub mailbox messages, and Grok is never chosen as an advisor.
10. **Strictness on `Runner::check` for all providers:** `swarmyard exec` refuses any provider that is unconfigured, missing, or switched off before `hub.mark_joined` and before spawning any CLI process.

---

## 6. What Not To Do Now (Deferred)

1. **Grok as an interactive host for chats:** Deferred to a separate PR (as decided). Adding `swarmyard serve` to `$GROK_HOME` currently conflicts with `grok inspect --json` inside `src/runner/acp.rs:76-86`; supporting Grok as a chat host requires MCP isolation changes in the Grok runner first.
2. **Grok as advisor or Pacer AI chooser:** Deferred. Grok CLI has no verified native toolless runner flag, so launching it as a toolless advisor/chooser would risk unwanted tool execution. `CHOOSER_PROVIDERS` and `advise_impl` stay limited to `claude`, `codex`, and `antigravity`.
3. **Relaxing Claude's 10% weekly reserve (`CLAUDE_DEFAULT_RESERVE = 10.0`):** Not changed (as decided). Single-provider Claude users can already lower it to `0%` in settings if they choose, and Priority is already hidden for 1-provider users.
4. **Rewriting or migrating users' saved `config.yaml` files automatically:** Not done. Saved configs continue to work via runtime stand-in fallback and `advisor_who_explicit`, preserving user comments, formatting, and explicit choices.
5. **Grok `plan_size` tier mapping (`src/provider/mod.rs:117-130`):** Deferred until real `subscription_tier` strings from `_x.ai/billing` are observed in live telemetry; Grok stays `plan_size = 1` until verified.
6. **Adding `edits: bool` to the public MCP `agent_pick` schema:** Not needed once all 4 supported providers (`claude`, `codex`, `antigravity`, `grok`) have `can_edit = true`; `edits` remains internal to `eligibility` and `PlanStepSpec`.

---

## 7. Decisions of the coordinator

These win over the text above.

1. **Base and version.** The base is 0.5.0. The new config fixture is `tests/fixtures/configs/v0.6.0.yaml`, not `v0.4.4.yaml`. `CHANGELOG.md` gets the heading `Unreleased`. Nobody changes the version in `Cargo.toml`: a new version on main publishes a release.
2. **Advisor at `ultrahard`.** Same-company fallback tries the existing last-resort advisor first, then the `standard` level.
3. **Part 2 is split in three** that work at the same time, on files that do not overlap:
   - **2a**: `src/eligibility.rs`, `src/lib.rs`, `config/*.yaml`, the fixture, `src/config.rs`, `src/config_edit.rs`, `src/config_edit/tests.rs`, `src/profiles.rs`, `src/priority.rs` (items 1 to 3).
   - **2b**: `src/pace/select.rs`, `src/server/plan.rs` (item 4).
   - **2c**: `src/cli/mod.rs`, `src/cli/provider.rs`, `src/runner/mod.rs`, `src/cli/exec.rs` (items 5 and 6).
4. **Part 6 is split in two**: **6a** is editing by Antigravity and the test matrix (items 1 and 3), **6b** is the advisor (item 2, `src/advisor/request.rs` and `src/server/advisor.rs`).
5. **Line numbers** are from 0.4.3 and may have moved. Find the functions by name.
6. **Measured with agy 1.6.4:** when a tool call is refused, agy may end without an answer, and the attempt then counts as failed. That is existing behaviour and not part of this work.
7. **Measured with agy 1.6.4, after the first version of Part 1:** without a mode, agy runs in `auto`. That adds files outside the folder and edits other repositories without asking, whatever `allowNonWorkspaceAccess` says. So `agentMode` is always set. The user's `allow` rules for commands and for writing are not passed on: agy runs an allowed command outside its sandbox.

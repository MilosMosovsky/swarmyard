# Configuration

Most settings are in the app under **Config**, and you can also ask for a change in a chat. This page is about the file behind both.

`swarmyard` reads `~/.config/swarmyard/config.yaml` (override with `SWARMYARD_CONFIG` or `--config`) and stores state in `~/.local/state/swarmyard/swarmyard.db` (override with `SWARMYARD_DB` or `--db`). If there is no file at the default path, it uses the built-in config ([config/default.yaml](../config/default.yaml)). Any other path set with `SWARMYARD_CONFIG` or `--config` must exist.

To customize routing, start from the built-in config:

```sh
mkdir -p ~/.config/swarmyard
swarmyard config > ~/.config/swarmyard/config.yaml
```

## Providers

Open **Config → Providers** on your Mac to see which tools Swarmyard found. Switch providers on or off and set the percentage of each weekly quota to keep for yourself. Run `swarmyard status` to check tool states in a terminal.

In setup, **Main** lists installed copies of Claude Code, Codex and Antigravity. Ready providers start checked unless you switched them off. Clear a checkbox to leave that provider out, then select **Finish setup**. You can finish without a main provider and choose **Run setup again** after installing one.

If a tool says **Not signed in**, sign in through that tool and refresh usage. **Update needed** means the installed tool is too old.

To add **Grok** (CLI 1.0.116 or later), sign in, check Grok under **Also found** and finish setup, or choose **Add** in the popup. **Not now** asks again next launch. **No** dismisses the offer permanently. You can also ask your agent to add Grok with `config_change` using this input.

```json
{"edit":{"op":"add_provider","provider":"grok"}}
```

Or run this in a terminal:

```sh
swarmyard provider add grok
```

This adds Grok and its models in one change. It also adds Grok at the end of your own `ui`, `animation` and `critique` lists, except a list that leaves out a main provider you use. `config_undo` reverses it. **xAI receives prompts and project files for Grok tasks.** Claude, Codex and Gemini get first choice at each level. Grok can step in before a more expensive level when the main providers are ahead of pace or unavailable.

You can prioritize Grok or ask for it by name. While Claude, Codex or Antigravity is in use, automatic work and the priority star need a readable quota, so a team account works by name only. With none of them in use, Grok gets work on its own also while its quota cannot be read, such as with a team account or before the first reading. A swarm still keeps to its share. An API-key account and a signed-out one never get work. Grok cannot make images, advise or choose models.

### One provider

Any one of Claude Code, Codex, Antigravity or Grok is enough for work. A list that names only providers that are missing or switched off is not left empty: a model from the closest level stands in, a same or higher level first, and `plan` says so. A list whose models are only out of quota waits for them. Images have no stand-in, so they need a provider listed under `image`. `cheapest` takes the lightest level that has a model you can use. Your file is not rewritten.

Swarmyard refuses a swarm or `agent_run` with a step nothing can do, before anything starts, and says why. A step that only has to wait for quota is accepted.

Cursor, Copilot and Kimi appear as **Found, not supported yet**.

### Local models

After you [start a local server](install.md#local-models), choose a chat model in setup or in the popup. You can also ask your agent to add it with `config_change`. Use the exact model ID from your server and choose `ollama` or `lmstudio` for `server`.

```json
{"edit":{"op":"add_provider","provider":"opencode","server":"ollama","model":"<model ID>"}}
```

OpenCode handles only light, read-only jobs, such as classifying log entries or finding references in code. In a swarm or `agent_run`, Swarmyard can pick it automatically when other light models are unavailable or ahead of pace. You can give it priority or ask for it by name. For `plan` and `agent_pick`, you must name OpenCode or the local model yourself.

The local model has no quota and does not count toward your weekly forecast. If the server stops answering, Swarmyard skips it. For `exploration`, which also covers running tests, it steps in only when you chose it or no other provider is left. Editing, image jobs and `ultrahard` steps always require another provider. With the default settings, research also requires another provider.

To switch models, open the local model in **Config** or repeat `add_provider` with the new server and ID. Your assignments follow the new model. To remove it and its assignments, use `{"edit":{"op":"remove_provider","provider":"opencode"}}`. You can undo each change with `config_undo`.

## Routing table

- **`models`**: each model once, with its `name`, `provider`, `cli_model_id`, the `efforts` it supports, the `quotas` it counts against (default `[weekly]`) and its `use`: `tasks` (the default) or `on_request`, which `plan` never proposes for a step.
- **`levels`**: three lists, `light`, `standard` and `frontier`, of `{model, effort}`. `auto` follows the difficulty of the step: `low` is medium effort, `medium` is high, `ultrahard` is x-high. A model with a `usual_effort` works at that instead, and one higher on an `ultrahard` step; Opus and Astra have `medium`. For the kinds listed under the model’s `raise_for`, `medium` steps get that higher effort too: Astra has it for `ui`, `animation` and `critique`. With your own `usual_effort` in the file, only your own `raise_for` counts. A model can be in several levels with different efforts.
- **`kinds`**: the lowest level for each kind of task. Every level from there up can be used, and lower ones are preferred while they are under pace. An `ultrahard` step always uses `frontier`.
- **`cells`**: your own list of models for one kind, or for one kind at one difficulty. The model with the highest `weight` gets the work; the next one steps in when it is out of quota, ahead of pace or not installed. Models with the same weight share the work by pace. Without weights the order of the list counts. With `prioritize: true`, here or under `levels`, a model goes before the others of its list even when it is ahead of pace, until its quota is used up (the reserve is kept). In a level it counts for the tasks that start at that level. Several prioritized models share the work by pace. By default GPT-6.3 Astra leads design work (`ui`, `animation`), and when it is ahead of pace, Opus and Gemini Neon at x-high effort share it. All three share the judging of designs (`critique`), and `image` has GPT-6.2 Sol at medium, then Gemini Helium at high. Adding Grok puts Grok 4.7 at high after the design models and at low in `light` ([config/more-providers.yaml](../config/more-providers.yaml)).
- **`descriptions`**: what each kind is for, up to 500 characters. Agents and the chooser read them.
- **`advisor`**: who gives second opinions: `enabled`, `who` (`other_company` or `any_other_model`), and the lists `normal` and `last_resort`. Without lists, frontier models from the main providers are asked, and `on_request` models only as a last resort. While the file does not set `who`, another company is asked first. When none can answer, because you use one provider or the others are at a limit, another model of the same company does, and the answer says so. If the lists are automatic and hold no other model of that company, one from `standard`, else `light`, answers. A written `who: other_company` is strict: then nobody of the same company answers. Choosing it in the app or with `config_change` writes it. To get the default back, delete the line, or take the change back with `config_undo` right away. A model never advises itself.
- **`swarm`**: `weekly_share`, the part of each provider's week one swarm may use (default `10`), `limits` (defaults: `at_once: 4` for all swarms together, `agents: 20` and `hours: 2` for each), and `keywords`, your own words that start a swarm (`add`) and built-in ones you do not want (`off`).
- **`app`** controls the desktop theme and activity display. Choose `theme: plum` (default) or `theme: blue` (Classic Blue) in the file or under **Config → App settings → Theme**. Existing files without a theme open in Plum. Both palettes follow macOS light and dark mode. Set `live_card: false` to hide agent activity without losing the style. The default is `true`. Choose `card_style: bubble` (default), `dock_left` or `dock_right`. The dock opens on click. Set `dock_hover: true` to also open it on hover.
- **`usage`** — The local log described under [The local log](#the-local-log): `enabled` (default true), `text` (default true) and `keep_days` (default 90).
- **`chooser`** — AI tie-breaker, on by default, that picks among models within `0.10` of the highest needed speed (skipped when only one model qualifies). With `provider: auto`, the default, it is the cheapest model of the installed provider where you have the biggest plan (Claude Max: Haiku, ChatGPT Pro: Luna); equal plans go Claude, Codex, Antigravity, and a provider at its limit is passed over. The same happens when the CLI of the named provider is not installed. Or name a `provider` and `cli_model_id` yourself: `antigravity` (`gemini-*` models only), `claude` or `codex`. It never uses premium advisor models, and falls back to rule order if disabled or on failure.
- **Pacing and reset thresholds** — `pace_slack` (default `2`), `pending_estimates` (`low: 0.2`, `medium: 0.5`, `ultrahard: 1.5`), `providers.claude.reserve` (default `10`), `stale_minutes` (default `75`), and `reset_advice` (`usage_threshold`, `min_hours_to_reset`, `expiry_warning_hours`).

## Files of other versions

- **Older:** every form since 0.1.0 is read. A week after a version first ran, its server writes an older form in the current one, so that old sessions can end first, and keeps the old file as `config.yaml.old-form`.
- **Newer, or misspelled:** settings this version does not know are ignored and named in `plan`, `swarmyard status` and `config_show`. A misspelled `enabled`, `reserve`, `use`, `auto_update`, `monitor_grok`, `live_card`, `dock_hover` or `weekly_share` is an error, and so is an unknown value of a known setting.

New settings must therefore be optional, leaving one out must be safe, and a setting must not get a new kind of value: older versions would refuse the file. There is no version number in the file, because versions up to 0.2.8 refuse every setting they do not know.

## How pacing works

For each quota, `swarmyard` checks two numbers:

- **Straight-line pace (`ahead`)** — How many percentage points above (`+`) or below (`-`) the straight line from `0%` at window start to `target` at reset (`100 - reserve`). A quota is eligible while `ahead <= pace_slack`, and its weight band is used before higher bands.
- **Needed speed (`speed`)** — How fast what is left (`target - used - pending`) must be spent over the time left until reset, compared to normal steady pace (`target / window length`). `1.0x` means steady use from now on finishes right at the reset; `1.87x` means `80%` is left with `3` of `7` days to go. Anything below `1.0x` is ahead of pace.

Inside the winning weight band, the eligible model with the highest needed speed wins. Models within `0.10` of that top speed count as tied and rotate by cursor (or go to the optional AI `chooser`, which sees only those tied models). Because each assigned step adds its `pending_estimates` right away, a multi-step batch lowers the picked provider's needed speed as steps are planned and spreads across providers on its own. When every model in a cell is ahead of pace, `swarmyard` still picks the one with the highest needed speed and attaches a `warning` with when its quota frees up.

Choose a provider under **Usage → Priority** to use it first, even when it’s ahead of pace. It gets work in the first available level or from the task’s custom list until it reaches your reserve. Named models and providers take precedence.

Two kinds of work can still go to another provider:

- **Checks:** in a swarm, a check goes to another provider than the one that made the finding whenever there is one.
- **Second tries:** when a worker fails, the second try goes to another provider if one is free. A worker that only ran out of time tries again at the provider you put first.

Choose **Automatic** to turn priority off. If you disable the provider or uninstall its CLI, priority pauses until it’s available again. You can clear the priority while it’s paused.

When a provider fails a usage check, planning and swarms go on with the last good reading. For Claude Code and Codex, that reading must come from the same login. If Codex keeps its login outside `auth.json`, Swarmyard cannot tell logins apart. It cannot for Antigravity and Grok either. They reuse their latest good reading. A swarm uses a last good reading for up to 24 hours, then waits for a new one. A limit that was reached stays reached until its reset.

## Multiple Claude Code logins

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

When omitted or empty, `swarmyard` reads the default login: `CLAUDE_CONFIG_DIR` when it is set, else `~/.claude`. Whichever entry matches it (by directory or signed-in account) is the active account; inactive accounts still appear in `swarmyard status`, marked as not pooled.

## How provider usage is read

Swarmyard asks each provider's CLI first. Only for Claude Code and Codex, if the CLI fails with a retryable error, Swarmyard falls back to a read-only HTTPS request to the provider's raw usage endpoint without following redirects. Tokens are never stored, refreshed or logged. Signed-out answers, API-key accounts, and mid-check Claude login changes never fall back. If a raw usage endpoint returns HTTP 429, only further raw fallback requests wait; the CLI check keeps running on its normal schedule.

- **Claude Code** — Asks `claude` for its usage over stdio (`get_usage`, as the Agent SDK does), once per login with that login’s `CLAUDE_CONFIG_DIR` (or `CLAUDE_CONFIG_DIR` / `~/.claude` when no accounts are configured). The check loads no settings, hooks or MCP servers, strips API-key and backend override variables, and sends no prompt. Claude Code renews its own sign-in when needed. A login without a subscription yields an unmeasured window and does not call the raw endpoint. On a retryable CLI failure where the login did not change, Swarmyard tries `GET https://api.anthropic.com/api/oauth/usage` with the OAuth access token read read-only from macOS Keychain (`Claude Code-credentials`, or `Claude Code-credentials-<first 8 hex of SHA-256(config_dir)>` for non-default folders) or, when the Keychain has no entry, from `<config_dir>/.credentials.json`. It skips expired tokens and folders without a known login.
- **Codex CLI** — Runs `codex app-server` over stdio JSON-RPC (`account/rateLimits/read`), including available free reset credits. On a retryable CLI failure (not signed-out or API-key errors), Swarmyard tries `GET https://chatgpt.com/backend-api/wham/usage` with `tokens.access_token` (and `tokens.account_id` when present) read read-only from `$CODEX_HOME/auth.json` or `~/.codex/auth.json`. API-key sign-ins are skipped, and so is a login that `config.toml` keeps outside `auth.json`. Redeeming reset credits and reading hook hashes stay CLI-only.
- **Antigravity** — CLI only. Runs `agy usage --json` and reads the `gemini-weekly` bucket (and `gemini-5h` when present). There is no raw usage endpoint fallback.
- **Grok** — CLI only. Runs `grok agent stdio` and asks the CLI for the signed-in account and its weekly or monthly usage. This check opens no project and sends no prompt. There is no raw usage endpoint fallback, and Swarmyard never opens Grok's sign-in file.
- **OpenCode** — Checks whether Ollama or LM Studio still serves your model over loopback HTTP. Sends no prompt, reads no quota, and has no raw usage endpoint.

## Paid usage

Swarmyard does not spend extra usage or credits by default. Once a weekly, 5-hour or model limit is 95% used, that provider gets no more steps until the limit resets, and it is not used as chooser or advisor either. If no other model can run a step, `plan` returns an error that names the limit instead of a model. CLIs started by Swarmyard do not receive API keys such as `ANTHROPIC_API_KEY` from the environment.

To keep using a provider past its limit, set `allow_paid_usage: true` under it in `providers`. The check relies on the last reading, so keep `swarmyard collect` running.

## Change settings by talking

Your own Claude Code, Codex or Antigravity session can read and change the routing settings for you, so you can say "use Gemini for documentation", "keep 20% of Claude for me" or "never use Codex this week". It does this with four tools that only your own session can call: `config_show` lists the settings in plain words with the values that are allowed, `config_change` makes one change, `config_undo` takes back the last change, and `usage` shows what was called. Every change goes through the same editor as the menu bar app, keeps your comments, reports what it was and what it is now, and can be undone.

Two things cannot be done this way, on purpose: turning on paid usage, and putting a premium model such as `fable` into a task for good. Edit the config file yourself for those. For one piece of work you can name any model: "use Fable for this". An agent can then ask for it, and Swarmyard refuses that if you did not name it in the session. Workers, advisors and swarm tasks never see these tools.

## Updates

Swarmyard monitors [personal Grok usage](install.md#grok-usage) by default. When Grok is missing from your settings or disabled, set `app.monitor_grok` to `false` to stop monitoring and hide its usage. When Grok is enabled, Swarmyard checks its quota and includes fresh readings in the combined access forecast.

New releases are installed by themselves. `app: {auto_update: false}` in the config turns that off; see [Updates](install.md#updates).

## New models

Each release brings the newest models in its default config. Your own config does not change by itself. When a release has a better model for a place in your config, the app shows a card with the places it would change:

- **Switch** puts the new model there. Effort, order, weights and stars stay. The old model is removed when nothing uses it any more. One undo in Config takes all of it back.
- **No, keep mine** changes nothing, and you are not asked about that model again.
- Closing the card asks you again when the app starts the next time.

Some models need no switch: Claude Code's `opus` and `sonnet` move to the newest version by themselves. Then the card only tells you, once.

The card comes only when the provider is in use and its CLI offers the model to you. You can also ask your agent; the change is called `adopt_model`. What replaces what is in [`config/model-updates.json`](../config/model-updates.json). The choice of models uses benchmarks by [Artificial Analysis](https://artificialanalysis.ai/).

## Live output

The sky on **Usage** shows average output tokens per hour over the last three hours. Swarmyard divides the total by three, including idle time. For example, 9,000 tokens in one burst count as 3,000 tokens/h until they leave the window. The number updates every second while the overview is visible. New or resumed session files can take up to 10 seconds to appear.

**Target** is an estimate of the hourly average that would use the remaining long-term quota by reset. It assumes similar work spread around the clock. A short burst above target is fine. Models, input size, caching and activity on other devices can change the relationship between local output and quota use. Shorter limits can still interrupt work. The estimate has no effect on provider selection or routing.

For each provider, Swarmyard matches local output to the change between two quota readings in the same reset window over the last 12 hours. It requires a fresh, single default account, at least an hour of history and a rise of at least two percentage points without a drop. It divides measured output by the points used, multiplies by the points left, then divides by the hours left at the latest reading. The combined target adds those estimates only when all providers with output in the last three hours have a target. It can take a few seconds to calculate on first open.

Click the sky to see each target and the actual counts for the last minute and hour. The app reads recent output counts from local Codex session files in `~/.codex/sessions` and Claude Code project files in `~/.claude/projects`. It respects `CODEX_HOME` and `CLAUDE_CONFIG_DIR` when set for the desktop app. The count includes all projects in those folders. Antigravity, remote sessions without local logs and other account folders are outside its scope.

Each bar shows one minute of reported output, with the most recent minute on the right. Counts can arrive in batches. Input and cached input are excluded. The app keeps counters and identifiers in memory, sends only totals to the popup and stops polling when you leave the Usage overview or close the popup. This feature does not write to the local activity log or affect routing.

## Stats

**Stats** shows the last hour, day, 7 days or 30 days. A run counts in the period in which it started.

- **Compared with** estimates how much your runs saved or cost extra against one model that you choose. The unit is input tokens of that model. It uses the providers’ public rates for input, cached input and output, not what your subscription costs. Another model might have needed more or fewer tokens.
- **Agents** shows the most agents of swarms and `agent_run` that ran and waited at the same time, sampled once a minute.
- **Limits and pace** shows each provider’s long limit against its pace line, with one line per account. Lines break where readings are missing or the login changed.
- **Tokens** counts input, cached input and output by model. Cache writes count as input.
- **Runs** lists each run with the reason for its provider. Open one to see who was not chosen and why.

The estimate covers only finished runs with complete counts and a known rate for every model. Stats says how many it leaves out. Some models cost more for long prompts. If any request of a run was over that limit, the whole run counts at the higher rate. If nobody knows, Stats says so.

Some runs have no token counts:

- subagents that Claude Code, Codex or Antigravity started themselves
- Codex runs that were stopped or ran out of time
- `swarmyard exec` with Codex without `--json`, or with Claude and `--output-format text`
- runs from before this version

Grok and OpenCode may report only a part. Missing counts never show as zero.

Stats needs the local log. Its runs follow the log’s retention, and deleting the log deletes them. The readings behind **Limits and pace** stay.

## Agent limits and queue history

**Config → Agent limits** shows the peak queue and how often steps waited while every slot was in use. The counts cover up to seven days since the last observed change to the limit. An active minute has at least one running agent or a step ready to start. A step waiting for a dependency or quota does not count toward the queue. A queue can also appear while agents are starting or when an older engine still uses a lower limit.

After 120 active minutes spanning at least 24 hours at the current limit, Swarmyard can suggest changing it by one slot. It only suggests an increase if the queue met a full machine in at least a quarter of those minutes and the enabled plans have room after reserves and the weekly share. If usage reached the slot limit and a plan risks running out, it can suggest a lower limit. Temporary modes, paid usage and missing or stale forecasts suppress suggestions. You decide whether to edit the number.

With local logging on, the desktop app and running swarms share one sample per minute in the local database. Each sample stores the minute, running agents, pending steps, how many of them are ready for a slot, and the effective slot limit. Missing minutes stay empty. Samples expire after 30 days or the shorter log retention you chose. Deleting the log clears them. The log export excludes these samples.

## The local log

Swarmyard logs every call of its MCP tools in its database on your Mac, so you can see what it decided, and send the log to whoever asked for feedback. Nothing is sent anywhere by itself.

- **Always, while the log is on:** the tool, which CLI called it, the project folder, the run or swarm, whether it worked, how long it took, for `plan` the kind, difficulty, model and provider of each step, and any task kind a call named that your config does not have.
- **With `text` on (the default):** what each call asked and answered, and its error, such as a plan's steps and prompts or a question to the advisor and its answer. Tokens are hidden before anything is written: values of keys such as `token` or `job_id`, and `token=` inside a text. A text longer than 100,000 characters is cut.
- **Kept for `keep_days` days** (90 by default, 1 to 3650). Older calls, and finished questions to the advisor, are deleted when `swarmyard collect` runs. Swarms and their results are not part of this.

With logging enabled, Swarmyard also records each refused usage check locally. It keeps the provider, time, caller, earliest retry and any wait, request count or reset time the provider supplied. Older jobs that run plain `swarmyard collect` appear as command-line checks. Use `swarmyard collect --scheduled` to identify scheduled jobs. These records follow the same retention and deletion settings and stay out of exports.

For **Stats**, it also keeps one record per run of an agent: its kind of work, model, provider, times, result, the reason for its provider from a fixed list, and its token counts. It holds no prompt, answer, title or path. The export contains these records.

A log entry that cannot be written never makes a tool call fail or wait.

```sh
swarmyard usage                 # the last 7 days, in words, and the size of the database
swarmyard usage --days 30 --json
swarmyard usage --clear         # delete the log
swarmyard usage export          # write it to swarmyard-log-<date>.jsonl
swarmyard usage export --days 14 --no-text --note "plan picked haiku for reviews"
```

The export is one JSON object per line. The first line (`"type":"meta"`) has the version, the period, the task kinds of your config, with `"own": true` on those you added, and your note. Then one line per tool call (`call`), question to the advisor (`advice`), swarm (`swarm`) and run of an agent (`attempt`), oldest first. Your home folder reads as `~`. With `--no-text`, lines hold only what was chosen and how it ended. Read the file before you send it: with texts it holds your prompts.

```yaml
usage:
  enabled: true
  text: true       # false keeps only what was chosen, never what was asked
  keep_days: 90
```

The menu bar app's **Activity** page shows the same counts, the size of the database and the task kinds Swarmyard does not know, and has these settings, an export button and a button to delete the log.

## Modes

A mode is a profile that is on for now. You switch it on the app's **Usage** page. It is kept in Swarmyard's database, not in this file, so your settings stay as you wrote them.

| Mode | What it does to your settings |
|---|---|
| Lower than yours | Takes levels and swarm limits down to those of the mode. Each model works one effort step lower, but not below medium |
| Higher than yours | Takes levels and swarm limits up to those of the mode |
| Burn | Starts most jobs one level higher. Swarms may use 8 agents at once, and each 32 in total, 4 hours and 25% of a provider's week. Lasts as long as you choose, 48 hours at most |

Models you chose for one kind of job stay in every mode. A swarm keeps the limits it started with. Modes change the work Swarmyard hands out, not the model you are chatting with.

**Switch modes automatically** (off by default) and **Tell me when the pace changes** (on by default) are in the app's **Config** page. Agents cannot switch modes or start Burn.

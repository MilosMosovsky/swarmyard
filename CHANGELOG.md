# Changelog

## Unreleased

### Fixed

- Sync and install now ask before replacing a customised Swarmyard section or applying a change to resolve a conflict with your own rules. You can keep your wording without being asked again for the same update.
- Unattended updates leave those decisions for you and still update skills, hooks and tools. Run `swarmyard sync` in a terminal to review them.

## 0.8.7

### Changed

- **The provider that gets the next work is at the top.** The app, the menu bar icons and `swarmyard status` list providers in the order they get work, not by how likely each is to run out.

## 0.8.6

### Added

- **Stats shows how your agents worked.** The new tab has running and waiting agents, limits and pace, and tokens by model for the last hour, day, 7 or 30 days. An estimate compares your runs with one model that you choose.
- **Every run says why it went to its provider.** Open a run in Stats to see who was not chosen and why.
- **The live card shows tokens** of each swarm or group while it works. Runs from before this version have no counts.

### Fixed

- **A step that ran out of time stays with the provider you put first.** Its second try went to another provider, as if the first one had failed.
- **A desktop app that runs Swarmyard for its sessions no longer gets “not running in this session”.** The guard looked for the server only under Claude Code itself. It now also sees one that the app above it runs, and asks for a plan before the next subagent.

## 0.8.5

### Added

- **Agents of one job are one entry in the live card.** `agent_run` takes an optional `group`, such as “Checkout research”. Agents that a session starts with the same group show together, each under its own name, also when they work in different folders. The Swarmyard skill explains when to use one agent, a group or a swarm.

### Changed

- **The dock shows what the work is about first** and the folder small below it. It counts single agents apart from swarms.

## 0.8.4

### Changed

- **Gemini Neon is the only Gemini model in Frontier.** Gemini Helium was there too and took about half of the hardest Gemini work, although it is weaker. It stays in the Worker and Mid levels. This is the default for new setups; your own levels stay.
- **Usage comes from each provider’s own CLI.** Swarmyard used to ask Anthropic’s server for Claude’s usage itself and was often refused. It now asks `claude`, as it already asked the other CLIs. If the Claude or Codex CLI fails, Swarmyard tries the provider’s server directly. A refusal there no longer delays the next check with the CLI.

### Fixed

- **Swarms keep using Claude when a usage check fails.** One refused check used to stop every swarm and single agent on Claude. They now go on with the last good reading for up to 24 hours. A limit that was reached stays reached until its reset.
- **Usage of different logins is no longer mixed up.** After you switch the Claude or Codex account, a failed check does not show the usage of the account before it. For Codex this needs the login in `auth.json`, which is the default.
- **A paused swarm waits for the next reset,** also when the last known reset has already passed.
- **Usage checks no longer receive API keys** or the session token of the Claude session they were started from.

## 0.8.3

### Fixed

- **Gemini workers have their tools back.** Since 0.8.0 Swarmyard kept Antigravity workers in a fence: no files outside their folder, no network for commands, no command outside the sandbox. One refused call ended the whole worker with “gave no answer after it was refused”. They now run with your own agy mode, sandbox and rules, as Claude and Codex workers do, and can read any file and open any website without a question nobody would answer.

### Security

- **This takes back the fence of 0.8.0.** In agy’s `auto` mode a worker can again add files outside its folder, edit other repositories and run commands outside the sandbox, also in a step that only reads. Its commands can reach the network. If you want it fenced in, add `deny` rules in agy. They reach every worker. Swarmyard neither collects nor undoes what a worker changes outside its folder. See [SECURITY.md](SECURITY.md).

## 0.8.2

### Changed

- **Releases are built in parallel,** so fixes reach you sooner. The app and the command work as in 0.8.1.

## 0.8.1

### Added

- **Banked resets in Usage.** See how many free Codex resets you have and when the first one expires. Click the strip for dates and advice. The Usage tab keeps the count visible while you’re in Config or Swarm.
- **Reset timelines.** A dot below each five-hour or weekly bar shows where you are between the estimated start and the next reset. The countdown in the middle shows how much time is left.

### Changed

- **Usage bars** now shift from gray toward red as a plan approaches its limit or risks running out early. Hover over the provider for its forecast.

### Fixed

- **The floating dock** shows each agent’s tier, model version and effort when available. Hover over the dock to see them without opening the run.

## 0.8.0

### Added

- **One subscription is enough.** With only Claude Code, Codex, Antigravity or Grok, design work and other lists no longer stop at models you don’t have: one of yours stands in. Your settings file is not rewritten. Images still need Codex or Antigravity.
- **Antigravity edits files.** It takes editing steps in swarms and `agent_run`. Its shell commands run in agy’s sandbox, and the files Swarmyard sets up for it stay off your branch.
- **Second opinions with one provider.** When no other company’s model can answer, another model of the same company does, and the answer says so. `advisor.who: other_company` in your file keeps it to other companies.
- **`swarmyard provider add grok`** adds Grok from a terminal and says that xAI receives the prompts and project files of its tasks.

### Changed

- **Design work moves on when Astra is under pressure.** Astra still goes first for `ui` and `animation`, but no longer until its quota is gone. When it is ahead of pace, Opus and Gemini Neon share the work by pace. All three share the judging of designs (`critique`). This is the default for new setups; your own lists stay.
- **Models with the same `weight` share the work by pace,** and the app now says so.
- **Grok alone gets work on its own,** also while its quota cannot be read, unless it is signed out or uses an API key. `allow_paid_usage` now counts for Grok too.
- **Impossible work is refused at the start** of a swarm or `agent_run`, with the reason, instead of pausing for hours.
- **A provider that does not start costs a step no try.** Another one takes the step.
- **`swarmyard exec` refuses a provider that is missing or switched off,** not only Grok.
- **The app speaks of one plan when you have one,** and Burn can last until its reset.

### Security

- **Antigravity workers stay inside their folder.** agy's own `auto` mode let them add files elsewhere and edit other repositories without asking, also when they were only meant to read. A command you always allow in agy also ran outside its sandbox. Workers now get neither.

## 0.7.1

### Changed

- **Menu bar icons only take a color when a provider needs attention.** They are white, or black on a light menu bar, while your quota should last until its reset. Yellow and orange mean it may run out before, and red means a limit is reached, also the 5-hour one.
- **Menu bar icons are in the same order as the list in Usage.** The provider you prioritize comes first, then those that should last.
- **On pace is now teal in Usage.** It was yellow, which looked like a warning.

### Fixed

- **A small lead right after a reset is no longer a warning.** With 3% used a few hours into the week, a provider could show "May hit 100%". With less than a day of readings, it now has to be more than 2 points ahead of even use.

## 0.7.0

Update both the app and CLI before raising the agent limit above eight. If you go back to 0.6.0, first set the limit to eight or fewer in **Config → Agent limits**.

### Added

- **See which swarms are waiting.** The floating dock shows how many agents are working, how many slots are in use and how many steps are queued. Select the queue count to bring waiting projects to the top. Expand a project in place to see its agents and completed work.
- **Adjust capacity in Config → Agent limits.** Type a limit above eight, or review a suggested change of one slot based on demand and available quota. Suggestions never change settings. With local logging on, Swarmyard keeps one sample per minute for up to 30 days. Each sample contains counts and the slot limit, without project names or prompts.
- **Read results inside Swarmyard.** Open a formatted Markdown report from the Swarm tab, widen it or copy the source.

### Changed

- Hovering over the dock or clicking it opens a temporary panel. Only **Pin open** keeps it visible after the pointer leaves. Up to three swarms expand by default. Larger groups start collapsed.
- The Activity page groups calls by tool, model and task so you can find failures and history settings without scrolling through every combination.
- **Tokens per hour** now averages local Codex and Claude Code output over the last three hours, including idle time. Open the chart for last-minute and last-hour totals.

## 0.6.0

### Added

- **Local models through OpenCode.** Choose a chat model that Ollama or LM Studio serves on this computer. Once you add it, Swarmyard can use it for small, read-only jobs such as summarizing a diff. It skips cloud and embedding models, uses no API key and downloads no model. [Setup and limits](docs/install.md#local-models)

## 0.5.0

### Added

- **A skill for reviews that end.** `review-loops` helps your agent decide how much review a change needs, has models of other providers judge important work, and says when to stop. Setting up Swarmyard installs it with the other two.
- **Install the skills with `npx skills add MilosMosovsky/swarmyard`.** Setting up Swarmyard no longer stops when `npx skills` put its skills there first: it leaves them alone and sets up the rest. The maintainer's own skill is no longer offered.
- **More words start a swarm:** `ultraswarm`, `ultracook` and `megacook`. `zerg` without "it" gives your agent a hint, because it can also be about the game. Switch any of them off under **Swarm → Swarm settings → Keywords**.

### Changed

- **Much shorter instructions in every session.** The block in `~/.agents/INSTRUCTIONS.md` now only says which tool or skill to use and which limits always hold. The steps are in the skills, which load when needed. `swarmyard sync` replaces the old block and keeps what you wrote around it.
- **Your agent offers a swarm instead of starting one you did not ask for.** The skills said both.

## 0.4.3

### Changed

- **Astra uses less of your Codex limit.** Ordinary steps now run at medium effort instead of high, and the hardest (`ultrahard`) ones at high instead of x-high. In public tests medium costs half as much as high and does nearly as well at coding. Ordinary design steps (`ui`, `animation`, `critique`) stay at high. Efforts you fixed yourself stay, and `usual_effort: ''` on the model brings the old ones back.

## 0.4.2

### Fixed

- **A model you named is no longer forgotten.** With several sessions open, a swarm or plan in another folder, such as a temporary one, was refused with “the user did not name it”. Swarmyard now finds the session it was asked from. What you named counts for 3 days after your last message there, instead of 12 hours.
- Swarmyard reports a finished swarm to the session that started it, also when the work was in another folder.

## 0.4.1

### Fixed

- **Fewer usage checks.** Every running swarm asked Claude, Codex and the others for your usage by itself, and Claude refused with “429 Too Many Requests”. Now all swarms share one stored reading. The macOS app renews it every 10 minutes while it is open.
- When Claude limits usage checks, Swarmyard waits as long as Claude asks, or 15 minutes to 1 hour, and keeps the last good reading.

### Changed

- If you use Swarmyard without the app, run `swarmyard collect` every 10 minutes instead of every 30. See [Keep usage fresh](docs/install.md#keep-usage-fresh). A swarm still reads usage by itself when nothing else has for 15 minutes.

## 0.4.0

### Added

- Mac setup groups installed coding tools under **Main** and **Also found**. Check the providers you want to use.
- **Config → Providers** and `swarmyard status` show the state of each tool found. OpenCode, Cursor, Copilot and Kimi are listed as **Found, not supported yet**. Swarmyard doesn’t run them.
- **Grok as a backup for Claude, Codex and Gemini.** Sign in with Grok CLI 1.0.116 or later, then add it in setup, in the popup or with `config_change`. xAI receives prompts and project files for Grok tasks. Grok supports plans, one-off agents and swarms, including edits. Run `swarmyard sync` to refresh your agents’ instructions.
- When you enable Grok, its fresh readings count toward the combined access forecast. Without a readable quota, Grok works by name only. API-key accounts are blocked. You can still monitor usage without adding Grok.

### Compatibility

- Restart sessions started with Swarmyard versions older than 0.2.16 before adding providers. Those sessions keep using the old command after an update.

## 0.3.5

### Added

- **Grok usage** in the macOS menu bar, **Usage** and `swarmyard status`. Sign in to a personal plan in the Grok CLI to see usage, a forecast and the exact local reset time.
- Turn monitoring off under **Config → App settings → Monitor Grok usage**. In 0.3.5, Grok was available for monitoring only, outside the combined access forecast and automatic mode changes.

## 0.3.4

### Changed

- The macOS app opens in **Plum** on new installs and upgrades. Choose **Classic Blue** under **Config → App settings → Theme** to switch back. The app remembers your choice, and both themes follow macOS light and dark mode.
- The [README](https://github.com/MilosMosovsky/swarmyard#readme) shows how Swarmyard picks models automatically, passes work between agents and checks findings independently. It also explains Advisor second opinions and shows how to track usage forecasts and free Codex resets.

### Fixed

- Long Usage headlines now fit beside live output on one line. Before the first reading, the app leaves the sky clear until a token rate is available.

## 0.3.2

### Fixed

- **Usage** now forecasts each plan at its own pace. One provider running out no longer increases the predicted usage of other providers. The app warns about lost access only when all plans may be unavailable at once.
- Mode suggestions and automatic switches use the same forecast.

## 0.3.1

### Added

- **Live output.** The sky on Usage shows estimated output tokens per hour from local Codex and Claude Code sessions, updated every second. When enough quota readings match, Target estimates the average rate you can sustain until reset. Click the sky for the last hour of output and each provider’s target.
- **Swarm Dock.** Choose the floating bubble or a dock on either edge of your screen during setup or in Config → App settings. Drag the dock vertically and choose whether it opens on hover.

### Changed

- **Usage** warns when you could lose access across all plans. Each provider shows its own forecast, the local reset date and time, and the hours remaining. The menu bar and popup use the same pace colors.
- **Live activity** shows the provider on the project tile, with progress beside the status. Minimize all keeps activity compact as agents join or finish.

### Fixed

- Reopening the popup returns to Usage and preserves unsaved forms. Model options now leave room below the removal button.

## 0.3.0

### Changed

- **Usage** shows the weekly outlook, current usage, the forecast at reset and exact local reset times together. Open a provider for details or change priority without leaving the overview.
- **Swarm** shows the active step, the model doing the work and what’s waiting. Stop and disconnect confirmations keep the affected run or apps visible.
- **Config** groups models by provider and shows where they’re assigned. Review suggested models, enter a model manually and select every quota that applies.
- **Setup and live cards** share the new light and dark appearance. Open the **…** menu for login settings, updates and Quit.

## 0.2.19

### Added

- **Provider priority.** Click a star in the main window to use that provider first until it reaches your reserve. Named models and providers take precedence. Click again to turn priority off.

## 0.2.18

### Changed

- **Simple jobs need one call.** `agent_run` now takes `model: auto`, which is also the default, and only needs to know how hard the task is. `difficulty: low`, for work such as classifying, extracting or summarizing, goes to a light model without a task kind.
- **Every agent learns how to ask one agent.** The global instructions for Claude Code, Codex and Antigravity, the skills and the `instructions` tool now explain it briefly. After the update the app shows a card for this: choose **Update** there, or run `swarmyard sync`.

## 0.2.17

### Added

- **Ask one agent.** `agent_run` lets any connected coding CLI give one question or job to a model of Claude, Codex or Antigravity. Pick by quota with `best`, use a light model with `cheapest`, or name a provider or model. The agent shares the swarm worker pool and answers through `agent_result` if it is still working when the call returns. Changes to files come back on a local branch. Use `agent_pick` to choose a model for a subagent you start yourself. After the update, run `swarmyard sync` or choose **Update** in the app, so that Antigravity may call the new tools and your agents learn about them.

## 0.2.16

### Fixed

- **"Run this in a swarm with opus" now runs it on Opus.** The skill told agents to pass the model you named, but `swarm_start` refused the field, so they started the swarm without it. `plan` and swarms also refused every model named in a current Claude Code or Codex: they now say who they are with each request, not once at the start, and Swarmyard did not know whose message to look in. A named model now also counts as the only one when a swarm checks what is left of your quota.
- **A model you name is no longer forgotten.** When your message names one, the agent is told how to pass it to `plan` or `swarm_start`. If no step asks for it, the plan is stopped once with a reminder. Names such as "Sonnet 5.6" work too, not only `sonnet`.
- **Updates reach the sessions you have open.** A session kept the Swarmyard it was started with, often for days. From this version on it passes its calls to the new version after an update. Sessions started before 0.2.16 need a restart, or a reconnect of the `swarmyard` MCP server, one last time.
- **A swarm's result reaches the Claude session that started it again**, and the log and `swarmyard usage` show which CLI called. Both had the same cause.

### Added

- **`plan` says when your Claude session still runs an older model.** A session you open again keeps its model, and its subagents get the same version: in a session on Opus 5.5, `opus` means 5.5. The note names the `/model` command that changes it.

## 0.2.15

### Fixed

- **An Antigravity worker no longer fails after its work is done when Git ignores `.agents/`.** `swarmyard exec` exited with 1 although the answer was complete, so a caller could pay for the same work twice. If the changes really can't be collected, the message now says that the worker itself finished.
- **A refused option comes with the list of allowed ones**, and `swarmyard exec --help` shows them for each CLI. Options are checked before the token, so you can try a command without a valid one.
- `swarmyard exec -- agy` accepts `-p` and `--print`, as in the usual headless command. The prompt still comes on stdin.

## 0.2.14

### Added

- **A local log of what Swarmyard decided, to read and to send.** Every MCP tool call is logged in Swarmyard's database on your Mac. It shows what `plan` chose, which task kinds calls named that your config does not have, and by default what was asked and answered, such as a plan's steps or a question to the advisor and its answer. Tokens are hidden before anything is written. `swarmyard usage export` writes the log to one JSON Lines file, with your home folder as `~` and an optional `--note`, for whoever asked you for feedback. The **Activity** page and `swarmyard usage` show the size of the database and the unknown task kinds. They also have settings to keep only what was chosen (`usage.text: false`) and for how long the log is kept (`usage.keep_days`, 90 days by default). Finished questions to the advisor are now deleted with the log instead of kept forever. **This keeps your prompts on your Mac from this version on**; switch texts off if you don't want that.

## 0.2.13

### Fixed

- **`swarmyard exec` accepts `--output-format json` for Antigravity and Claude workers.** They always answered with JSON, but the option itself was refused. For Claude, `-p` and `--no-session-persistence` are fine now too.
- **A refused option is named.** Until now the message only said to send the prompt on stdin, also when the prompt was there.
- **A refused command no longer shows its step as failed.** The options are checked before the step starts, so you can correct the command and run it again.

## 0.2.12

### Fixed

- **A card that came while the screen was asleep stayed invisible.** It was one pixel small, also after the screen was on again, until the app started the next time. So after an update at night nobody saw the news about Opus 5.6 and Sonnet 5.6. Now the card gets its size as soon as there is a screen.

## 0.2.11

### Added

- **The app tells you about models that need no switch.** A card says once that Claude Opus 5.6 and Sonnet 5.6 are out. Until now a card came only when there was something to change in your config.

### Changed

- **Claude Opus 5.6 and Sonnet 5.6.** From version 2.1.354 on, Claude Code's `opus` and `sonnet` mean the new models, so steps use them without a change to your config. Sessions opened before keep their model, and so do the subagents they start, until you use `/model opus` there. The app shows their new names, also when your config was saved with the 5.5 ones; names you chose yourself stay. Every place, effort and star stays as it was: both do better work than 5.5 at the same token prices.

### Fixed

- **Only one Swarmyard runs at a time.** After a restart of the Mac there could be two in the menu bar: one from "Open at login" and one that macOS opened again.
- The app starts again after it updated itself, also when "Open at login" had started it.

## 0.2.10

### Changed

- **Workers run as you set up each CLI.** Workers of a swarm and of `swarmyard exec` used to run in a sandbox of Swarmyard's: no network for commands, the web only in research steps, none of your environment variables, MCP servers or hooks, and Antigravity only reading. Now Claude Code, Codex and Antigravity start with your own settings, permission mode, sandbox, MCP servers, claude.ai connectors, hooks and environment, as a subagent you start yourself would. Options a coordinator passes to `exec` may narrow your settings, never widen them. Workers can use the web, install packages and call your servers, whatever your setup allows them without asking. Swarmyard still gives each its own copy of the project without secret-looking files, adds its own server and hook, takes away the tools for agents, schedules and other worktrees, and leaves out API keys that would bill an account. The plan's checks run as plain commands with your environment. **If you relied on the old fence, set it up in each CLI**: a sandbox, a permission mode that asks, or `--no-mcp` for `exec`. In Claude's `default` mode a worker cannot edit, because nobody is there to approve it.

## 0.2.9

### Added

- **One advisor for Claude Code, Codex and Antigravity.** When an agent is not confident, is about to do something that is hard to undo, or has failed at the same fix twice, it asks a strong model of another company with `advise`. The instructions that Set up writes for every CLI now say when and how, and so does the server when a session connects; before, only a skill did, and agents rarely read it. Workers of a swarm can ask too. A run may ask 10 times, and all other sessions together 60 times an hour.
- **Ask for a model by name.** Say "use Opus for this" and your agent passes it as `model` (and `effort`) of a step, in `plan` and in a swarm. It goes ahead of the pace, until its quota is used up; then you are told, and no other model takes its place. Swarmyard refuses it when you did not name that model in a message of the session; for this the prompt hook keeps the names of the models, never your words.

### Fixed

- **A config file from a newer version no longer stops Swarmyard.** Settings it does not know are ignored and named in `plan`, `status` and `config_show`, and a change that would remove them is refused. A misspelled `enabled`, `reserve`, `use`, `auto_update` or `weekly_share` is still an error, so that nothing you switched off stays on. So is a value this version does not know in a setting it does.
- A config file of an older form is written in the current form when the server starts, a week after this version first ran, so that old sessions can end. The old file stays beside it as `config.yaml.old-form`.
- Claude could not ask for advice with its own model ID, such as `claude-opus-5-5`: only `opus` was known. Now any Claude, GPT or Gemini model can ask, also one your config does not list.

## 0.2.8

### Changed

- **Several swarms can run at the same time.** They share the agents you allow at once, so two swarms put no more load on your computer than one. A swarm that finds no free agent waits for its turn, and that time does not count against its hours. The total, the hours and the share of the week are still for each swarm.
- A change of how many agents work at once now also counts for swarms that run.

## 0.2.7

### Changed

- **Workers started with `swarmyard exec` get your own MCP servers**, and your own settings in each CLI decide what they may call. If those never ask, neither does a worker. `swarmyard exec --no-mcp` leaves the servers out as before. Swarms still never get them.
- An Antigravity worker that stopped without an answer because a tool was refused now counts as failed.

## 0.2.6

### Added

- **Switch modes on the Usage page:** Occasional, Power, Ultra or Burn, for now. A mode lies over your own settings and never changes them; a line below says which one they are closest to. Open sessions follow at once; one opened before this update needs a restart first. A swarm that is already running keeps its limits.
- **Burn**, for when a reset is near or you are about to be away: most jobs start one level higher, and a swarm may use 8 agents at once, 32 in total, for 4 hours. You choose how long, 48 hours at most, and it ends by itself. While it is on, the floating card shows it with the time left, also when you turned the card off for agents. Only you can start it.
- **Suggestions that follow your pace.** When all your AI is likely to run out before a reset, a card suggests the next lower mode. When there is room again, it suggests going back. When your plans allow more than your settings use, it says so.
- **Switch modes automatically**, in Config and off by default. The app then saves and goes back by itself, and each time a card says so, with Undo. It never goes above your own settings and never starts Burn.
- **A card when a provider changes:** likely to run out, at its limit, or lasting again. A change counts when two readings in a row show it, and the same card comes at most every six hours. Turn it off with **Tell me when the pace changes** in Config.

### Changed

- **A new Usage page**, less than half as tall and with a new look. Each provider is one row: whether it lasts, when the limit and the reset come, how much is used, and a small chart of the last 24 hours. Click it for the rest. A further limit in trouble, such as the 5-hour one, shows without a click. Activity is one line that opens its page.
- **How long all your AI lasts, in hours:** "55 h left · next reset in 52 h" counts what is left of all providers at the rate of the last 24 hours. The sky behind it follows your clock, from sunrise to moonlight.
- **The last 24 hours as a chart**, one bar for every two hours. A line marks the use that would just last until the reset, so you see when you went too fast.
- **One colour per provider.** The menu bar, the headline, the bar and the words beside it now come from one verdict: blue when the quota should last until its reset, orange when it likely runs out before, red when that is within a day or it is used up. "To spare" no longer stands beside "Limit likely": when the last day was too fast to last, it says "Faster lately".
- **The providers that last come first** on the Usage page, then the ones likely to run out, then those at their limit. The order follows each new reading. Which provider gets the next piece of work has not changed.
- **Hours instead of days:** "Limit likely Mon at 08:49, in 47 h" and "Resets in 52 h" can be compared at a glance.

### Fixed

- A model name in Config was cut off although there was room for it.
- A session that was open during an update could not read newer settings, and its agent could "repair" the config by removing them. It now says that the session has to be restarted and that the file is fine. This works from this version on.

## 0.2.5

### Added

- **New models, one click away.** When a release brings a better model, a card in the corner says who released it, what it replaces and where in your own setup. Switch changes exactly those places and keeps your efforts, order and stars; No keeps your setup and does not ask again. One undo in Config takes it back. It asks only when your CLI offers the model.
- **A task group for data**: queries, spreadsheets, charts and everyday analysis go to the Mid level instead of Frontier. `docs` now also covers articles, website text and translations. New setups have both; existing configs stay as they are.

### Changed

- **Gemini Helium takes the place of Gemini 4 Hydrogen** in the Mid and Frontier levels and for images.
- **Gemini Helium at Medium effort takes the place of Gemini 4 Neon** in the Worker level, where it costs less than half as much.
- **Gemini 4 Neon at X-high effort takes the place of Gemini 4 Carbon** in the Frontier level.

## 0.2.4

### Added

- **Welcome to Swarmyard:** a window that sets everything up the first time the app starts, and once for everybody who updates. It shows your plans, has your cheapest model look for global instructions that get in the way and offers small changes, suggests a profile, and shows the whole setup to adjust before anything is saved. Open it again with **Run setup again** in Config.
- **Profiles:** Occasional, Power and Ultra set how many agents a swarm may use, for how long, how much of your week, and which jobs get the strongest models. The limits are in the config now, under `swarm.limits`.
- **The floating card says which model is at work:** the level (Worker, Mid or Frontier), the model and the effort of every agent. While the result is tested, it says which check runs.
- **Move the floating card** by dragging it; it stays where you put it. Turn it off on the card itself or in Config.
- **Pause a swarm:** running agents finish, nothing new starts, and it waits until you resume it. In the app, with `swarmyard swarm pause <id>`, or by asking your agent (`swarm_control`).
- **Write to work in progress** with `swarm_message` or `swarmyard swarm message`: to every agent, to one step, or to the session that started it, also from another session. `swarm_list` shows what is at work. What workers write to the starter now reaches that session and is in `swarm_wait`.
- **Saved swarms:** keep the plan of a swarm under a name and start it again later, in any project and from any of the three CLIs (`swarm_saved`, or `swarmyard swarm save`, `saved` and `run`). Each is a JSON file in `~/.config/swarmyard/swarms`.
- **A setup card:** when the app starts and a coding agent is not set up, or not any more, a card in the corner says so and sets it up with one click.
- **`instructions`,** a tool for sessions where the setup is missing or failed: it returns how to use Swarmyard and says what the setup lacks.

### Changed

- **Design work goes to GPT-6.3 Astra** by default: interface design, animation and visual review, with Opus when Astra is out of quota or not installed. The profiles set this too, unless you chose models for these jobs yourself.
- **Prioritize a model** with the star beside it, in any level or in a task's own list. It goes first even when it is ahead of pace, until its quota is used up; the reserve stays yours. Several starred models share the work. Astra has the star for design work; take it off to choose by pace.
- **New job: images.** Making and editing pictures goes to Codex, then to Gemini. Claude never gets it, as it cannot make images.
- **Opus works at medium effort** unless your agent marks a step as `ultrahard`, which gets high. Before, ordinary steps ran at high and ultrahard ones at x-high. Set `usual_effort: high` on the model to have more. Efforts you fixed yourself stay.
- The app calls the levels of models Worker, Mid and Frontier. In the config file they are still `light`, `standard` and `frontier`.
- **Nothing to edit by hand:** Set up now adds its line to an existing `CLAUDE.md` or `GEMINI.md`, and its section to an existing `AGENTS.md`, instead of asking you to. The rest of the file stays, a backup is kept, and removing Swarmyard takes it out again.
- **Pacer AI picks its own model:** by default it is the cheapest one of the installed provider where you have the biggest plan, such as Haiku with Claude Max. Before, it was always Gemini, and off without Antigravity or without a `chooser` in the config. A config file that still has the old default changes to this a week after the update; any other choice stays. Choosing Automatic yourself before that needs your open sessions restarted.
- Swarms name cheaper kinds of work: the skill now says what each kind costs, and steps that only find or list things go to light models. The example plan for an audit sent them to the strongest ones.

### Fixed

- A swarm step that was to change files but changed none is named in the result.
- Claude Code could start no subagents for the rest of a turn in which it had compacted the conversation: the hook did not see that `plan` had been called.
- The app no longer says that new work goes elsewhere because the 5-hour window is used a little fast. That was never so: only a 5-hour window at its limit stops new work.
- Codex plans with a monthly limit, and limits that nobody has used yet, are read. Before, they showed "no account was measured". If a limit is still unknown, the message now says what Codex sent.
- Workers of a swarm no longer depend on `join`: Swarmyard knows who they are without it.

## 0.2.3

### Added

- **Check for updates** at the bottom of the app's window, for the app and the command.

### Fixed

- The live card knows when an agent of Claude Code is done: its turn ended and it waits for no work of its own. Before, such an agent showed as running until its run was closed. This needs two more hooks: choose **Update** on the app's **Swarm** page, or run `swarmyard sync`.
- A run where nobody has worked for ten minutes leaves the card.

## 0.2.1

### Fixed

- After a restart of the computer, the live card no longer shows agents from before it as running.
- The live card no longer opens and closes every second while the pointer is somewhere else.
- The live card opens by itself when work starts, when an agent joins or ends, and when everything is done. It no longer opens for a pause.

## 0.2.0

### Changed

- **Paceyard is now Swarmyard.** The command, the MCP server, the skill, the settings folder (`~/.config/swarmyard`), the data folder (`~/.local/state/swarmyard`) and the environment variables (`SWARMYARD_*`) have the new name. To move: run `paceyard uninstall` and `claude mcp remove -s user paceyard`, copy the two folders to their new names, rename `paceyard.db` to `swarmyard.db`, then run `swarmyard install` and `claude mcp add -s user swarmyard -- swarmyard serve`. Change the name in your scheduled `collect` job, and restart open sessions.

- Pacing now ranks eligible models (and all-ahead fallbacks) by **needed speed** instead of fixed rotation across the whole band: models within `0.10` of the highest needed speed share cursor turns and chooser picks, and batch pending lowers speed step by step so large batches spread automatically. Added `speed` to assignment reasons, `swarmyard status`, and the MCP `status` output.

- Workers started with `swarmyard exec` now get only what they need. This can change what an existing call does:
  - They lose your other MCP servers, hooks and plugins, and cannot start agents of their own. Only Swarmyard's mailbox stays. `agy` has no switch for hooks and plugins, so there only the servers' tools and the agents are refused.
  - **Claude** gets an explicit tool list. Without `--tools`, that is `Read`, `Grep` and `Glob`, the edit tools with `--permission-mode acceptEdits`, and whatever `--allowedTools` names. Without `--permission-mode`, it is `dontAsk` instead of your own setting. For web research, name `WebSearch` and `WebFetch`.
  - **Claude** runs commands only in its sandbox, which has no network. If the sandbox is not available, the worker does not start.
  - **Codex** ignores your `config.toml` and your saved command rules, and a trusted project's own MCP servers do not start.
  - **agy** always runs in its sandbox, without a shared server, and its file tool can no longer write to your home folder. `--mode auto` is refused.
- Every worker gets the project's `AGENTS.md`, or else its `CLAUDE.md`, as part of the prompt (at most 32 KB), because the locked-down CLIs no longer read it themselves.
- Workers no longer inherit `GIT_*` variables or the variables that connect a program to the Claude session it was started from.
- Git commands for `agy` worktrees run no hooks and no filters. With Git LFS, files appear there as pointers.

- The 5-hour windows of Codex and Antigravity are now read, where the plan has one, and shown and counted like Claude's. A limit Codex calls reached counts as full.
- `swarmyard sync` and `swarmyard uninstall` stop when a settings file was changed while they ran, instead of overwriting the change.

### Added

- **Ready-made downloads and automatic updates.** One line installs the command and the app. Both update themselves from signed GitHub releases; `swarmyard update` does it at once, and `app: {auto_update: false}` turns it off.
- **Setup on the first page.** The app opens by itself the first time, shows the coding agents it found and connects them with one click. If only the app is installed, this also puts the signed `swarmyard` command in `~/.local/bin`.
- **Swarms.** Ask for one in Claude Code, Codex or Antigravity, and an engine works through the plan in the background with agents from all three: several angles, checks by another provider, repeats until nothing new turns up, and code changes on a local branch. See [docs/swarms.md](docs/swarms.md).
- "Just swarm it" at the end of a request starts a swarm, and so does "zerg it". "Nuke it" counts as a hint, because it can also mean "delete it". Talking about the phrase does not.
- **A menu bar app for macOS** with usage, settings and swarms, and a live card that shows the agents as they join.
- One line for all providers together: whether they last at today's rate, or when none would be left.
- `swarmyard sync` checks and updates the setup of every CLI it finds.

- Change settings by talking. Four tools for your own session: `config_show`, `config_change`, `config_undo` and `usage`. They use the same editor as the app, so comments are kept and every change can be undone. Turning on paid usage or putting a premium model into a task is not possible through them. Workers, advisors and swarm tasks never get them. The `swarmyard` skill tells the agent when to use them.
- Settings for second opinions: an `advisor` block in the config (`enabled`, `premium`, and `models` to switch single models off). `advise` now answers with a sentence when the advisor is off or no advisor is left. A config without the block behaves as before.
- Usage records: every MCP tool call is recorded in the local database (tool, CLI, project, ok or failed, duration, and what `plan` chose), never what was asked. Kept 90 days, off with `usage: {enabled: false}`, shown by `swarmyard usage [--days N] [--json] [--clear]` and by the app, which can also delete them. The database format only gains tables, so an older `swarmyard` still opens it.
- One-time backup of all six global CLI instruction files (plus deduplicated symlink targets) into `<state>/originals/` before the first `swarmyard install` or `swarmyard sync`, `swarmyard uninstall --reset-instructions` (saving replaced files into `<state>/before-reset-<time>/` first), and `install::originals_status`.
- Building blocks for swarms: one safe way to call git, shared supervision of worker processes, and one interface for workers of all three CLIs.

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

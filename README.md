<div align="center">

# Swarmyard

**Describe the job. Swarmyard automatically picks a model for each step.**

Ask once in Claude Code, Codex or Antigravity. Agents share findings, review code and return one result using the subscriptions you already have.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/readme/hero-dark.webp">
  <img alt="A floating bubble and dock badge track two agents reviewing a CSV export. Usage shows a banked Codex reset and five-hour and weekly reset timelines." src="assets/readme/hero-light.webp" width="900">
</picture>

[![CI](https://github.com/MilosMosovsky/swarmyard/actions/workflows/release.yml/badge.svg?branch=main)](https://github.com/MilosMosovsky/swarmyard/actions/workflows/release.yml?query=branch%3Amain)
[![License: MIT](https://img.shields.io/badge/license-MIT-2F55B7)](LICENSE)

[Install](#install) · [Router](#the-right-model-for-every-task) · [Swarms](docs/swarms.md) · [Configuration](docs/configuration.md) · [Reference](docs/reference.md) · [Security](SECURITY.md)

</div>

## Try it in one chat

Ask in Claude Code, Codex or Antigravity after [setup](#install).

> Add CSV export to the orders page. Have two other models review it, fix any confirmed bugs and run the tests. Just swarm it.

It works like a group chat. Swarmyard passes work between agents so you never have to copy code from one chat to another. The example above illustrates the exchange next to the macOS app with sample usage data.

- **Automatic model selection.** Your agent breaks the request into steps. Swarmyard chooses the provider, model and effort for each step based on the job and the quota left on each plan. You can name a model if you have a preference.
- **Independent judges.** A separate agent tries to disprove each finding in a verification step. To reduce bias, Swarmyard picks a judge from another provider whenever possible. Only confirmed findings move on.
- **Second opinions.** Ask your agent to consult the Advisor before making a decision. By default, a model from another company reviews the evidence and answers without running tools or editing files. When none can, another model of the same company answers, and the answer says so.
- **Reset monitoring.** Open [Usage](#know-if-you-will-run-out) to see when each plan resets, whether it will last and when free Codex resets expire. You decide when to redeem one.

You can close the session. Open **Swarm** in the menu bar to see what’s running. Select a run to see its steps, pause or stop it, or open a finished result. If the engine exits, it continues from the last finished step when it restarts.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/readme/swarm-dark.webp">
  <img alt="Swarm overview, run details and the edge dock showing one working agent" src="assets/readme/swarm-light.webp" width="760">
</picture>

Claude Code, Codex, Antigravity and Grok (if you add it) can edit files in separate copies of your project. You get the combined changes on a local branch to inspect before you merge or push. The files Swarmyard sets up for an Antigravity worker stay off that branch.

[How swarms work, with example plans →](docs/swarms.md)

## The right model for every task

Renaming files should not cost you your best model, and a security review should not get your cheapest one. So every step goes through an adaptive router. The agent says what kind of work it is and how hard. The router picks the provider, the model and the effort.

```mermaid
flowchart LR
  T["Task<br>kind + difficulty"] --> L["Level<br>Worker, Mid, Frontier"]
  L --> M["Models of that level<br>from every provider"]
  M --> U["What is left of each<br>subscription right now"]
  U --> P["Model + effort"]
  P -. "usage changes the next pick" .-> U
```

| The task | Starts at | Picks from, by default |
|---|---|---|
| Rename, format, search code, read logs | Worker | Haiku, GPT-6 Luna, Gemini Helium |
| Build a feature, fix a bug, write docs, research | Mid | Sonnet, GPT-6.2 Sol, Gemini Neon and Helium |
| Review code, design a system, check facts, anything very hard | Frontier | Opus, GPT-6.3 Astra, Gemini Neon |

It adapts as you work. The provider with the most to spare gets the next step, and one that is used too fast gets a rest. Each pick counts at once, so a batch of steps spreads out instead of landing on one provider. When a level has no room, a stronger one can step in.

The router works without a swarm too. Whenever your agent starts subagents of its own, it asks the router first, and those agents get a shared mailbox. For a hard question, an agent can ask a strong model, of another company when it can, for a [second opinion](docs/configuration.md#routing-table).

For one question or a small job, such as classifying or summarizing, your agent makes a single call: it says how hard the task is, Swarmyard picks the model, and the answer comes back. You can also ask for the cheapest model, a provider or one model. See [Ask one agent](docs/reference.md#ask-one-agent).

### Make it yours

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/readme/levels-dark.webp">
  <img align="right" alt="Configuration with the model catalog, Worker, Mid and Frontier levels, task assignments and provider settings" src="assets/readme/levels-light.webp" width="330">
</picture>

Open **Config → Models** to see models by provider and which levels use them. Choose **Add model** to review suggestions or enter a provider’s model ID. If you leave the level unassigned, the router won’t automatically pick that model for a task until you assign it.

Use **Task assignments** to give a kind of work its own list. You can also ask in a chat.

> Use Gemini for documentation

> Keep 20% of Claude for me

Every change can be undone, and it all lives in one commented YAML file.

One provider is enough. When a list of models names only providers you don’t use, a model of yours from a level stands in. Images need Codex or Antigravity. In setup, check the apps you want under **Main** and choose **Finish setup**. Work sent to Claude Code goes to Anthropic, Codex to OpenAI and Antigravity to Google.

**Grok is an optional backup.** Check Grok under **Also found** in setup, choose **Add** in the popup, ask your agent to add Grok with `config_change` or run `swarmyard provider add grok`. When Claude, Codex and Gemini are unavailable or ahead of pace at the level you need, Grok can take the task. With none of those three in use, Grok gets work on its own. **xAI receives the prompts and project files for Grok tasks.**

**Run small, read-only jobs locally.** Add a chat model that Ollama or LM Studio serves on this computer. OpenCode can then summarize a diff or search your files. These jobs use no cloud model and no API key. [Set up a local model →](docs/install.md#local-models)

Cursor, Copilot and Kimi appear as **Found, not supported yet** in **Config → Providers** and `swarmyard status`.

[Every setting, and how the router decides →](docs/configuration.md)

<br clear="right">

## See who is working

The app opens in **Plum** after installation or upgrade. Switch to **Classic Blue** in **Config → App settings → Theme**. Both follow macOS light and dark mode.

Choose how to follow agents during setup or in **Config → App settings**.

- Drag the **Floating bubble** anywhere. It shows how many agents are working and briefly opens when one joins or finishes.
- Put **Swarm Dock** on either edge. The number counts working agents. An amber clock means more steps are queued. Drag the dock up or down to reposition it.

Click the dock or turn on **Open on hover**. The panel shows occupied slots, queued steps and the projects they belong to. It closes when the pointer leaves unless you choose **Pin open**.

Up to three swarms open in full. With four or more, click a project to expand it in place. Each agent shows its model, configured tier and effort when available. Open **Done** to see completed work or **View run** for the full details.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/readme/card-dark.webp">
  <img alt="Floating bubble and Swarm Dock with two agents working, one queued step and completed work folded below" src="assets/readme/card-light.webp" width="900">
</picture>

## Know if you will run out

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/readme/pace-dark.webp">
  <img align="right" alt="Usage with a banked Codex reset, quota bars and a countdown to each provider’s next reset" src="assets/readme/pace-light.webp" width="330">
</picture>

Open **Usage** to see whether you’ll have AI access over the next seven days. Swarmyard projects each plan at its own pace and checks its reset time. You’ll see an access warning only if all plans could be out of quota at the same time. When you switch providers, new readings update the forecast.

**Track banked resets.** The gold strip at the top of Usage shows how many free Codex resets you have and which expires first. Click it for exact expiry times and any advice. In Config and Swarm, a badge on the Usage tab keeps the count visible. Swarmyard never redeems a reset automatically.

**See how your agents worked.** **Stats** shows agents, limits, tokens and every run of the last hour, day, week or month. Open a run to see why it went to its provider. [Read how Stats counts](docs/configuration.md#stats).

**See live output.** The number over the sky on **Usage** shows average output tokens per hour across the last three hours of local Codex and Claude Code activity. It updates every second and includes work outside Swarmyard. When enough readings match, **Target** estimates how many output tokens per hour would stretch your remaining quota to reset. Click the sky for actual totals and each provider’s target. [How it’s counted →](docs/configuration.md#live-output)

**Track Grok usage.** With a personal plan, **Usage** shows the percentage used, forecast and local reset time. You can keep Grok on **Monitor only** or turn monitoring off. Once you enable Grok for work, its quota counts toward your combined access forecast. [Grok setup and limits →](docs/install.md#grok-usage)

**Read the bars.** The solid fill shows how much quota you’ve used. The lighter fill estimates how much more you’ll use before reset. Bars turn from gray toward red as you approach the limit or risk running out early. Hover over a provider for its forecast.

**Check the reset time.** On five-hour and seven-day plans, the dot marks where you are in the current window. The timeline shows the estimated start on the left, time remaining in the middle and the scheduled reset on the right. All times are local.

Usage lists your providers in the order they get the next work, so the preferred one is at the top: your **Priority** while it can take work, then those with room, those ahead of pace and those at their limit. The menu bar follows the same order. An icon changes color when a provider hits a limit or may run out before its next reset, including a five-hour reset.

**Choose who goes first.** Set **Priority** to a provider to prefer it until it reaches your reserve. Return to **Automatic** to let Swarmyard choose. Explicit model and provider requests still take precedence.

**Change the pace.** [Switch modes](docs/configuration.md#modes) to save quota or choose **Burn** for a temporary boost. The app returns to your usual mode when the timer ends.

**No surprise bills.** At 95% of a limit a provider gets no more work. Extra usage and credits stay untouched unless you allow them.

<br clear="right">

## Install

You need macOS or Linux and at least one of Claude Code, Codex CLI and Antigravity CLI, signed in. The menu bar app is for macOS.

```sh
# the command and the menu bar app; on Linux leave out "-s -- --app"
curl -fsSL https://raw.githubusercontent.com/MilosMosovsky/swarmyard/main/scripts/install.sh | sh -s -- --app

swarmyard sync --dry-run   # shows every change it would make
swarmyard sync             # connects the CLIs it finds
claude mcp add -s user swarmyard -- swarmyard serve   # for Claude Code
swarmyard collect          # first look at your usage
```

Restart the sessions you have open, then ask for a swarm. Your settings files are backed up before they are changed, and `swarmyard uninstall` takes everything out again.

Swarmyard then keeps itself up to date from signed releases. You can turn that off.

When **Update your coding apps** appears, choose **What changes?** to see the details. The card names the model and provider that may read your global instructions. If Swarmyard proposes replacing customised wording or adapting its section to your rules, review the changes and choose **Apply** or **Keep mine**. You can close the review and return to it in **Swarm → Swarm settings → Connected apps**.

[Downloads, updates, building it yourself, uninstall →](docs/install.md)

## Good to know

- **It uses the CLIs you are signed in to.** There is no Swarmyard account and no server. What an agent reads goes to its provider, as it does when you use that CLI yourself.
- **Swarms have limits:** by default, 4 agents at a time for all swarms together, and for each swarm 20 in total, 2 hours, and 10% of each provider's week. Change these in setup or your config. Say "max 6 agents" to keep it smaller.
- **Worker permissions depend on the CLI.** Claude Code, Codex and Antigravity use your settings, sandbox and tools. Grok uses its own sandbox. OpenCode can only read and search files and use the mailbox. Swarm workers get their own copies of the project, with files that look like secrets left out. [Security and permissions](SECURITY.md)
- **It keeps a log on your Mac.** What Swarmyard chose for each call, and by default what was asked and answered, with tokens hidden. `swarmyard usage export` writes it to one file you can read and send when someone asks for feedback. Turn texts off, change how long it is kept or delete it on the app's **Activity** page. [More →](docs/configuration.md#the-local-log)
- **Models make mistakes.** Checked findings are better than unchecked ones, not certain.
- **It is young.** Expect rough edges, and please [open an issue](https://github.com/MilosMosovsky/swarmyard/issues) when you hit one.

Want to help? Start with [CONTRIBUTING.md](CONTRIBUTING.md) and the [design notes](docs/design.md). [MIT licensed](LICENSE).

<sub>Not affiliated with Anthropic, OpenAI or Google. Product names and logos belong to their owners. The pictures show sample data.</sub>

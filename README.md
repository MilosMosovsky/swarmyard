<div align="center">

# Swarmyard

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/readme/hero-dark.webp">
  <img alt="A MacBook with Swarmyard: a terminal that started a swarm, the menu bar popup with the usage of three providers, and a card with three running agents" src="assets/readme/hero-light.webp" width="900">
</picture>

<h3>Just swarm it.</h3>

**The harness for the AI subscriptions you already have.**

Swarmyard turns Claude Code, Codex and Antigravity into one team. It routes every task to the<br>right model, runs swarms across all three, and keeps you clear of the limits.

[![CI](https://github.com/MilosMosovsky/swarmyard/actions/workflows/ci.yml/badge.svg)](https://github.com/MilosMosovsky/swarmyard/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-2F55B7)](LICENSE)

[Install](#install) · [Router](#the-right-model-for-every-task) · [Swarms](docs/swarms.md) · [Configuration](docs/configuration.md) · [Reference](docs/reference.md) · [Security](SECURITY.md)

</div>

## Say it, and it runs

> Audit the login code, just swarm it

Your agent writes a plan and hands it over. From there Swarmyard runs it in the background:

1. **It splits the work.** Three angles on the same code, for example, each with its own agent.
2. **It picks the model for every step**, from what is left of each subscription at that moment.
3. **It has findings checked**, by another provider than the one that made them when there is one. What is disproved is dropped.
4. **It writes one result**, and tells the session that asked.

You can close the session. If the engine is killed, it goes on from the last finished step.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/readme/swarm-dark.webp">
  <img alt="The Swarm page: a running swarm with its steps, the agent on each step, and earlier swarms with their results" src="assets/readme/swarm-light.webp" width="760">
</picture>

Swarms review, research, hunt bugs, compare designs and change code. Each agent that changes code works in its own copy of the project, and the changes come back as a local branch. Nothing is pushed or merged for you.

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
| Rename, format, search code, read logs | Worker | Haiku, GPT-6 Luna, Gemini Neon |
| Build a feature, fix a bug, write docs, research | Mid | Sonnet, GPT-6.2 Sol, Gemini Neon and Helium |
| Review code, design a system, check facts, anything very hard | Frontier | Opus, GPT-6.3 Astra, Gemini Neon and Helium |

It adapts as you work. The provider with the most to spare gets the next step, and one that is used too fast gets a rest. Each pick counts at once, so a batch of steps spreads out instead of landing on one provider. When a level has no room, a stronger one can step in.

The router works without a swarm too. Whenever your agent starts subagents of its own, it asks the router first, and those agents get a shared mailbox. For a hard question, an agent can ask a top model of another company for a [second opinion](docs/configuration.md#routing-table).

For one question or a small job, such as classifying or summarizing, your agent makes a single call: it says how hard the task is, Swarmyard picks the model, and the answer comes back. You can also ask for the cheapest model, a provider or one model. See [Ask one agent](docs/reference.md#ask-one-agent).

### Make it yours

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/readme/levels-dark.webp">
  <img align="right" alt="The Config page: the levels Worker, Mid and Frontier with their models, and the level each kind of task starts at" src="assets/readme/levels-light.webp" width="330">
</picture>

Change the levels, pin models to a task, or add a task of your own in the app. Or say it in a chat:

> Use Gemini for documentation

> Keep 20% of Claude for me

Every change can be undone, and it all lives in one commented YAML file.

You do not need all three providers. Swarmyard finds what is installed and uses that.

[Every setting, and how the router decides →](docs/configuration.md)

<br clear="right">

## See who is working

A card opens when agents join, folds into a small pill after a few seconds, and opens again when one joins or finishes. Click an agent to see its step.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/readme/card-dark.webp">
  <img alt="The live card three times: one agent running, three running, six done" src="assets/readme/card-light.webp" width="900">
</picture>

## Know if you will run out

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/readme/pace-dark.webp">
  <img align="right" alt="The Usage page: how long all your AI lasts, a switch for the mode, then each provider with its usage, its reset and the last 24 hours" src="assets/readme/pace-light.webp" width="330">
</picture>

Every subscription has its own weekly limit and its own reset. The app puts them in the menu bar and answers two questions.

**Will I be left without AI?** The top line adds up all providers at the rate you use them now. When one runs out its work moves to the others, so it tells you when *none* would be left, and when the first one is back.

**Which one is at risk?** Each provider shows what is used, where even use would be today, and when the limit is likely to hit. A card tells you when that changes.

**What can you do about it?** [Switch the mode](docs/configuration.md#modes). A lower one saves until the next reset, and the app suggests it in time. Burn is for when you have plenty left: stronger models and bigger swarms for a few hours, then it ends by itself.

Click a provider’s star in the main window to put it first until it reaches your reserve, or click it again to turn priority off.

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

[Downloads, updates, building it yourself, uninstall →](docs/install.md)

## Good to know

- **It uses the CLIs you are signed in to.** There is no Swarmyard account and no server. What an agent reads goes to its provider, as it does when you use that CLI yourself.
- **Swarms have limits:** by default, 4 agents at a time for all swarms together, and for each swarm 20 in total, 2 hours, and 10% of each provider's week. Change these in setup or your config. Say "max 6 agents" to keep it smaller.
- **Agents run as you set them up.** Each CLI starts with your own settings, permission mode, sandbox, MCP servers and connectors, as if you had started it yourself, so workers can use the web, install packages and call your tools. Each gets its own copy of the project, without files that look like secrets. [SECURITY.md](SECURITY.md) says what that means.
- **It keeps a log on your Mac.** What Swarmyard chose for each call, and by default what was asked and answered, with tokens hidden. `swarmyard usage export` writes it to one file you can read and send when someone asks for feedback. Turn texts off, change how long it is kept or delete it on the app's **Activity** page. [More →](docs/configuration.md#the-local-log)
- **Models make mistakes.** Checked findings are better than unchecked ones, not certain.
- **It is young.** Expect rough edges, and please [open an issue](https://github.com/MilosMosovsky/swarmyard/issues) when you hit one.

Want to help? Start with [CONTRIBUTING.md](CONTRIBUTING.md) and the [design notes](docs/design.md). [MIT licensed](LICENSE).

<sub>Not affiliated with Anthropic, OpenAI or Google. Product names and logos belong to their owners. The pictures show sample data.</sub>

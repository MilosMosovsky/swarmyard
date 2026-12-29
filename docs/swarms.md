# Swarms

A swarm is a plan that many models work through in the background. Your agent writes the plan once. From then on an engine on your Mac carries it out: it picks a model for every step, starts the workers, hands results from one step to the next, checks them, and writes one result.

Because the engine runs the plan, and not a chat, closing the session does not stop it. If the engine itself is killed, it continues from the last finished step.

## Starting one

Say it in Claude Code, Codex or Antigravity:

> Use a swarm to audit the login code

End any request with "just swarm it" and it becomes a swarm. If you say "nuke it", your agent asks first when you could also mean "delete it". "Ultracode", "ultraswarm", "ultracook", "megacook", "zerg it", "run subagents" and "spawn agents for each file" work too, and you can add your own words or switch some off under **Swarm → Swarm settings → Keywords**. Your agent starts one only when you ask. Say "max 6 agents" to keep it small.

## The plan

```json
{
  "workspace": "/Users/you/Projects/shop-api",
  "name": "Audit the login",
  "goal": "Find real authentication bugs in the login and session code",
  "steps": [
    {
      "id": "find", "kind": "review", "difficulty": "medium", "returns": "list",
      "variants": ["missing checks", "token handling", "race conditions"],
      "prompt": "Find authentication bugs under src/. Report only what you can point to in the code."
    },
    {
      "id": "check", "kind": "verification", "difficulty": "medium", "returns": "verdict",
      "for_each": "find",
      "prompt": "Try to disprove this finding. Read the code it names."
    },
    {
      "id": "report", "kind": "docs", "difficulty": "low", "after": ["check"],
      "prompt": "Write one ranked report of the confirmed findings, with the evidence."
    }
  ]
}
```

The plan says what kind of work each step is, not which model does it, unless you named one for this work. Otherwise that is decided when the step starts, from what is left of each subscription at that moment.

To choose yourself, say so in your message: "run this in a swarm with opus" puts every step on Opus, and "let astra do the design" only the design steps. Agents can't pick a model you did not name, and Swarmyard stops a plan once when you named one and no step uses it.

| Building block | What it does |
|---|---|
| `variants` | One worker per entry: different angles, areas or options |
| `for_each` | One worker per item another step found, each starting as soon as its item exists |
| `after` | Wait for other steps and read their results |
| `returns: "list"` | Findings as separate items that later steps can work on |
| `returns: "verdict"` | `confirmed`, `rejected` or `unsure`, with evidence. Only confirmed items go on |
| `repeat` | Search again until a round finds nothing new |
| `edits: true` | The step changes files |
| `checks` | Commands the workers may run, such as `cargo test` |

A check goes to another provider than the one that made the finding whenever there is one, so a model does not mark its own homework.

## Shapes that work well

- **Review:** several angles, then one sceptic per finding, then a report.
- **Bug hunt:** the same, repeated until a round brings nothing new.
- **Research:** list the subjects first, then one worker per subject, then a table.
- **Design panel:** three designs with different priorities, then a comparison.
- **Large change:** parts that do not touch the same files, then a review of the combined result.

For a single question or a small edit, skip the swarm. Your agent is faster alone.

## Swarms that change code

Each worker edits its own copy of the project. The engine merges the copies one after another into a local branch, `swarmyard/swarm-<id>`, and runs your `checks` on the merged result.

- Nothing is pushed or merged, and no pull request is opened.
- The engine leaves your files, your branches and your uncommitted work as they are. A worker is told to stay in its copy, but it can change files elsewhere if your CLI’s settings allow it. Swarmyard does not undo that.
- If two changes do not fit together, the second worker does its step again on top of the first. If that fails too, its version stays on a branch of its own and the result says so.
- If tests could not run, the result says "not tested".

A swarm with a step that no provider of yours can do, such as an image with only Claude, is refused before anything starts, also with a dry run.

## Limits

| Limit | Value |
|---|---|
| Swarms at a time | No limit |
| Workers at a time, in all swarms together | 4 by default. Enter a positive whole number in **Config → Agent limits**. |
| Workers in total, retries included | 20 by default, configurable from 1 to 40, or fewer if you say so |
| Time, not counting sleep | 2 hours by default, configurable from 0.5 to 6 |
| Time per worker | 30 minutes |
| Share of each provider's week | 10%, which you can change |
| 5-hour window | No new worker on a provider that has used 70% of it |

The usage profiles in setup set these configurable limits. Edit them in `swarm.limits` and `swarm.weekly_share` in your config. A change of the workers at a time counts at once, also for swarms that run. The other limits are for each swarm, which keeps the ones it started with, including when resumed. Two swarms can therefore use twice the share of a week.

Swarms that run at the same time take turns: a free place goes to the one with the fewest workers. A swarm without any waits, and that time does not count.

When a provider’s worker does not start, the step keeps its try and another provider can take it. The swarm gives the refusing provider no more steps until its engine starts again, such as after you pause and resume it or when it goes on by itself after a pause. With no other provider for the step, the swarm fails and says why. A local model is the exception: it uses up a try.

When no provider has room, the swarm pauses, says why and when it goes on, and then continues by itself. It never spends paid credits unless you allowed that for a provider.

## Watching and stopping

Choose **Floating bubble** or **Swarm Dock** during setup or in **Config → App settings**. The bubble expands as agents join. Click the dock or enable **Open on hover** to see agents. The panel closes when you leave it unless you choose **Pin open**. Select the queued count to see which swarms are waiting for slots. Drag the dock vertically or onto another display. Turn off **Show agent activity** to hide both styles while keeping setup and Burn notices. The app's **Swarm** page has the steps, the models, and buttons to pause and stop. In a terminal:

```sh
swarmyard swarm list
swarmyard swarm show 18
swarmyard swarm wait 18
swarmyard swarm pause 18
swarmyard swarm stop 18
swarmyard swarm resume 18
```

**Pause** lets the running workers finish and starts nothing new. **Stop** cuts them off at once. Both keep the finished steps, and **Resume** goes on from there, also days later and from another session. Agents can pause and stop a swarm; they are told to resume one only when you ask.

## Writing to a swarm

You can talk to a swarm while it works, from the session that started it or from any other one. Ask your agent ("tell the swarm to leave the tests alone"), or in a terminal:

```sh
swarmyard swarm message 18 all "Leave the tests alone"
swarmyard swarm message 18 review "Look at the login first"
swarmyard swarm message 18 coord "Wrap it up, please"
```

`all` reaches every worker, a step's name reaches the workers of that step, and `coord` reaches the session that started the swarm. An agent reads a message after its next tool call. It is a request: a model can overlook it, so use Pause or Stop when the work must end.

The same works for agents that your session dispatched itself (a run from `plan`). Swarmyard did not start those, so it can write to them but not pause or stop them.

## Saving a swarm

Tell your agent to save a swarm that worked well ("save this swarm as weekly audit") and later to start it again ("run the weekly audit swarm here"). Or:

```sh
swarmyard swarm save 18 weekly audit
swarmyard swarm saved
swarmyard swarm run weekly audit
```

A saved swarm is the plan: the goal, the steps and the checks. It starts from the beginning, in the project you choose, from Claude Code, Codex or Antigravity. It is a JSON file in `~/.config/swarmyard/swarms` that you can edit and share.

## The result

Every swarm writes a `result.md`: the last step's answer, the number of confirmed, rejected and unsure findings, changed files and tests, and everything that failed or was left out. The app opens it, and the session that started the swarm is told that it is ready.

Workers are models, and what they write can be wrong. The result marks their text as information, not as instructions, and your agent is told to check claims against the code before repeating them.

## What workers can reach

- A worker gets a copy of the project, without files that look like secrets and without files that are not in git yet. The result lists what was left out.
- Grok can take read-only and editing steps after you [add it](configuration.md#providers). xAI receives its prompts and project files. Grok uses its own [sandbox](../SECURITY.md).
- After you [add a local model](configuration.md#local-models), OpenCode can use it for light, read-only steps such as looking up a function or summarizing a log. The model runs through Ollama or LM Studio on this computer. It can read, list and search files in its copy and use the mailbox. It cannot run commands or edit files. With only a local model available, a research step fails under the default settings.
- Claude, Codex and Antigravity start as you set them up: your settings, permission mode, sandbox, MCP servers, connectors, hooks, and the environment of the Swarmyard that starts it (your CLI session's, or the app's, which has fewer variables when it was opened from the Finder). What your setup allows, a worker may do, the web and your servers included. In Claude's `default` mode nobody is there to approve an edit or a command, so set `defaultMode` (for example `auto` or `acceptEdits`) if workers should edit; Codex needs a sandbox that may write.
- Swarmyard takes away the tools for agents, swarms, schedules and other worktrees, since a worker ends with its step. A command it runs could still start a CLI of its own. Antigravity may read any file and open any website unless your agy rules say otherwise, and Swarmyard’s own files stay off the branch with its edits.
- The plan's checks run as plain commands in the merged copy, with the same environment.

[SECURITY.md](../SECURITY.md) has the details and what is not covered.

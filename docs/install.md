# Install and set up

On a Mac, with the menu bar app:

```sh
curl -fsSL https://raw.githubusercontent.com/MilosMosovsky/swarmyard/main/scripts/install.sh | sh -s -- --app
```

On Linux, or without the app:

```sh
curl -fsSL https://raw.githubusercontent.com/MilosMosovsky/swarmyard/main/scripts/install.sh | sh
```

The script downloads the [latest release](https://github.com/MilosMosovsky/swarmyard/releases/latest), compares it with the list of checksums, and puts the command in `~/.local/bin` and the app in `/Applications`. `SWARMYARD_BIN_DIR`, `SWARMYARD_APP_DIR` and `SWARMYARD_VERSION` change that.

With [Rust](https://rustup.rs) 1.89 or newer you can build the command yourself. The last word matters: the repository also holds the app.

```sh
cargo install --git https://github.com/MilosMosovsky/swarmyard swarmyard
```

## Updates

Swarmyard updates itself from the releases on GitHub. Every release is signed, and nothing is replaced unless the signature is right.

- **The app** looks for a new version every six hours, installs it, and restarts when its window and the live card are closed. Open **More options (…) → Check for updates** to check immediately for both the app and the command.
- **The command** looks once a day, as part of `swarmyard collect`, and never while a swarm is running. `swarmyard update` does it now, and `swarmyard update --check` only looks. Sessions that are open use the new version from their next call on; those started before 0.2.16 need a restart once.

Turn it off in the app under **Settings**, **Automatic updates**, or with `app: {auto_update: false}` in the config. A copy from Homebrew or from a source folder is never replaced.

## Grok usage

Install Grok CLI **1.0.116 or later** on your `PATH` or in `~/.grok/bin` and sign in. Click **Refresh** in **Usage** or run `swarmyard collect` and `swarmyard status`. With a personal plan you can see your usage and next reset without adding Grok for work.

To use Grok as a backup for Claude, Codex and Gemini, check it under **Also found** and finish setup, click **Add** in the popup or ask your agent to add Grok with [`config_change`](configuration.md#providers) or run `swarmyard provider add grok`. **xAI receives prompts and project files for tasks Grok takes.** Run `swarmyard sync` to update the dispatch instructions in your coding apps.

While Claude, Codex or Antigravity is in use, Grok needs a readable quota for automatic work, and you can ask for it by name with a team account. With none of them in use, Grok gets work on its own. Swarmyard refuses API-key accounts even by name.

While Grok is absent from your settings or switched off, **Config → App settings → Monitor Grok usage** controls usage checks and visibility. Setup can still check sign-in. When Grok is enabled for work, its fresh readings count toward the combined access forecast.

## Local models

1. Install OpenCode CLI **1.19.3 or later in the 1.x series** on your `PATH` or in `~/.opencode/bin`.
2. Start Ollama on `127.0.0.1:11434` or LM Studio on `127.0.0.1:1234` with a chat model you already have. For LM Studio, make sure `lms` is on your `PATH` or in `~/.lmstudio/bin` so Swarmyard can check where the model runs.
3. Check **OpenCode** under **Also found** and finish setup, or choose **Add** in the popup. If several models are available, pick one. Without the app, [add it with `config_change`](configuration.md#local-models).

Keep the server running while you work. Swarmyard skips cloud models, models on linked computers and models that only produce embeddings. Local jobs need no sign-in or API key. Swarmyard downloads no model. OpenCode itself may download small helper packages, and the search tool ripgrep if your computer has none. Ollama must be new enough to say what its models can do; if none is offered, update it.

Cursor, Copilot and Kimi appear as **Found, not supported yet**.

## Connect your CLIs

The first time, the app opens **Welcome to Swarmyard**: your plans, a check of your global instructions, a profile that fits, and the setup to confirm. You can do the same by hand. Choose **Set up**; click an agent first to see every change in plain words. If you only installed the app, this also downloads the signed `swarmyard` command to `~/.local/bin`. In a terminal:

```sh
swarmyard sync --check      # what is missing, changes nothing
swarmyard sync --dry-run    # the exact differences
swarmyard sync              # connect Claude Code, Codex and Antigravity
```

`swarmyard sync` sets up each CLI it finds: the MCP server, three skills (`swarmyard`, `swarm` and `review-loops`), the hooks, and a short block of run instructions in `~/.agents/INSTRUCTIONS.md`. `--only claude`, `--only codex` or `--only agy` limits it to one. Restart a session that was already open.

### Only the skills

The same skills are available without the rest, for any agent that reads skills:

```sh
npx skills add MilosMosovsky/swarmyard
```

`review-loops` is useful alone. `swarm` and `swarmyard` need Swarmyard itself, so run `swarmyard sync` for those. If you installed the skills globally with `npx skills` first, `sync` leaves its links alone and sets up everything else; `npx skills update -g` then keeps those skills up to date. Otherwise `sync` installs the skills that belong to your version, and you do not need `npx skills`.

### Claude Code's tools

For Claude Code, also register the MCP server:

```sh
claude mcp add -s user swarmyard -- swarmyard serve
```

The word "ultracode" then starts a swarm in Claude Code instead of its built-in workflow. `swarmyard sync --ultracode claude` gives it back.

### What it protects

- **One-time originals of global instructions:** Before changing anything for the first time, Swarmyard saves untouched copies of all six global instruction files — `~/.claude/CLAUDE.md`, `~/.codex/AGENTS.md`, `~/.codex/AGENTS.override.md`, `~/.gemini/GEMINI.md`, `~/AGENTS.md`, and `~/.agents/INSTRUCTIONS.md` — whether or not Swarmyard will edit them. For each path it records whether it was missing, a regular file (content and mode), or a symlink (its target, plus one copy of the file it leads to even if that file lives outside those paths). These are stored in `<state-dir>/originals/` (default `~/.local/state/swarmyard/originals/`, folder `0700`, files `0600`) with an `index.json`. Later syncs never overwrite them, uninstall never deletes them, and settings files are never saved there because they may hold secrets. If the copy cannot be made, nothing is installed.
- **Per-change backups:** Every existing file that `swarmyard install` or `swarmyard sync` modifies is also backed up beside it as `<file>.<UTC-timestamp>.<random>.bak`, and earlier files and newly created links are rolled back if any step fails.

### Your global instructions

No CLI reads `~/.agents/INSTRUCTIONS.md` on its own, so `swarmyard install` also checks each detected CLI's global instructions file (`~/.claude/CLAUDE.md`, and when `~/.gemini` or `~/.codex` exist, `~/.gemini/GEMINI.md` and `~/.codex/AGENTS.md`):

- **Missing:** creates a relative symlink (`../.agents/INSTRUCTIONS.md`) and prints `link <path> -> ~/.agents/INSTRUCTIONS.md`.
- **Already linked to `~/.agents/INSTRUCTIONS.md`**, or a file that already contains `@~/.agents/INSTRUCTIONS.md`: left alone.
- **Your own file:** gets a small addition and keeps everything else, with a backup beside it. `swarmyard uninstall` takes exactly that out again.
  - **Claude Code** and **Antigravity / Gemini** get one line at the end: `@~/.agents/INSTRUCTIONS.md`.
  - **Codex**, which cannot import files, gets the section between `<!-- swarmyard dispatch -->` marks. Later syncs keep it up to date.
- **A symlink that leads elsewhere:** never changed or followed. Swarmyard prints what to add and where.

#### Reviewing a change to the Swarmyard section

Both `swarmyard sync` and `swarmyard install` compare the marked section with the last version Swarmyard wrote. If you changed a line or an older installation has no record of that section, Swarmyard leaves any unfamiliar wording in place until you approve a replacement. Files linked to the shared instructions get one review together.

When a section needs updating or an app starts importing it, Swarmyard looks for rules about agents, delegation and dispatch tools. If it finds relevant rules or a customised section, it sends the full instruction text, including files that import the shared section, to the cheapest available model in your settings. The model runs without tools and can suggest small edits only within the new section. Your own rules take priority. If the check fails, Swarmyard leaves the affected section and any new imports pending for the next sync.

In a terminal, review the current and proposed sections and the reasons for the changes. Type **yes** to apply them together, **keep** to retain your sections until they or the bundled instructions change, or press **Enter** to decide later. If a reviewed file changes meanwhile, run sync again for a fresh review.

When a command runs without a terminal, Swarmyard leaves proposals pending and continues setting up skills, hooks and tools. Run `swarmyard sync` in a terminal to review them. Use `swarmyard sync --check` for a quick status check without a model. The install record stores the bundled instructions and a hash of the chosen section. Uninstall removes even a customised marked section.

If the setup is missing or broken but the MCP server is connected, the agent can call the `instructions` tool: it returns the same instructions and says what the setup lacks. The server mentions this tool when a session connects.

In the desktop app, **Update your coding apps** names the model and provider before a check. Choose **What changes?** for details or **Update** to start. If a change needs review, the app waits before updating your apps. **Apply** accepts all the proposed sections. **Keep mine** leaves those sections alone. Closing the review keeps it available in **Connected apps** while Swarmyard is running. After quitting, choose **Update** to check again.

In the welcome window, **Check instructions** lets you review separate suggestions for your own rules. Only changes you select are saved with your settings. When you choose **Finish setup**, Swarmyard checks its own section and pauses for any proposals.

## Keep usage fresh

Take a first usage snapshot and check your pace lines:

```sh
swarmyard collect
swarmyard status
```

The macOS app checks Claude usage every 20 minutes and other subscriptions every 10 minutes. Swarms share these readings. Each check asks the provider's CLI first. For Claude Code and Codex only, if the CLI fails (not when signed out, on an API key, or when a Claude login changes mid-check), Swarmyard falls back to a read-only call to the provider's usage endpoint. It reads only the access token needed for that call (macOS Keychain or `.credentials.json` for Claude Code; `$CODEX_HOME/auth.json` or `~/.codex/auth.json` for Codex) and never stores, refreshes or logs tokens. A refusal (HTTP 429) from that endpoint delays only further fallback requests, not the CLI check. Antigravity and Grok stay CLI-only. If a check fails, Swarmyard goes on with the last good reading (for Claude, only from the same login) for up to 24 hours for swarms, and tries again at the next check. Without the app, run `swarmyard collect --scheduled` every 10 minutes. On macOS, save this as `~/Library/LaunchAgents/local.swarmyard.collect.plist` and run `launchctl load` on it:

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>local.swarmyard.collect</string>
  <key>ProgramArguments</key>
  <array><string>/Users/you/.local/bin/swarmyard</string><string>collect</string><string>--scheduled</string></array>
  <key>StartInterval</key><integer>600</integer>
  <key>RunAtLoad</key><true/>
</dict>
</plist>
```

On Linux, a cron line does the same:

```sh
*/10 * * * * $HOME/.local/bin/swarmyard collect --scheduled
```

### The app (macOS)

New installations and upgrades from 0.3.2 or earlier open in Plum. Select **Config → App settings → Theme → Classic Blue** to restore the previous palette. The app remembers your choice.

`Swarmyard.app` puts one icon in the menu bar for each enabled or monitored provider with a quota, in the order of the list in **Usage**. The small bar follows the primary quota shown there. An icon is white, or black on a light menu bar, while its provider should last until the reset. Yellow and orange mean it may run out before. Red means one of its limits is reached, also the 5-hour one. Missing or stale readings appear faded.

The bar fills to the share already used. Hover over the icons for a forecast, including any shorter window that could interrupt work. If the app cannot read usage or no provider is enabled, the Swarmyard mark appears and its tooltip says why.

Click the item to open a popup under it, with each provider's usage, pace, reset times, reset credits, reset advice, any read errors and when it was last read. Click it again, or anywhere else, to close it. The next click opens **Usage**.

In the popup, the refresh button takes one reading, **Open at login** starts the app when you log in, and **Quit** closes it. If the menu bar is full, macOS keeps the item behind the arrow for hidden items; opening the app again also shows the popup.

The app reads the local database every minute. The app and scheduled job check each subscription only when its reading is due.

The **Usage** page forecasts the next seven days using each plan’s own usage history and resets. A provider can reach its limit while you still have access through another plan. Only overlapping outages trigger an access warning. If you move work to another provider, the forecast adjusts when that provider reports the new usage.

To build it yourself, run `cargo install tauri-cli --locked` and `cd desktop && cargo tauri build --bundles app`, and move `target/release/bundle/macos/Swarmyard.app` to `/Applications`.

The app is not notarized by Apple yet. The install script is not affected. If macOS blocks a copy you downloaded in the browser, choose **Open Anyway** in System Settings → Privacy & Security, or run:

```sh
xattr -dr com.apple.quarantine /Applications/Swarmyard.app
```

Apps opened from Finder do not see your shell settings. If you use `SWARMYARD_DB` or `SWARMYARD_CONFIG`, also set them with `launchctl setenv`. **Refresh now** looks for `codex` and `agy` in `~/.local/bin`, `~/.bun/bin`, `~/.cargo/bin`, `/opt/homebrew/bin` and `/usr/local/bin`; for any other place, set `PATH` the same way.

## Uninstall

There are two ways to remove Swarmyard from your CLI files. Both support `--dry-run` to preview what will happen without changing anything, and neither deletes `<state-dir>/originals/` (both print where it is):

1. **Normal uninstall (default):** removes Swarmyard's skills, hooks, config entries, links it created, and its `<!-- swarmyard dispatch -->` block while keeping any edits you made since. If a file is unchanged since Swarmyard wrote it, the `.bak` copy is put back; otherwise only Swarmyard's own entries are removed. If any global instruction file still differs from its saved original, normal uninstall ends by naming that file and telling you that `--reset-instructions` puts the original back.

```sh
swarmyard uninstall --dry-run
swarmyard uninstall
```

2. **Reset global instructions to originals:** runs the normal removal and then puts those six global instruction files (and any symlink target they led to) back to the exact state saved in `<state-dir>/originals/` before the first install — restoring symlinks and removing files that did not exist then (and leaving out any Swarmyard dispatch block that was already present). Files that are already identical are left alone. Before replacing or removing any file, Swarmyard saves the present version in `<state-dir>/before-reset-<UTC-timestamp>/` (`0700`/`0600`) and prints per file what will happen and how many lines you added since. If no originals exist (from an installation before instruction backups were added), Swarmyard says so and runs normal removal only.

```sh
swarmyard uninstall --reset-instructions --dry-run
swarmyard uninstall --reset-instructions
```

Then run `claude mcp remove -s user swarmyard`, unload and delete the `collect` schedule if you set one up, remove `~/.local/state/swarmyard/` (once you no longer need `originals/` or `before-reset-*`) and `~/.config/swarmyard/`, and remove the binary:

```sh
rm ~/.local/bin/swarmyard    # or: cargo uninstall swarmyard
rm -r /Applications/Swarmyard.app
```

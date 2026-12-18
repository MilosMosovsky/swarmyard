# Onboarding: the contract between the parts (removed before release)

"Welcome to Swarmyard" is a window of its own. It opens by itself once per computer, for new users and for users who update and never went through it, and any time from the app's settings ("Run setup again"). Three pages: (1) Welcome: what is installed, and whether the user's global instructions fit Swarmyard; (2) a profile, one suggested; (3) the actual configuration, adjustable, then "Finish".

Rules for all parts: plain short English, sentence case, no jargon (never "pace", "cell", "band"). No status by a coloured left border, rail or inset stripe. No model names in Rust code or in desktop/dist (a test enforces it): names come from the user's config. Every concept has one owner; reuse what exists. Untrusted text goes into the page with textContent only. Nothing paid is ever switched on. Dependencies: add none.

## Profiles: `config/profiles.json`, compiled in

| id | for whom | at once | agents in total | hours | percent of a week | strongest models (`frontier`) for |
|---|---|---|---|---|---|---|
| occasional | one small plan | 2 | 6 | 1 | 5 | architecture only |
| power | at least one large plan (size 2 or 3) | 4 | 14 | 2 | 10 | architecture, review |
| ultra | large plans at two or more providers | 6 | 24 | 3 | 15 | architecture, review, verification, scientific |

Other built-in kinds that start at `frontier` today start at `standard` in a profile that does not list them. `mechanical`, `triage`, `exploration` are `light` in all; in `occasional` `docs` and `browser` are `light` too. `ultrahard` steps use `frontier` in every profile, as now. Kinds the user added, models, pins, reserves, keywords and everything else in their config stay. A profile also sets the Pacer AI to on and automatic.

Plan size is `provider::plan_size` (0 free, 1 ordinary or unknown, 2 and 3 large) of installed, enabled providers only.

## Config

`swarm.limits: {at_once, agents, hours}` (all optional) next to `swarm.weekly_share`. Defaults 4, 20, 2. Allowed: at_once 1-8, agents 1-40, hours 0.5-6. A swarm's own `max_workers` can still only lower `agents`. Limits are fixed when a swarm starts; a resumed swarm keeps its own.

One edit writes all of it at once, with one undo:
`{"op":"apply_profile","profile":"power","limits":{"at_once":4,"agents":14,"hours":2,"weekly_share":10},"kinds":{"review":"frontier"}}` (`limits` and `kinds` optional: what the user adjusted). And `{"op":"set_swarm_limits","at_once":..,"agents":..,"hours":..}` (each optional).

Library: `swarmyard::profiles::{Profile, Limits, all(), suggest(&Config, &BTreeMap<String, Reading>) -> &'static str, of_config(&Config) -> Profile}`.

## Global instructions: `swarmyard::instructions_check`

The cheapest usable model (`chooser::resolved`, the same one that picks) reads the user's global instruction files and proposes the smallest edits where they contradict Swarmyard (for example "always use Claude's own workflows for parallel work", or another tool that must be asked first). It runs without tools, files are data in its prompt, and it never writes.

`find(home, cfg, readings) -> Check`, `Check { status: "clean" | "conflicts" | "skipped" | "failed", by: String /* model label */, message: String, edits: Vec<Edit> }`, `Edit { file: String /* shown as ~/... */, old: String, new: String, why: String }`. `apply(home, &[Edit]) -> Result<(), String>`: each `old` must occur exactly once, a backup is kept, all or nothing.

## Commands of the window (Tauri)

`onboarding_snapshot` ->
```json
{"version":"0.2.4","first":true,
 "providers":[{"name":"claude","installed":true,"plan":"Max 20x","size":3}],
 "suggested":"power",
 "profiles":[{"id":"power","name":"Power user","about":"You have at least one large plan.",
   "limits":{"at_once":4,"agents":14,"hours":2,"weekly_share":10},
   "kinds":{"mechanical":"light","implementation":"standard","review":"frontier"}}],
 "current":{"limits":{},"kinds":{}},
 "levels":{"light":["Model A"],"standard":["Model B"],"frontier":["Model C"]},
 "picker":{"provider":"claude","cli_model_id":"x","label":"Model A"},
 "clis":[{"cli":"claude","state":"ready","reason":"","changes":[]}]}
```
`onboarding_check` -> `Check` (slow: up to a minute; the page shows it is at work and lets the user go on).
`onboarding_finish {profile, limits, kinds, edits: [0, 2]}` -> error sentence or nothing: applies the accepted edits (indexes into the last check, kept in Rust), the profile, then sets up all installed coding agents, and remembers that onboarding was done.
`onboarding_close` -> hides the window and remembers that it was shown (it does not come by itself again for this version of the onboarding).
`onboarding_open` -> from the popup's settings.
Event to the page: `onboarding` when the window is opened again (take a new snapshot).
After Finish the page says: close open sessions and start them again, then end a request with "just swarm it".

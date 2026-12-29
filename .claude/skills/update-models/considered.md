# Models already looked at

What the CLIs offer and the default config does not use. Models and efforts that are neither here nor in `config/default.yaml` are new. Refused suggestions for task groups and settings go here too. No scores here: they are not ours to publish, and they go out of date.

| CLI model | Date | Why it is not a default |
|---|---|---|
| gemini-4-hydrogen | 2026-12-19 | Replaced by gemini-helium. |
| gemini-4-carbon | 2026-12-19 | Replaced by gemini-4-neon at xhigh. |
| gpt-6.2-astra, gpt-6-astra | 2026-12-19 | Older than gpt-6.3-astra. |
| gpt-6.1-sol, gpt-6-sol | 2026-12-19 | Older than gpt-6.2-sol. |
| gpt-6.1-terra | 2026-12-19 | Weaker than gpt-6.2-sol at each effort; costs much more per task than gpt-6-luna at medium and high. |
| gpt-5.6-luna | 2026-12-19 | Older than gpt-6-luna. |
| claude-opus-5-5, claude-sonnet-5-5 | 2026-12-21 | Replaced by 5.6. The CLI's names `opus` and `sonnet` follow by themselves. |
| gemini-helium in `frontier` | 2026-12-29 | Weaker than gemini-4-neon at xhigh. Two models of one provider share its quota, so pace gave the weaker one half of the work. |
| gemini-4-neon at medium | 2026-12-19 | Replaced by gemini-helium in `light`: it cost more there than most of `standard`. |

## Refused suggestions

| Suggestion | Date | Why |
|---|---|---|
| Merge `animation` and `critique` into `ui` | 2026-12-19 | They route the same, but saved configs and instructions use the names. The gain is only a shorter list. |
| A group for security | 2026-12-19 | `review` already sends this work to `frontier`. |

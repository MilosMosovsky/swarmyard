---
name: review-loops
description: Decide how much review a change needs, who judges it and when to stop. Use for a review or QA gate with more than one round or reviewer, for judging important work with models of other providers, and for building or repairing anything that repeats, such as a scheduled agent, a cron job or CI triage that keeps reporting the same problem.
---

# Reviews and loops that end

## Match the review to the risk

- A small change that is easy to undo gets one review pass at most.
- Keep several rounds for money, sign-in, data migrations, security and what cannot be undone.

## Let another model judge

- The model that made the work is not its only judge. For important work, ask models of other providers.
- With Swarmyard: one `agent_run` per judge, `kind: "review"`, and only the provider as `model`. A judge sees files that are in git. Put anything else in the prompt, without credentials or private data.
- Judge the real result against the request and real references, not the maker's summary. High scores without a visible improvement mean nothing.
- Say which providers answered, which did not, and where they disagree. If only one was available, say that too.

## End the loop

- Before round 1, write down what ends it, in the gate's own terms: no serious defect left, the tests pass, a reviewer's verdict.
- From round 2 on, check the earlier findings first. Block only on regressions and serious new defects. Write smaller ones down and go on.
- Start another round only when something changed that can move the verdict.
- Two rounds with the same verdict: stop. Change the scope, or finish and list what is left.
- Checks that only read run side by side from the first round. Checks that write get their own environment.

## Anything that repeats

- Every problem it reports needs a step that acts on it. Without one, the same report comes back forever.
- Repair comes before new work, with its own line in the report. Do not cap repairs per run; verify each one.
- "Cannot reproduce" ends the attempt, not the run: note what was ruled out and take the next item.
- An old "already ruled out" list is a claim. Test it again.
- A label or a ticket closes nothing. A defect is closed when the fix is verified, or when it waits for a named decision of someone else.

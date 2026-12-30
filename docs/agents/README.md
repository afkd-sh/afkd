# How afkd ships itself

afkd develops afkd. A tracker trigger, from a tracker plugin, claims an issue and
starts a run for it; a builder agent works in this repository under an OS jail; a
critic agent gates each phase and only signs off work it would stake its name on;
a human reviews the result. The issue's state follows the run as it starts,
finishes or fails.

```text
  plan → critique → implement → critique → commit
            │                      │
            └──────────────────────┴─ no marker: the phase runs again
```

The prompts are checked in beside this page, starting with
[`00-conventions.md`](00-conventions.md). The last review before a change is
merged has its own guide, [`60-review.md`](60-review.md). An agent's skills ship inside
plugins — `@afkd/telegram`'s `telegram`, and each tracker's own — as
[Skills](../configuration.md#skills) says.

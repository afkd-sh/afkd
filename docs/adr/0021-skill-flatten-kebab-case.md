# ADR-0021 — Skill name flatten emits kebab-case (`-`), not `__`

Status: accepted. 2026-06-25. A one-character correction to the name-flatten transform
introduced by [ADR-0017](0017-skill-resolution-and-linking.md) and pinned by the
[ADR-0019](0019-afkd-runtime-namespace.md) revision: the namespace separator in a
staged skill folder is `-`, not `__`. No new DSL surface, no new port, no new vendor
token, no config-facing spelling change.

**Builds on [ADR-0017](0017-skill-resolution-and-linking.md)** (the `skills` key, the
resolve-then-stage step, the non-injective name flatten and its loud collision
detection) and **[ADR-0019](0019-afkd-runtime-namespace.md)** (staging skills flat
under the run's `.afkd/` scratch as a plugin the vendor CLI is pointed at via
`--plugin-dir`).

## Context

A namespaced skill name like `code/review` cannot stage as a nested
`skills/code/review/SKILL.md`, because a `--plugin-dir` plugin discovers skills only as
**direct** children of `skills/`. ADR-0017 therefore flattens each path separator to a
single staged segment. It chose `__` as the separator: `code/review` → `code__review`.

Claude Code, however, requires plugin and skill names to be **strict kebab-case** —
lowercase letters, digits, and single hyphens only; underscores are rejected
(https://code.claude.com/docs/en/plugins-reference.md). A `code__review` folder is an
**illegal** plugin/skill name, so the staged skill does not load through `--plugin-dir`.
This also produced an internal contradiction in ADR-0017 itself: the bundled skill's
frontmatter `name:` is `trello-commenting` (§292) while the flatten staged it as
`trello__commenting` (§362) — the folder name and the declared name disagreed.

## Decision

The flatten emits **kebab-case `-`**: `code/review` → `code-review`,
`trello/commenting` → `trello-commenting`, `a/b/c` → `a-b-c`. `-` is the **only** legal
kebab-case separator, so this is the only conforming target — the choice is not between
`-` and some other char, it is between conforming and not. For an already-kebab-case
input, the staged folder is now a legal Claude Code plugin/skill name and matches the
author's frontmatter `name:`. The flatten corrects only the *separator*; per-segment
legality (lowercase, no repeated/adjacent hyphens) remains the skill author's
responsibility — `My/Skill` flattens to `My-Skill`, which the separator swap does not
make legal. Those segments were equally illegal under `__`, so this is no regression.

This supersedes the `__` flatten in ADR-0017 §362 (and the §59/§230 examples) and
resolves the §292-vs-§362 contradiction in favour of the hyphen form.

## Consequences

- The flatten stays **non-injective**: `a/b`, `a\b`, and a literal `a-b` still collide on
  the same staged segment `a-b`. Only the separator char changed.
- Collisions are now **more probable** than with `__`, because real skill names
  legitimately contain hyphens (`a-b` is a natural name; `a__b` was contrived). This is
  the deliberate, unavoidable cost of conforming to kebab-case — there is no other legal
  separator to dodge it with.
- The loud collision detection (first-in-order staged, later skipped with a warning
  naming both names and the shared segment) and the read-only grant of **every** resolved
  dir are **unchanged**.
- No frontmatter parsing, no injectivity change, no config-facing spelling change
  (`skills trello/commenting` is untouched), no new module responsibility. The only
  functional change is the output char of `flatten_name`; everything else is mirrored
  prose, tests, and the one shipped `SKILL.md`.

# afkd docs — index

The published copy of these docs is at **[afkd.sh](https://afkd.sh)**, generated from
this directory at build time — this checkout is the source of truth, the site is its
copy.

Two kinds of document live here, and a file's kind is readable from its banner:

- **Reference** — no banner. Current truth at HEAD; if it drifts, that is a bug.
- **Living ledgers** — a `> Living ledger …` banner naming a date. Appended one
  entry per round, true as of that entry, not necessarily at HEAD.

## Reference

- **[`getting-started.md`](getting-started.md)** — from a bare Linux box to a
  supervised service: prerequisites, install, the first run, the offline checks, and
  a service of your own. The site's front door — it is what `/docs` opens on.
- **[`concepts.md`](concepts.md)** — service, trigger, run, step, agent, jail,
  daemon: what the pieces are and how they fit, before the grammar for them.
- **[`language/overview.md`](language/overview.md)** — the language toured by example:
  one short section per feature, most with a complete config to copy.
- **[`language/guide.md`](language/guide.md)** — the language taught task by task, each
  chapter but the last, on scripts, ending in a complete config. All three parts are
  written: a first service, triggers, commands and agents; procs, structs, jails, scopes,
  parallel and failures; packages, plugins and a tracker pipeline, conventions and style,
  and scripts.
- **[`language/reference.md`](language/reference.md)** — the language specified construct
  by construct: grammar, meaning and load errors. All three parts are written: the core
  language, declarations and definitions, and programs and the runtime.
- **[`language/idioms.md`](language/idioms.md)** — afk written the way afk is written, for
  an agent that brings the habits of other languages: the seven it brings, the calls no
  lint makes, and where each mistake shows up.
- **[`cli.md`](cli.md)** — the CLI reference: the six commands and their arguments,
  the options, the two directories afkd keeps its files in, and the exit codes.
- **[`configuration.md`](configuration.md)** — afkd's own features: every key, kind,
  trigger, jail axis and skill, and the daemon. The language is in the guide and the
  reference.
- **[`lang-design.md`](lang-design.md)** — the design record the afk language was built from,
  accepted in [ADR-0083](adr/0083-config-language-v2.md), kept as history: its design,
  alternatives and migration guide from the language before 1, and each decision as it was
  made. A rule it states may not hold; the rules are in the [reference](language/reference.md).
- **[`plugins.md`](plugins.md)** — the plugin authoring guide: the three shapes, the
  manifest, the trigger and worker protocols, and the control wire a companion speaks.
- **[`ai-clients.md`](ai-clients.md)** — connecting your own AI to a configuration on
  app.afkd.sh over MCP: the URL to add, the clients, what read and write allow, and revoking.
- **[`glossary.md`](glossary.md)** — one canonical word per concept, and the
  deliberate overloads to not confuse them with.
- **[`compared.md`](compared.md)** — when afkd fits, and when cron, systemd timers, GitHub
  Actions, n8n, Zapier or an agent framework such as LangGraph fits better.
- **[`tui-style.md`](tui-style.md)** — the `afk top` render rules (casing, key
  hints, glyphs, layout, footer parity), enforced by colocated drift guards.
- **[`adr/`](adr/README.md)** — the Architecture Decision Records, one per design
  call, with an index that carries each record's own status. Three of them a newcomer
  trips over early: [ADR-0069](adr/0069-no-backward-compat-before-1.0.md) — no
  backward-compatibility code before 1.0, so a rename removes the old spelling rather
  than aliasing it; [ADR-0075](adr/0075-xdg-base-directories.md) — where afkd's files
  live; and [ADR-0077](adr/0077-version-numbering.md) — what the version number means.
- **[`agents/`](agents/README.md)** — how afkd ships itself: its own pipeline's
  prompts (`plan → critique → implement → critique → commit`) and their shared
  conventions.

## Living ledgers

- **[`cli-review.md`](cli-review.md)** — the review of every CLI command and flag before
  1.0: what each does, whether its name says that and matches its siblings, a verdict,
  and the open points for the renames (2026-12-19).
- **[`security-review.md`](security-review.md)** — the per-surface security verdict
  ledger: threat model, what has been audited, and what has not (2026-09-05).

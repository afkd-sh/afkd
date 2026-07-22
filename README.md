<table>
<tr>
<td>

# afkd

**A Rust supervisor that runs sandboxed AI agents from a single config file** —
scheduled, confined automation without the cron lines, shell glue, and SDK
wiring.

[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
![Built with Rust](https://img.shields.io/badge/Built%20with-Rust-orange.svg)
![Platform: Linux](https://img.shields.io/badge/Platform-Linux-lightgrey.svg)
<!-- Static badges only: a CI/version badge can be added once a public repo slug exists. -->

You describe *what* should happen in one **vendor-blind DSL** — triggers,
workflows, agents, sandboxes. afkd supervises the rest, and every command an
agent runs passes through a single **fail-closed confinement chokepoint** that
keeps it inside the box you drew.

</td>
<td width="150" valign="top">
<img src="docs/images/afkd-gaming.png" alt="afkd" width="150" />
</td>
</tr>
</table>

## Show me

A whole service is a few lines. This one echoes a heartbeat once an hour:

```conf
service welcome {
  work_dir "/tmp"
  init       { run_cmd "echo 'afkd is installed and running.'" }
  trigger interval { every 1h }
  run { run_cmd "echo 'afkd heartbeat: still running.'" }
}
```

```sh
afkd                     # supervise the services in ~/.afkd/afkd.conf
```

Every step narrates itself into a per-service log with a compact `[tag]` — starts,
results, and region boundaries, each on one line. Below is the plain `afkd`
console: a `yymmdd hh:mm:ss.sss` stamp, the aligned `[service]` prefix, then the
event. `afkd top` renders the *same* events in a live TUI, trimmed for the terminal
(no service label, time-only stamps) — the same stream, not an identical layout:

```text
260701 14:32:01.004 [selfdev] [wf] run_workflow selfdev_task: start
260701 14:32:01.007 [selfdev] [sbox] enter selfdev_sandbox
260701 14:32:01.051 [selfdev] [wt] enter in_worktree origin/main
260701 14:32:01.102 [selfdev] [RUN] run_cmd: cargo build
260701 14:32:13.502 [selfdev] [OK] run_cmd: cargo build (exit 0, 12.40s)
260701 14:32:13.510 [selfdev] [RUN] run_agent: fixer  prompt_file=docs/agents/fixer.md
260701 14:35:02.720 [selfdev] [OK] run_agent: fixer  prompt_file=docs/agents/fixer.md (14 turns, 2m49s, $0.83)
260701 14:35:02.730 [selfdev] [RUN] run_cmd: cargo test
260701 14:35:13.440 [selfdev] [ERR] run_cmd: cargo test (exit 101, 10.71s)
260701 14:35:13.446 [selfdev] [if] cargo test -> false (else)
260701 14:35:13.490 [selfdev] [BG] run_cmd: ./scripts/serve.sh --port 8080
260701 14:35:13.540 [selfdev] [wt] leave in_worktree origin/main
260701 14:35:13.550 [selfdev] [sbox] leave selfdev_sandbox
260701 14:35:13.560 [selfdev] [wf] run_workflow selfdev_task: finished (3m12s, $0.83)
```

---

## Why afkd

- **One DSL, no glue code.** Triggers, workflows, agents, sandboxes, and
  environments are all declarative — no cron lines, no shell wrappers, no SDK to
  import, and nothing to babysit.
- **The agent stays in the box.** Confinement is applied at a *single* spawn
  chokepoint — every command an agent runs is wrapped by the sandbox policy you
  named, fail-closed by construction. Every restriction you attach is a ceiling,
  never a loophole.
- **Vendor-blind core.** The config and engine layers name no model, tool, or
  secret. [Claude Code](https://docs.anthropic.com/en/docs/claude-code) and
  Trello are pluggable providers behind a system boundary, not assumptions baked
  into the grammar.
- Much of afkd's own roadmap is driven by a Trello board: a service polls a list,
  runs a critique-gated workflow per card, and hands finished work to a human for
  review.

---

## Status

Working today: the config pipeline, the supervisor, every trigger kind
(`interval`/`hourly`/`daily`/`monthly`, `fswatch`, `webhook`, `none`, and the
`trello`/`gitea`/`gitlab`/`github` work sources), the `afkd top` TUI (local and
over TCP), worktrees, `if`/`else` control flow, detached background processes,
and the headless daemon (signals, JSON logs, status file, stale-claim reaper).

Caveats, plainly: sandbox confinement is **Linux-only** (it uses Bubblewrap);
afkd is **built from source** (not published to crates.io, and the repo URL below
is a placeholder); **Claude Code** is the one wired agent vendor today; and it is
**pre-1.0** (`0.1.x`) — expect rough edges.

---

## Quick start

afkd is a Cargo workspace. Build the binary, then let it bootstrap your home
config on first run:

```sh
git clone <repo-url> afkd
cd afkd
cargo install --path crates/cli      # provides the `afkd` command
afkd                                  # seeds ~/.afkd/afkd.conf, then supervises
```

The seeded config activates a single self-contained **`welcome`** service (the
snippet above): an interval trigger that echoes a heartbeat once an hour. It
touches no files, needs no credentials, and cannot fail — proof the supervisor is
alive. Everything else in the seeded file is a commented walkthrough of every
construct. Set `$AFKD_HOME` to relocate the config.

Prefer a live dashboard over a log stream? Attach `afkd top` to a running daemon:

```sh
afkd top         # live TUI: per-service status, logs, start/stop, reload
```

A local `afkd top` **seeds each service's run tree, activity peek, and log view from
its latest persisted run** on attach — so a run that fired while nothing was watching,
and a closed-and-reopened `afkd top`, still show the most recent run (not an empty
board). Live events extend all three from there. To render an **older** run's tree after
the fact, read it offline from the `trace.jsonl` every fire persists beside its `run.log`
(no daemon needed):

```sh
afkd trace <service>/<run>          # e.g. afkd trace nightly/260714-093015
afkd trace path/to/run/trace.jsonl  # or a path to the file / its run dir
```

Check a config before you depend on it — `validate` loads and constructs it
offline (no network, no agents), and `doctor` adds a host-readiness probe:

```sh
afkd validate path/to/your.conf     # exit 0 = valid, 1 = config error, 2 = usage
afkd doctor   path/to/your.conf     # validate + probe host; exit 3 = host not ready
```

> **Prerequisites are per-feature, not up-front.** The core supervisor needs
> nothing beyond the binary. You only need the `claude` CLI when a workflow runs
> an agent (`run_agent`), Bubblewrap (`bwrap`) when a step enters an `in_sandbox`
> region on Linux, and a `git` checkout when a step opens an `in_worktree`. A
> workflow that just runs shell commands needs none of them — and `doctor` tells
> you what's missing before you rely on it.

---

## Your first useful thing

Each is a trimmed excerpt; the [`examples/gallery/`](examples/gallery/) has the
full, runnable version linked beside it.

**Rebuild docs the moment a file changes** — a `fswatch` trigger is an edit/save
loop instead of a clock ([`05-watch-rebuild.conf`](examples/gallery/05-watch-rebuild.conf)):

```conf
service rebuild_docs {
  work_dir "/path/to/repo"
  trigger fswatch {
    paths    "docs" "README.md"     # watched roots, relative to the service root
    events   create modify
    glob     "**/*.md"              # markdown at any depth
    debounce 500ms                  # collapse a burst of saves into one fire
  }
  run { run_cmd "make docs" }
}
```

**A self-healing test loop** — cut a throwaway worktree, let an agent edit, and
stop as soon as the suite is green
([`07-worktree.conf`](examples/gallery/07-worktree.conf)):

```conf
service fix_flaky {
  work_dir "/path/to/repo"
  trigger interval { every 2h }
  run {
    in_worktree origin/main {
      times 3 {
        run_agent fixer { prompt """Make `cargo test` pass. Keep changes minimal.""" }
        if run_cmd "cargo test" { break }   # stop once the suite is green
      }
    }
  }
}
```

The gallery has the rest: `daily`/`monthly` schedules, detached background
services, webhooks, work-source triggers, sandboxes, parallelism, and constants.

---

## How afkd ships its own work

afkd's roadmap lives on a Trello board, and afkd runs the board. A `trello`
trigger draws cards from a list and runs a workflow per card, moving each card
across the board as work starts, finishes, or fails.

The pipeline that ships afkd's own changes runs **in-repo under an OS sandbox**
as a **critique-gated** loop: a builder agent does the work, a strict read-mostly
critic reviews each phase against its feedback, and finished work lands in a
**Review** column for a human to check
(`interpret → critique → plan → critique → implement → critique → commit`). It is
supervised, not unattended. See [`examples/gallery/`](examples/gallery/) and the
ADRs for the confinement, worktree, and control-flow steps this relies on.

---

## Where next

- **[Configuration / DSL reference](docs/configuration.md)** — the complete
  vocabulary: services, lifecycle hooks, every trigger kind — time-based
  (`interval`, `daily`, `hourly`, `monthly`), filesystem (`fswatch`), inbound
  (`webhook`), on-demand (`none`), and work-source (`trello`, `gitea`, `gitlab`,
  `github`) — agent/worker fields, workflow steps, constants, sandboxes,
  environment, and skills.
- **[`llms.txt`](llms.txt)** — the whole DSL and CLI surface as one self-contained
  file, written so an LLM can author a valid config without reading anything else.
- **[Glossary](docs/glossary.md)** — one canonical word per concept (service,
  trigger, fire, run, step, worker, claim, seam, daemon, client, …) and the
  deliberate overloads to not confuse them with.
- **[`examples/gallery/`](examples/gallery/)** — 27 focused, single-feature
  configs (`01`–`27`), one per trigger and construct, plus `shared-agents.conf`.
- **[`examples/afkd.conf`](examples/afkd.conf)** /
  **[`examples/agents.conf`](examples/agents.conf)** — fuller,
  separately-validated reference configs.
- **[`examples/keys.conf`](examples/keys.conf)** — every `afkd top` action at its
  stock binding, as a copy-paste `keys` block.
- **[Architecture Decision Records](docs/adr/README.md)** — the design story, one
  record at a time.

### CLI at a glance

`afkd [PATH]` supervises (the default, and the only mode that bootstraps
`~/.afkd/`); `afkd top` attaches the live TUI to a running daemon; `afkd validate
[PATH]` and `afkd doctor [PATH]` check a config offline; `afkd trace <service>/<run>`
(or a path) renders a completed run's tree offline from its `trace.jsonl`. When `PATH`
is omitted, afkd uses `~/.afkd/afkd.conf` (resolved under `$AFKD_HOME`, else `$HOME`).

**Exit codes:** `0` success (a clean drain, including an `afkd_quit` self-update —
the process manager relaunches it) · `1` failure (config, bootstrap, or runtime) ·
`2` usage error · `3` host not ready (`doctor`) · `130` forced shutdown.

### Run on a server

A bare `afkd` is already headless: no TTY, structured logs to stdout, signals
handled. **SIGTERM** drains in-flight agents before exit, **SIGHUP** hot-reloads
the config. A per-home lock (`~/.afkd/lock`, pid-stamped) refuses a second
instance; `afkd status` prints what it's doing from `~/.afkd/status.json`.

To run it unattended under systemd, use the reference unit at
[`packaging/afkd.service`](packaging/afkd.service): it wires SIGHUP to
`systemctl reload`, respawns on the `75` restart-exit, and gives the drain a
generous stop timeout. Point `--log-format json` at journald and pipe through
`jq`. Keep API keys and forge tokens in the unit's `EnvironmentFile`, never in
the committed config.

Under a daemon, `journalctl -u afkd -f -o cat` is the live tail of afkd's own
narration — `[RUN]`/`[OK]` step lines and faults, what each service is *doing*.
Each fire's *verbatim* agent and command transcript is deliberately kept off the
journal (it is a firehose) and lives complete in that run's `run.log`, under the
service's run tree in `runs_dir`. Running `afkd` **by hand** on a terminal still
prints that transcript to your terminal as before.

### TUI keybindings

In the service list, plus the keys that work everywhere:

| Key         | Action                                             |
|-------------|----------------------------------------------------|
| `j` / `k` (or `↓` / `↑`) | Move the selection                    |
| `g` / `G`   | Jump to the first / last service                   |
| `Enter` / `Space` | On a group: collapse / expand it. On a service: peek its recent activity |
| `h` / `←`   | Collapse the group (from a member, folds its parent) |
| `l` / `→`   | Expand the group                                   |
| `H` / `L`   | Collapse all / expand all groups                   |
| `f`         | Toggle the flat, fully-qualified list (no group headers) |
| `/`         | Filter the list (`Esc` clears it)                  |
| `s` / `x`   | Start / stop the selected service                  |
| `t`         | Force one run of an idle service now (the only way to fire a `none` service) |
| `r`         | Restart the selected service                       |
| `o`         | Open the selected service's split run view         |
| `i`         | Open the info / detail view (`i` / `Esc` back)     |
| `Ctrl-R`    | Cold-reload the config to adopt changes            |
| `?`         | Toggle the help overlay                            |
| `q`         | Quit (detach; the daemon keeps running)            |

While a confirm modal is up it owns the keyboard: `y` accepts, `n` or `Esc`
dismisses.

In the split run view (`o` from the list, `o` / `Esc` back). The frame keys work
whichever pane has focus; the rest act on the focused one:

| Key         | Action                                             |
|-------------|----------------------------------------------------|
| `Tab`       | Switch focus between the tree and log panes        |
| `z`         | Maximize the focused pane to full height (`z` again re-splits) |
| `s`         | Scope the log to the tree cursor's node (`s` again shows the whole service log) |
| `j` / `k` (or `↓` / `↑`) | Move the tree cursor · scroll the log a line |
| `Enter` / `Space` | Tree: collapse / expand the node             |
| `h` / `←` · `l` / `→` | Tree: collapse / expand the node         |
| `H` / `L`   | Tree: collapse / expand the whole tree             |
| `g`         | Tree: jump to the first node · Log: jump to the top |
| `G`         | Tree: jump to the frontier and follow · Log: jump to the bottom and follow |
| `f`         | Toggle follow mode in the focused pane             |
| `Ctrl-U` / `Ctrl-D` | Log: scroll half a page                    |
| `PageUp` / `PageDown` | Log: scroll a page                       |

Every one of these is rebindable — see the
[`keys` block](docs/configuration.md#keybindings-the-keys-block) in the config
reference, and [`examples/keys.conf`](examples/keys.conf) for the whole table at
its stock defaults.

Shift amplifies scope: `H` / `L` fold **every** group the way `h` / `l` fold the one
under the cursor, mirroring how `g` / `G` jump to the first / last service.

A **bare, non-namespaced** service renders at the top level of the tree, in no bucket;
`h` / `l` are inert on it — it has no group to fold — but `Enter` / `Space` still
peeks it, exactly like a grouped service.

A default-icon service's diamond carries two cues, health × activity. It **grows** to
the large diamond (🔹 → 🔷) while the service is executing its own code — `init` (arming),
a fire (`run`), or cleanup — and shrinks back when parked; it turns **orange** (🔹/🔷 →
🔸/🔶) while it has had a failed fire **or** crashed since it started, clearing when the
fault does — the fail counter resets and the crash re-arms on restart. So the leftmost
icon strip alone answers "is anything running?" and "is anything in trouble?": 🔹
parked-clean, 🔸 parked-troubled (failed or crashed), 🔷 executing-clean, 🔶
executing-failed. A crash is terminal (never executing), so it only ever shows the small
🔸, never the large 🔶. A **stopped** service leaves the diamonds entirely and shows ◾, so
the strip also answers "is anything switched off?" — trouble outranks off, though, so a
stopped service that failed since it armed keeps 🔸 rather than hiding the alarm, and a
draining one is still executing, so it keeps 🔷 until the drain ends. A custom `icon` is
left as chosen — never recolored or resized.

The dashboard tree is a **third expand level** deep: a group folds to hide its members,
and any *service* can be expanded with `Enter` / `Space` to reveal a rolling peek of its
last few **activity** lines (tool/narration events, not raw stdout) inline beneath it —
non-selectable rows the cursor jumps over, refreshed once a second. Each peek line spans
the full list width like the run tree: the label left-flushes (shedding to `…` first) and
the `OUT` / `TOOK` / `ST` metadata rail (result glyph, duration, and output/cost where the
node has them) right-flushes on a fixed right column, aligned with the `o` tree — so the
peek reads as a compact slice of it. The result glyph is always shown, and a running node's
duration ticks on the heartbeat. A service with no captured activity yet (e.g. just after attach) shows a
single dim-italic `empty` placeholder instead. It is the ambient glance: for the full
picture, `o` opens the split run view.

The per-service run view is **one** split screen (`o` to enter from the list, `o` / `Esc`
to leave): the selected service's own list row pinned as a header, the collapsible run
**tree** in the top half, the flat **log** in the bottom half, and a single footer. Both
panes are live at once; exactly one has **focus**, and `Tab` flips it — the footer swaps to
that pane's legend. `z` maximizes the focused pane to the full body height and `z` again
returns to the even split; `s` scopes the log to the tree cursor's node (its title reads
`Log · <node>` instead of `Log · all`) and tracks the cursor as it moves, until `s`
un-scopes.

Each pane **follows the live frontier**: as a run opens nodes the tree auto-scrolls to keep
the deepest active node in view, and the log tails. `f` toggles follow in the focused pane,
`G` jumps to the frontier (tree) or the tail (log) and follows, any manual move
(`j` / `k` / `g`) disengages, and a `●` / `○` in the footer shows the state. When a pane's
content is taller than the pane a 1-column `░` track / `█` thumb scrollbar rides its right
edge — proportional to what is on screen, tracking the scroll offset (and the frontier
under follow), hidden when everything fits.

---

## Contributing

afkd is a Cargo workspace; build and test with `cargo build` / `cargo test`.
`tools/bcx` runs fmt-check, clippy, build, and test exactly as CI does — a green
`bcx` predicts a green CI. See [`docs/manifest.md`](docs/manifest.md) for the
crate graph and gates.

## License

MIT. See [LICENSE](LICENSE).

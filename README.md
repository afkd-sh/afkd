<table>
<tr>
<td>

# afkd

**A Rust supervisor that turns one config file into AI agents that run
themselves** — for developers who want scheduled, sandboxed automation without
the cron lines, shell glue, and SDK wiring.

[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
![Built with Rust](https://img.shields.io/badge/Built%20with-Rust-orange.svg)
![Platform: Linux](https://img.shields.io/badge/Platform-Linux-lightgrey.svg)
<!-- Static badges only: a CI/version badge can be added once a public repo slug exists. -->

You describe *what* should happen in one **vendor-blind DSL** — triggers,
workflows, agents, sandboxes. afkd supervises the rest: scheduling, retries, and
the single **fail-closed confinement chokepoint** that keeps every agent inside
the box you drew.

</td>
<td width="150" valign="top">
<img src="docs/images/afkd-gaming.png" alt="afkd" width="150" />
</td>
</tr>
</table>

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

---

## See it run

Every step narrates itself into a per-service log with a compact `[tag]` — starts,
results, and region boundaries, each on one line. Below is the plain `afkd run`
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

Under the hood, one config file flows through four stages and becomes a running,
sandboxed supervisor:

```mermaid
flowchart LR
  A[".conf DSL"] --> B["config: lexer → grammar → resolve → validate"]
  B --> C["engine: services · triggers · workflow interpreter"]
  C --> D["system: confinement chokepoint"]
  D --> E["sandboxed Claude Code agent"]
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
- **Supervise long-lived background processes.** Launch a dev server or a watcher
  with `run_cmd { detached true }` — afkd fires it and returns immediately, then
  probes and reaps it across the service lifecycle.
- **Real control flow.** Branch and bail out with `if` / `else`, guard on boolean
  expressions (`&&`, `||`, `not`, parens — short-circuiting), and abort a run
  explicitly with `fail` — so a workflow can react to what actually happened, not
  just march forward.
- Much of afkd's own roadmap is driven by a Trello board: a service polls a list,
  runs a critique-gated workflow per card, and hands finished work to a human for
  review.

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

## Real use cases

Each is a trimmed excerpt; the [`examples/gallery/`](examples/gallery/) has the
full, runnable version linked beside it.

**Rebuild docs the moment a file changes** — a `watch` trigger is an edit/save
loop instead of a clock ([`05-watch-rebuild.conf`](examples/gallery/05-watch-rebuild.conf)):

```conf
service rebuild_docs {
  work_dir "/path/to/repo"
  trigger watch {
    paths    "docs" "README.md"     # watched roots, relative to the service root
    events   create modify
    glob     "**/*.md"              # markdown at any depth
    debounce 500ms                  # collapse a burst of saves into one fire
  }
  run { run_cmd "make docs" }
}
```

**A morning digest on a wall-clock schedule** — `daily` fires when civil time
matters ([`03-daily-schedule.conf`](examples/gallery/03-daily-schedule.conf)):

```conf
service standup_digest {
  work_dir "/path/to/repo"
  trigger daily {
    at       "09:00"                # one or more 24h wall-clock times
    days     mon tue wed thu fri    # absent ⇒ every day
    timezone "Europe/Amsterdam"     # IANA zone name
  }
  run {
    run_agent reviewer {
      prompt """Summarize what changed since yesterday and flag anything urgent."""
    }
  }
}
```

**A month-end report on a calendar day** — `monthly` fires on given day(s)-of-month
([`19-monthly-report.conf`](examples/gallery/19-monthly-report.conf)):

```conf
service month_end_reconcile {
  work_dir "/path/to/repo"
  trigger monthly {
    day      last                   # 1..=31 and/or `last` (each month's real last day)
    at       "18:00"                # one or more 24h wall-clock times
    timezone "Europe/Amsterdam"     # IANA zone name
  }
  run {
    run_agent reviewer {
      prompt """Reconcile the month's ledger and flag anything unbalanced."""
    }
  }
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

**Supervise a background dev server** — launch it detached, probe it each fire,
reap it on shutdown, and hold it parked until you sit down to work. `autostart`
defaults to `true`; `autostart false` boots the service `Stopped` with its
trigger un-armed, to be started by hand with the interactive `s` control
(the TUI / `afkd top`) rather than by a headless `run`
([`15-background-service.conf`](examples/gallery/15-background-service.conf)):

```conf
service dev_server {
  work_dir "/path/to/repo"
  autostart false
  init {
    run_cmd "echo $$ > .server.pid; exec ./scripts/serve.sh --port 8080" { detached true }
    sleep 2s
  }
  trigger interval { every 5m }
  run {
    if is_file ".server.pid" {
      run_cmd "curl -fsS http://localhost:8080/health"
    }
  }
  cleanup {
    run_cmd "kill -- -$(cat .server.pid)"
    delete_file ".server.pid" { force true }
  }
}
```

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

## Documentation

- **[Configuration / DSL reference](docs/configuration.md)** — the complete
  vocabulary: services, lifecycle hooks, every trigger kind — time-based
  (`interval`, `daily`, `hourly`, `monthly`), filesystem (`watch`), inbound
  (`webhook`), on-demand (`none`), and work-source (`trello`, `gitea`, `gitlab`,
  `github`) — agent/worker fields, workflow steps, constants, sandboxes,
  environment, and skills.
- **[`llms.txt`](llms.txt)** — the whole DSL and CLI surface as one self-contained
  file, written so an LLM can author a valid config without reading anything else.
- **[Glossary](docs/glossary.md)** — one canonical word per concept (service,
  trigger, fire, run, step, worker, claim, seam, daemon, client, …) and the
  deliberate overloads to not confuse them with.
- **[`examples/gallery/`](examples/gallery/)** — 26 focused, single-feature
  configs (`01`–`26`), one per trigger and construct, plus `shared-agents.conf`.
- **[`examples/afkd.conf`](examples/afkd.conf)** /
  **[`examples/agents.conf`](examples/agents.conf)** — fuller,
  separately-validated reference configs.
- **[Architecture Decision Records](docs/adr/README.md)** — the design story in
  60 records (`0000`–`0059`), from the config pipeline and vendor-blind core
  through confinement, worktrees, declared environment, the TUI, cold reload,
  control flow, detached commands, the GitLab/GitHub work-source triggers, the
  redesigned log-line format, the boot-time `autostart` control, per-service
  lifecycle verbs, the `webhook` trigger, config-value constants, and the
  headless daemon surface (signals, JSON logs, status file, stale-claim reaper).

### CLI at a glance

`afkd [PATH]` supervises (the default, and the only mode that bootstraps
`~/.afkd/`); `afkd top` attaches the live TUI to a running daemon; `afkd validate
[PATH]` and `afkd doctor [PATH]` check a config offline. When `PATH` is omitted, afkd uses
`~/.afkd/afkd.conf` (resolved under `$AFKD_HOME`, else `$HOME`).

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

### TUI keybindings

| Key         | Action                                             |
|-------------|----------------------------------------------------|
| `j` / `k`   | Move the selection                                 |
| `g` / `G`   | Jump to the first / last service                   |
| `1`–`9`     | Jump to a service by number                        |
| `/`         | Filter the list (`Esc` clears it)                  |
| `s` / `x`   | Start / stop the selected service                  |
| `t`         | Force one run of an idle service now (the only way to fire a `none` service) |
| `r`         | Restart the selected service                       |
| `l`         | Open the log view (`Esc` leaves it)                |
| `i`         | Open the info / detail view                        |
| `Ctrl-R`    | Cold-reload the config to adopt changes            |
| `?`         | Toggle the help overlay                            |
| `q`         | Quit (press again while quitting to force-quit)    |

---

## Contributing

afkd is a Cargo workspace; build and test with `cargo build` / `cargo test`.
`tools/bcx` runs fmt-check, clippy, build, and test exactly as CI does — a green
`bcx` predicts a green CI. See [`docs/manifest.md`](docs/manifest.md) for the
crate graph and gates.

## License

MIT. See [LICENSE](LICENSE).

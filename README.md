<div align="center">

<img src="docs/images/afkd-gaming.png" alt="afkd" width="320" />

# afkd

**A supervisor for AI agents: one config, a sandbox, a trace.**

[![Manual: afkd.sh](https://img.shields.io/badge/manual-afkd.sh-1f6feb?style=for-the-badge)](https://afkd.sh) [![License: MIT](https://img.shields.io/badge/license-MIT-blue?style=for-the-badge)](LICENSE) ![Built with Rust](https://img.shields.io/badge/built%20with-Rust-orange?style=for-the-badge) ![Platform: Linux](https://img.shields.io/badge/platform-Linux-lightgrey?style=for-the-badge)

![Worker: Claude Code](https://img.shields.io/badge/worker-Claude%20Code-8a6dd4) ![Worker: Codex](https://img.shields.io/badge/worker-Codex-555555) ![Sandbox: Bubblewrap](https://img.shields.io/badge/sandbox-Bubblewrap-2f7d32)

*Linux-only (Bubblewrap) · built from source · not public yet · two wired workers, Claude Code and Codex · pre-1.0 (`0.2.x`) — expect rough edges.*

</div>

A service is a trigger, a workflow and an agent in one block. You describe *what*
should happen in one **vendor-blind DSL**; afkd fires it, runs every command
through a single **fail-closed confinement chokepoint**, and writes a trace that
replays — because the daemon works while you're away from keyboard.

## Quick start

afkd is a Cargo workspace, so you build it yourself. The fourth line is the whole
first run — with no config in place afkd writes one and starts supervising it, and
`afkd top` in a second terminal attaches the dashboard below.
[`docs/getting-started.md`](docs/getting-started.md) is the canonical walkthrough.

```sh
git clone https://github.com/afkd-sh/afkd afkd
cd afkd
cargo install --path crates/cli      # provides the `afkd` command
afkd                                  # seeds ~/.config/afkd/afkd.conf, then supervises
```

```text
afkd 0.2.0 · ● Running 6s · 1 up                                                       0 tok · $0.00
 cpu ▂▂▂▂▃▃▃▄▃▃▃▄▃  34% · mem ▄▄▄▄▄▄▄▄▄▄▄▄▄ 5.9G/16G · net ↓▁▁▁▂▃▅▆▆▆▆▅▆ 1.4M/s ↑▁▁▁▁▂▃▃▃▃▃▃▃ 620k/s

Service      State                 Trigger            Last Activity   Next Run
🔹 welcome   ● Idle                Every 1h                            59m 53s

s start    r restart    o output      g/G first/last  / find    Ctrl+R reload
x stop     + widen      i info        v grouped                 ? help
t trigger  - narrow     Enter peek    b busy ○                  q quit
```

The `welcome` row in that frame is the service the first run seeded — it works in
`/tmp`, writes no files, needs no credentials and cannot fail:

```conf
service welcome {
  work_dir "/tmp"
  init       { run_cmd "echo 'afkd is installed and running.'" }
  trigger interval { every 1h }
  run { run_cmd "echo 'afkd heartbeat: still running.'" }
}
```

## ⚡ One DSL, no glue

**A whole service is a few lines.** No cron entries, no shell wrappers, no SDK to
import, nothing to babysit. This one wakes an agent every morning and hands it
the checkout:

```conf
agent reviewer {
  worker claude { model sonnet }
}

service standup_digest {
  work_dir "/path/to/repo"
  trigger daily { at "09:00" }
  run {
    run_agent reviewer {
      prompt "Summarize yesterday."
    }
  }
}
```

Every step narrates itself with a compact `[tag]` — starts, results, and region
boundaries, one to a line. Below, abridged, is the plain `afkd` console; `afkd top`
renders the *same* events trimmed for the terminal — one stream, two layouts:

```text
260701 14:32:01.004 [backlog] [wf] run_workflow backlog_task: start
260701 14:32:01.007 [backlog] [sbox] enter backlog_sandbox
260701 14:32:13.510 [backlog] [RUN] run_agent: fixer  prompt_file=docs/agents/fixer.md
260701 14:35:02.720 [backlog] [OK] run_agent: fixer  prompt_file=docs/agents/fixer.md (14 turns, 2m49s, $0.83)
260701 14:35:13.440 [backlog] [ERR] run_cmd: cargo test (exit 101, 10.71s)
260701 14:35:13.560 [backlog] [wf] run_workflow backlog_task: finished (3m12s, $0.83)
```

## 🔒 The agent stays in the box

**Confinement is one seam, not a scatter of checks.** Every agent command crosses
[`Confiner::confine`](crates/sandbox/src/lib.rs#L262)
(`crates/sandbox/src/lib.rs:262`), wired once in
[`crates/app/src/confinement.rs`](crates/app/src/confinement.rs) and **fail-closed
by construction**: a policy that wants confinement on a box with no backend fails
the spawn closed. One chokepoint, one thing to audit.

## 🧩 Vendor-blind by construction

**The core names no model, no tool, no secret.** The `config`, `engine` and
`sandbox` crates know nothing about Claude, Trello or any forge; the layering is
the workspace manifest's ([`Cargo.toml:3-36`](Cargo.toml#L3)): core → effects →
backends → vendor triggers/workers → frontend.
[Claude Code](https://docs.anthropic.com/en/docs/claude-code) and the forges are
**pluggable providers behind a system boundary** — swap one, keep the language.

Two more, trimmed from runnable gallery lessons. **Rebuild docs the moment a file
changes** — a `fswatch` trigger is an edit/save loop instead of a clock
([`05-watch-rebuild.conf`](examples/gallery/05-watch-rebuild.conf)):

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

**A self-healing test loop** — cut a throwaway worktree, let an agent edit, and stop
as soon as the suite is green ([`07-worktree.conf`](examples/gallery/07-worktree.conf)):

```conf
# The agent the service below calls. Minimal, so this snippet validates on its own.
agent fixer { worker claude { model sonnet } }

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

## 🔁 It ships itself, critique-gated

**afkd grooms and ships its own Trello board.** A `trello` trigger draws cards from
a list and runs a workflow per card, moving each card across the board as work
starts, finishes, or fails. The pipeline that ships afkd's own changes runs **in-repo
under an OS sandbox**: a builder works, a critic signs each phase off, a human reviews.

```text
  interpret → critique → plan → critique → implement → critique → commit
                  │                 │                      │
                  └─────────────────┴──────────────────────┴─ no marker: the phase runs again
```

## 🎛️ Every trigger kind, working today

**Not a roadmap — every one of these fires now.** The
[`examples/gallery/`](examples/gallery/) holds **29 focused, single-feature
configs** (`01`–`29`), one per trigger and construct (`shared-agents.conf` is an
include fragment and `conf.d/` holds lesson 28's two drop-ins — neither is one):

| Trigger        | Fires when…                                   | Copy from |
|----------------|-----------------------------------------------|-----------|
| `interval`     | a fixed period elapses (`every 1h`)           | [`02-interval-job.conf`](examples/gallery/02-interval-job.conf) |
| `hourly`       | a chosen minute of each hour arrives          | [`04-hourly-window.conf`](examples/gallery/04-hourly-window.conf) |
| `daily`        | a wall-clock time each day arrives            | [`03-daily-schedule.conf`](examples/gallery/03-daily-schedule.conf) |
| `monthly`      | a day-of-month + time arrives                 | [`19-monthly-report.conf`](examples/gallery/19-monthly-report.conf) |
| `fswatch`      | watched paths change (debounced)              | [`05-watch-rebuild.conf`](examples/gallery/05-watch-rebuild.conf) |
| `webhook`      | an inbound HTTP request rings the doorbell    | [`21-webhook-doorbell.conf`](examples/gallery/21-webhook-doorbell.conf) |
| `none`         | you force it by hand (on-demand only)         | [`22-on-demand.conf`](examples/gallery/22-on-demand.conf) |
| `trello`       | a card lands in a watched list                | [`01-trello-workflow.conf`](examples/gallery/01-trello-workflow.conf) |
| `gitea`        | a Gitea issue / PR needs work                 | [`11-gitea-workflow.conf`](examples/gallery/11-gitea-workflow.conf) |
| `gitlab`       | a GitLab issue / MR needs work                | [`18-gitlab-workflow.conf`](examples/gallery/18-gitlab-workflow.conf) |
| `github`       | a GitHub issue / PR needs work                | [`17-github-workflow.conf`](examples/gallery/17-github-workflow.conf) |

The rest cover sandboxes, worktrees, parallelism, includes, control flow, service
instances, file guards and config reload — one lesson per file.

## 🏗️ A layered workspace of 16 product crates

**The dependency arrows only point one way.** Sixteen product crates, grouped
core → effects → backends → vendor → frontend, anchored to the members list in
[`Cargo.toml:3-36`](Cargo.toml#L3) (`xtask` is dev tooling, outside the DAG):

```mermaid
flowchart TD
  subgraph core["core — pure logic, vendor-blind"]
    config[config]; config_derive[config-derive]; engine[engine]; sandbox[sandbox]
  end
  subgraph effects["effects"]
    system[system]
  end
  subgraph backends["backends"]
    bwrap[bwrap]
  end
  subgraph vendor["vendor — triggers · workers"]
    forge[forge]; trello[trello]; gitea[gitea]; gitlab[gitlab]; github[github]; claude[claude]; codex[codex]
  end
  subgraph frontend["frontend — the shipped product"]
    tui[tui]; app[app]; cli[cli]
  end
  core --> effects --> backends --> vendor --> frontend
```

Quality is enforced, not aspirational: **210+ test files across the workspace**,
and `tools/bcx` runs fmt-check, clippy, build, and test exactly as CI does.

## 🛡️ Offline safety net

**Check a config before you depend on it — no network, no agents.** `validate`
loads and constructs one entirely offline; `doctor` adds a host-readiness probe,
which is where you learn which per-feature prerequisites *your* config wants; and
`trace` re-renders any completed run from the `trace.jsonl` it left behind:

```sh
afkd validate path/to/your.conf     # exit 0 = valid, 1 = config error, 2 = usage
afkd doctor   path/to/your.conf     # validate + probe host; exit 3 = host not ready
afkd trace <service>/<run>          # replay a completed run's tree, e.g. nightly/260714-093015
```

## 📺 afkd top

**Attach a dashboard to a running daemon, or peek at it across the network.** A local
`afkd top` seeds each service's run tree, activity peek and log view from its latest
persisted run on attach, then extends all three live. Every key, the icon ladder and
the split run view are in [the CLI reference](docs/cli.md#the-afkd-top-dashboard).

<details>
<summary>🐰 <b>AFK mode</b> — the other eight moods</summary>

<p align="center"><img src="docs/images/afkd-fishing.png" alt="fishing" width="120" /> <img src="docs/images/afkd-camping.png" alt="camping" width="120" /> <img src="docs/images/afkd-bath.png" alt="bathing" width="120" /> <img src="docs/images/afkd-beach.png" alt="beach" width="120" /> <img src="docs/images/afkd-gardening.png" alt="gardening" width="120" /> <img src="docs/images/afkd-porch.png" alt="porch" width="120" /> <img src="docs/images/afkd-sleep.png" alt="sleeping" width="120" /> <img src="docs/images/afkd-stargazing.png" alt="stargazing" width="120" /></p>

</details>

<details>
<summary><b>Run on a server</b></summary>

A bare `afkd` is already headless: **SIGTERM** drains in-flight agents before exit,
**SIGHUP** hot-reloads the config. The reference unit is
[`packaging/afkd.service`](packaging/afkd.service); the
[manual](docs/cli.md#running-under-a-service-manager) has the whole recipe.

</details>

## Where next

- **[afkd.sh](https://afkd.sh)** — the official site: the whole manual, published from this repo at build time.
- **[Getting started](docs/getting-started.md)** — prerequisites, the install lines, the first run, the first edit.
- **[Configuration / DSL reference](docs/configuration.md)** — the complete vocabulary, construct by construct.
- **[`examples/gallery/`](examples/gallery/)** — 29 focused, single-feature
  configs (`01`–`29`), one per trigger and construct (`shared-agents.conf` is an
  include fragment and `conf.d/` holds lesson 28's two drop-ins — neither is a lesson).

<details>
<summary>The rest of the manual</summary>

- **[Concepts](docs/concepts.md)** — service, trigger, run, agent, sandbox: what each is, and how they fit. Read before the grammar.
- **[CLI reference](docs/cli.md)** — every command with its real output, the `afkd top` dashboard, the options, where afkd keeps its files, the exit codes.
- **[`llms.txt`](llms.txt)** / **[Glossary](docs/glossary.md)** — the whole DSL and CLI surface as one self-contained file an LLM can author from, and one canonical word per concept with the deliberate overloads to not confuse it with.
- **[`examples/afkd.conf`](examples/afkd.conf)** / **[`examples/agents.conf`](examples/agents.conf)** / **[`examples/keys.conf`](examples/keys.conf)** — fuller reference configs, and every `afkd top` action at its stock binding.
- **[Architecture Decision Records](docs/adr/README.md)** / **[`docs/README.md`](docs/README.md)** — the design story one record at a time, and the docs index: what is true at HEAD, what is a running ledger, what is frozen in `archive/`.

</details>

## Contributing · License

afkd is a Cargo workspace; build and test with `cargo build` / `cargo test`, and
`tools/bcx` runs the CI gate locally. MIT, see [LICENSE](LICENSE).

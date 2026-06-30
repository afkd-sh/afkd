<img src="docs/images/afkd-gaming.png" alt="afkd" width="150" align="right" />

# afkd

**Declarative AI automation, supervised.** afkd is a Rust supervisor that turns
a small config file into long-running **services** whose **triggers** — a Trello
card, a file change, a clock — fire multi-step **workflows** that run
[Claude Code](https://docs.anthropic.com/en/docs/claude-code) agents inside OS
sandboxes.

You describe *what* should happen in one vendor-blind DSL. afkd supervises the
rest: scheduling, retries, isolation, and the single spawn boundary that keeps an
agent inside the box you drew.

```sh
afkd                     # supervise services from ~/.afkd/afkd.conf
afkd -i                  # ...with the interactive TUI dashboard
afkd validate my.conf    # parse + build offline, then discard
afkd doctor my.conf      # validate, then probe the host for readiness
```

<sub>MIT licensed · Linux · written in Rust</sub>

<br clear="right" />

---

## Why afkd

- **One small DSL, no glue code.** No cron lines, no shell wrappers, no
  orchestration scripts. Triggers, workflows, agents, sandboxes, and environments
  are all declarative — there is no SDK to import and nothing to babysit.
- **The agent stays in the box.** Confinement is applied at a single spawn
  chokepoint — every command an agent runs is wrapped by the sandbox policy you
  named, fail-closed by construction. Every restriction you attach is a ceiling,
  never a loophole.
- **Vendor-blind core.** The config and engine layers name no model, tool, or
  backend, and read no secret. Claude Code and Trello are pluggable providers
  behind a system boundary, not assumptions baked into the grammar.
- Much of afkd's own roadmap is driven by a Trello board: a service polls a
  list, runs a critique-gated workflow per card, and hands finished work to a
  human for review.

---

## 60-second quickstart

afkd is a Cargo workspace. Build the binary, then let it bootstrap your home
config.

```sh
git clone <repo-url> afkd
cd afkd
cargo install --path crates/cli      # provides the `afkd` command
```

On its first start, afkd seeds `~/.afkd/afkd.conf` (set `$AFKD_HOME` to
relocate it) from a bundled template and the bundled skills, then starts
supervising:

```sh
afkd
```

The seeded config activates a single self-contained **`welcome`** service: an
interval trigger that fires once an hour and echoes a heartbeat. It touches no
files, needs no credentials, and cannot fail — proof the supervisor is alive.
Everything else in the seeded file is a commented walkthrough of every construct.

```
afkd is installed and running. Edit your config (afkd.conf, in afkd home)
to define your own agents and services — see the commented examples in that file.
```

Prefer a live dashboard over a log stream? Add `-i`:

```sh
afkd -i          # interactive TUI: per-service status, logs, start/stop, reload
```

Check a config before you commit to it — `validate` loads and constructs it
offline (no network, no agents), and `doctor` adds a host-readiness probe:

```sh
afkd validate path/to/your.conf     # exit 0 = valid, 1 = config error, 2 = usage
afkd doctor   path/to/your.conf     # validate + probe host; exit 3 = host not ready
```

> **Prerequisites are per-feature, not up-front.** The core supervisor needs
> nothing beyond the binary. You only need the `claude` CLI when a workflow runs
> an agent (`run_agent`), Bubblewrap (`bwrap`) when a step enters an `in_sandbox`
> region on Linux, and a `git` checkout when a step opens an `in_worktree`. A
> workflow that just runs shell commands needs none of the above — and `doctor`
> tells you what's missing before you depend on it.
>
> The config path is positional and optional. Omit it and afkd uses
> `~/.afkd/afkd.conf` (or `$AFKD_HOME/afkd.conf`).

---

## The DSL in one screen

Open `~/.afkd/afkd.conf` and replace the `welcome` service with your own. The
template is a fully commented walkthrough of every construct; here is the shape.

```conf
# A named, pre-tuned worker that workflows invoke by name.
agent reviewer {
  timeout 15m
  worker claude { model opus; effort high }   # vendor-blind settings
}

# A long-running service: a root, a trigger, and what to run on each fire.
service nightly_check {
  root "/path/to/repo"

  trigger interval { every 1h }               # fires on a wall-clock interval

  on_trigger {
    run_agent reviewer {
      prompt """Summarize what changed since the last run and flag anything urgent."""
    }
  }
}
```

A service has at most one `trigger` and three optional lifecycle bodies:
`init { … }` runs once at startup, `on_trigger { … }` runs on every fire, and
`cleanup { … }` runs once at shutdown.

### Triggers — five kinds

| Kind       | Fires when…                          | Key settings                                    |
|------------|--------------------------------------|-------------------------------------------------|
| `interval` | a fixed duration elapses             | `every 1h`                                       |
| `daily`    | a wall-clock time, on chosen days    | `at "09:00"`, `days`, `timezone`                 |
| `hourly`   | a minute-of-hour, within a window    | `at ":15"`, `between`, `days`, `timezone`        |
| `watch`    | files change under a path            | `paths`, `events`, `glob`, `ignore`, `debounce`  |
| `trello`   | a card lands in a list               | `board`, `pick_from`, lifecycle actions          |

### Workflow steps

The body of a workflow (or an `init` / `on_trigger` / `cleanup` block) is a
sequence of steps. The complete set:

| Step                          | Does                                                       |
|-------------------------------|------------------------------------------------------------|
| `run_agent NAME { … }`        | invoke a named agent (optional call-site override)         |
| `run_workflow NAME`           | call another workflow                                      |
| `run_cmd "<cmd>"`             | run a shell command                                        |
| `if run_cmd "<cmd>" { … }`     | run the body if the command succeeds                       |
| `times <n> { … }`             | repeat the body `n` times                                  |
| `break`                       | break the enclosing `times`                                |
| `sleep <duration>`            | wait                                                       |
| `file_exists <path>`          | predicate: succeeds if the path exists                     |
| `delete_file <path>`          | delete a file; faults if absent unless `{ force true }`    |
| `delete_dir <path>`           | remove a dir (`rmdir`); `{ recurse true }` / `{ force true }` |
| `create_dir <path>`           | create a dir (`mkdir`); `{ create_parents true }` for `mkdir -p` |
| `in_worktree <rev> { … }`     | run the body in a throwaway git worktree cut from `<rev>`  |
| `in_sandbox NAME { … }`       | confine the body under a named sandbox (Linux/bwrap)       |
| `in_parallel { … }`           | run each child branch concurrently (fail-fast join)        |
| `in_env { … } { … }`          | scope environment bindings around a body                   |

### Workers, sandboxes, and environment

| Construct                | Knobs                                                                                   |
|--------------------------|-----------------------------------------------------------------------------------------|
| `worker claude { … }`    | `model`, `effort` (`low`/`medium`/`high`/`xhigh`/`max`), `permission_mode` (`acceptEdits`/`auto`/`bypassPermissions`/`default`/`dontAsk`/`plan`), `skills`, and the three tool-scoping lists `tools` / `allowed_tools` / `disallowed_tools` |
| `sandbox NAME { … }`     | `network` (`none`/`loopback`/`host`), `read_only`, `read_write` — absolute paths only   |
| `env` / `in_env`         | a service `env { KEY "value" }` baseline plus `in_env { … } { … }` to scope a region; `pass HOST_VAR` forwards a host variable without restating its value |
| `include "file"`         | pull in another config file (paths relative to the includer)                            |

---

## Examples

Every snippet below uses real DSL keywords and validates against the grammar.
The repo ships a runnable version of each in
[`examples/gallery/`](examples/gallery/) — eleven focused, single-feature configs.

### Hello, world — the bundled welcome service

The active block in a fresh config. No credentials, no files, can't fail.

```conf
service welcome {
  root "/tmp"
  init       { run_cmd "echo 'afkd is installed and running.'" }
  trigger interval { every 1h }
  on_trigger { run_cmd "echo 'afkd heartbeat: still running.'" }
}
```

### Rebuild docs the moment a file changes

`watch` is an edit/save loop instead of a clock. Depth is the glob's job
(`*.md` is top-level, `**/*.md` is any depth) — there is no `recursive` knob.

```conf
service rebuild_docs {
  root "/path/to/repo"

  trigger watch {
    paths    "docs" "README.md"     # watched roots, relative to the service root
    events   create modify          # fire on new or changed files
    glob     "**/*.md"              # markdown at any depth
    ignore   "**/node_modules/**" "*.tmp"
    debounce 500ms                  # collapse a burst of saves into one fire
  }

  on_trigger { run_cmd "make docs" }
}
```

### A morning digest on a wall-clock schedule

`daily` fires when civil time matters — a 09:00 standup summary on weekdays.

```conf
service standup_digest {
  root "/path/to/repo"

  trigger daily {
    at       "09:00"                # one or more 24h wall-clock times
    days     mon tue wed thu fri    # absent ⇒ every day
    timezone "Europe/Amsterdam"     # IANA zone name
  }

  on_trigger {
    run_agent reviewer {
      prompt """Summarize what changed since yesterday and flag anything urgent."""
    }
  }
}

agent reviewer {
  worker claude { model opus; effort high }
}
```

### Confine a build, isolate a fix

A `sandbox` names a confinement policy once; `in_sandbox` wraps a region so every
spawn inside it runs under that policy. Restrictions compose by *meet* — attaching
more only ever tightens the ceiling. `in_worktree` cuts a throwaway checkout so an
agent can edit freely from any revision:

```conf
sandbox repo_only {
  network    none                   # no network at all
  read_write "/path/to/repo"        # the working tree is writable
  read_only  "/usr" "/etc/ssl"      # toolchain + TLS roots visible, not writable
}

service fix_flaky {
  root "/path/to/repo"
  trigger interval { every 2h }

  on_trigger {
    in_worktree origin/main {
      times 3 {
        run_agent fixer {
          prompt """Make `cargo test` pass. Keep changes minimal."""
        }
        if run_cmd "cargo test" { break }   # stop as soon as the suite is green
      }
    }
  }
}

agent fixer {
  timeout 30m
  worker claude { model sonnet; permission_mode acceptEdits }
}
```

Sandbox paths must be absolute. The policy keys are intent vocabulary,
interpreted by whichever backend afkd selects on the host — never by the config
layer.

See [`examples/agents.conf`](examples/agents.conf) for named agents with `model` /
`effort` / `permission_mode` / `skills` and the three tool-scoping knobs
(`tools`, `allowed_tools`, `disallowed_tools`), and
[`examples/afkd.conf`](examples/afkd.conf) for a complete multi-service config.

---

## How afkd ships its own work

afkd's roadmap lives on a Trello board, and afkd runs the board. A `trello`
trigger draws cards from a list and runs a workflow per card, moving each card
across the board as work starts, finishes, or fails.

The pipeline that actually ships afkd's own changes runs **in-repo under an OS
sandbox** (no worktree), as a **critique-gated** loop: a builder agent does the
work, a strict read-mostly critic reviews each phase, and finished work lands in a
**Review** column for a human to check. It is supervised, not unattended.

Here is a faithful condensation of the config that develops afkd:

```conf
# Confine the agent: repo + caches read-write, network for cargo/claude.
sandbox selfdev_sandbox {
  network    host
  read_write "/home/me/Projects/afkd" "/home/me/.cargo" "/home/me/.claude"
}

agent selfdev_builder { timeout 3h; worker claude { model opus; effort high; permission_mode bypassPermissions } }
agent selfdev_critic { worker claude { model opus; effort high
  disallowed_tools Edit "Bash(git commit *)" "Bash(git push *)"   # read-mostly: it judges, it does not ship
} }

workflow selfdev_task {
  in_sandbox selfdev_sandbox {
    # Each phase: do the work, critique it, loop until the critic writes its .ok marker.
    times 3 {
      run_agent selfdev_builder { prompt """Plan the change from the card.""" }
      run_agent selfdev_critic  { prompt """If the plan is genuinely sound, run: touch .afkd/selfdev/plan.ok""" }
      if run_cmd "test -f .afkd/selfdev/plan.ok" { break }
    }
    # …interpret, implement, and commit phases follow the same gated shape.
  }
}

service afkd_selfdev {
  root "/home/me/Projects/afkd"

  trigger trello {
    board "https://trello.com/b/REPLACE_ME/board"
    api_key "REPLACE_ME"; token "REPLACE_ME"
    pick_from    "Up for Grabs"       # where new tasks come from
    max_attempts 2                    # retries per card before giving up

    on_start  { move_to "In Progress" { at top } }
    on_finish { move_to "Review"      { at top } }   # → a human, not "Done"
    on_fail   { move_to "Backlog"     { at bottom } }
  }

  on_trigger { run_workflow selfdev_task }
}
```

> **A faithful condensation, not a copy.** The full pipeline runs three
> critic-gated build phases — `interpret`, `plan`, `implement` — each retried
> against the critic's feedback until a `.ok` marker passes the gate, then a final
> `commit` phase: `interpret → critique → plan → critique → implement → critique →
> commit`. It is
> supervised, not unattended-autonomous: a human reviews every result in the
> **Review** column. `in_worktree <rev>` is a real, shipping DSL step for
> git-worktree isolation — afkd's own self-dev simply runs in-repo under a
> sandbox instead.

---

## How it works

One config file flows through four stages and becomes a running, sandboxed
supervisor:

```mermaid
flowchart LR
  A[".conf DSL"] --> B["config: lexer → grammar → resolve → validate"]
  B --> C["engine: services · triggers · workflow interpreter"]
  C --> D["system: confinement chokepoint"]
  D --> E["sandboxed Claude Code agent"]
```

```text
.conf DSL
  → lex · parse · resolve · validate   (afkd-config — vendor-blind, key-blind)
  → services + triggers                (afkd-engine — pure control flow over ports)
  → workflow steps
  → spawn chokepoint                   (afkd-system — applies the launch plan)
  → sandboxed Claude Code agent        (afkd-claude, confined by afkd-bwrap)
```

- **Config** parses the DSL in four stages and validates strictly. It names no
  vendor and reads no secret — the body of a `trigger`, `worker`, or `sandbox`
  block is a generic settings tree that the matching provider interprets later.
- **Engine** holds the supervisor, the trigger machinery, and the workflow
  interpreter — pure control flow over the `Worker` and `Trigger` ports that
  adapters implement (the confinement `Confiner` port lives in `afkd-sandbox`).
- **System** is the single spawn chokepoint. It composes the active sandbox stack
  into an OS-free launch plan and applies it before every spawn, so confinement is
  unconditional and fail-closed.
- **Providers** plug in below: `afkd-claude` shells out to the `claude` CLI,
  `afkd-trello` polls boards, and `afkd-bwrap` implements OS confinement on
  Linux. Adding a new trigger source or worker means writing one provider — no
  change to the DSL or the engine.

Two distinctions worth keeping straight:

- **Agent tool permissions** (`tools` / `allowed_tools` / `disallowed_tools` on a
  worker) *scope* what a tool may do — they are forwarded to the `claude` CLI
  verbatim. They are **not** the security boundary.
- **OS confinement** (`in_sandbox` + a `sandbox` policy) is the security boundary.
  Keep the two distinct when you reason about safety.

---

## The interactive dashboard

`afkd -i` swaps the `[name]`-prefixed log stream for a full-height TUI, one
row per service with live status:

| Key       | Action                                              |
|-----------|-----------------------------------------------------|
| `j` / `k` | Move the selection                                  |
| `1`–`9`   | Jump to a service                                   |
| `/`       | Filter                                              |
| `s` / `S` | Start / stop a service                              |
| `l`       | Open the selected service's captured log view       |
| `l` / `Esc` | Leave the log view (back to the list)             |
| `R` / `r` | Cold-reload the config / restart to adopt changes   |
| `q` / `Q` | Quit / force-quit (both global)                     |

---

## CLI reference

| Command                  | What it does                                                                        |
|--------------------------|------------------------------------------------------------------------------------|
| `afkd [PATH]`          | Load config and supervise services until shutdown (the default action). The only mode that bootstraps `~/.afkd/`. |
| `afkd -i`              | Same, with the [interactive TUI dashboard](#the-interactive-dashboard) (`--interactive`). |
| `afkd validate [PATH]` | Load + construct the config offline, then discard. No supervisor, no network, no agents. |
| `afkd doctor [PATH]`   | `validate`, plus a host-readiness probe. Exit `3` if the host isn't ready.         |
| `afkd --help` / `-V`   | Usage banner / version string.                                                     |
| `afkd run …`           | Deprecated alias for the bare invocation (prints a one-line notice; to be removed). |

When `PATH` is omitted, afkd uses `~/.afkd/afkd.conf` (resolved under
`$AFKD_HOME`, else `$HOME`).

**Exit codes:** `0` success · `1` failure (config, bootstrap, or runtime) ·
`2` usage error · `3` host not ready (`doctor`) · `130` forced shutdown.

---

## The workspace

afkd is eleven crates with a one-way dependency graph; `config` and `engine`
form the vendor-blind, key-blind core:

| Crate            | Role                                                                  |
|------------------|-----------------------------------------------------------------------|
| `afkd-config`  | the DSL: lexer, grammar, model, loader, strict validation             |
| `afkd-engine`  | pure runtime control flow + the `Worker` / `Trigger` ports             |
| `afkd-sandbox` | sandbox policy algebra (compose / meet of network + path axes) + the `Confiner` port |
| `afkd-system`  | the single spawn chokepoint; the adapters behind the engine's ports   |
| `afkd-claude`  | the Claude Code worker provider                                       |
| `afkd-trello`  | the Trello board trigger + client                                     |
| `afkd-bwrap`   | the Linux Bubblewrap confinement backend                             |
| `afkd-tui`     | the interactive dashboard                                             |
| `afkd-app`     | orchestration: load, plan, supervise, bootstrap, validate/doctor, exit codes |
| `afkd` (cli)   | the thin CLI binary: arg parsing + rendering                         |
| `xtask`          | build/dev automation (not a production dependency)                   |

---

## Documentation

- **[Configuration / DSL reference](docs/configuration.md)** — the complete
  config vocabulary: services, lifecycle, every trigger kind, agent/worker fields,
  workflow steps, sandboxes, environment, and skills.
- **[Architecture Decision Records](docs/adr/README.md)** — the design story in
  29 records (`0000`–`0028`), from the config pipeline and vendor-blind core
  through confinement, worktrees, declared environment, the TUI, and cold reload.
- **[`examples/gallery/`](examples/gallery/)** — eleven single-feature configs, one
  per trigger and per construct.
- **[`examples/afkd.conf`](examples/afkd.conf)** /
  **[`examples/agents.conf`](examples/agents.conf)** — fuller, separately-validated
  reference configs.

Specific deep dives: confinement (ADR-0008, ADR-0011), vendor-blind core
(ADR-0006), worktree isolation (ADR-0015), declared environment (ADR-0023), the
interactive TUI (ADR-0024, ADR-0025), cold reload (ADR-0028).

---

## License

MIT. See [LICENSE](LICENSE).

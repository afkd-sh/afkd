# Concepts

The seven words the afkd language is built out of — service, trigger, run,
step, agent, sandbox, daemon — and how they fit together.

The [language reference](language/reference.md) is the grammar, and the
[configuration reference](configuration.md) every key; this page is the shape they
describe. If you have not run anything yet, start with
[Getting started](getting-started.md). If you only want the one-line definition of
a word, the [glossary](glossary.md) is the table.

---

## Service — the unit afkd supervises

A **service** is one configured project: a name, a working directory, exactly one
trigger, and the workflow to run when that trigger fires. It is the thing afkd
owns a loop for — arming it, firing it, restarting it, reporting on it — and it is
the row you see in `afkd top`.

Everything else in the config hangs off a service, or is shared between several.
A config with no service loads fine and supervises nothing.

```conf
import "core"
import "core:daily"

nightly_report :: service(daily) {
  at "02:00"

  work_dir "/srv/reports"

  on_run(run: core.Run) {
    $ ./build-report.sh
  }
}
```

Services can be namespaced with `::` (`docs::build`, `docs::deploy`), which is
purely a naming convention the dashboard folds into groups — there is no `group`
key. A name's identity **ignores case**: `Docs::Build` and `docs::build` are the same
service, so declaring both is a load error, and afkd shows the spelling you authored
while the run directory and the git branch it cuts are lowercase. Two service keys
change how many run at once, in opposite directions:
`instances N` materializes several independent copies of one service
(`name.0`, `name.1`, …) so it can work several items in parallel, while a `queue` is
a named lane *shared between* services, so at most the lane's declared `parallelism`
fires — one, unless the declaration says otherwise — run on it at a time, and none at all
at `parallelism 0`, which holds the lane.

→ [Services](configuration.md#services)

---

## Trigger and fire — when it happens

A **trigger** is the condition that decides *when* a service acts. Exactly one per
service, and the kind is part of the config:

- **clocks** — `interval` (a gap between runs), `hourly`, `daily`, `monthly`;
- **the filesystem** — `fswatch`, which debounces a burst of saves into one event;
- **inbound** — `webhook`, an HTTP request that rings a doorbell;
- **work trackers** — Trello, Gitea, GitHub and GitLab, through their plugins
  (`afkd install @afkd/trello`, …), which poll a board and turn each item into work;
- **`manual`** — nothing fires it automatically; you press `t` in `afkd top`.

One activation of a trigger is a **fire**. The trigger is the standing condition;
the fire is the event. Fires of one service are serial — afkd never overlaps two
runs of the same service — so a slow run delays the next fire rather than racing
it.

A work-tracker trigger is the one place a **stranger's text** enters a run. It
fetches an item somebody else wrote — a card, an issue, a review comment — and
writes it into the run's scratch directory as `task.md`, which is normally handed
straight to an agent as its prompt. afkd writes that file under a header naming
where the text came from and marking everything below it as data rather than
instruction, so the boundary is visible to the agent and to you. That is
legibility, not a defence: an item can still say anything, and what actually bounds
what an agent may do with it is the sandbox you wrap the run in and the tool
permissions you give the agent. afkd sets no floor of its own under either.

→ [Triggers](configuration.md#triggers)

---

## Run, step and workflow — what happens

A **run** is one execution of a service's `run` body. Each run gets its own scratch
directory, its own `run.log`, and a `trace.jsonl` you can re-render later with
`afkd trace`. One fire drives one run.

A **step** is one item inside it: `run_cmd` (a shell command), `run_agent` (an AI
agent), `sleep`, `if`/`times`/`break` for control flow, `create_dir` and friends
for the filesystem, and the scoping regions — `in_sandbox`, `in_worktree`,
`in_parallel`, `in_env` — which wrap a block of other steps.

A **workflow** is a named, reusable list of steps, invoked with `run_workflow`, so
several services can share one procedure. A service's own `run`, `init` and
`cleanup` bodies are workflows too — just anonymous ones.

Steps nest, and a run is therefore a tree rather than a list. That is exactly what
`afkd trace` prints:

```text
⊟ ⊘︎ test ! -f done.marker                                                                    0.0s  ✓︎
├─ ⚙︎ mkdir -p out                                                                    0 ln    0.0s  ✓︎
├─ ⊟ ∥︎ in_parallel                                                                           0.0s  ✓︎
│  ├─ ⚙︎ echo one > out/a.txt                                                         0 ln    0.0s  ✓︎
│  └─ ⚙︎ echo two > out/b.txt                                                         0 ln    0.0s  ✓︎
├─ ⊟ 🌀 times 2/2                                                                            0.0s  ✓︎
│  ├─ ⚙︎ echo tick                                                                    1 ln    0.0s  ✓︎
│  └─ ⚙︎ echo tick                                                                    1 ln    0.0s  ✓︎
└─ ⚙︎ touch done.marker                                                               0 ln    0.0s  ✓︎
```

→ [Statements](language/reference.md#4-statements)

---

## Agent and worker — who does the thinking

An **agent** is a configured AI persona: which model, how much effort, what it is
allowed to touch, how long it may take. You declare one by name and call it from a
step.

A **worker** is the mechanism that turns that persona plus a prompt into a real
subprocess — today `claude` or `codex`. The split matters because the config layer
is **vendor-blind**: it stores a worker's settings as plain values and never
interprets them, so the vocabulary of a vendor lives entirely in the settings of an
`agent(<kind>) { … }` block. Swapping the vendor does not change the language.

```conf
import "vendor:claude"

reviewer :: agent(claude) {
  timeout 15m
  model   "opus"
  effort  high
}
```

An agent can be given **skills** — small, named bundles of instructions and helper
scripts that get mounted into its context. Run `afkd unpack-skills` to copy the
bundled set into your config directory and read them.

→ [Agents](configuration.md#agents)

---

## Sandbox — the box the agent stays in

A **sandbox** is a named confinement policy: what is readable, what is writable,
whether the network is on. Attaching it to a region — `with sandbox(repo_only) { … }`
— confines *every* command inside that region, not just the agent's own.

Confinement is **fail-closed by construction**. If a policy needs a confinement
backend and none is installed, the spawn fails rather than quietly running
unconfined; that is what `afkd doctor` is checking when it prints a
`sandbox <name>` row. Every restriction you attach is a ceiling, never a loophole.

```conf
repo_only :: sandbox {
  network    none
  read_only  "/usr/", "/etc/"
  read_write "/srv/project"
}
```

The run's own scratch directory is not listed: every sandbox binds it read-write on its
own, so a step can always write its run's artifacts there.

→ [Sandboxes](configuration.md#sandboxes)

---

## Daemon and client — the two processes

A bare `afkd` is the **daemon**: the headless supervisor that owns the services,
fires the triggers, and writes the logs. It is what a systemd unit runs, and only
one may own a given state directory at a time.

`afkd top` is a **client**: it attaches to a running daemon — over a local socket,
or a TCP endpoint if the daemon was configured to listen on one — and renders what
it is doing. Which daemon is a property of the invocation, written `@host[:port]`
anywhere in the line: `afkd @orion top` watches the one on `orion`. Attaching
changes nothing; detaching with `q` leaves the daemon running. `afkd status` is
the one-shot version of the same question.

This split is why the dashboard can be closed and reopened without interrupting
work, and why a run that fired while nothing was watching is still there when you
attach.

→ [Daemon and client](configuration.md#daemon-and-client)

---

## Putting it together

A **trigger** on a **service** produces a **fire**, which starts a **run** of that
service's workflow. The run executes **steps** in a tree, some of which invoke an
**agent** through a **worker**, possibly inside a **sandbox**. The **daemon**
supervises all of it and narrates every step; a **client** watches.

Here is all of that in one config: a **service**, the **trigger** that runs it, the
**proc** its **run** calls, and the **agent** that proc sends to:

```conf
import "core"
import "core:daily"
import "core:git"
import "vendor:claude"

upgrader :: agent(claude) {
  permission_mode auto
}

bump :: proc() {
  with git.worktree("origin/main") {
    got := upgrader <- `
      Bump each dependency: read its
      migration guide, then migrate.
    `
    if !got.ok { fail(got.error) }
    // no changes: the run ends here
    r := $ git commit -am deps
    if !r.ok { return }
    // don't take the agent's word
    $ cargo test
    $ git push origin HEAD
    $ gh pr create --fill
  }
}

weekly_bump :: service(daily) {
  work_dir "/path/to/repo"
  at       "06:00"
  days     mon

  on_run(run: core.Run) {
    r := git.fetch("origin", "main")
    if !r.ok { fail(r.error) }
    bump()
  }
}
```

Next: the [CLI reference](cli.md) for the commands, the
[language guide](language/guide.md) to learn the language, or the
[language reference](language/reference.md) for the grammar.

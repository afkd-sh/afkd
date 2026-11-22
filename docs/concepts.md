# Concepts

The seven words the afk language is built out of — service, trigger, run,
step, agent, sandbox, daemon — and how they fit together.

The [language reference](language/reference.md) is the grammar, and the
[configuration reference](configuration.md) every key; this page is the shape they
describe. If you have not run anything yet, start with
[Getting started](getting-started.md). If you only want the one-line definition of
a word, the [glossary](glossary.md) is the table.

---

## Service — the unit afkd supervises

A **service** is one configured project: a name, a working directory, exactly one
trigger, and the code to run each time that trigger goes off. It is the thing afkd
owns a loop for — starting it, running it, restarting it, reporting on it — and it is
the row you see in `afkd top`.

Everything else in the config hangs off a service, or is shared between several.
A config with no service loads fine and supervises nothing.

```conf
import "svc:daily"

nightly_report :: service(daily) {
  at "02:00"

  work_dir "/srv/reports"

  on_run proc(run) {
    $ ./build-report.sh
  }
}
```

A service's identity is `<package>.<name>`, and a package is a directory: the
services declared in `docs/` are `docs.build` and `docs.deploy`, and the dashboard
groups them under `docs`, while the config root's own services — package main —
keep their plain names. There is no `group` setting. Names are case-sensitive and
written `lower_snake`, and two names in one package that differ only in case are a
load error, so an identity is shown and stored exactly as written: in `afkd top`, in
the run directory and in the worktree branch a run cuts. Two service settings
change how many run at once, in opposite directions:
`instances n(N)` makes a pool of up to N independent copies of one service
(`docs.build.0`, `docs.build.1`, …), which starts the next whenever none is idle and is
shared out over a configuration's machines, so it can work several items in parallel, and
`on({"<pattern>": n(N)})` gives each machine a pattern matches a pool of its own, while
a `queue` is a named lane *shared between* services, so at most the lane's
`capacity` — one, unless the declaration says otherwise — run on it at a time, and
none at all at `capacity 0`, which pauses the lane.

→ [Services](configuration.md#services)

---

## Trigger and run — when it happens

A **trigger** is the condition that decides *when* a service acts. Exactly one per
service, and the kind is part of the config:

- **clocks** — `interval` (a gap between runs), `hourly`, `daily`, `monthly`;
- **the filesystem** — `fswatch`, which debounces a burst of saves into one event;
- **inbound** — `webhook`, an HTTP request that rings a doorbell;
- **work trackers** — Trello, Gitea, GitHub and GitLab, through their plugins
  (`afkd install @afkd/trello`, …), which poll a board and turn each item into work;
- **`manual`** — nothing runs it automatically; you press `t` in `afkd top`.

Each time a trigger goes off, the service gets a **run**. The trigger is the
standing condition; the run is the event. Runs of one service are serial — afkd
never overlaps two runs of the same service — so a slow run delays the next one
rather than racing it.

A work-tracker trigger is the one place a **stranger's text** enters a run. It
fetches an item somebody else wrote — a card, an issue, a review comment — and
writes it into the run's scratch directory as the folder `task/`: its `README.md`,
which is normally handed straight to an agent as its prompt, and the files it links
— an attachment, an image — beside it. afkd writes the README under a header naming
where the text came from and marking everything below it as data rather than
instruction, so the boundary is visible to the agent and to you; the files beside it
are the item's too, and just as untrusted. That is
legibility, not a defence: an item can still say anything, and what actually bounds
what an agent may do with it is the sandbox you wrap the run in and the tool
permissions you give the agent. afkd sets no floor of its own under either.

→ [Triggers](configuration.md#triggers)

---

## Run, step and proc — what happens

A **run** is one execution of a service's `on_run`. Each run gets its own scratch
directory, its own `run.log`, and a `trace.jsonl` you can re-render later with
`afkd trace`. Each time the trigger goes off, one run starts.

A **step** is one node of the run: a `$` line (a shell command), an agent call
(`reviewer("…")`), a std call such as `fs.make_dir(…)` or `time.sleep(5s)`,
a proc call, and the scopes — `with sandbox(…)`, `with git.worktree(…)` and
`parallel { }`, each of whose branches is a node too — which wrap a block of other
steps. Control flow (`if`, `for`, `break`, `continue`) and `with env.vars(…)` open no node of
their own: the steps they run take their place in the tree.

A **proc** is a named, typed piece of code, called like a function —
`lint_and_test()` — so several services can share one procedure. A service's own
`on_start`, `on_run` and `on_stop` slots are procs too, written in place as the
setting's value, `on_run proc(run) { … }`, or named, `on_run build`, and run
once when it starts, once per run, and once when it stops.

Steps nest, and a run is therefore a tree rather than a list. That is exactly what
`afkd trace` prints — here for an `on_run` of a `$` line, a `parallel` of two `$`
lines, a `for` over two items and a last `$` line, where the loop's two passes are
two lines in place:

```text
⚙︎ mkdir -p out                                                                       0 ln    0.0s  ✓︎
⊟ ∥︎ parallel                                                                                 0.0s  ✓︎
├─ ⊟ ∥︎ branch 1                                                                              0.0s  ✓︎
│  └─ ⚙︎ echo one > out/a.txt                                                         0 ln    0.0s  ✓︎
└─ ⊟ ∥︎ branch 2                                                                              0.0s  ✓︎
   └─ ⚙︎ echo two > out/b.txt                                                         0 ln    0.0s  ✓︎
⚙︎ echo tick '1'                                                                      1 ln    0.0s  ✓︎
⚙︎ echo tick '2'                                                                      1 ln    0.0s  ✓︎
⚙︎ touch out/done.marker                                                              0 ln    0.0s  ✓︎
```

→ [Statements](language/reference.md#4-statements)

---

## Agent and worker — who does the thinking

An **agent** is a configured AI persona: which model, how much effort, what it is
allowed to touch, how long it may take. You make one by name and call it from a
step.

A **worker** is the mechanism that turns that persona plus a prompt into a real
subprocess — today `claude` or `codex`. The split matters because the config layer
is **vendor-blind**: it stores a worker's settings as plain values and never
interprets them, so the vocabulary of a vendor lives entirely in an agent's settings:
the lines of its `agent(<kind>) { … }` block, or the named arguments of a
`<kind>.agent(…)` call where a local makes one. Swapping the vendor does not change
the language.

```conf
import "ai:claude"

reviewer :: agent(claude) {
  timeout 15m
  model   "opus"
  effort  high
}
```

An agent can be given **skills** — small, named bundles of instructions and helper
scripts that get mounted into its context. They come from your project's `.afkd/skills`,
your config directory's `skills/`, or a plugin such as `@afkd/telegram`.

→ [Agents](configuration.md#agents)

---

## Sandbox — the box the agent stays in

A **sandbox** is a named confinement policy: what is readable, what is writable,
which hosts and ports the network reaches, and which of the daemon's environment
variables its commands get. Attaching it to a region — `with sandbox(repo_only) { … }`
— confines *every* command inside that region, not just the agent's own.

Confinement is **fail-closed by construction**. If a policy needs a confinement
backend and none is installed, the spawn fails rather than quietly running
unconfined; that is what `afkd doctor` is checking when it prints a
`sandbox <name>` row. Every restriction you attach is a ceiling, never a loophole.

```conf
repo_only :: sandbox {
  network    [ ]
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
starts the runs its triggers call for, and writes the logs. It is what a systemd
unit runs, and only one may own a given state directory at a time.

`afkd top` is a **client**: it attaches to a running daemon — over a local socket,
or a TCP endpoint if the daemon was configured to listen on one — and renders what
it is doing. Which daemon is a property of the invocation, written `@host[:port]`
anywhere in the line: `afkd @orion top` watches the one on `orion`. Attaching
changes nothing; detaching with `q` leaves the daemon running. `afkd status` is
the one-shot version of the same question.

This split is why the dashboard can be closed and reopened without interrupting
work, and why a run that started while nothing was watching is still there when you
attach.

→ [Daemon](configuration.md#daemon)

---

## Putting it together

A **trigger** on a **service** starts a **run** of that service's `on_run`. The run
executes **steps** in a tree, some of which invoke an **agent** through a
**worker**, possibly inside a **sandbox**. The **daemon** supervises all of it and
narrates every step; a **client** watches.

Here is all of that in one config: a **service**, the **trigger** that runs it, the
**proc** its **run** calls, and the **agent** that proc calls:

```conf
import "ai:claude"
import "std:git"
import "svc:daily"

upgrader :: agent(claude) { permission_mode auto }

bump :: proc() {
  with git.worktree("origin/main") {
    match upgrader(`
      Bump each dependency: read its
      migration guide, then migrate.
    `
    ) {
      .ok(_) => { }
      .err(e) => fail(e.message)
    }
    // no changes: the run ends here
    r := $ git commit -am deps
    match r {
      .ok(_) => { }
      .err(_) => return
    }
    // don't take the agent's word
    $ cargo test
    $ git push origin HEAD
    $ gh pr create --fill
  }
}

weekly_bump :: service(daily) {
  work_dir "/path/to/repo"
  at       "06:00"
  day      mon

  on_run proc(run) {
    match git.fetch("origin", "main") {
      .ok(_) => { }
      .err(r) => fail(r.message)
    }
    bump()
  }
}
```

Next: the [CLI reference](cli.md) for the commands, the
[language guide](language/guide.md) to learn the language, or the
[language reference](language/reference.md) for the grammar.

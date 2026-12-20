# Glossary — one word per concept

afkd uses one canonical word for each concept, in code, comments, docs, CLI help,
dashboard labels, log lines and the afk language. This page pins those words so a
reader never has to hold a translation table. When two words look interchangeable, the
distinction is real and recorded here; use the canonical word. The **Retires** column
names the words a term replaced: they do not appear in new text or new code.

---

## The core vocabulary

| Term | What it names | Retires |
|------|---------------|---------|
| **service** | A supervised unit: a name, one trigger named in its header (`service(interval)`), its settings, and its code slots (`on_start`, `on_stop` and `on_fail` for every service, the run slots its trigger kind gives it). The unit the supervisor owns a loop for. | — |
| **trigger** | What causes runs: an interval, a wall-clock schedule, a file watch, a `webhook`, `manual`, or a tracker plugin's poll. Its kind is the argument of `service(...)`, and a service has exactly one. | "trigger" as a verb |
| **run** (noun) | One execution of a service's `on_run`, with its own scratch dir, `run.log` and run tree. | "fire" as a noun |
| **run** (verb) | What a trigger does to a service; also `afkd.run(...)` in code, `afk run` on the command line and the dashboard's "run now". | "fire", "force-fire" |
| **run id** | A run's identifier: its directory name under `runs/<service>/`, the `id` of the `afkd.Run` a run slot receives, and the `RUN` column of `afk runs`. | "stamp", "run name" |
| **start**, **stop** | A service being armed or parked: `s` / `x` in `afk top`, `afk start` / `afk stop`, `afkd.start(...)` / `afkd.stop(...)`. | "arm" in user-facing text |
| **`on_start`**, **`on_run`**, **`on_stop`** | A service's lifecycle slots: code run once when it starts, once per run, and once when it stops. | `init`, `cleanup`, the old `run` body |
| **hook** | A trigger kind's own `on_*` slot, such as a tracker's `on_claim` or `on_done`. | — |
| **copy** | One of a service's instances: `develop.0`, `develop.1`. | `develop+1` |
| **proc** | A named, typed piece of code, called like a function: `lint_and_test()`. | workflow |
| **package** | A directory of `.afk` files, named by its path from the config root and loaded by it, `import "shared"`; an import binds the path's last segment. The entry file's directory is package `main`. | namespace, include, fragment |
| **step** | One node of the run tree: a call, an agent call, a `$` line, a scope, a branch. | — |
| **result**, **reply** | The value of a command-like call (`sh`, `fs.*`, `afkd.*`) and of an agent call, a `result[T, E]`: `Ok` when it worked, `Err` of its error when it did not, read with `match` or `ok(…) ??`, or asked with `result.is_ok` or `result.is_err`. A failed one never fails the run by itself. | — |
| **scope**, **withable** | What `with` enters for one block (a worktree, a lane's place, an env overlay), and a call that returns one: `git.worktree(...)`, `queue(...)`, `env.vars(...)`. A jail is entered by `jailed`, not by `with`. | the `in_*` steps |
| **jail** | A named confinement policy, `name :: jail { … }`: a process with its own view of the files, the network and the environment. A service sets `jail name`, a block runs in it as `jailed name { … }`, and its type is `afkd.Jail`. | sandbox |
| **lane**, **capacity** | A queue, and how many runs it admits at once. | parallelism, width, "slots" for a lane's size |
| **claim** | A tracker trigger taking one card, issue or merge request, handed to the kind's slots as a parameter. Also the verb: afkd *claims* an item. | thread |
| **agent** | A named, pre-tuned AI worker with a deadline, declared as a block with `::`, at the top level or in a proc's block, `builder :: agent(claude) { … }`, its kind in parentheses (imported, `import "ai:claude"`) and every setting a line; a `:=` local is made by a call, `claude.agent(…)`, whose named arguments are its settings. Its type is its kind's, `claude.Agent`. | — |
| **agent call** | Running an agent once with a prompt, and for that call alone its own `timeout`, `model` or `effort`, with `ask` in front of the call: `ask builder("…")`. | send, `<-`, `run_agent` |
| **name** | A definition's identity. **Case-sensitive**: a reference matches the declared spelling exactly, and two names in one scope that differ only in case are an error. Every declared name is written in its case — types and enum members start with a capital and hold a small letter (`Http_Request`, `HttpRequest` and `HTTPRequest` all do), `UPPER_SNAKE` constants, `lower_snake` everything else. Its identity is `pkg.name`, or plain `name` in `package main`, and that one spelling is also its run directory and worktree branch segment. | `ns::name` |
| **seam** | An internal architectural boundary the core defines and vendors or front-ends plug into: the `Worker` trait, `Reporter`, `ServiceControl`, `LogSink`, `WallClock`/`FsWatch`. | — |
| **daemon** | The headless supervisor process (`afkd [PATH]`) — a server, or a systemd unit. Code acts on it through the runtime's own package, `import "afkd"`: `afkd.reload()`. | — |
| **client** | A process that attaches to a daemon (`afk top`). | — |
| **attach** | Connecting a client to a daemon, over the local socket or a configured TCP endpoint. | — |

---

## Words with a second, legitimate sense

A few English words carry a distinct, deliberate second meaning. These are *not*
drift, and are kept:

- **unit** — a `unit test`, a duration *unit* (`ms`/`s`/`m`/`h`), a Rust *unit
  struct*, or a *systemd unit*. There is no concept simply named "unit".
- **job** — only the English idiom "X's job" (X's responsibility — `validate`'s
  job, the glob's job) and "a CI job" (`ci`, `soak`). There is **no concept
  named `job`**.
- **task** — a `WorkerTask` (the request value handed to a worker), a `tokio`
  task, or "this task's scope" in prose about a change.
- **worker** — the code seam that turns an agent and a prompt into a real
  subprocess: the `Worker` trait, `WorkerTask`, `worker_kind`. The config spells the
  kind in the block that declares the agent instead, `agent(claude) { … }`, so a reader of a config
  never meets the word.

# Glossary — one word per concept

afkd uses one canonical word for each concept, in code, comments, ADRs, docs, CLI
help, and the config DSL. This page pins those words so a reader never has to hold
a translation table. When two words look interchangeable, the distinction is real
and recorded here; use the canonical word.

The vocabulary is already consistent across the tree — this is the reference that
says so plainly, not a proposal to rename anything.

---

## The core vocabulary

| Term | What it names | Not to be confused with |
|------|---------------|-------------------------|
| **service** | One configured project: a name, a `work_dir`, exactly one `trigger`, the `on_trigger` workflow, and optional `init`/`cleanup`. The unit the supervisor owns a loop for. | — |
| **trigger** | The condition that decides *when* a service acts — an interval, a `watch`, `daily`/`hourly`/`monthly`, a work-tracker poll, a `webhook`, or `none`. Exactly one per service. | a **fire** (the trigger is the condition; a fire is one activation of it). |
| **fire** | One activation of a trigger — the *event*. "The trigger fired." | a **run** (event vs. execution). |
| **run** | One execution of a service's `on_trigger` workflow. It gets a run-token, a per-run scratch dir, and a `run.log`. One fire drives one run. | a **fire** (execution vs. event); an **invocation** (a run may make several). |
| **step** | One item in a workflow: `run_cmd`, `run_agent`, `sleep`, `in_parallel`, guards, sandbox/env scoping, and the rest. | — |
| **workflow** | The ordered list of steps a run executes — `on_trigger`, and the `init`/`cleanup` bodies. | — |
| **agent** | A configured AI persona (`agent { … }`): model, effort, permission mode, skills, tool lists, deadline, and its `worker` block. | a **worker** (the persona vs. the mechanism that launches it). |
| **worker** | The provider abstraction that turns an agent + prompt into a real subprocess — the `Worker` trait, `WorkerTask`, `worker_kind` — and the config keyword `worker <kind> { … }`. | a **run** (the launcher vs. one execution). |
| **invocation** | One `run_agent` step's agent call — finer grain than a run. | a **run** (a run can contain several invocations). |
| **unit of work** | The external item a trigger turns into a run: a Trello card, a Gitea/GitHub/GitLab issue or PR/MR, or the `WorkerTask` itself. | a **run** (the input item vs. its execution). |
| **claim** | The durable marker that a run / unit of work is owned (the headless claim + the stale-claim reaper). Also the verb: afkd *claims* a unit of work. | — |
| **name** | A definition's identity *and* its key — a `service`/`agent`/`workflow`/`sandbox`/`queue`, a `const`, a `map`, and every `::` namespace segment of one. **Case-insensitive**: two names that differ only in case are one name, so declaring both is a load error, and the on-disk run directory and git branch segment are lowercase. | a **key** in a `map`, or an environment variable name — both data, and both case-**sensitive**. |
| **seam** | An internal architectural boundary the core defines and vendors/front-ends plug into: the worker seam, `Reporter`, `ServiceControl`, `LogSink`, `WallClock`/`FsWatch`. | — |
| **daemon** | The headless supervisor process (`afkd [PATH]`) — a server, or a systemd unit. | a **client**. |
| **client** | A process that attaches to a daemon (`afkd top`). | a **daemon**. |
| **attach** | Connecting a client to a daemon, over the local UDS or a configured TCP endpoint. | — |

---

## Words with a second, legitimate sense

A few English words carry a distinct, deliberate second meaning. These are *not*
drift, and are kept:

- **unit** — a `unit test`, a duration *unit* (`ms`/`s`/`m`/`h`), a Rust *unit
  struct*, or a *systemd unit*. There is no concept simply named "unit"; when the
  external work item is meant, the term is **unit of work**.
- **job** — only the English idiom "X's job" (X's responsibility — `validate`'s
  job, the glob's job) and "the deep-fuzz CI job". There is **no concept named
  `job`**.
- **task** — a `WorkerTask` (the request value handed to a worker), a `tokio`
  task, or "this task's scope" in prose about a change.
- **worker** / **unit of work** — deliberate, load-bearing terms (a config keyword
  and the work-item name). Reword neither; changing the keyword is its own change.

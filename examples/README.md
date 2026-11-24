# afkd examples

Three kinds of example live here:

- **Tour** — [`tour/`](tour/) is one config that shows everything at once, the way a
  real setup looks, as a small package tree:
  - [`tour/daemon.afk`](tour/daemon.afk) — the entry file, in package `main`: a sandbox
    policy, a proc with a worktree and a retry loop, one service per clock and watch
    trigger, and lifecycle slots. It loads the agents with `import "agents"`.
  - [`tour/agents/agents.afk`](tour/agents/agents.afk) — package `agents`, its directory:
    named, pre-tuned agents of both worker kinds, with model, effort, permission and
    tool-permission settings.

- **Gallery** — [`gallery/`](gallery/) holds small, single-concept lessons. Each one is a
  directory whose `daemon.afk` is a whole config that demonstrates exactly one idea end to
  end, so you can read or copy it in isolation. The two lessons about packages,
  [`12-import`](gallery/12-import/) and [`28-drop-in-directory`](gallery/28-drop-in-directory/),
  carry the package they import in a subdirectory beside it. Every example passes
  `afkd validate`, the webhook lesson with the `DEPLOY_HOOK_SECRET` it reads set.

- **Plugin** — [`plugins/@examples/web_ui/`](plugins/@examples/web_ui/) is the one thing
  under this directory that is not a config: an installable
  [companion plugin](../docs/plugins.md#companion-plugins-the-control-wire) the daemon runs
  beside itself, serving the service board as a page you can run services from.
  `afkd install ./examples/plugins/@examples/web_ui` is the whole opt-in: every installed
  companion runs, with its settings in `plugins/@examples/web_ui.afk`. It also ships a
  [skill](../docs/plugins.md#shipping-a-skill), `board-tour`, which an agent reaches as
  `skills "@examples/web_ui/board-tour"` once the plugin is installed.

**Every example reads define-before-use:** a name is declared above the first line that
uses it, so reading a file top to bottom you never meet an agent call, a proc call, a
`sandbox` or a `queue` naming something you have not been shown yet. The order inside a
file is `import` first, then constants, then `sandbox`, `queue`, `agent`,
`proc` and `service` definitions — and where one service drives another by name, the
driven ones come first. afkd itself does not require this (a package's names are visible
in any order); it is house style for the material we ship, and a test enforces it.

## Gallery index

| Lesson | Teaches |
|--------|---------|
| [`02-interval-job`](gallery/02-interval-job/) | `service(interval)` + `every 1h` — run on a fixed interval; afkd as a plain scheduler. |
| [`03-daily-schedule`](gallery/03-daily-schedule/) | `service(daily)` + `at` / `day` / `timezone` / `catch_up` — wall-clock times on chosen weekdays, and `time.weekday`, the `time.Weekday` that `day` lists. |
| [`04-hourly-window`](gallery/04-hourly-window/) | `service(hourly)` + `at ":MM"` / `between` — minutes past the hour, inside an active window. |
| [`05-watch-rebuild`](gallery/05-watch-rebuild/) | `service(fswatch)` + `paths` / `events` / `match` / `ignore` / `debounce`, and `on_run proc(run, changes)` — react to filesystem changes. |
| [`06-sandbox`](gallery/06-sandbox/) | A reusable `name :: sandbox { … }` policy applied two ways: a `with sandbox(name) { … }` region and the whole-service `sandbox name` setting. |
| [`07-worktree`](gallery/07-worktree/) | `with git.worktree("<rev>") { for _ in 0..<3 { … match sh("cmd") { .Ok(_) => break; .Err(_) => { } } } }` — an isolated worktree with a retry loop. |
| [`08-service-lifecycle`](gallery/08-service-lifecycle/) | `on_start` / `on_run` / `on_stop` — set up once, run each time, tear down defensively. |
| [`09-agent-permissions`](gallery/09-agent-permissions/) | An agent with `allow` / `deny`, names and rules, a stricter second agent instead of a call-site override, and `fs.read_file` for a prompt file. |
| [`10-shared-proc`](gallery/10-shared-proc/) | One `proc` called by two services. |
| [`12-import`](gallery/12-import/) | `import "shared"` — a package directory whose definitions another file reaches as `shared.name`. |
| [`13-environment`](gallery/13-environment/) | `env { … }` service baseline plus `with env.vars({ … }) { … }` — set environment variables and scope them to one block. |
| [`14-parallel`](gallery/14-parallel/) | `parallel { … }` with `sh(…, timeout=…)` — run independent checks concurrently, joining fail-fast. |
| [`15-background-service`](gallery/15-background-service/) | `sh(…, detached=true)` with `time.sleep`, `fs.is_file` and `on_stop` — supervise a long-running child process. |
| [`16-control-flow`](gallery/16-control-flow/) | `if` / `&&` / `\|\|` / `!` / `else` / `fail(…)` over whether a command worked — guard on a short-circuiting condition, end the run explicitly, and fail on a missing value with `?? fail(…)`. |
| [`19-monthly-report`](gallery/19-monthly-report/) | `service(monthly)` + `day` / `at` / `timezone` — run on given days of the month, including the `last` day. |
| [`20-self-update`](gallery/20-self-update/) | `afkd.quit()` — pull, re-install, and quit the whole daemon; the process manager relaunches it into the freshly built binary. |
| [`21-webhook-doorbell`](gallery/21-webhook-doorbell/) | `service(webhook)` + `secret` / `listen` — run on an authenticated inbound HTTP request (a capability-URL doorbell), its secret read from the environment with `env.get(…) ?? fail(…)`. |
| [`22-on-demand`](gallery/22-on-demand/) | `service(manual)` — a service with no schedule that runs only when you run it. |
| [`23-service-control`](gallery/23-service-control/) | `afkd.stop` / `afkd.start` / `afkd.restart` / `afkd.run` — one service orchestrating others by name; plus `afkd.set_capacity` and `afkd.reset_capacity`, which hold a shared lane down for the length of a swap. |
| [`24-constants`](gallery/24-constants/) | `NAME :: value` + `#{NAME}` and list `+` — name a value once and use, interpolate or extend it everywhere. |
| [`25-service-instances`](gallery/25-service-instances/) | `instances n(N)` + `AFKD_INSTANCE` — a pool of up to N copies of one service definition, shared out over a configuration's machines, and `on({"<pattern>": n(N)})`, one for each machine a name pattern matches; a pool above one copy (explained, not loaded — it needs a tracker plugin's claim-bearing trigger) grows on demand and retires an idle spare. |
| [`26-file-guards`](gallery/26-file-guards/) | `fs.exists` / `fs.is_dir` / `fs.make_dir(…, parents=true)` — branch on on-disk state and make directories idempotently. |
| [`27-config-reload`](gallery/27-config-reload/) | `afkd.reload()` — watch the config and reload it in place; re-read and reconcile without draining and bouncing the process. |
| [`28-drop-in-directory`](gallery/28-drop-in-directory/) | `import "jobs"` — a package directory as a drop-in folder: every file in it loads, in no particular order. |
| [`29-queue-priority`](gallery/29-queue-priority/) | `name :: queue` + a service's `queue name(priority=…, weight=…)` — a lane spanning services, who a freed lane goes to next, and how lane-mates at one level share it. |
| [`30-procs-as-tools`](gallery/30-procs-as-tools/) | `tools=[ run_check, report_to ]`, with `report_to := fn.partial(report, file=…)`, and `///` lines, a `Parameters:` block and a `Returns` paragraph — procs an agent may call, run as the config's own code. |

> **`doctor` note:** there is no config keyword for host requirements. `afkd doctor`
> *derives* its readiness probes from what a config uses — e.g. `06-sandbox` uses a
> sandbox, so doctor checks that a confinement backend is present.

Validate any lesson by naming its entry file:

```sh
afkd validate examples/gallery/02-interval-job/daemon.afk
```

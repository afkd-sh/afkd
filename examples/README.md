# afkd examples

Four kinds of example live here:

- **Full tour** — the two top-level files show everything at once, the way a real
  setup looks:
  - [`afkd.conf`](afkd.conf) — kitchen-sink main config: reusable workflows,
    a sandbox policy, worktree isolation, all the trigger kinds, lifecycle blocks,
    and call-site overrides. Pulls in `agents.conf`.
  - [`agents.conf`](agents.conf) — named, pre-tuned agents (`worker claude { … }`
    with model/effort/permission/tool-permission settings).

- **Gallery** — [`gallery/`](gallery/) holds small, single-concept files. Each one
  demonstrates exactly one idea end to end and is self-contained, so you can read
  or copy-paste it in isolation. Every file passes `afkd validate`.

- **Reference** — [`keys.conf`](keys.conf) is the `afkd top` keymap with every
  action written out at its stock binding, one per line. It is not a lesson but a
  lookup table: copy the two lines you want to change into your own config. It
  declares no service, so it validates on its own.

- **Plugin** — [`plugins/@examples/web-ui/`](plugins/@examples/web-ui/) is the one thing
  under this directory that is not a config: an installable
  [companion plugin](../docs/plugins.md#companion-plugins-the-control-wire) the daemon runs
  beside itself, serving the service board as a page you can fire from. Two steps, in this
  order — `afkd install ./examples/plugins/@examples/web-ui` places it, and a
  `plugin @examples/web-ui { … }` block in your config is what makes the daemon run it. It
  also ships a [skill](../docs/plugins.md#shipping-a-skill), `board-tour`, which an agent
  reaches as `skills @examples/web-ui/board-tour` once the plugin is installed.

**Every example reads define-before-use:** a name is written out above the first
line that uses it, so reading a file top to bottom you never meet a `run_agent`,
`run_workflow`, `in_sandbox` or `sandbox` reference to something you have not been
shown yet. The order inside a file is `include` and `const` first, then `sandbox`,
`agent`, `workflow`, `service` — and where one service drives another by name, the
driven ones come first. afkd itself does not require this (only `const` genuinely
must be declared before it is referenced); it is house style for the material we
ship, and a test enforces it.

## Gallery index

| File | Teaches |
|------|---------|
| [`01-trello-workflow.conf`](gallery/01-trello-workflow.conf) | The canonical loop: a `trello` trigger that runs a workflow per card and moves the card on start/finish/fail. |
| [`02-interval-job.conf`](gallery/02-interval-job.conf) | `trigger interval { every 1h }` — fire on a fixed interval; afkd as a plain scheduler. |
| [`03-daily-schedule.conf`](gallery/03-daily-schedule.conf) | `trigger daily { at … ; days … ; timezone … }` — wall-clock times on chosen weekdays. |
| [`04-hourly-window.conf`](gallery/04-hourly-window.conf) | `trigger hourly { at ":MM" ; between … }` — minutes past the hour, inside an active window. |
| [`05-watch-rebuild.conf`](gallery/05-watch-rebuild.conf) | `trigger fswatch { paths ; events ; glob ; ignore ; debounce }` — react to filesystem changes. |
| [`06-sandbox.conf`](gallery/06-sandbox.conf) | A reusable `sandbox` policy applied two ways: an `in_sandbox NAME { … }` region and the whole-service `sandbox NAME` property. |
| [`07-worktree.conf`](gallery/07-worktree.conf) | `in_worktree <rev> { times N { … ; if run_cmd "cmd" { break } } }` — isolated worktree with a retry loop. |
| [`08-service-lifecycle.conf`](gallery/08-service-lifecycle.conf) | `init` / `run` / `cleanup` — setup once, run per fire, tear down defensively. |
| [`09-named-agent-override.conf`](gallery/09-named-agent-override.conf) | An `agent` with tool permissions, plus a `run_agent` call that overrides one worker key. |
| [`10-shared-workflow.conf`](gallery/10-shared-workflow.conf) | One `workflow` invoked by two services via `run_workflow NAME`. |
| [`11-gitea-workflow.conf`](gallery/11-gitea-workflow.conf) | A `gitea` issue trigger that runs a workflow per issue and opens a PR via the bundled `gitea` skill. |
| [`12-include.conf`](gallery/12-include.conf) | `include "file"` — splice shared definitions from another config, resolved relative to this file. |
| [`13-environment.conf`](gallery/13-environment.conf) | `env { … }` service baseline plus `in_env { … } { … }` — set environment variables and scope them to one region. |
| [`14-parallel.conf`](gallery/14-parallel.conf) | `in_parallel { … }` with `run_cmd … { timeout … }` — run independent checks concurrently, joining fail-fast. |
| [`15-background-service.conf`](gallery/15-background-service.conf) | `run_cmd … { detached true }` with `sleep`, `is_file`, and `cleanup` — supervise a long-running child process. |
| [`16-control-flow.conf`](gallery/16-control-flow.conf) | `if` / `&&` / `\|\|` / `not` / `else` / `fail` — guard on a short-circuiting boolean expression and abort the sequence explicitly. |
| [`17-github-workflow.conf`](gallery/17-github-workflow.conf) | A `github` issue trigger + `github_pr_review`, running a workflow per issue and acting on review feedback via the bundled `github` skill. |
| [`18-gitlab-workflow.conf`](gallery/18-gitlab-workflow.conf) | A `gitlab` issue trigger + `gitlab_mr_review`, running a workflow per issue and acting on review notes via the bundled `gitlab` skill. |
| [`19-monthly-report.conf`](gallery/19-monthly-report.conf) | `trigger monthly { day … ; at … ; timezone … }` — fire on given day(s)-of-month, including the `last` day. |
| [`20-self-update.conf`](gallery/20-self-update.conf) | `afkd_quit` — pull, re-install, and quit the whole daemon; the process manager relaunches it into the freshly-built binary. |
| [`21-webhook-doorbell.conf`](gallery/21-webhook-doorbell.conf) | `trigger webhook { id ; listen }` — fire on an authenticated inbound HTTP request (a capability-URL doorbell). |
| [`22-on-demand.conf`](gallery/22-on-demand.conf) | `trigger none` — a service with no schedule that fires only on the operator's `[t]` key. |
| [`23-service-control.conf`](gallery/23-service-control.conf) | `afkd_stop` / `afkd_start` / `afkd_restart` / `afkd_trigger` — one service orchestrating others by name; plus `afkd_queue`, which sets a shared lane's width for the length of a swap. |
| [`24-constants.conf`](gallery/24-constants.conf) | `const NAME value…` + the `@NAME` / `@{NAME}` references — name a value once and splice/interpolate it everywhere. |
| [`25-service-instances.conf`](gallery/25-service-instances.conf) | `instances N` + `AFKD_INSTANCE` — materialize N independent copies of one service definition; `instances auto` grows the pool on demand and retires an idle spare. |
| [`26-file-guards.conf`](gallery/26-file-guards.conf) | `path_exists` / `is_dir` / `create_dir` — branch on on-disk state and make directories idempotently. |
| [`27-config-reload.conf`](gallery/27-config-reload.conf) | `afkd_reload` — watch the config file and reload it in place; re-read + reconcile without draining and bouncing the process. |
| [`28-drop-in-directory.conf`](gallery/28-drop-in-directory.conf) | `include "conf.d/*.conf"` — splice a whole folder of fragments, in byte-wise name order, each file at most once. |
| [`29-queue-priority.conf`](gallery/29-queue-priority.conf) | `queue NAME` + `queue NAME { priority high\|normal\|low }` — a mutual-exclusion lane spanning services, and who a freed lane goes to next. |

> **fragment note:** [`shared-agents.conf`](gallery/shared-agents.conf) is not a
> numbered lesson but the include *fragment* that `12-include.conf` pulls in — it
> defines a shared `agent` and declares no service, so it is meant to be
> `include`d, not run on its own. The two files under
> [`gallery/conf.d/`](gallery/conf.d/) are fragments of the same kind: nothing names
> them, and `28-drop-in-directory.conf` splices the whole directory with one
> patterned `include`. Their `10-`/`20-` prefixes fix the order — it is byte-wise,
> so a `2-` prefix would sort *after* `10-`.

> **`doctor` note:** there is no DSL keyword for host requirements. `afkd doctor`
> *derives* its readiness probes from what a config uses — e.g. `06-sandbox.conf`
> uses a sandbox, so doctor checks that a confinement backend is present.

Validate any file with:

```sh
afkd validate examples/gallery/01-trello-workflow.conf
```

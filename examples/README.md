# afkd example configs

Two kinds of example live here:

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

## Gallery index

| File | Teaches |
|------|---------|
| [`01-trello-workflow.conf`](gallery/01-trello-workflow.conf) | The canonical loop: a `trello` trigger that runs a workflow per card and moves the card on start/finish/fail. |
| [`02-interval-job.conf`](gallery/02-interval-job.conf) | `trigger interval { every 1h }` — fire on a fixed interval; afkd as a plain scheduler. |
| [`03-daily-schedule.conf`](gallery/03-daily-schedule.conf) | `trigger daily { at … ; days … ; timezone … }` — wall-clock times on chosen weekdays. |
| [`04-hourly-window.conf`](gallery/04-hourly-window.conf) | `trigger hourly { at ":MM" ; between … }` — minutes past the hour, inside an active window. |
| [`05-watch-rebuild.conf`](gallery/05-watch-rebuild.conf) | `trigger watch { paths ; events ; glob ; ignore ; debounce }` — react to filesystem changes. |
| [`06-sandbox.conf`](gallery/06-sandbox.conf) | A reusable `sandbox` policy applied by wrapping a region in `in_sandbox NAME { … }`. |
| [`07-worktree.conf`](gallery/07-worktree.conf) | `in_worktree <rev> { times N { … ; if run_cmd "cmd" { break } } }` — isolated worktree with a retry loop. |
| [`08-service-lifecycle.conf`](gallery/08-service-lifecycle.conf) | `init` / `on_trigger` / `cleanup` — setup once, run per fire, tear down defensively. |
| [`09-named-agent-override.conf`](gallery/09-named-agent-override.conf) | An `agent` with tool permissions, plus a `run_agent` call that overrides one worker key. |
| [`10-shared-workflow.conf`](gallery/10-shared-workflow.conf) | One `workflow` invoked by two services via `run_workflow NAME`. |
| [`11-gitea-workflow.conf`](gallery/11-gitea-workflow.conf) | A `gitea` issue trigger that runs a workflow per issue and opens a PR via the `gitea/pr` and `gitea/commenting` skills. |

> **`doctor` note:** there is no DSL keyword for host requirements. `afkd doctor`
> *derives* its readiness probes from what a config uses — e.g. `06-sandbox.conf`
> uses a sandbox, so doctor checks that a confinement backend is present.

Validate any file with:

```sh
afkd validate examples/gallery/01-trello-workflow.conf
```

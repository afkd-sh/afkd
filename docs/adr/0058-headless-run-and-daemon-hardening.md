# ADR-0058 — Headless run restored + daemon hardening (SIGTERM, SIGHUP reload, single-instance lock)

Status: accepted. 2026-07-11. **Implemented.** Reintroduces the headless
(console, no-TTY) supervisor as the **default action** of a bare `afkd`, alongside
the interactive dashboard `afkd -i` — the server/daemon front door removed by
`f6fdb14` (ADR-0024/0029's "running requires `-i`" amendments). Adds the pieces a
long-running unattended supervisor needs and the previous headless mode lacked:
graceful shutdown on **SIGTERM**, a **SIGHUP** config reload, a **single-instance
lock**, and a headless mapping of the `afkd_quit_and_restart` step onto a
process-manager-owned restart. **Supersedes** the "running requires `-i`"
amendments to [ADR-0024](0024-interactive-tui-dashboard.md) and
[ADR-0029](0029-implicit-run-default-command.md).

## Context

The engine was built headless first: `Supervisor` defaults to a `NoopReporter`
and no control channel, `StdioSink` writes prefixed lines to the console, and the
`Reporter`/`LogSink`/`ServiceControl` seams ([ADR-0024](0024-interactive-tui-dashboard.md)/
[ADR-0027](0027-log-capture-seam.md)/[ADR-0026](0026-service-control-seam.md)) were
all explicitly designed so "the headless `run` path is byte-for-byte unchanged."
`f6fdb14` then removed only the *app-level* entrypoint (`afkd_app::run` +
`build_supervisor`) and gated a run behind `-i`, so a bare `afkd` (a systemd unit,
a cron line) exits 2 without starting. The whole supervision core — TTY-free
(`crates/engine`/`crates/app` core have zero `is_terminal`/`crossterm`/stdin
references) — survived. Restoring headless is largely re-wiring that core; the new
work is the operability layer a person sitting at the TUI made unnecessary.

## Decision

**1 — Bare `afkd` supervises headlessly; `-i` selects the dashboard.** The
dispatch gate is removed: `run_mode(path, interactive)` routes `true` →
`run_interactive`, `false` → the restored `run_headless`. The CLI prints the
`[name]`-prefixed service plan (`render::service_plan`) then hands off; service
output flows to the console `StdioSink` (the `None`-sink `build_first` path). Help
and `Route::Run` docs describe both run lines again; the `run` alias still
deprecates and now runs (headless or `-i`) rather than gating.

**2 — SIGTERM drains like SIGINT.** `SignalListener` registers `[SIGINT, SIGTERM,
SIGHUP]`; SIGINT **and** SIGTERM both forward one `Interrupt` onto the
`SignalSource` channel, so the supervisor's existing first-interrupt-drains /
second-forces machine ([ADR-0026](0026-service-control-seam.md)) handles a
`systemctl stop` (SIGTERM) exactly as a `Ctrl-C`. Benefits the TUI too (its
`forward_sigint` reads the same channel). A drain waits out the in-flight fire,
which "may take hours" ([ADR-0028](0028-cold-reload.md)) — the unit file needs
`TimeoutStopSec` set high.

**3 — SIGHUP reloads the config.** SIGHUP forwards a `Reload` onto a **separate,
depth-1 coalescing** channel (`sync_channel(1)` + dropping `try_send`), so a burst
collapses to one reload and an unread channel (the TUI never reads it) cannot grow.
The headless run loop blocks on a `{Reload, Done}` wake channel — no polling — and
on each `Reload` runs `headless_reload`: the signal-driven counterpart to the TUI's
`Ctrl-R`, reusing the **shared** `build_reload`/`behaves_the_same`/`reconcile`
([ADR-0028](0028-cold-reload.md)). It **inserts** new services **parked** (an `Insert`
alone, never a `Start` — `autostart` is read only by boot's `arm_all`, ADR-0043, because a
rename is a remove-plus-add and arming the add left a duplicate running beside the orphan),
**drains-and-re-arms** changed *running* services onto their new
recipe (a `Stop` plus a re-arm deferred to the `service_paused(true)` edge — the
headless analogue of the TUI's stop-edge re-arm), reports removed services, and
swaps the config-of-record, narrating each action to stderr. A parse fault /
unhonorable sandbox keeps last-good.

**4 — Single-instance lock.** `run_headless` takes an advisory `flock` on a
dedicated `<config_path>.lock` sidecar (stable inode, immune to an editor's
write-new-then-rename of the config). A second `afkd` on the **same** config
refuses (`InstanceLockError::AlreadyRunning`, exit 1) while different configs
coexist. It guards the daemon path specifically: unattended there is no TUI to
reveal a running supervisor, and two would double-fire every trigger and race the
same forge claim label.

**5 — `afkd_quit_and_restart` exits a restart code headless.** The step
([ADR-0049](0049-afkd-self-update.md)/[ADR-0052](0052-per-service-lifecycle-steps.md))
does **not** re-exec in place headless (no TTY to reattach). A small headless
`Reporter` latches `restart_requested`, raises the interrupt to drain, and the run
returns `Outcome::RestartExit` → exit **75** (`RESTART_EXIT_CODE`, `EX_TEMPFAIL`).
With `Restart=on-failure` the process manager re-launches on 75 (and on a crash)
but not on a clean stop (SIGTERM → drain → 0). The in-place `Outcome::Restart`
self-exec stays the interactive path.

**Correction (2026-07-13):** the implementation landed differently — there is no
`Outcome::RestartExit`/exit-75 path. The headless `afkd_quit_and_restart` drains
and exits a clean **0** (`Outcome::Success`), and the shipped unit uses
**`Restart=always`** (relaunch on a clean exit *and* a crash, never after an
explicit `systemctl stop`) rather than `Restart=on-failure`. `TimeoutStopSec=
infinity` is unchanged and correct. Setting `Restart=on-failure` as this slice and
§Consequences first wrote would break the self-update: a clean exit-0 relaunch
would not fire.

**6 — A `run_agent` streams to the console.** The per-fire `captured_output`
(ADR-0027) — the agent's decoded turn-by-turn output — was interactive-only, so a
headless `run_agent` was silent between `[RUN]` and `[OK]` (minutes, for a real
fire). It is now built **unconditionally**, like `narration`: the console
(`None`-sink) run streams the agent's activity to the `[name]`-prefixed `StdioSink`
with the same timestamp as `run_cmd`, so a headless operator sees the same log-view
content the TUI shows. `validate`/`doctor` construct it and drop it without firing,
so the unconditional `Some` is inert there.

**The headless `Reporter`** also tracks the running-service set (arm/pause/crash
events) so the SIGHUP reload reconciles against what is actually running — the
headless stand-in for the TUI model's card set.

## Consequences

A bare `afkd` runs as a systemd unit again. Suggested unit: `ExecStart=… afkd`
(the amendment of 2026-12-18 below makes it a user unit), `Environment=HOME=…`
(ADR-0020 needs it), `EnvironmentFile=` for `@{env:…}` secrets
([ADR-0056](0056-env-var-references-in-config-values.md)), `KillSignal=SIGTERM`
(now graceful), `TimeoutStopSec=infinity` (a drain runs the in-flight fire),
`Restart=always` (re-launches on the clean exit-0 self-update + crashes, not an
explicit stop — see the slice-5 correction; not `Restart=on-failure`).

**Empty-cgroup guarantee at final exit (2026-07-16) — the `afkd_quit` restart is
immediate.** systemd will not relaunch a unit until its cgroup is empty, but a
process can be pinned in that cgroup without being in afkd's process tree: an e2e
test daemon whose `Daemon` Drop guard was skipped by a SIGKILL, a tool orphaned by a
watchdog — cgroup membership survives reparenting, so afkd's own fire-reaping never
sees it. Such a straggler would stall the next self-update restart for the full
`TimeoutStopSec` (a multi-minute "afkd isn't coming back" window). Defense in depth
closes it: (A) every e2e-harness-spawned daemon carries
`PR_SET_PDEATHSIG(SIGKILL)`, so the kernel reaps it when its spawning thread dies even
on an abnormal death; (B) `tools/bcx` runs the test step in its own session, group-kills
it on a timeout, and sweeps any surviving `<repo>/target/*/afkd` after the step; and
(C) as its **last act** — strictly after every drain completes and every fire's process
group is reaped — a `--managed` daemon reads its own cgroup's `cgroup.procs` and SIGKILLs
every member that is not itself, so its cgroup is empty when it exits and systemd
relaunches within `RestartSec`. Layer C is gated on the explicit, **non-inherited**
`--managed` argv flag (set by the unit's `ExecStart`): env vars and the cgroup basename
are both inherited by / shared with a transient test daemon, so nothing weaker can tell
the real daemon apart from an `afkd` that a run's `cargo test` spawns *inside* the same
`afkd.service` cgroup — an ungated sweep there would SIGKILL cargo, the shell, and the
real daemon. The accepted cost: an operator who runs `afkd` without `--managed` gets no
sweep (the pre-fix behaviour); layers A+B still stop the common leak, and no afkd child
is designed to outlive the daemon (the keep-alive pattern is kill-on-stop), so the sweep
needs no carve-out.

**Amendment (2026-10-24) — a run cgroup per child, and the sweep walks the tree.** A
`--managed` daemon whose unit sets `Delegate=yes` and `OOMPolicy=continue` builds a tree in
the unit's cgroup at start: it moves itself into `daemon/` (a cgroup with children may hold
no processes) and starts every tracked child in a leaf of its own under `runs/`, capped at
its memory and swap ceiling (ADR-0011 §4.4), removed when the child is reaped. It asks
systemd for both settings (`systemctl [--user] show`) rather than trust a writable cgroup,
since every unit of a user manager is writable without delegation, and with the default
`OOMPolicy=stop` one run killed at its ceiling would stop the unit with every run in
flight. Any other host runs uncapped and says why at start and in `doctor`. The same
`--managed` gate guards the tree as guards the sweep, for the same reason: an ungated
build in such a test daemon would move cargo into `daemon/`. The packaged unit's
`ExecStart` now carries the `--managed` this section always suggested. Layer C reads
`cgroup.procs` from the tree's root and **every** cgroup below it, so `daemon/` and each
lingering run leaf are swept as the single cgroup was.

**Amendment (2026-12-18) — each run a systemd scope; the tree, the sweep and `--managed`
go.** The two sections above built a cgroup tree inside the daemon's own unit and swept
it at exit, behind an argv flag, because afkd could not tell its own cgroup from a test
daemon's. Both went at the root: afkd no longer owns a cgroup tree at all. Every command
and agent a run starts joins a **transient systemd scope** of its own, made with
`StartTransientUnit` on the manager of the unit afkd runs in (the user manager when the
unit sits under a user's own manager unit, else the system manager; the calls go through
`busctl`, so no D-Bus crate is added). Each scope carries `MemoryMax=` and
`MemorySwapMax=` from the jail, or the default (80 % of the tightest limit on afkd's
own cgroup chain and the machine), `OOMPolicy=continue`, `KillSignal=SIGKILL`, and `BindsTo=`,
`PartOf=` and `Before=` afkd's own unit. A scope stops when its run ends; all of them
stop when the unit does, whether it is stopped, restarted, crashed or killed, and a stop
lets the run in flight drain first because `Before=` orders the scopes' stop after afkd's.
The scope's first process is a holder that keeps its cgroup alive until its
`memory.events` is read; the child joins it by writing `0` to `cgroup.procs` before it
`exec`s, as it joined a leaf before.

**The holder forks and then execs `sleep infinity`.** A holder that only waited in its
fork would carry a copy of the daemon's page tables, so its resident size would be about
the daemon's whole anonymous memory, though those pages stay charged to afkd's own cgroup.
The kernel's OOM killer picks its victim by a process's own resident size, swap and page
tables, not by what its cgroup is charged, so at a scope's ceiling it would take the holder
before a run process smaller than the daemon, and free nothing. Two promises would then
break: the kernel kills the run's largest process alone, and the holder keeps the cgroup
until `memory.events` is read. With the holder gone and the run's processes after it,
systemd collects the empty scope, the read races it, and the step ends as a plain kill, not
`out of memory`. So the holder calls `setsid`, closes every descriptor, then `execv`s a
plain `sleep infinity`, found on `PATH` before the fork, so the child after the fork makes
only async-signal-safe calls and is a few hundred kilobytes resident. The `setsid` gives it
a session and process group of its own with no controlling terminal, so the Ctrl-C or
hangup that starts a hand-run daemon's drain never kills the holders of the runs in
flight. Self-update needs no filter for it: it is another binary's process, not a copy of
afkd. A unit test touches 64 MB, starts a holder and asserts its `VmRSS` stays small.

**A kill at the ceiling takes one process, not the scope.** The old leaf wrote
`memory.oom.group=1`, so the kernel killed a run's whole tree at once. A scope with
`OOMPolicy=continue` leaves it at 0, since systemd sets it only for `OOMPolicy=kill`: the
kernel kills the run's largest process, and a shell or an agent goes on after its killed
child. This is kept on purpose. `OOMPolicy=kill` would also make systemd stop the scope at
the first kill and take its cgroup, and the holder with it, so afkd could no longer read
`memory.events` to tell the step it ran out of memory; the scope's `Result` would have to be
read over `busctl` before the scope is collected, with `CollectMode=inactive` and a
`ResetFailedUnit` afterwards, for a guarantee the daemon and the other runs do not need.
The step still ends `out of memory` (`memory.events` counts the kill) and afkd and every
other run carry on. No jail setting asks for a whole-tree kill today; a later change could
offer one with `OOMPolicy=kill`. A unit test of `start_transient_unit_args` pins the
property.

What goes: the `--managed` flag (now refused as any unknown switch), the `daemon/` and
`runs/` tree, `sweep_cgroup_tree` and the exit-time sweep (layer C), and the unit's
`Delegate=yes` and `OOMPolicy=continue`. The layer-C guarantee, that a restart is
immediate, now holds by construction: a process a run leaves behind is in its scope, not
in the unit's cgroup, and the scope is killed with the unit. Layers A and B stay.

Where afkd cannot make a scope it runs **uncapped** and says so once at start and in
`afk doctor`, as before: no cgroup v2, afkd not in a systemd unit, a non-root afkd under
the *system* manager (which refuses a user's scopes), no memory controller or swap
accounting in afkd's cgroup, a manager that does not answer, or systemd older than 253
(the first to set `OOMPolicy=` on a scope). The packaged unit is therefore a **user unit
of the `afkd` user**, with `loginctl enable-linger afkd`, which puts afkd and its scopes
on one manager; a system unit with `User=` runs uncapped and the reason names the user
unit as the fix. Self-update used `--managed` to tell a daemon its process manager
restarts from one a person started; it now reads the copy's parent, `/proc/<ppid>/comm`
being `systemd`, past the last `)` of `/proc/<pid>/stat`, *and* its `/proc/<pid>/cgroup`
being a `.service` unit's. A daemon a person started by hand and left running is
re-parented to `systemd` when its shell exits, but keeps its login's or terminal's
`.scope`, so self-update still only reports it. The packaged unit's
`EnvironmentFile=` is now read by the `afkd` user's own manager, so the file must be
readable by that user (`root:afkd`, `0640`), and the unit drops
`ProtectSystem=`/`ReadWritePaths=`/`PrivateTmp=`, which imply `PrivateUsers=` in a user
unit.

Out of scope (recorded, not built): log rotation/retention of the unbounded
`<root>/.afkd/runs/` scratch ([ADR-0050](0050-traceable-runs-per-run-scratch-and-file-logs.md)
§7); structured/JSON log output; a daemon/client socket split (the `Reporter` +
`ServiceControl` seams are the natural RPC surface); `sd_notify` readiness;
persisting scheduled-trigger last-fire timestamps (missed wall-clock fires stay
silently skipped, [ADR-0016](0016-watch-daily-hourly-triggers.md)) and a
stale-forge-claim reaper (a crash mid-fire leaves an issue labelled but unresumed).
Changed-service adoption on SIGHUP drains the in-flight fire, same as a TUI `r`.

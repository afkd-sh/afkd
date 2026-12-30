# ADR-0086 — A jail confines its whole block

Status: accepted; **implemented**, 2026-11-27.

Scope: decides where the body of a `jailed` block, and each slot of a service with a `jail`
setting, runs. It amends [ADR-0011](0011-sandbox-composition.md) §2, §6 and §7 (a jail
confines everything in its block, not only the spawns in it), takes up the `--nest` launcher
[ADR-0084](0084-sandbox-network-lists.md) §4 added for it, and supersedes the last sentence of
ADR-0011's 2026-11-26 amendment (`os.hostname()` inside a jail). The policy algebra, the
launcher and the cgroup tree are unchanged. Per
[ADR-0069](0069-no-backward-compat-before-1.0.md), a config whose jailed block read a daemon
variable its jail does not list is not converted: it reads `nil`, §8.

---

## 1. Context

A jail confined the processes started inside it: each `$` line, each agent. The code of the
block itself ran in the daemon's process, so `fs.write_file`, `fs.read_file`, a `net` call,
`os.which`, `path.home` and `env.get` reached whatever the daemon reached, with the jail's
lists checked by afkd's own code before it did. That is a boundary only as strong as that
code, and the reference had to say which calls it covered. The kernel confines a process
whatever it calls, so the answer is to run the block in one.

## 2. Decision — the block runs in a confined `afkd jail-eval` child

- For each jail scope the daemon starts `afkd jail-eval` through the spawn chokepoint under
  the scope's composed stack, the plan being `Confiner::confine_jail_child`: the plan of
  `confine`, with `--nest` right after `jail-net` whenever the plan starts with the launcher,
  so a listed jail gives the child a control socket and its own spawns nest under the jail's
  filter ([ADR-0084](0084-sandbox-network-lists.md) §4).
- **A spawn with the jail's own policy runs without a new `bwrap`.** The daemon tells the
  child what the scope's levels compose to with no structural dirs (`--own-network`,
  `--own-read-only`, `--own-read-write`, `--own-env`). A spawn of the child whose composed
  policy grants all of that, the same network, each path at least as writable and each
  variable, runs in the jail as it is: the jail's namespaces, mounts and network already hold
  it to no more, and a second layer cannot nest on every host (Ubuntu's `bwrap` profile
  refuses a namespace inside another, and a file the jail binds that the host has since
  replaced cannot be bound again). It still runs under its cgroup leaf and memory ceiling, and
  carries the jail's network variables. A narrower spawn, a nested `jailed` block with a
  narrower list among them, gets its own `bwrap` as before, under the jail's filter when it
  keeps the jail's network.
- The child is served over a Unix socket by the engine's `JailServer`, the daemon end of the
  channel that `InProcessJail` runs over memory. The child holds the
  block's statements, its locals and its std calls; the daemon holds the run's trace, log,
  lanes, control, inbox and everything else the child asks for (§3).
- **A leaf of its own.** The child joins a cgroup leaf at the default ceiling and need not
  join it (a run scope since ADR-0058's amendment of 2026-12-18). The jail's own memory and
  swap ceilings bind the spawns the child makes, whose leaves it asks the daemon for and a
  request can only lower (§4).
- **Null stdin and stdout; stderr is the daemon's.** The child talks over its channel alone.
- **The channel is an inherited descriptor.** The daemon makes a socket pair and hands the
  child its end as a file descriptor without close-on-exec, in `AFKD_JAIL_CHANNEL`. Before it
  starts a thread `jail-eval` reads the number, removes the variable from its own
  environment, so `env.get` and every process it starts never see it, and sets close-on-exec
  on the descriptor again, so no process of the jail inherits the channel. What else it
  needs, the line prefix, the untagged flag, the worktree repository and namespace and the
  `bwrap` path, is its arguments, never its environment, which the block reads.
- **A `TMPDIR` of its own.** The child's `TMPDIR` is a short directory, `afkd-jail-XXXXXX`,
  in the daemon's own temp dir, bound read-write for it and removed with it; a jail inside
  it makes its own inside that. It is not in the run's scratch dir: the tool servers the
  child opens for an agent are sockets at `$TMPDIR/afkd-tools-XXXXXX/s`, and a socket path
  holds 107 bytes, which a scratch dir's long path would overrun. The daemon, asked to run a
  plugin worker's task for the jail, holds a tool directory exactly when it is directly
  inside that `TMPDIR`.
- **The child's seams are real.** Its command runner, filesystem, worktrees, clocks, host,
  random source and HTTP client are afkd's own adapters, built in the process the kernel
  confines. Its agents' workers are built there too, over the same `ChildProcessGroups`
  chokepoint, so an agent runs under the jail it is in. A plugin worker's kind runs in the
  daemon (§3, third exception).
- **A jail with no backend fails its whole block closed.** If the child cannot be started,
  because there is no `bwrap`, no afkd binary to run, no image to bind or a stack that does
  not compose, the block fails at once with `the jail cannot be started: <why>`, before any
  statement of it runs, and the failure is recorded on the scope's trace node. There is no
  fallback to the daemon's process: [ADR-0011](0011-sandbox-composition.md) §5 holds for the
  block as for each spawn.
- **A jail whose ceiling the host cannot hold starts no child, and refuses.** A daemon that
  cannot make cgroups (it cannot make a systemd scope per run, ADR-0058 as amended
  2026-12-18) refuses every spawn under a jail that sets `memory` or `swap`, rather than
  run it uncapped. A block of that jail starts no child either, and before any socket,
  directory or process exists the daemon runs it itself over seams that refuse: its `fs.*`
  calls, worktrees, `net` calls, tool servers and calls of a remote daemon fail with the
  chokepoint's own sentence, `a jail here sets a memory ceiling, but afkd cannot make
  cgroups: …; refusing to spawn uncapped`, and its `$` lines and agents are refused by the
  chokepoint with the same words. Nothing of the block that changes the machine runs, on a
  host with user namespaces or without, so the one reading of when a ceiling refuses is
  shared by the chokepoint, the daemon's leaves and the jail's host. What
  the block can still do is evaluate and read the daemon's own process: the clocks, random
  numbers, `env.get`, `path.home`, `os.which` and `os.hostname` read the daemon, not a jail,
  and the local `afkd.*` calls are the daemon's, as the exceptions below say. It is the same
  fail-closed rule as the one above, not a fallback: the block cannot run unconfined here, so
  nothing in it that has an effect runs. A host that makes cgroups is not affected: the child
  starts and is confined as above. On a host that confines but cannot make cgroups, `fs` and
  `net` in such a jail are therefore refused, where they used to run confined but uncapped.
- **The child never outlives the scope.** The daemon kills its process group when the scope
  ends, a panic included, reaps it and removes its leaf and `TMPDIR`; and a child that is
  still running 5 s after the scope was abandoned is killed. `afkd stop --abandon` and
  `kill_all` kill the group at once, and the child's own pid namespace takes every process
  under it. A channel that ends before the child is done fails the scope with
  `the jail's process ended: <status>`, the child's exit status as Rust shows it, such as
  `exit status: 1` or `signal: 9 (SIGKILL)`. The daemon gives a child whose channel has ended
  1 s to exit on its own, then kills its group, so a child that closes its channel and runs
  on never holds the serve. The scope's plugin processes are exited, and the trace nodes the
  child left open are closed as `Killed`, newest first, before the failure is recorded.

## 3. Decision — a closed message set, and three exceptions

The channel carries a closed set of messages, each a JSON frame, and a frame outside the set
fails the scope.

| Direction | Message |
|---|---|
| daemon → jail | `Start` (the program, the body, the context's data, what the run has spent), `Reply` (to one ask, by id) and `Stop` (wind down, or abandon) |
| jail → daemon | `Event` (one of `Opened`, `Closed`, `Failed`, `Relabeled`, `Said`, `Report`, `Log`, `Captured`, `Output`, `Mask`, `StepAside`, `Deferred`), `Ask` (answered by one `Reply`) and `Done` (how the body ended) |

`Output` is the new event: one line of a `$` line's or `sh(…)` call's output, which the
child's command runner streams and the daemon writes, under the real trace node, to the sink
its own runner writes to, so the line lands where it would have outside a jail. The context
the child rebuilds carries the data of the daemon's (its directories, token, environment,
stack, backing store, payload, locals) and a proxy for each handle (trace, report, control,
inbox, lanes, mask, counters), each of which sends or asks. The program carries each agent
kind whose worker runs in the daemon with its blank reply fields, and whether the scope has
lanes.

What a jailed body reaches outside its process is three things, and no other:

1. **A plugin trigger's own actions and scopes** go to the trigger child the daemon runs for
   the service, which the daemon holds and which runs unconfined (ADR-0082 §6), under the
   identity of the service. The child asks; it cannot start one.
2. **Cgroup leaves** are made by the daemon: the child cannot write the cgroup tree. A
   request can only lower the ceilings the jail's scope composed, so a child that asks for
   more gets the jail's, and a leaf still open when the scope ends is removed by the daemon.
3. **Plugin calls, scopes and plugin agents** are started by the daemon, under the calling
   jail's stack, working directory and run token: the daemon holds the plugin children and
   their state directories, which no jail binds. A jail's call reaches a plugin no further
   than the same call confined in it would.

Local `afkd.*` calls (`start`, `stop`, `restart`, `run`, `quit`, `reload`, the lanes'
capacities) cross the channel and the daemon's supervisor acts as for a body outside a jail,
so a waiting `afkd.stop` in a jail returns when `on_stop` is done. A call of a remote daemon
is dialled from inside the jail and is its own network traffic.

## 4. Decision — the network nests

A listed jail's child is started with `--nest` (§2), so it holds the control socket
[ADR-0084](0084-sandbox-network-lists.md) §4 defines and its own spawns, agents and nested
jails register their narrower lists on it. It learns its jail from `AFKD_JAIL_NET` and
`AFKD_JAIL_NET_CONTROL`, which are in its environment with the proxy variables, and builds
its confiner `with_jail_net`; a jail that sets those variables wrongly makes it refuse every
policy, with the reason. A jail whose network is `[]` has nothing to give a control socket
for: `--nest` does nothing there.

A `net` call in the block still checks every list first and names the jail that refuses.
It is then sent from the jail's process: a name goes through the jail's proxy, and the
loopback, where a list names it, goes direct. A name that resolves to the loopback is refused
by the proxy, as it is for any process of the jail.

## 5. Decision — the images the child needs are bound

The child is `afkd` itself, which a jail's `read_only` list does not name. The confiner
works out the files a jail child needs to start, the afkd binary and the shared objects
mapped into this process, then `bwrap` and the shared objects its loader reports for it
(`Confiner::jail_images`). Each image is listed by its path and its resolved path; one that
a read-only grant of the jail already reaches is left to that grant; the rest are bound
read-only at their own paths, with no directory above them. A confiner that cannot work
them out fails the child's start.
After `self-update` the running daemon starts the new binary as its jail child, and a scope
started while the message set has changed fails as a frame outside the set until the daemon
restarts.

## 6. Decision — the hostname is the jail's

Every confined spawn unshares the UTS namespace and sets the hostname `afkd-jail`
([ADR-0011](0011-sandbox-composition.md), 2026-11-26). The block now runs in it, so
`os.hostname()` in a jailed block gives `afkd-jail`; outside a jail it gives the host's.
That supersedes the last sentence of that amendment.

## 7. Decision — what a jailed body reads

Everything a std call reads, it reads in the jail's process, so these are the rules, each
a consequence of the child being what it is:

- **`env.get`** reads the child's environment: the daemon's variables the jail's `env` lists,
  with the daemon's values, and the ones afkd sets for the jail itself: its own `TMPDIR`
  and, under a network list, the proxy variables and `AFKD_JAIL_NET` and
  `AFKD_JAIL_NET_CONTROL`. It never sees `AFKD_JAIL_CHANNEL`, the service's `env` or an
  `env.vars` overlay, which are set on the processes the block starts. A read at load still
  reads the daemon's environment.
- **`path.home`** reads the jail's `HOME`, so it is `nil` unless `env` lists it.
- **`os.which`** searches the `PATH` a service `env` or `env.vars` sets, else the jail's
  own, over the files the jail binds. It is `nil` when there is no `PATH`.
- **The time zone** of `time.today`, `time.weekday`, `time.format`, `time.parse` and `#{t}` is
  `TZ` when the jail passes it, else the `/etc/localtime` the jail binds, else UTC. A read at
  load keeps the daemon's zone.
- **`os.hostname`** is §6.

These hold for a block that has a child. The block of a jail whose ceiling the host cannot
hold (§2) has none: it reads the daemon's own environment, home, `PATH`, zone and host,
which are all it can do of the machine's.

## 8. Consequences

- Every std call in a jail is confined by the kernel, the reference's list of what a jail
  covers becomes one sentence, and a jail's lists are no longer checked by the code they bind.
- A body that read a daemon variable its jail does not list now gets `nil`, one that wrote
  outside what the jail binds fails, and a jailed `net` call to a listed name that resolves
  to the loopback is refused by the proxy. These are the point.
- On a host with `bwrap` but no usable user namespaces, a jailed block that spawned nothing,
  a `net` call alone, now fails closed: its child cannot start. CI confines.
- Each jailed scope costs a process and a `bwrap` start, tens of milliseconds, and the
  scope holds a child that a wedged body can keep: the abandon grace, the scope's end and
  `kill_all` each cut it.
- `InProcessJail` stays the default of `Interpreter`, and of a runner that never asked for
  process jails: it is the host for the engine's and the system crate's unit tests, whose
  executable is no afkd. The daemon's runners, the plugin triggers' hooks and a script's turn
  process jails on.

---

> **Amendment (2026-11-28) — a jail inside a jail nests out of process.** A `jailed` block
> that runs inside a jail child starts a nested `afkd jail-eval` of its own, under the stack
> composed from the outer one: the child's interpreter carries a `ProcessJail` whose server
> relays what the inner child asks for through the outer child's channel proxies. Trace
> events, lane requests, cgroup leaves and plugin calls and scopes therefore reach the daemon,
> each level one deeper, and the daemon narrows the stack of a call that has grown by pushed
> levels before it runs it. The inner jail only narrows: what its child, its plugin calls and
> its spawns may do is the meet of every level above it, so a path the outer jail binds and
> the inner does not is unreadable inside the inner one. §2's rule that a child never
> outlives its scope holds at each level: an abandon or a kill of the outer child's group
> takes the inner child with it, as the pid namespace takes every process under it.

> **Amendment (2026-12-05) — a nested jail on a host that refuses nesting says so.** A jail
> inside a jail whose narrower stack gets its own `bwrap` fails to start on a host that refuses
> a namespace inside another (§2: Ubuntu's `bwrap` profile). `bwrap` writes its refusal to its
> stderr and exits 1, and the scope used to fail with only `the jail's process ended: exit
> status: 1`. Three things change. The first two are for the host of a jail inside a jail
> only (the one `afkd jail-eval` builds); the daemon's own jail host is as §2 says for them.
> The third holds for every host whose server can ask it, the daemon's own included.
>
> - **Stderr is piped and forwarded there.** §2's "stderr is the daemon's" holds for the
>   daemon's host. The nested host pipes its child's stderr, a detached thread writes each
>   chunk to its own stderr, so the daemon's log is unchanged, and keeps the last 8 KiB. The
>   thread is never joined, so a descendant that holds the pipe open cannot hold the serve.
> - **The refusal is explained.** When the child ends before it is done and the tail holds
>   `bwrap`'s namespace refusal, the scope fails with an explanation followed by `bwrap`'s
>   own line, and not `the jail's process ended: <status>`: the host refuses a namespace
>   inside another, so a jail inside a jail cannot start here unless it grants all its outer
>   jail does (§2, a spawn with the jail's own policy). On Ubuntu it names
>   `kernel.apparmor_restrict_unprivileged_userns` and the `bwrap-userns-restrict` profile,
>   which refuse it. Any other end keeps the status text.
> - **A child that ends before the Start frame is sent gives the host's reason.** A child
>   that exits at once makes the send fail; the scope then fails with the reason the host
>   gives for its process ending, the explanation above (nested host) or `the jail's
>   process ended: <status>` (any host), and not `the jail cannot be started: <why>`. This
>   applies to every host whose server has an `ended` to ask, so on the daemon's own host a
>   child that exits at once now fails with `the jail's process ended: <status>`. It refines
>   §2's `the jail cannot be started` wording ("A jail with no backend fails its whole block
>   closed") for a child that started and then died: that wording stays for a jail whose
>   child could not be started at all, and for a server with no process of its own to ask.

> **Amendment (2026-12-29) — a plugin's child has its executable, and not the body's own
> variables.** §3's third exception has the daemon start a plugin's child under the jail's
> stack, which binds only what the jail's lists name, so a jail that did not name afkd's plugin
> folder could not start the program.
>
> - **The executable is bound.** A child for one call, a scope's child and a plugin worker get
>   their own executable read-only, beside their state directory read-write. Nothing else of
>   the plugin's folder is bound: a plugin that reads files beside its program needs the jail
>   to name the folder.
> - **A variable the body chose stays refused.** An `env.vars` inside the block reaches such a
>   child only where the jail's `env` lists its name or the run already sets that name around
>   the block. A `$` line and an agent are started by the jail's own process, but the daemon
>   raises a plugin child's jail from outside it: `afkd jail-net` and `bwrap` run with the
>   child's environment, so a name such as `LD_PRELOAD` would load the body's code into a
>   process no jail holds. Passing the values with `bwrap --setenv` would put them in an argv,
>   which [ADR-0085](0085-sandbox-environment.md) §5 rejects, and a deny list of loader
>   variables would miss names.

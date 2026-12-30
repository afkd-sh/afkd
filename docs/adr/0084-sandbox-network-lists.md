# ADR-0084 — A sandbox's network is a list of the hosts and ports it reaches

Status: accepted; **implemented**, 2026-11-13; amended 2026-11-27 (§4: a listed
jail started with `--nest` lets a spawn nest under it).

Scope: replaces [ADR-0008](0008-agent-isolation.md)'s coarse network modes (§4: `none`,
`loopback`, `host`) and builds the per-host allow-list that its §11 deferred. It amends
[ADR-0011](0011-sandbox-composition.md)'s network axis (§4.1): the meet is now every
level's list rather than the narrower mode. The filesystem, the pid namespace and the
memory ceilings are unchanged. Per [ADR-0069](0069-no-backward-compat-before-1.0.md),
nothing converts a config that writes the old words: the checker refuses them, each with
a hint.

---

## 1. Context

`network host` was the only mode an agent could work in: coding agents reach their
vendor's API, a forge, a registry. It also reached everything else on the machine and the
internet, which is the exfiltration path the sandbox exists to close. `off` and `loopback`
gave the sandbox a network namespace of its own, so it could not reach the machine's own
services either, such as a database on `localhost:5432` a test suite needs.

## 2. Decision — `network` lists `name:port` entries

```afk
repo_jail :: sandbox {
  network "api.anthropic.com:443", "github.com:22", "*.crates.io:443", "localhost:5432"
}
```

- An entry is a host name, `*` for every name, `*.name` for every name with one or more
  labels in front of `name`, an IP address (IPv6 in brackets), or `localhost`; then a
  port, 1 to 65535, and `*` only in `localhost:*`. The language owns the grammar
  (`afkd_lang::parse_network_entry`), so the checker, the meet, the launcher and the
  `net` calls' client read entries one way.
- A sandbox reaches only what its list names, connecting or listening. `network []`, and
  a sandbox that sets no network, reach nothing, the machine's loopback included.
- A sandbox has **no network of its own**. Its `localhost` is the machine's, reached only
  by a `localhost` entry or one that writes the `.localhost` name asked for, never by `*`, connecting to the machine's service or listening on the
  loopback, never on `0.0.0.0`.
- A name is reached only at that name, through a proxy afkd runs (§5). An IP-address entry
  is reached at that address directly. No UDP leaves.
- Composition (ADR-0011): a connection must be named by every list in the stack; a level
  that sets no network inherits.

## 3. Decision — the walls: Landlock and a seccomp filter

`bwrap` keeps the filesystem and the pid namespace; the network is walled by afkd itself,
by `afkd sandbox-net`, which the confiner puts in front of `bwrap`, so the walls cover the
whole confined tree and never afkd's own supervisor and proxy.

- **Landlock** (ABI 6, Linux 6.12): its TCP port rules, a superset of the ports the
  supervisor may allow, and its scope that refuses an abstract Unix socket made outside
  the sandbox, since the abstract namespace is the machine's once the sandbox shares its
  network.
- **A seccomp filter**: `socket` allows Unix and netlink, and TCP only under a list (no
  UDP, raw, SCTP or MPTCP); `sendto`/`sendmsg` with `MSG_FASTOPEN`, which connects past
  `connect`, and io_uring, whose operations no filter sees, are refused; a foreign
  architecture is killed, x32 refused. Under a list, `connect`, `bind` and `listen` stop
  and go to the supervisor.

Landlock alone was rejected: it filters by port, so a port opened for the proxy or for
`localhost:5432` would be open to every address on the internet.

## 4. Decision — the supervisor makes the calls itself

A classic BPF filter cannot read the address behind `connect`'s pointer, so a seccomp
*user notification* supervisor in the launcher checks each call. It never answers
"continue": a thread of the process could swap the address, or the fd table, between the
check and the kernel's own call. Instead it takes a duplicate of the process's socket
(`pidfd_getfd`), checks its own copy of the address and makes the call on the duplicate,
then answers with the result. A Unix path is resolved inside the process's own root
(`openat2` with `RESOLVE_IN_ROOT` from `/proc/<tid>/root`), so it reaches only what the
sandbox's filesystem view shows; the peer of such a connection sees the supervisor's
credentials, and a bound socket takes its umask. A refused call fails with `EACCES` and
one line on the step's stderr, so a missing entry shows in the run's log.

The kernel allows one notification listener in a process's filter chain. A sandbox with a
list therefore cannot start inside another sandbox with one (an afkd running inside a
sandbox), and fails closed saying so; nor inside an empty network, whose filter refuses its
proxy. Registering an inner list with the outer supervisor was considered and left for a
need: it puts a second protocol into the security core for a case only afkd's own test
suite hits. *(Reversed 2026-11-27, below, for a launcher started with `--nest`.)*

> **Amendment (2026-11-27) — a listed jail started with `--nest` lets its confined child
> nest spawns under it.** The need arrived: a confined child that is itself afkd, and spawns
> a sandbox of its own. The refusal above stands, word for word, for every launcher that
> finds no control socket; `--nest` is the opt-in that gives its child one.
>
> - **The control socket.** `afkd jail-net --nest --list … -- PROG` makes a socketpair and
>   hands its child the child end, inherited by fd without close-on-exec. The fd's number is in
>   `AFKD_JAIL_NET_CONTROL`, and the child's own network, `Network::to_args` joined by
>   spaces, in `AFKD_JAIL_NET`. A launcher with a list that finds `AFKD_JAIL_NET_CONTROL`
>   binds no proxy and raises no filter, which the kernel would refuse it. It registers
>   instead, then execs its program, bwrap, as the process it registered. `--nest` on a
>   launcher that is itself nested does nothing: the outermost control socket serves every
>   depth. Inheriting the fd into a `network []` jail grants nothing, since that jail's filter
>   refuses TCP.
> - **The registration.** The registrant makes a fresh socketpair and sends one end over the
>   control socket, so a reply reaches the process that asked and no other reads it. On its
>   own end it sends its pidfd, then a four-byte big-endian length and its network
>   arguments joined by newlines, and reads one line, `ok <port>` or `refused <why>`. The
>   launcher takes the pid from the pidfd and requires it to equal the peer's `SO_PEERCRED`
>   pid, so a process nests only itself, and only a process inside the jail's tree. A
>   second registration of a pid, and one past the cap, are refused.
> - **The meet.** The nest's network is the lists of the nest the registrant stands in now,
>   followed by its own, so a nested list can only narrow. It has a proxy port of its own, on
>   `127.0.0.1`, with its own admission of the connections the supervisor made to it, and
>   the registrant's program gets the proxy variables for that port. The supervisor decides
>   each call by the deepest registered root among the calling thread's ancestors, found by
>   walking `PPid` through `/proc` up to the launcher's child, and a failed read answers
>   `ESRCH`. Every connect is the supervisor's own, outside the confined Landlock domain, so
>   a nest's new port needs no Landlock rule.
> - **The bounds.** At most 64 nests, a request of at most 64 KiB, and 2 s for the whole of
>   a registration, which the launcher takes serially. What a hostile child makes the launcher
>   hold is what those three allow.
> - **When a nest ends.** A watch on each root's pidfd drops the nest and closes its proxy
>   when the root exits. The program a nested launcher runs is bwrap with
>   `--unshare-pid` and `--die-with-parent`, so the root's death ends the namespace's pid 1
>   and with it every process of the nest, before the nest is dropped; an orphan inside the
>   namespace reparents to that pid 1, so the walk stays inside the nest. A pid reused in the
>   window before the watch drops the nest only narrows.
> - **The confiner.** A `BwrapConfiner` built `with_jail_net` learns the jail's own network
>   from the two variables. A spawn whose composed network equals it gets bwrap alone, under
>   the filter the jail already holds, and its plan's environment carries the two jail
>   variables and the proxy ones, which the chokepoint would otherwise clear. A spawn with a
>   narrower list gets the ordinary `afkd jail-net --list … -- bwrap …` plan, whose
>   environment carries the two jail variables. A spawn that reaches nothing keeps its
>   plan, with no environment. The daemon emits `--nest` for the jail children it starts
>   ([ADR-0086](0086-a-jail-confines-its-whole-block.md)): their plan comes from
>   `Confiner::confine_jail_child`, which puts `--nest` right after `jail-net`.

## 5. Decision — names go through a proxy outside the sandbox

The launcher serves an HTTP/1.1 proxy on `127.0.0.1` for each sandbox with a list:
`CONNECT host:port`, and plain HTTP in absolute form, forwarded with `Connection: close`
so a second request cannot reach another host. It checks the name against the lists,
resolves it itself and dials it, and refuses a name that resolves to the loopback (a
`.localhost` name is the loopback by definition, RFC 6761). It serves only the
connections its own supervisor made: the supervisor notes the source address and port of
each connection to the proxy it makes, an IPv4-mapped address as its IPv4 form, and the
proxy turns any other away, so another process, another sandbox included, cannot use its
names, and no client has to send credentials, which npm does not. The child gets it in
`HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY` and their lowercase forms, `NO_PROXY` naming the
loopback, `NODE_USE_ENV_PROXY=1`, and, unless set, `GIT_SSH_COMMAND` with a `ProxyCommand`
of `afkd sandbox-connect %h %p`, the afkd binary bound read-only into the sandbox. Under
`--nest` (§4) it also gets `AFKD_JAIL_NET_CONTROL` and `AFKD_JAIL_NET`.

A network namespace with relays was rejected: its `localhost` would not be the machine's,
in both directions, and `localhost:*` could not be relayed.

## 6. Decision — afkd's own requests

A `net` call is afkd's own, sent from the daemon, so it checks the URL's host and port
against the same lists before anything is sent, and each redirect before it follows it,
which holds when the daemon sends through a proxy of its own.

## 7. Consequences

- Every sandbox needs Linux 6.12; one with a list also seccomp notifications and a pidfd
  for one thread (6.9). The launcher checks before anything runs and fails closed with what
  is missing; `afkd sandbox-net --check` says it on its own.
- A tool that ignores the proxy variables cannot reach a name. The stderr line names what
  it tried.
- A sandbox's network is configuration a run's needs drive: a host nobody listed is
  refused until it is added.

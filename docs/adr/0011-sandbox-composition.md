# ADR-0011 — Sandbox composition: every attachment is a ceiling

Status: accepted; **implemented**. This ADR fixes the composition model, the per-axis
lattice, and the crate seam that owns the meet. This was a **design-only** record at
authoring — the ADR came first, the implementation later — the phased §10 rollout
landed, and the widening check it specifies is `ConfigWarning::SandboxWidening`. The network axis
(§4.1) is amended by [ADR-0084](0084-sandbox-network-lists.md): it meets every level's list
of `name:port` entries rather than the narrower of three modes. [ADR-0085](0085-sandbox-environment.md)
adds the environment axis §4.4 and §10 deferred. The working directory is no longer structural:
the 2026-12-17 amendment under §4.3 binds it only as the composed grant reaches it.

Scope: defines how the sandbox attachments of ADR-0008 **compose** when more than one
applies to a spawn. It **supersedes** ADR-0008's "override, not compose" rule (§8) and
**amends** its threat-model conclusion (§1), its `enforcement` decision (§5), and its
backend/crate placement (§6/§9). It consumes ADR-0007's call-site override blocks and
ADR-0006's provider pattern; it changes neither. It interprets no new DSL surface — the
vocabulary is ADR-0008's (`network`, `read_only`, `read_write`).

This ADR revises a previously-accepted ADR. Where the two conflict, **0011 wins** and the
superseded text in 0008 is marked below (§9).

---

## 1. Context — why compose, and what override lacked

ADR-0008 §8 decided that a sandbox attached at an inner scope **replaces** the outer one
whole ("nearest wins"), and justified it from the §1 threat model: the sandbox protects
against *the agent*, not the *author*; the author controls every level, so a looser inner
policy is the author's deliberate choice, not an escalation. **That reasoning is correct
and this ADR does not dispute it.** Override is *safe*.

But "safe" is not the only property a confinement boundary should have. Override makes the
service-level sandbox a mere **default** — any nested `run_cmd "x" { sandbox loose }` silently
escapes it. That costs the author the one property a ceiling is *for*:

> **Local reasoning.** Looking at a service's sandbox, the author cannot conclude anything
> about what the steps inside can reach — an inner attachment may have widened it. The
> ceiling is not a ceiling; it is a suggestion overridable out of sight.

The model this ADR is for is the opposite: **the service sandbox is an
upper bound on privilege for everything that runs inside it; nesting can only ratchet
*down*, never widen.** This is the classic least-privilege/capability posture — nested
scopes drop privileges, they cannot regain them. With a trusted author the *value* is not
"stops an attacker" (override already does, per §1) but:

- **Local reasoning** — a service ceiling is a real invariant: nothing inside exceeds it.
- **No accidental escape** — a careless or generated inner step cannot silently punch out
  of the service jail; the jail holds by construction.

So 0011 flips the default from **override** to **compose**, and narrows what "override" even
means (§3). The §1 threat model is unchanged; only its §8 *conclusion* changes.

---

## 2. Decision — the invariant

> **Every sandbox attachment is a ceiling for everything nested inside it. The effective
> policy at a spawn is the _meet_ (most-restrictive composition) of every attachment in its
> containment chain. Composition can only restrict; it never widens.**

Walking the containment chain `service → agent → call-site`:

- **service** sandbox — the outermost ceiling; everything composes under it.
- **agent** sandbox — composes *under* the service ceiling. A call-site may **override** the
  agent's *own* contribution (§3), but the service ceiling still composes on top, so the
  result can never exceed it.
- **run_cmd / call-site** sandbox — same rule. `run_cmd` has no reusable definition behind
  it, so its step-level sandbox simply composes under the service ceiling.

Two edges fall out and are part of the spec:

- **No sandbox at a level** → that level contributes ⊤ (no constraint); the meet is over the
  levels that *do* attach one.
- **No sandbox anywhere in the chain** → unsandboxed (the deliberate default, ADR-0008 §8).
  For an agent call this is no longer the default: unconfined is chosen in the config,
  `jail unconfined` or `jailed unconfined { … }`, and a call no jail covers is a load error
  (reference §8.2).

Because the meet (§4) is **commutative and associative**, "meet down the chain" is
well-defined at any nesting depth and **independent of chain order**. Order is therefore
irrelevant to the *composed result*; it matters only for the override *slot-fill* of §3.

> **Amendment (2026-11-27) — a jail confines everything in its block, not only the spawns
> in it ([ADR-0086](0086-a-jail-confines-its-whole-block.md)).** §2's meet decided the policy
> of each spawn, and until now the daemon applied it to those spawns alone: a `jailed` block's
> `fs.write_file`, `net` call or `os.which` ran in the daemon's own process, outside the
> jail's reach. The body of a `jailed` block, and every slot of a service with a `jail`
> setting, now runs in a child `afkd jail-eval` process that the daemon starts through the
> spawn chokepoint under the scope's composed stack. The kernel therefore confines every std
> call in the block, and the invariant reads over the whole block: nothing inside a jail, a
> spawn or not, exceeds the meet of its chain.
>
> - **§6/§7, the chokepoint.** `afkd-system` still calls `compose` at the one chokepoint, now
>   for one more spawn: the jail child, whose plan is `Confiner::confine_jail_child` (the plan
>   of `confine`, with `--nest` for a listed network, [ADR-0084](0084-sandbox-network-lists.md)
>   §4). The stack travels into the child in the context it is sent, so each spawn it makes
>   composes the whole chain again, in its own process, through the same `compose` and the same
>   confiner. A jail with no backend fails its whole block closed, before the first statement
>   runs, as §5 requires of every spawn.
> - **What is not enforced by the kernel.** The memory and swap ceilings stay per spawn: the
>   child itself holds the default ceiling, and each spawn it makes asks the daemon for a cgroup
>   leaf, which a request can only lower to the jail's own (the 2026-10-24 amendment). A plugin's
>   child is started by the daemon, which holds it, under the stack of the jail that called it.
> - **Supersedes the 2026-11-26 amendment's last sentence.** `os.hostname()` no longer reads the
>   daemon's host from inside a jail: the block runs in the jail's UTS namespace, so it gives
>   `afkd-jail`, as `hostname` does. Outside a jail it still reads the host's.

---

## 3. Decision — override and compose are different operations, in different layers

"Compose" and "override" are not two keywords. There is **no `override` keyword**. They are
two distinct operations that happen to both involve sandboxes:

| | Operation | What it does | Layer |
|---|---|---|---|
| **Compose** | stack *reduction* | meet of the attachments in the containment chain (§2) | `afkd-sandbox` (key-aware, §6) |
| **Override** | stack *assembly* | choose *which* sandbox a definition contributes — the ADR-0007 call-site block swaps an agent's own declared sandbox | wiring + runner (key-blind, §6) |

**Override** is ADR-0007's existing call-site override block, where `sandbox` is one more
override key (`AGENT_OVERRIDE_KEYS += "sandbox"`, exactly as ADR-0008 §8 already planned).
`run_agent coder { sandbox X }` makes the agent contribute `X` instead of its declared
sandbox **for that call** — but `X` is then composed under the parent ceiling like anything
else. Override changes a *definition's own* slot; it never removes a ceiling above it.

The separation is the point: **override picks the opaque tree for a slot (no key
interpretation needed); compose meets the assembled stack (all key interpretation).**
Neither operation knows about the other.

### Worked examples (the DSL)

```
sandbox repo-full  { read_write "/repo"; network host }   # rw repo + network
sandbox repo-nonet { read_write "/repo"; network none }   # rw repo, no network

agent coder {
  sandbox repo-nonet            # the agent's OWN default — normally offline
  worker claude { … }
}

service ci {
  root "/repo"
  sandbox repo-full             # the PARENT ceiling for everything in this service
  trigger …
  steps {

    # (1) COMPOSE — coder's own no-network default composes under the ceiling.
    run_agent coder { prompt "review the diff offline" }
    #   repo-full ⊓ repo-nonet  →  network min(host, none) = none
    #   effective: rw repo, NO network  (the agent's tighter default wins)

    # (2) OVERRIDE — this call needs network, so swap coder's own sandbox.
    run_agent coder { sandbox repo-full; prompt "npm install then build" }
    #   slot-fill: coder contributes repo-full (overriding repo-nonet) for THIS call
    #   repo-full ⊓ repo-full   →  network min(host, host) = host
    #   effective: rw repo, network ON  — but ONLY because the ceiling permits it.
    #
    #   If the service ceiling were repo-nonet instead:
    #     repo-nonet ⊓ repo-full  →  network min(none, host) = none
    #   the override is clamped by the ceiling — it cannot widen past the service.
  }
}
```

A consequence to state plainly, because it shapes how authors write policies:

> The service ceiling must be the **loosest** privilege any step needs; steps tighten *down*
> from it. You express "tight default + one loose exception" as "loose ceiling + tighten most
> steps," never the reverse. The maximum privilege is always declared at the top, visible,
> and nothing nested can exceed it.

---

## 4. Decision — the axes and their meets

A policy is a set of **independent axes**, each with a "less privilege" order. The meet is
**per-axis**. For each axis, a level is either **set** (it stated the axis) or **unset** (it
did not). The composition rule is uniform and order-independent:

1. **Per axis, the meet ignores _unset_ levels** (unset = ⊤ = "no opinion"; meeting with it
   changes nothing). This is what makes a level silent on an axis *inherit* the outer value
   rather than clobber it.
2. **After the meet, an axis still unset by _every_ level takes its _secure default_** — the
   most-restrictive value. This is ADR-0008 §4's deny-by-default, generalized: a sandbox you
   declare but leave silent on an axis is *sealed* on that axis, not opened.

Both steps are order-independent (the meet is commutative; "set by no level" and the final
default do not depend on order), so §2's order-independence holds.

The axes (ADR-0008 §4; `enforcement` is removed by §5):

### 4.1 `network` — a total-order chain

Privilege order `none < loopback < host`; meet = **min**; secure default (unset everywhere)
= `none`.

| parent | child | composed |
|---|---|---|
| `host` | `none` | `none` |
| `loopback` | `host` | `loopback` (child cannot escalate) |
| `host` | *(unset)* | `host` (inherit) |
| *(unset)* | *(unset)* | `none` (secure default) |

Unlike §4.2's fs grants, `network` is a **single mode per level**, not a declaration
list: a level that writes `network` twice is a load error naming both lines, not an
override and not a silently-kept first line. Within a level there is no meet to take —
the operator must say which mode they meant; escalation is only ever refused *across*
levels, by the table above.

### 4.2 Filesystem — model A, complete-policy meet

Each policy resolves to a per-path mode in `none < read_only < read_write` (`none` =
invisible). **Within one policy**, the most-specific declared prefix wins (`read_write "/a"`
then `read_only "/a/b"` ⇒ `/a/b` is ro). **Across levels**, the composed access at every path
is the **pointwise meet** (the lesser mode). The axis is **set** for a level iff that level
declared ≥1 `read_only`/`read_write` line.

A level's declarations may be written on **several lines** of the same key, and they
fold in source order: `read_write "/a"` then `read_write "/b"` is exactly
`read_write "/a" "/b"`. This is the general settings-tree rule for a list-valued key
(see `docs/configuration.md`), not a sandbox special case — it is what makes the
common two-line shape (a working tree, then `read_write "@{run:scratch_dir}"`) grant
both paths.

```
parent: read_write "/a"          child: read_write "/a/b"
→ /a/b: min(rw, rw) = rw ;  /a: min(rw, none) = none      ⇒ only /a/b, rw   (narrow to subtree)

parent: read_only  "/a"          child: read_write "/a"
→ /a: min(ro, rw) = ro                                    ⇒ child cannot upgrade ro→rw

parent: read_write "/a"          child: (no fs lines, fs UNSET)
→ child inherits; composed fs = parent's {/a: rw}         ⇒ silence inherits, no clobber

parent: read_write "/a"          child: read_write "/b"   (disjoint, fs SET)
→ /a: none ; /b: none                                     ⇒ both gone (accepted footgun)
```

**Model A is deliberate** (chosen over a restriction-delta model): a level that states *any* fs line owns its **complete** fs grant
and is met whole — to preserve-and-narrow, restate the grant then narrow
(`read_write "/a"; read_only "/a/log"`). The disjoint→empty case is the intended consequence
of "you can only restrict, never expand." A level **silent** on fs is *unset* and inherits
(rule 4.1), so adding a step that only tweaks `network` does **not** nuke the inherited fs.

Secure default (fs unset by every level, but a sandbox is present): **only the structural
dirs (§4.3) are visible** — ADR-0008 §4 deny-by-default exactly. *(Superseded 2026-12-17,
§4.3: the working dir is not among them; it is an empty unwritable dir.)*

Expansion attempts need **no validate-time rejection**: the meet clamps them
(`min(ro, rw) = ro`, `min(none, rw) = none`). Monotonicity is a *theorem of the meet*, not a
checked invariant — which is precisely why the law belongs in one place (§6) and the core
needs no lattice.

### 4.3 The worktree and granted dirs are always read-write

*(Superseded 2026-12-17 for the working directory: see the amendment below. Only the
`granted_dirs` stay forced.)* The spawn's working directory and `granted_dirs` (ADR-0008 §4
`SpawnDirs`) are **always
visible and read-write**, at every level, never narrowable by composition. A step that
cannot write where it runs is broken; the sandbox bounds what a step reaches *around* itself,
not the ground it stands on. Mechanically: after computing the composed fs meet, **force the
structural dirs to `read_write`**, overriding whatever the meet produced for those paths.
They are never nameable in the DSL, so there is no surface to downgrade them and none is
added.

> **Amendment (2026-07-21) — the per-run scratch dir becomes nameable, additively.**
> The per-run scratch dir (`$AFKD_SCRATCH_DIR`, one `granted_dir` under ADR-0008 §4) may
> now be **named explicitly** in a policy as `read_write "@{env:AFKD_SCRATCH_DIR}"`. The
> reference is **late-bound**: unlike an ordinary `@{env:NAME}` (resolved at config load
> against the daemon's own environment, ADR-0056), a run-injected var
> (`AFKD_SCRATCH_DIR`, `AFKD_INSTANCE`, `AFKD_INSTANCE_COUNT`) is set only in the *child*
> env at spawn, so the config const pass leaves the reference **literal** and the
> **composer resolves it against the run's child env after the fs meet, before the
> structural forcing**. `validate` tolerates the deferred literal (it is not measured as a
> relative path) and `afkd validate` warns when a sandbox omits it.
>
> **This amendment landed additively**, in two commits sequenced across a deploy boundary
> per ADR-0072: first the late-bind mechanism with the auto-bind kept (so no config broke
> and naming was optional), then the removal below, for once every sandbox config names the
> scratch dir.
>
> **Amendment (2026-07-21, follow-up) — the scratch auto-bind is removed.** The per-run
> scratch dir is **no longer a structural dir**: no caller pushes it into `granted_dirs`
> (neither the `run_cmd`/detached path nor the worker path), so a sandbox reaches it
> **only** by naming it `read_write "@{env:AFKD_SCRATCH_DIR}"`. An unnamed scratch dir is
> unreachable exactly like any other path the policy never mentioned — the one dir that
> was both structural and nameable stops being an exception. `working_dir` and a worktree
> body's backing store remain structural and force-`read_write` (the forcing above is
> path-blind; it simply no longer sees scratch). *(Superseded 2026-12-17 for `working_dir`:
> it is no longer forced; the backing store still is.)*
>
> **Failure shape: run time, not load time.** A step under a scratch-less sandbox that
> writes there gets the kernel's `ENOENT`/`EACCES`; there is no new refusal. afkd cannot
> know statically whether a step touches scratch (a `run_cmd` body is opaque shell), and a
> tight sandbox around steps that never do is legitimate — so `SandboxOmitsScratch` stays
> a **non-fatal** `afkd validate` warning, reworded from "it is auto-bound today" to say
> the writes will fail.

> **Superseded (2026-10-31):** three passages above and below describe the v1 language,
> where a policy wrote its own scratch path and could leave it out: the additive
> amendment's "`afkd validate` warns when a sandbox omits it", the removal above with its
> failure shape, and, in the 2026-07-23 `--add-dir` paragraph, the confined agent under a
> scratch-less policy that "the warning names". Loading a config binds the scratch dir
> into every sandbox through a run reference (the 2026-10-31 amendment below), so no
> config a user can write builds a scratch-less sandbox, and `SandboxOmitsScratch` is gone.
> What stays true: the composer pushes no scratch dir into `granted_dirs` and forces none
> read-write, so scratch reaches a spawn only as a policy path; and `--add-dir` is still
> built from `add_dir_paths`, not the bind set.

> **Amendment (2026-07-21, follow-up) — the late bind is no longer sandbox-only.** The
> deferral above is scoped by variable **name**, not by position, so a run-injected
> reference validates anywhere; it now also *resolves* anywhere. Every construct that
> carries the literal to run time late-binds it through one shared primitive
> (`afkd_config::late_bind_run_env`): the interpreter binds a step's value operands at
> dispatch (fs-verb paths, `run_cmd`, `run_agent` `prompt`/`prompt_file`, `in_env` values,
> `if` guards), the runner binds `work_dir` and the service `env` baseline at per-fire
> context construction, and the composer binds policy paths here. §4.3 therefore describes
> the composer's share of a general rule, not the only place it holds.
>
> **Amendment (2026-07-23) — the spelling is `@{run:scratch_dir}`, not `@{env:…}`.** The
> lazy `@{env:…}` was reversed (ADR-0056 restored): `@{env:NAME}` is single-layer,
> load-time again, with no name exempt. The deferral moved to the **run-context** namespace
> `@{run:KEY}` (ADR-0064 as amended): a policy names the scratch dir
> `read_write "@{run:scratch_dir}"` (or its leaf, `@{run:name}`). The mechanism is
> unchanged — the const pass leaves `@{run:…}` literal (`Reserved`), and the composer
> late-binds it after the fs meet, before the structural forcing — but it binds against the
> fire's **`RunContext`** (`run_context_map`, keyed by context key), carried on `SpawnDirs`
> as `context` rather than the child `env`. That is what makes an `env { AFKD_SCRATCH_DIR
> "…" }` binding structurally unable to move the sandbox boundary: the resolver reads
> `ctx.scratch_dir`, never a child-env value. The shared primitive is now
> `afkd_config::bind_run_context`; an illegal `@{run:KEY}` is a load-time
> `IllegalRunRef` fault (a config value naming a nonexistent run key), not a literal
> reaching the meet.
>
> **`--add-dir` stays automatic, decoupled from the bind.** A provider's agent-reachability
> flag is built from `WorkerTask::add_dir_paths()` (scratch first, then `granted_dirs`),
> **not** from the bind set: it must also hold on the overwhelmingly common *unconfined*
> run, which consults no policy at all, and scratch is where the task artifacts and staged
> skills live (ADR-0062 amendment). The consequence is accepted deliberately: a confined
> agent under a scratch-less policy is handed `--add-dir <scratch>` for a path absent from
> its namespace. That configuration is the misconfiguration the warning names; the
> alternative would drag the sandbox algebra into a vendor crate and break scratch
> reachability for every unconfined run.

> **Amendment (2026-10-25) — the bind comes before the meet.** The composer binds each
> level's `@{run:KEY}` paths against the `RunContext` when it lifts the level, and takes
> the fs meet over concrete paths only — not, as the amendments above say, after the meet.
> The meet compares paths component-wise, so a literal `@{run:scratch_dir}` was never
> under a concrete prefix nor a concrete path under it: a parent `read_write
> "/var/lib/afkd/runs"` around a child `read_write "@{run:scratch_dir}"` dropped the
> scratch dir, and so did a parent naming `@{run:scratch_dir}` around a child naming the
> same dir by its value. It only ever narrowed, and no config a user can write reaches
> it: loading puts the same `@{run:scratch_dir}` into every level (the 2026-10-31
> amendment below), and a literal met by the same literal survives. Binding first keeps
> the composition right for any level that carries a run reference, whatever the other
> levels name; for a config written today it changes nothing. A missing key still fails
> closed at line 0; the offline `validate` still leaves the reference literal. Inside one
> level, a run path and a literal that bind to the same dir resolve as two literal
> spellings do: read-write wins.

> **Amendment (2026-10-31) — loading binds scratch into every sandbox.** The language
> manual's §10.1 binds the run's scratch directory read-write in every sandbox, never
> listed, and loading keeps that promise through a run reference. Setting text cannot
> write one: text holding `@{run:` is a load error. A sandbox that lists
> `run.scratch_dir` in `read_write` or `read_only` draws a warning that the scratch dir is
> bound automatically, and the listed item is dropped. Either way, lowering then appends
> `@{run:scratch_dir}` to each declared sandbox's `read_write`, or adds that entry when
> none is written. Every level of a composed stack therefore carries it, a service's
> `sandbox` and a `with sandbox(…)` block alike, and the composer binds it with the rest of
> that level's paths before the meet. The composer itself adds no scratch path: a
> hand-built `SandboxStack` without the reference, as the live and argv tests build, leaves
> scratch unreachable, but a loaded config cannot build one. So the scratch-less confined
> agent of the 2026-07-23 paragraph no longer comes from a loaded config; `--add-dir`
> itself stays automatic, built from `add_dir_paths` for the unconfined run.

> **Amendment (2026-11-24) — the scratch bind does not set the fs axis.** §4.2's rule,
> "the axis is set for a level iff that level declared ≥1 `read_only`/`read_write` line",
> now reads: set iff the level names a path other than the `@{run:scratch_dir}` lowering
> adds. A level whose only path is that bind inherits the fs grant, as a level silent on
> fs does; with no level naming a path, the grant is the bound scratch dir. This refines
> the 2026-10-31 amendment: every level still carries the bind and the composer still
> binds it, a missing key failing closed, but in a level that names no other path the
> bind does not enter the meet. Without it, an inner `network [ ]` sandbox met the outer
> grant down to the scratch dir alone and lost the outer's `/usr`, `/etc/ssl` and repo, so
> the reference's own nested example could not find `cargo`. A level that names its own
> path beside the bind is met whole, as before.

> **Amendment (2026-12-17) — the working directory is bound only as the grant reaches it.**
> A jail that granted a few dirs under `$HOME` still handed out the whole of it read-write
> when the working dir was `$HOME`, because `compose` forced `working_dir` read-write: a
> `read_only` or absent grant could not narrow it. `compose` no longer forces it. The working
> dir is bound read-write, read-only or not at all, as the composed `fs` reaches it (a key
> that is it or an ancestor of it). When no key reaches it, `compose` sets
> `ResolvedPolicy::hidden_working_dir`, and the backend shows the spawn an empty dir there
> that it makes unwritable (bwrap: `--perms 0555 --dir` then `--chmod 0555`, after every
> bind), so the step still starts in that path, sees only the paths the jail grants under it
> and cannot write there. The `granted_dirs`, the carve-outs and the read-only paths stay
> forced. A `with git.worktree` copy stays read-write because the construct puts the copy's
> path first in the `read_write` of the backing store it stamps on its body, which `compose`
> forces as a granted dir. This supersedes the working-dir sentences of §4.3 above, of the
> 2026-07-21 follow-up amendment, and of the `ResolvedPolicy` and `compose` sketch below.

### 4.4 No other axes in this ADR

`network` + filesystem only. Granular network egress allow-lists, env/secret scrubbing, and
any future axis (ADR-0008 §11/§12) extend the lattice the same way (each gets a "less
privilege" order with a secure default); they are out of scope here.

> **Amended 2026-11-14 — the environment is an axis ([ADR-0085](0085-sandbox-environment.md)).**
> A sandbox's `env` lists the daemon's variables a confined process gets. Its meet is the
> names every level that sets `env` lists, a level that sets none inheriting, and none when
> no level sets it, the secure default; `ResolvedPolicy::env` carries it, and the spawn
> chokepoint, not the confiner, builds the child's environment from it.

> **Amendment (2026-08-29) — the pid namespace is unconditional mechanism, not a fourth
> axis.** Every confined spawn now unshares the **pid namespace** (`bwrap --unshare-pid`,
> emitted in the always-on prefix directly after `--die-with-parent`). It is **not** an
> axis: no DSL key, no mode enum, no meet, no `ResolvedPolicy` field, no opt-out — exactly
> like `--die-with-parent` and the mandatory `/proc`+`/dev`, and independent of both
> `network` and the fs grant. It is the mechanism layer keeping two promises the ADRs
> already make.
>
> **It is what makes "no child outlives the parent" true for a confined run.** ADR-0005's
> forced-shutdown path promises exactly that (`kill_all()` — "`killpg(SIGKILL)` on every
> tracked group so no child outlives the parent"), and it holds only for what afkd tracks.
> `--die-with-parent` cannot extend it downwards either: the
> flag is a single `prctl(PR_SET_PDEATHSIG, SIGKILL)` on the process bwrap execs, and
> PDEATHSIG is **not** inherited across a fork — so anything that process backgrounds,
> daemonizes or `setsid`s reparents to the nearest subreaper and outlives the run. Nor can
> the tracked process group reach it: an escapee that calls `setsid` leaves the group the
> chokepoint signals. With the pid namespace, bwrap's own init is pid 1 inside it and takes
> the PDEATHSIG; when the step's command exits, the monitor exits, pid 1 dies, and the
> kernel tears down **every** process left in the namespace.
>
> **It is also what makes the always-mounted `/proc` genuinely private.** The mechanism
> layer (§6) mounts `--proc /proc` unconditionally so a sandbox is usable, and documented
> it as a **private** instance that therefore does not weaken §4.2's deny-by-default. That
> only holds with the pid namespace: bubblewrap branches on it, and while the namespace is
> shared it **bind-mounts the host's procfs** — so a confined step could enumerate, inspect
> the cmdline of and (as the same uid) signal every process on the box. The unshared
> namespace makes the mount a fresh `proc` listing only the sandbox's own processes, which
> is what the mount was always claimed to be.
>
> **Two costs, both accepted.** (1) Pids inside a sandbox are **namespace-local**, and every
> spawn gets its own namespace — so a pid or process group recorded in one step means
> nothing in another, and the documented `detached` pidfile teardown idiom works only
> **unsandboxed** (a sandboxed detached child still dies with its own step, it simply cannot
> be addressed from a later one). (2) A host permitting `CLONE_NEWUSER`+`CLONE_NEWNS` but
> denying `CLONE_NEWPID` now fails every confined spawn — that is §5 fail-closed with
> bwrap's own diagnostic, not a silent under-confinement, and `bwrap_available()` stays a
> cheap PATH probe rather than growing a second live capability check.

> **Amendment (2026-11-26) — the UTS namespace is unconditional mechanism, not an axis.**
> Every confined spawn also unshares the **UTS namespace** and gives it a fixed hostname
> (`bwrap --unshare-uts --hostname afkd-jail`, emitted in the always-on prefix directly
> after `--unshare-pid`; bubblewrap requires the unshare for `--hostname`). Like the pid
> namespace it is **not** an axis: no DSL key, no meet, no `ResolvedPolicy` field and no
> opt-out, and independent of `network` and the fs grant. A confined step sees its own
> hostname, so `hostname` and `uname -n` print `afkd-jail` and not the host's, and it cannot
> set the host's. `os.hostname()` still reads the daemon's host: afkd evaluates it, not the
> confined process.

> **Amendment (2026-10-24) — `memory` and `swap` are two new axes, enforced by cgroups,
> not by the confiner.** A sandbox may set `memory "8G"` and `swap "1G"`, sizes counted in
> 1024s. Each is a ceiling with the obvious privilege order, a lower ceiling being less
> privilege, so the meet is the **minimum** over the levels that set it, and a level silent
> on one inherits (`ResolvedPolicy::{memory, swap}`, `None` when no level sets it). Neither
> counts toward "a sandbox sets at least one key": a body with only a ceiling would quietly
> deny the filesystem and the network, so it still needs one of the three confinement keys.
>
> **The confiner ignores them.** They are enforced at the spawn chokepoint, which puts each
> tracked child in a cgroup leaf of its own under afkd's delegated tree (ADR-0058) with that
> `memory.max` and `memory.swap.max` (since ADR-0058's amendment of 2026-12-18, a transient
> systemd scope of its own with that `MemoryMax=` and `MemorySwapMax=`). A child with no
> ceiling of its own, unsandboxed ones included, gets the default: 80 % of afkd's own
> limit, or of the machine's RAM and swap. The ceiling is per child, not per run, because a
> `with sandbox(…)` block or a parallel branch can carry a lower one than its run's.
>
> **Fail closed, like the rest of §5, for an explicit ceiling only.** Where afkd cannot
> make cgroups, a spawn whose composed policy sets a ceiling is refused before any
> confinement, and `doctor` says why on that sandbox's row. The default never stops work:
> such a host runs default-capped children uncapped and says so once at start.

---

## 5. Decision — `enforcement` is removed; fail-closed is an invariant

ADR-0008 §5 offered two enforcement levels (`required` default, `best_effort` opt-in). This
ADR **removes `best_effort` entirely.** A sandbox is **enforced or the spawn hard-fails** —
there is no degrade-and-continue.

Rationale: `best_effort` re-introduces the exact false-confidence §5 set out to prevent — you
opt into "maybe confined," and a partially-applied jail reads as a jail. Collapsing to
enforce-or-fail makes the guarantee **binary**, which is what a security boundary must be.

Consequences:

- **`enforcement` leaves the DSL.** It is no longer a policy key; the grammar/vocabulary
  drops it.
- **Fail-closed is a contract invariant of the `Confiner` backend (§7), not a setting.** A
  backend that cannot honor a policy returns `ConfinementError`; the chokepoint fails the
  spawn closed.
- **Enforcement is total, not partial.** The backend honors the *whole* composed policy or
  fails — there is no "network isolated but filesystem skipped."
- **The failure must say _why_.** A well-formed policy this platform cannot honor (no bwrap;
  unsupported OS) is a **launch-time** hard fail whose message names the cause ("requires
  bwrap; not found on PATH"). This is distinct from a **load-time** malformed-policy error
  (§6): the first is mechanism feasibility (backend), the second is policy well-formedness
  (`afkd-sandbox`, offline).
- **Recorded trade-off:** a confined service will **not run at all** where no backend exists
  — no silent unconfined fallback. Correctness over portability, intended (ADR-0008 §11).

The `enforcement` axis therefore **does not participate in composition** — there is nothing
to compose. §4's axes are network + filesystem, full stop.

---

## 6. Decision — composition lives in a vendor-blind policy-algebra crate

This is the separation-of-concerns core. "Most restrictive" interprets intent keys, so it
**cannot** live in `config` or `engine` (both forbidden from interpreting keys, ADR-0008 §3).
ADR-0008 §6 lumped "validate + interpret" into "the backend"; this ADR **splits that** into
two layers, because the composition law is security-critical and must be defined **once**:

| Layer | Knows | Names | Home |
|---|---|---|---|
| **Carriage** | nothing about keys or tools | — | `config` (opaque tree), `engine` (opaque *stack*) |
| **Policy algebra** | intent-key *semantics*: the lattice, the meet, validation | keys (`network`/`read_only`/…), **no tool** | **`afkd-sandbox`** (new) |
| **Mechanism** | how to realize a *composed, validated* policy on a platform | a tool (`bwrap`, …) | `afkd-bwrap`, … (one per backend) |

Why a **new crate** and not `app`: the runtime composition happens at the spawn chokepoint in
`afkd-system`, which is *below* `app`; putting the algebra in `app` would invert the
dependency. The algebra must sit below `system`. It is pure (no I/O), so it is also reusable
by ADR-0010's offline `validate` — which is the second reason it cannot live in a backend.

What each layer does with composition:

- **`engine`** carries an **opaque stack** of attachments (was: one opaque `SandboxPolicy`),
  exactly as it carries `working_dir`. It interprets nothing and names no tool. Stack
  *assembly* is key-blind: wiring seeds the service level; the runner appends the
  agent/call-site levels (with the §3 override slot-fill) — all by moving opaque trees, never
  reading a key.
- **`afkd-sandbox`** owns the canonical `ResolvedPolicy`, the `compose` function (validate
  + meet + structural-dir forcing), and the `Confiner` port that consumes a `ResolvedPolicy`.
  The `Confiner` port **moves here from `engine`**: it now consumes the *interpreted* policy,
  so it belongs with that type, not in the key-blind engine.
- **`afkd-system`** (the chokepoint) calls `afkd-sandbox::compose(stack, dirs)` per spawn,
  then hands the resulting `ResolvedPolicy` to the platform-selected `Confiner`.
- **backends** (`afkd-bwrap`, …) implement `Confiner`: `ResolvedPolicy → LaunchPlan`. They
  contain **no composition logic and no lattice** — they translate an already-composed,
  already-validated policy into their launcher, and reject (fail-closed) only on *mechanism*
  grounds.

Two validation kinds, cleanly split (matching §5's two failure classes):

- **Intent well-formedness** (unknown key, `network bogus`, non-string path) → `afkd-sandbox`,
  **offline**, load/`validate`-time. Shared by every backend and by ADR-0010.
- **Mechanism feasibility** (is bwrap here? can this OS honor it?) → backend, **launch-time**.

---

## 7. Decision — canonical types and contracts (implementation-ready)

```rust
// afkd-engine — opaque carriage only (key-blind, tool-blind).
// Existing `SandboxPolicy` keeps its opaque tree; the `enforcement` field is REMOVED (§5).
pub struct SandboxPolicy { policy: SettingsTree }            // one attachment, opaque

// The containment chain for a spawn, outermost → innermost. Order is for diagnostics
// only; the meet is order-independent (§2). Empty ⇒ unsandboxed.
pub struct SandboxStack(pub Vec<SandboxPolicy>);            // carried like `working_dir`

// `SpawnDirs`, `LaunchPlan`, `ConfinementError` stay in engine as today (OS-free data).
```

```rust
// afkd-sandbox — the vendor-blind policy algebra (NEW crate). Names keys, no tool.
pub enum NetworkMode { None, Loopback, Host }
pub enum FsMode { ReadOnly, ReadWrite }

/// A composed, validated, canonical policy. Deny-by-default is implicit: any path not in
/// `fs` is invisible. `fs` already includes the structural dirs forced to ReadWrite (§4.3).
/// (2026-12-17: the working dir is no longer forced; see `hidden_working_dir`.)
pub struct ResolvedPolicy {
    pub network: NetworkMode,                 // always concrete (secure default None)
    pub fs: Vec<(PathBuf, FsMode)>,           // normalized composed grant
    pub hidden_working_dir: Option<PathBuf>,  // working dir no `fs` key reaches (2026-12-17)
}

/// A policy that failed intent validation (unknown key / bad value). Offline, load-time (§6).
pub struct PolicyError(/* message + source line */);

/// Validate every attachment's intent keys, compute the per-axis meet (§4), force the
/// structural dirs to ReadWrite (§4.3; not the working dir since 2026-12-17).
/// `Ok(None)` ⇒ empty stack ⇒ unsandboxed.
/// Pure; reusable by the runtime chokepoint AND by ADR-0010 `validate`.
pub fn compose(stack: &SandboxStack, dirs: &SpawnDirs)
    -> Result<Option<ResolvedPolicy>, PolicyError>;

/// The OS-free confinement port — MOVED here from engine (§6). Mechanism backends implement
/// it. Fallible: a backend that cannot honor the policy fails the spawn closed (§5). No
/// `enforcement` parameter — fail-closed is the invariant, not a setting.
pub trait Confiner: Send + Sync {
    fn confine(&self, policy: &ResolvedPolicy) -> Result<LaunchPlan, ConfinementError>;
}
```

The chokepoint (`afkd-system`) per spawn: `match compose(stack, dirs)? { None => spawn
unconfined, Some(rp) => apply(confiner.confine(&rp)?) }`.

---

## 8. Crate placement and leak tests

| Concern | Home |
|---|---|
| parse `sandbox` defs/attachments; opaque policy value; name uniqueness | `afkd-config` |
| opaque `SandboxStack` carried to the chokepoint; `SpawnDirs`, `LaunchPlan`, `ConfinementError` | `afkd-engine` |
| `ResolvedPolicy`; `compose` (validate + meet + dir-forcing); the `Confiner` port | **`afkd-sandbox`** (new) |
| `ResolvedPolicy → LaunchPlan` for a platform (shells out) | `afkd-bwrap`, … (one per backend) |
| stack assembly (service seed; runner appends agent/call-site + override slot-fill) | `afkd-app` wiring + the engine runner — **key-blind** |
| platform/backend selection | `afkd-app` wiring |
| reuse `compose` validation for offline checking | `afkd-config`/`validate` path (ADR-0010) |

Two leak tests, both hold by construction:

- **Tool leak** — `rg -i 'bwrap|socat|sandbox-exec'` over `config`, `engine`, **and
  `afkd-sandbox`** returns nothing. Tools appear only in backend crates.
- **Key leak** — `config` and `engine` interpret no intent key (`network`/`read_only`/…);
  only `afkd-sandbox` does. The opaque `SettingsTree`/`SandboxStack` carry; they never read.

---

## 9. Changes to ADR-0008 (explicit)

- **§1 (threat model)** — the model is unchanged; its *conclusion* "Override, not
  intersection, is safe" no longer sets the default. Both are safe; 0011 chooses **compose**
  for the ceiling/local-reasoning property (§1 here). Mark the §1 bullet superseded by
  ADR-0011 §1–2.
- **§5 (enforcement)** — `best_effort` **removed**; fail-closed becomes a backend-contract
  invariant; the `enforcement` key leaves the DSL (ADR-0011 §5).
- **§6 (backends)** — refined: "the backend validates and interprets" splits into the
  `afkd-sandbox` policy algebra (validate + compose, vendor-blind) and the mechanism
  backend (ADR-0011 §6). The `Confiner` port moves engine → `afkd-sandbox`.
- **§8 (override semantics)** — **superseded.** "Composition = override, not compose / nearest
  wins whole" is replaced by ADR-0011 §2 (compose = meet down the chain) and §3 (override =
  ADR-0007 slot-fill of a definition's own sandbox, still under the ceiling). The override
  hierarchy table in §8 is deleted.
- **§9 (crate placement)** — superseded by ADR-0011 §8 (adds `afkd-sandbox`; engine carries
  a stack; the `enforcement` mapping row is removed).
- **§10 (phasing)** — the "override resolution" of v2 now means compose + override slot-fill;
  see ADR-0011 §10.
- **§13 (consequences)** — "Override semantics keep it predictable — nearest policy wins
  whole" is replaced by ADR-0011 §11.

Existing v1.2 code touched when this lands:

- `crates/engine/src/sandbox.rs` — drop `SandboxPolicy::enforcement` (field + `enforcement()`
  accessor + `new` arg); the engine carries a `SandboxStack`; **move** the `Confiner` trait to
  `afkd-sandbox` (and with it the `&ResolvedPolicy` signature). `SpawnDirs`, `LaunchPlan`,
  `ConfinementError` stay.
- `crates/app/src/lib.rs` — drop `ENFORCEMENT_KEY` and its `opt_scalar` lift; `resolve_sandbox`
  becomes **stack assembly** (build the `SandboxStack`, no key reads) rather than producing a
  single policy + enforcement scalar.
- New crate `afkd-sandbox` with the §7 types; `afkd-system` calls `compose` at the
  chokepoint; ADR-0010 `validate` reuses `compose`'s validation.

---

## 10. Phasing

Aligned behind ADR-0008's slices (which already deferred the backend):

- **With ADR-0008 v1 (service-level + bwrap)** — introduce `afkd-sandbox` with
  `ResolvedPolicy` + `compose` + the moved `Confiner`. At runtime the stack is single-element
  (`[service]`), so the meet is a no-op *reduction*, but `compose` still **validates** and
  **forces structural dirs**, and the full per-axis meet (§4) ships and is unit-tested on
  synthetic multi-level stacks. Remove `enforcement` (§5) in the same slice.
- **With ADR-0008 v2 (agent + call-site)** — the runner assembles multi-level stacks with the
  §3 override slot-fill; the already-built meet now runs for real. Additional backends consume
  the *same* `ResolvedPolicy`.
- **Deferred** — additional lattice axes (egress allow-lists, env scrubbing, §4.4). Both
  have since landed: the egress lists as [ADR-0084](0084-sandbox-network-lists.md) and the
  environment as [ADR-0085](0085-sandbox-environment.md) (amended 2026-11-14).

Each slice ends green with an SoC critique confirming the two leak tests (§8) and that the
meet lives only in `afkd-sandbox`.

---

## 11. Consequences

- **A service sandbox is a real ceiling.** Composed ≤ every contributing policy on every axis
  — a *theorem of the meet*, not a checked invariant. Authors get local reasoning: the
  service sandbox bounds everything inside it, with no out-of-sight escape.
- **Override is narrowed to its safe form.** It swaps a *definition's own* sandbox (ADR-0007
  slot-fill) and is always clamped by the parent ceiling; it can loosen an agent up to, never
  past, the service. No `override` keyword exists.
- **The composition law is defined once.** `afkd-sandbox` owns the lattice and the meet;
  backends only translate. No per-backend divergence of a security-critical rule.
- **One binary guarantee, no false confidence.** `best_effort` is gone; a sandbox is enforced
  or the spawn hard-fails with a reason. Cost: confined services do not run where no backend
  exists.
- **The core stays vendor-blind and key-blind.** `config`/`engine` carry opaque trees/stacks;
  only `afkd-sandbox` reads keys; only backends name tools. Both leak tests hold.
- **Cost** — one new crate (`afkd-sandbox`), a stack-shaped engine seam (was a single
  policy), and the `Confiner` port relocation. Bounded, and most of it is pure/testable.

---

## 12. Open questions

- **Stack assembly ownership at v2** — the runner appends the agent/call-site levels; confirm
  the exact split between `app` wiring (service seed) and the engine runner (per-step levels)
  when ADR-0008 v2 is implemented. Both stay key-blind regardless.
- **`ResolvedPolicy.fs` normalization** — the canonical form of a composed prefix-based grant
  (how overlapping subtree bindings are normalized before a backend emits binds) is an
  `afkd-sandbox` implementation detail; the *semantics* (pointwise meet of access functions,
  §4.2) are fixed here.

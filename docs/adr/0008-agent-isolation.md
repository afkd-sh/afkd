# ADR-0008 — Agent/command isolation (sandboxing)

Status: accepted; **implemented**; its network modes (§4) are replaced by
[ADR-0084](0084-sandbox-network-lists.md)'s lists of `name:port` entries, which build §11's
deferred allow-list, and §12's open question on the environment is decided by
[ADR-0085](0085-sandbox-environment.md). This ADR fixes the model and the seams; the §10
slices it deferred have since landed — the OS-free engine port is
`engine::sandbox::{LaunchPlan, Confiner}` and its one backend is `afkd-sandbox`'s
Bubblewrap confiner, both citing this record by section. **Partially superseded by
[ADR-0011](0011-sandbox-composition.md)**, which replaces §8's override semantics with
composition (the meet down the chain), removes the §5 `enforcement` key (fail-closed
becomes an invariant), and refines §6/§9 (a new vendor-blind `afkd-sandbox`
policy-algebra crate owns composition + the `Confiner` port). Where the two conflict,
ADR-0011 wins (see ADR-0011 §9). **§8 further superseded by
[ADR-0015](0015-sandbox-scoping-and-worktree-union.md)**, which replaces per-step
attachment with the `in_sandbox` scoping step (restoring a wrapping scope), removes
the service/agent/call-site sandbox properties, bans relative policy paths, and grants
a worktree's git backing store as a structural read-write union (no VCS axis). Where
§8 and ADR-0015 conflict, ADR-0015 wins.

Scope: a new feature — OS-level confinement of the processes afkd spawns
(workers and shell commands). It introduces a `sandbox` DSL construct, a confinement
seam, platform-selected backend providers, and one prerequisite runtime refactor
(a unified spawn chokepoint). It **consumes** ADR-0007's DSL (settings syntax, the
call-site override blocks, override semantics) and ADR-0006's provider pattern;
it changes neither.

---

## 1. Context — the problem

afkd runs **agentic CLIs** (`claude`, future `codex`/`gemini`) and shell commands
unattended, against real repositories, driven by an LLM. The worker's own
permission model (e.g. Claude's `permission_mode plan/acceptEdits`) limits what the
*agent decides* to do, but nothing limits what the *process can reach* at the OS
level — the rest of the filesystem, the network, secrets in the environment.

Goal: let a configuration confine those processes — restrict the filesystem they
see and the network they can reach — as **defense in depth beneath** the worker's
permission model. Adding this must not leak a specific sandbox tool into the core,
must work across platforms, and must fail safely when it cannot.

### Threat model (this drives every decision below)

The sandbox protects against **the agent** — the LLM and the code it runs — **not
against the config author.** The author is the trust authority; the agent cannot
edit the configuration to change its own confinement. Two consequences:

- **Override, not intersection, is safe** (§8): a less-restrictive policy at an
  inner scope is the *author's* choice, not an escalation by the untrusted party.
- **A silently-disabled sandbox is the real danger** (§5): false confidence is
  worse than no confinement, so "couldn't confine" must fail loudly by default.

---

## 2. Decision — intent-named DSL, never tool-named

The configuration expresses **what** to confine, never **how**. It names
`network`, `read_only`, `read_write` — never `bwrap`, `socat`, `sandbox-exec`,
`firejail`, or a container runtime. Naming a tool in the DSL would be the same leak
ADR-0006 removed when it deleted `CLAUDE_CLI` from the core: the mechanism is an
implementation detail the backend chooses (§6), swappable without touching configs.

```
sandbox repo-only {
  network    none
  read_write "."
  read_only  "/usr" "/etc/ssl"
}
```

---

## 3. Decision — a sandbox policy is a vendor-blind settings tree

A `sandbox` body parses into the generic `SettingsTree` (ADR-0006 §4, as revised by
ADR-0007 §3) — the core stores it and never interprets it. The **selected backend**
(§6) validates and interprets it: `network`/`read_only`/`read_write` are
backend-vocabulary, validated there via `reject_unknown` + typed accessors, exactly
as worker and trigger settings are. An unsupported key is a load-time
`ConfigError::InvalidSetting` with a source line — the same diagnostics path as
every other provider.

`sandbox` becomes a fourth top-level definition kind (`DEFINITION_KINDS +=
"sandbox"`), named and referenced like `workflow`/`agent`, with the same
name-uniqueness and reference-resolution rules in `validate`.

---

## 4. Decision — the filesystem and network models (v1)

**Filesystem — deny-by-default**, the bwrap model:

- `read_only  PATHS…` — visible, not writable.
- `read_write PATHS…` — visible and writable.
- anything **not listed is not visible.**
- There is **no "write-only"** — it is not a meaningful directory mode. The axes
  are read-only, read-write, and absent.
- The spawn's **working directory and granted dirs are structural**, not declared:
  the engine already tracks `WorkerTask.working_dir`/`granted_dirs`, so the worktree
  a step runs in is read-write without being named in the policy. The policy
  declares only what isn't derivable.
  *(Amended 2026-12-17, ADR-0011 §4.3: the working directory is no longer structural. It is
  bound only as the policy grants it, and an ungranted one is an empty unwritable dir. A
  worktree's copy is forced read-write through the granted dirs.)*

**Network — coarse modes (v1):**

| mode | meaning | mechanism sketch |
|---|---|---|
| `none` | no network | unshare net namespace |
| `loopback` | only `127.0.0.1` (reach a relayed-in local service) | unshare net, keep loopback |
| `host` | full host network, **no** network isolation | don't unshare net |

`host` exists because coding agents routinely need the network (`npm install`,
`cargo fetch`, `git`). Granular per-host egress allow-lists (the `socat`/proxy path)
are **deferred** — recorded in §11, not built in v1.

---

## 5. Decision — `enforcement`: fail closed by default

A policy carries an enforcement level:

- `enforcement required` (**default for any declared sandbox**) — if the platform
  cannot honor the requested isolation, **refuse to run** with a clear error. A
  sandbox that silently no-ops gives false confidence and is worse than none.
- `enforcement best_effort` — apply what the platform supports, warn about the rest,
  continue. Opt-in only.

"No sandbox specified anywhere" is **unsandboxed** (the deliberate default, §8) —
distinct from "a sandbox was requested but couldn't be enforced," which `required`
turns into a hard failure.

> **Amendment (2026-11-30) — unconfined is chosen in the config, and is no longer the
> default for an agent.** The built-in jail `unconfined` names "no sandbox anywhere" in the
> config: `jail unconfined` on a service, `jailed unconfined { … }` around a block. An agent
> or session call that no jail covers is a load error (reference §8.2), so a config that
> runs an agent unconfined says so; the choice is written, never assumed. A command with no
> jail is still unsandboxed.

---

## 6. Decision — backends are platform-selected pluggable providers

Confinement backends are **providers**, like ADR-0006's workers and triggers, with
**one crucial difference: they are selected by platform/capability, not by a config
`kind` string.** The author asks for confinement; the system picks the mechanism.

- **Seam in `afkd-engine`** — a confinement concept the engine names without any
  vendor (no `bwrap` in engine). The engine carries a *resolved, generic*
  `SandboxPolicy` value to the spawn chokepoint (§7), like it already carries
  `working_dir` — it never interprets it.
- **One provider crate per backend** — `afkd-bwrap` (Linux), a macOS
  `sandbox-exec` backend, a container backend, … Each is "a different
  vendor/platform," mirroring `afkd-claude`/`afkd-trello`. A bwrap backend
  **shells out**, so (per ADR-0006's own reasoning for the Claude worker) it depends
  on `engine` (the seam) **+ `afkd-system`** (the spawn path).
- **Selection lives in wiring** (`afkd-app`/a small `afkd-system` capability
  probe), keyed on the **environment**: Linux + bwrap available → bwrap; macOS →
  sandbox-exec; else container, or `required` → fail. This is the registry pattern
  of ADR-0006 §6, keyed on platform instead of a config token.

### Seam vs decorator

Confinement is **how you spawn**, not **what you spawn**, so the backend is best
expressed as a **decorator over the spawn chokepoint** (§7), implementing the same
interface and prepending the confinement launcher, rather than a separate seam the
interpreter must remember to call. Same-interface-in/out keeps "unconfined" and
"bwrap" interchangeable instances, and there is no new concept for `engine`/`interp`
to learn. (A standalone seam someone must invoke risks a forgotten call site = a
silent hole — the opposite of fail-closed.)

---

## 7. Decision — unify the spawn chokepoint (prerequisite)

Today there are **two** spawn paths: `afkd-system`'s `ShellCommandRunner` (for
`run_cmd`) and the Claude worker's own spawn (it spawns directly via the
process-group registry to get a tracked group + deadline race, ADR-0006 §3). A
decorator only confines what flows through the path it wraps.

**Decision: funnel all process creation through one chokepoint** in `afkd-system`
— a single `spawn_in_group`-style primitive that both the worker spawn and
`ShellCommandRunner` call. Confinement is then applied **at that one place**, so it
is **impossible to bypass**: one chokepoint → one decorator → every spawned process
confined. This refactor is the prerequisite for sandboxing and is independently
landable (it is a strict improvement to spawn hygiene even before any backend
exists).

---

## 8. Decision — application points, override semantics, default

A sandbox is **defined once** as a named top-level construct (§3) and **attached**
at any of three points, all using ADR-0007 syntax:

1. **Service-level** (default for the service's spawns) — a property beside `root`:
   ```
   service s { root "…"; sandbox repo-only; trigger … ; steps { … } }
   ```
2. **Agent-level** (the agent's default sandbox) — a core agent field beside
   `timeout` (ADR-0006 keeps the agent level a fixed-key core block):
   ```
   agent coder { sandbox repo-only; worker claude { … } }
   ```
3. **Call-site** — an options block on the step itself, overriding the level above
   for that one spawn. `run_cmd` **gains an options block** (whose sole key, for now,
   is `sandbox`); `run_agent` reuses its ADR-0007 §4 override block, where `sandbox`
   is just another override key (`AGENT_OVERRIDE_KEYS += "sandbox"`):
   ```
   steps {
     run_cmd "build.sh" { sandbox repo-only }
     run_agent coder { sandbox repo-only; prompt """…""" }
   }
   ```

**Sandbox is a per-step attachment, not a separate scope.** An earlier draft made it
a worktree-style scope wrapping a *block* of steps (`sandbox NAME { …steps… }`); that
form is **dropped**. To confine a group of steps under one policy, set it at the
enclosing **service** or **agent** level; to confine a single spawn, attach it on
that `run_cmd`/`run_agent`. This is why `run_cmd` now carries an options block at all
— confining one command is `run_cmd "…" { sandbox x }`, not a wrapping scope.

**Composition = override, not compose.** The effective policy for a spawn is the
**nearest level that specifies one, used whole** — no field merging, no inheritance:

```
call-site sandbox  >  agent sandbox  >  service sandbox  >  (none → unsandboxed)
```

An override is therefore a **complete** policy (it doesn't inherit the dirs of the
policy it replaced) — which is exactly why the **named** `sandbox` construct earns
its keep: define complete policies once, point each level at the right whole one.
Override (not intersection) is safe because of the §1 threat model: the author
controls every level.

> **Amendment (2026-11-30) — "none → unsandboxed" no longer reaches an agent.** The chain's
> last link is still "no sandbox", but an agent call that ends the chain there is refused at
> load: unconfined is chosen in the config, `jail unconfined` or `jailed unconfined { … }`
> (reference §8.2, §8.3), and is no longer the default.

Both reference (`sandbox repo-only`, a bare word) and inline (`sandbox { … }`, a
block) forms are allowed at **every** attachment point, distinguished by peeking
word-vs-`{`.

---

## 9. Crate placement

| Concern | Home |
|---|---|
| `sandbox` parse, name resolution, references, vendor-blind policy value | `afkd-config` |
| resolved generic `SandboxPolicy` carried to the chokepoint; the confinement decorator point | `afkd-engine` (seam) + `afkd-system` (chokepoint) |
| bwrap backend (validate policy → confinement launcher; shells out) | `afkd-bwrap` (→ engine + system) |
| further backends (macOS sandbox-exec, container) | one crate each |
| platform selection / backend registry; `enforcement` policy mapping | `afkd-app` (wiring) |

`config` and `engine` name **no** backend, exactly as ADR-0006 requires; the leak
test (`rg -i 'bwrap|socat'` over `config`/`engine` returns nothing) holds by
construction.

---

## 10. Phasing

- **Slice 0 (prerequisite)** — unify the spawn chokepoint (§7). No behavior change;
  improves spawn hygiene; unblocks everything else.
- **v1** — service-level `sandbox` only, plus the named top-level construct;
  `afkd-bwrap` backend; filesystem `read_only`/`read_write`; network
  `none|loopback|host`; `enforcement required` default + fail-closed; Linux only.
- **v2** — agent-level and call-site (`run_cmd`/`run_agent`) application + override
  resolution (§8);
  additional backends (macOS, container); platform selection + fail-closed on
  unsupported platforms.
- **Deferred** — granular network egress allow-lists (socat/proxy); list-append for
  multi-dir overrides; Windows-native confinement.

Each slice ends green and gets an SoC critique — the critique should confirm no
backend name reaches `config`/`engine` and that every spawn flows through the §7
chokepoint.

---

## 11. Windows

bwrap is Linux-namespaces-only; native Windows isolation (AppContainer, restricted
tokens) is weaker and differently shaped. Strategy, in order of preference: run
under **WSL2** (Linux again), use a **container** backend, or — with `enforcement
required` — **fail closed** ("isolation unavailable on this platform"). v1 does not
attempt to map intent onto native Windows primitives.

---

## 12. Open questions

- **`loopback` plumbing** — `loopback` is in v1 (§4), but reaching a host service
  from a loopback-only sandbox needs a relay (the deferred socat path). Confirm v1
  ships `loopback` as "isolated loopback namespace" only, with relays in the
  deferred egress work.
- **Container backend scope** — is a container backend a v2 deliverable or only the
  Windows/macOS fallback? Affects how much of v2 is platform-agnostic.
- **Env/secret confinement** — this ADR covers filesystem + network. Whether the
  sandbox also scrubs/allow-lists environment variables (secrets) is a likely v2
  addition; recorded, not decided.

  > **Amended 2026-11-14 — decided by [ADR-0085](0085-sandbox-environment.md).** A sandbox
  > allow-lists them: its `env` setting names the daemon's variables a confined process
  > gets, and it gets no others, none at all where no level of its stack sets `env`.

---

## 13. Consequences

- **Adding a confinement backend touches neither `config` nor `engine`** — a new
  provider crate + platform-selection line, mirroring ADR-0006's vendor isolation.
- **Confinement is impossible to bypass** once §7 lands: one chokepoint, one
  decorator, every spawn confined — and `required` makes "couldn't confine" a loud
  failure, not a silent gap.
- **The DSL stays tool-agnostic** — configs say `network none`, never `bwrap …`, so
  the mechanism can change (firejail, nsjail, containers) without touching them.
- **Override semantics keep it predictable** — nearest policy wins whole; named
  policies make that ergonomic; the threat model makes it safe.
- **Cost** — one runtime refactor (the chokepoint) and at least one new crate per
  platform backend. Bounded and phased, and the chokepoint is a standalone win.

# ADR-0014 — Host readiness: the `doctor` command

Status: accepted; **implemented**. A third command word — `doctor` — that loads a
config, validates it exactly as `validate` does, and then asks one further question
that `validate` deliberately cannot: **can this host actually run this config?** It
probes the local environment for the tools and capabilities the config's constructs
need (the `claude` CLI on `PATH`, a confinement backend that can confine on this
platform), reports every gap, and gates its exit code on the verdict.

Scope: a new CLI command word (`afkd-cli` route + a readiness render branch) and
a `doctor` wrapper in `afkd-app`, plus a small OS-free **readiness port** that a
construct implements to *declare* its host requirements, executed by a system-side
runner. It **reuses** the ADR-0010 load + `build_services` path verbatim as its
front-half, and **reuses** the ADR-0011 `Confiner` port (`afkd-sandbox`) as the
sandbox capability probe. It adds **no DSL surface**, no `Step` kind, no provider,
and no vendor name; it does **not** alter `run` (ADR-0005), `validate` (ADR-0010),
the DSL (ADR-0007), or the provider model (ADR-0006). It is the local-only
realization of the `doctor`-style command ADR-0010 §"Open questions" deferred.

---

## 1. Context — the problem

`validate` (ADR-0010) answers exactly one question — *is this config
well-formed?* — and answers it **hermetically**: load → `build_services` → discard,
under a contract of *"no network, no credential requirement, no filesystem
mutation, no process spawn."* That contract is load-bearing and test-guarded
(`shipped_example_parses_and_validates`, provider factories pure at construction),
and this ADR does not touch it.

But a well-formed config is not a runnable one. A config can validate cleanly on a
machine that **cannot run it**:

- The `claude` worker spawns the `claude` CLI at run time (`Worker::with_program("claude", …)`,
  invoked in `Worker::run`). If `claude` is not on `PATH`, the config is perfectly
  valid and every fire fails the moment the worker spawns.
- A service's `sandbox` composition is checked for **well-formedness** offline by
  `afkd_sandbox::validate(&stack)` — which `validate` already runs. But whether a
  `Confiner` backend is actually **installed and able to confine on this platform**
  is a *mechanism* question, distinct from well-formedness (the sandbox crate
  documents the two as separate concerns). Today that question is answered only at
  the **spawn chokepoint**, which fails **closed** (ADR-0011 §5) when a composed
  policy needs confinement but no backend can honor it on this host. The operator
  discovers it by starting a `run` and watching the first spawn fail.

So there is a gap between "the config parses and constructs" and "this box can
execute it," and it is exactly the gap an operator wants closed **before** a
deploy, not during one. `validate` cannot close it without spawning processes and
touching the host — which would destroy its hermeticity contract (§5). The check
belongs to a different command with a different subject: not the config, the
**host**.

ADR-0010 already anticipated this. Its open questions earmarked a *"`doctor`
command"* for the *"connectivity/liveness checks `validate` excludes,"* fixing only
that they are **not** `validate`'s job. This ADR builds that command — narrowed to
**local** readiness (network and credential liveness stay out entirely, §4).

Non-goals (deferred — §11): any network or credential probe (Trello board
reachability, key/token validity); a readiness pre-check inside `run`; a `--fix`/
remediation mode; readiness for constructs that have no host dependency.

---

## 2. Decision — `doctor`, a third command word that asks "can this host run this config?"

`afkd doctor [PATH]` becomes the **third command word** alongside `run` and
`validate` (ADR-0003 command grammar; at most one command word per invocation). It
takes the same optional positional `PATH` as `validate` — defaulting to the
`afkd.conf` in the launch directory, includes resolved relative to it (ADR-0002).

`doctor` is `validate` plus a readiness pass:

```
validate(config) = load(config)? → build_services(config)?            → drop, Ok
doctor(config)   = load(config)? → build_services(config)? → probe(host)? → report
```

It first proves the config well-formed by driving the **exact** ADR-0010 path
(`load` + `build_services`), then walks the constructed graph, collects each used
construct's host requirements, runs them against the real machine, and reports a
readiness verdict. A ready host exits 0; an unready one exits 3 (§8).

**Name: `doctor`, not `preflight`/`readiness`/a `validate` flag.** `doctor` is the
established convention for "check my environment is set up right"
(`brew doctor`, `flutter doctor`, `npm doctor`) — it reads, on sight, as *diagnose
the host*, which is precisely this command's subject. A `validate --preflight` flag
was rejected (§5). `preflight`/`readiness` as command words were considered but
carry no prior art and read as intent/property rather than "inspect the system."

---

## 3. Decision — config-driven: validate first, then probe only what the config uses

`doctor` probes are **derived from the config**, never a fixed checklist. It runs
the full validation front-half first, then asks only the constructs that *this*
config actually wires for their host requirements:

- A config whose workers are all `claude` contributes a *"`claude` resolvable and
  runnable"* probe; a config with no `claude` worker does not probe for it.
- A config whose services compose a sandbox that needs confinement contributes a
  *"a `Confiner` backend can confine this policy on this host"* probe; a config that
  needs no confinement contributes none.
- A `trello` trigger contributes **no** local probe — its only host dependency is
  the network, which is out of scope (§4). An `interval` trigger likewise. This is
  the SoC payoff (§7): a construct with no local host need declares nothing, and
  `doctor` stays silent about it.

This makes the validation a **precondition**, not a parallel step: you cannot
enumerate "what to probe" from a config that did not parse and construct. So **a
config that fails validation short-circuits** — `doctor` reports the config error
through the existing `ConfigError` path and exits 1 (§8), and **never probes the
host**. Readiness is meaningless for a config that is not well-formed, and the set
of probes is undefined until construction succeeds.

---

## 4. Decision — local host-readiness only; doctor's own contract (the load-bearing boundary)

`doctor` is **not** hermetic — that is the whole point, and the reason it is a
separate command (§5). But its non-hermeticity is **bounded**, and the bound is a
contract as deliberate as `validate`'s:

`doctor` MAY **spawn read-only, idempotent host probes** (resolve an executable on
`PATH`; invoke a benign `--version`-class call; ask a `Confiner` backend whether it
can confine). It MUST NOT:

- **touch the network** — no Trello API call, no DNS, no socket;
- **require or read credentials** — it never resolves an `api_key`/`token`, never
  authenticates; secrets are never on `doctor`'s path;
- **mutate the host** — no filesystem writes, no installs, no config changes;
- **start the workload** — no supervisor, no trigger arms, no service runs (it is
  `run` minus the supervisor, exactly as `validate` is).

The scope boundary that earns this section's "load-bearing" tag is **network and
credentials stay out, entirely** — not deferred to `doctor`, *dropped*:

- **Why no credentials.** The environment that runs `doctor` is routinely **not**
  the environment that holds the secrets (you lint in CI or on a dev box; the key
  lives in prod). A credential being absent at `doctor` time is *normal*, so
  checking it produces false failures on a config that is fine. Credentials are the
  one input whose absence here is expected; `doctor` does not treat them as a
  readiness target.
- **Why no network.** Reaching a live resource (does the Trello board exist, does
  this key have access) is a different question from *can this host run the
  config* — it depends on remote state and remote auth, not on the machine. It also
  re-introduces the secrets surface this contract just excluded. `doctor` is the
  natural future home if network checks are ever wanted (§11), but it ships
  **local-only**.

The distinction `doctor` adds over `validate`, stated sharply: `validate` proves
the sandbox composition is **well-formed** (`afkd_sandbox::validate`, hermetic);
`doctor` proves a backend can **actually confine it here** (the `Confiner`
mechanism, live). Well-formedness vs. availability — `validate` owns the first,
`doctor` the second, and neither reaches into the other's contract.

---

## 5. Decision — a separate command, not `validate --preflight`

The host checks could have been a flag on `validate` (`--preflight`). They are a
**separate command** instead, for one decisive reason and three supporting ones:

- **Decisive: a flag would break `validate`'s test-guarded invariant.** ADR-0010
  §"Hermeticity is a contract" forbids `validate` from doing *"… no process
  spawn."* A readiness probe execs `claude --version` and exercises a `Confiner`
  backend — process spawns, by definition. There is no way to add host probing to
  `validate` without violating a contract the project promotes to a *maintained
  invariant* and guards with tests. A separate command keeps `validate` 100%
  hermetic, with no exception-carved-out mode, forever.
- **It overrules a deliberate decision.** ADR-0010 explicitly ruled liveness *out*
  of `validate*` and into a `doctor`-style command, *"because the natural pressure
  on this command is to 'make it actually validate' … doing so would silently
  destroy the property."* `--preflight` is exactly that pressure; `doctor` honors
  the ruling.
- **Different subject, different failure owner.** `validate` checks the *config*
  (your artifact); `doctor` checks the *host* (your machine). A config error means
  your config is wrong; a readiness failure means the box is not provisioned —
  nothing to do with the config. Two commands make that split **structural**, and
  retire the awkward single-command exit code we would otherwise need to
  disambiguate "bad config" from "unprovisioned host."
- **`doctor` ⊇ `validate`.** It runs `validate`'s full pipeline as its front-half,
  so nothing is lost by the split: the operator who wants both runs one command.

---

## 6. Decision — readiness gates the exit code; indeterminate is not-ready; probes are fault-isolated but counted

`doctor` is a **go/no-go gate**, and its exit code is the verdict. The three
outcomes of a probe collapse to two for the gate:

| Probe outcome | Meaning | Gate |
|---|---|---|
| **ready** | tool resolved and runnable / backend can confine | pass |
| **not ready** | tool absent or unrunnable / no backend can confine here | **fail** |
| **indeterminate** | the probe itself could not run (spawn errored, timed out, permission denied) | **fail** |

The third row is the subtle one and it is intentional: a readiness gate cannot
**certify what it could not check**. If `doctor` cannot determine whether `claude`
runs, the real `run` is no better off — it would hit the same wall. "Could not
determine" is therefore a **no-go**, not a shrug. There is **no advisory mode and
no `--strict`** — the existence of the `doctor` command *is* the opt-in. An operator
who does not want readiness to gate an exit code simply does not run `doctor`.

Two properties keep this strict gate from being brittle:

- **Robustness ≠ leniency.** A probe that throws is **caught** and turned into a
  clean *"readiness: could not determine sandbox support (bwrap not found)"* line
  with a non-zero exit — never an uncaught panic or stack trace. Probes are
  **time-bounded** and **fault-isolated**: one probe hanging or blowing up cannot
  sink the others or the command. But a caught/timed-out probe still **counts as a
  failure** — robustness is about *reporting* cleanly, not about *passing*
  leniently.
- **Collect-all.** `doctor` runs every probe and reports **every** gap in one pass,
  then exits — it does not stop at the first missing tool. One invocation tells the
  operator the full list of what this box lacks, the way a readiness checklist
  should.

---

## 7. Decision — SoC: constructs declare readiness through a port; the system runs it; the command stays dumb

This is the separation-of-concerns decision, and it mirrors the confinement seam
(ADR-0008/0011) exactly: an **OS-free declaration** in the engine/provider, the
**OS-touching execution** isolated on the system side, and the command merely
orchestrating between them.

- **Constructs declare, they do not probe.** A construct with a host dependency
  implements a small OS-free **readiness port**: it *names* its requirement (e.g.
  *"executable `claude` must resolve and run"*) without performing any host I/O.
  This keeps providers pure and unit-testable, and keeps OS knowledge out of the
  engine — the same discipline ADR-0011 §6 enforces by keeping `LaunchPlan`/
  `Confiner`'s data types OS-free.
- **The system side executes.** A system-side **probe runner** turns declarations
  into verdicts against the real host: `PATH` resolution, a benign spawn, a
  platform check. For the **sandbox** requirement it does **not** invent a parallel
  mechanism — it reuses the existing `Confiner` port (`afkd-sandbox`): asking the
  platform-selected backend whether it can confine the composed policy *is* a
  dry-run of the ADR-0011 §5 fail-closed check, performed without spawning the real
  workload. doctor thus surfaces, ahead of time, the precise condition `run` would
  otherwise hit closed at the spawn chokepoint.
- **The command stays dumb.** `afkd-cli` routes `doctor` and renders the report;
  `afkd-app`'s `doctor` wrapper orchestrates (load → `build_services` → gather
  declarations from the constructed graph → drive the probe runner → return a
  structured readiness report). No keyword lists, no provider knowledge, and no
  host-probing logic leak into the front-end — the CLI is presentation, the app is
  orchestration, the providers own their own requirements, the system side owns the
  host I/O.

A new construct with a host dependency adds its own declaration and is picked up by
`doctor` automatically; `doctor` never learns the construct exists by name.

### Amendment — the confinement dry-run composes against a stand-in run context

The confinement dry-run has no fire behind it, so it has no scratch dir; composing it
with **no** run context at all made every sandbox naming a deferred path
(`read_write "@{run:scratch_dir}"` — the line the `SandboxOmitsScratch` lint asks the
operator to add) fail to compose, and `doctor` reported it as a permanent host fault on
a config `validate` calls valid.

The probe asks whether *this host* can confine *this shape of policy*, and that question
needs **a** path, not the run's path. So the composition binds `@{run:KEY}` against a
**stand-in** run context (`afkd_engine::run_ref::probe_context`), built by the same
per-key renderer that renders a live run's context — a key added to the context set
therefore gets its stand-in for free and cannot be forgotten here. The stand-in is
**fixed** (`$TMPDIR/afkd-doctor-probe`), not derived from the config's runs dir, so the
verdict depends on the policy and the host rather than on where a run would land; and it
is a *path*, **never a directory the probe creates** — §4's "no filesystem writes" is
unconditional.

This is also the honest limit of the check: with a stand-in, the probe cannot promise
that the *real* scratch path would be accepted by the backend. So a policy that named a
run path discloses it on its row — `confinable on this host (run paths checked against a
stand-in)` — while a policy that named none reads exactly as before. "Did this policy
name a run path" is answered **key-blind** by `afkd-sandbox` (`names_run_path`, over the
declaration), keeping intent-key interpretation inside that crate per ADR-0011 §6.

---

## 8. Exit codes

`doctor` extends the ADR-0003 exit-code table with one new value and reuses the
rest unchanged:

| Code | Condition |
|---|---|
| 0 | config valid **and** host ready |
| 1 | config invalid (short-circuit, §3) — the existing `ConfigError` exit, rendered through the existing banner |
| 2 | usage error (bad arguments / a `PATH` given where unaccepted) — unchanged |
| **3** | **config valid but host not ready** — at least one readiness probe failed or was indeterminate (§6) |

Exit **3 is new and deliberately distinct from 1**: a CI gate or operator must be
able to tell *"your config is wrong"* (fix the config) from *"this box is not
provisioned"* (fix the machine) — different problem, different owner. Collapsing
them onto a single non-zero would erase exactly the distinction `doctor` exists to
draw. Success on stdout is a short readiness summary; the unready report lists each
failed/indeterminate probe with its reason. Presentation lives entirely in the CLI
`render` module (ADR-0003 §Output); `app`/`config` carry no terminal concerns.

`doctor` reports **host readiness only** — the config verdict + checked-file listing
belong to `validate`, so a clean run prints no `✓ valid` block. Any validation output
(errors card, or warnings) is a distinct section printed **first**, only when non-empty,
ahead of the host readiness section (config soundness is the precondition for doctoring).

```
$ afkd doctor
readiness:
  claude     ok       (resolved on PATH, runnable)
  sandbox    FAILED   no confinement backend can confine `network none` on this host
not ready: 1 of 2 checks failed
$ echo $status
3
```

---

## 9. Crate placement

| Concern | Home |
|---|---|
| `doctor` command word: `Route::Doctor(Option<String>)`, the optional `PATH` positional (mirrors `validate`), readiness render branch, command-row listing | `afkd-cli` |
| `doctor(path)` wrapper: load → `build_services` → gather readiness declarations from the constructed graph → drive the probe runner → return a structured readiness report; short-circuit to `ConfigError` on invalid config | `afkd-app` |
| OS-free readiness **declaration** (the port a construct implements to name its host requirement) | `afkd-engine` (port) |
| per-construct declarations: *"`claude` resolvable + runnable"*; sandbox requirement expressed against the existing `Confiner` capability | `afkd-claude`, `afkd-sandbox` |
| system-side **probe runner** (host I/O: `PATH` resolution, benign spawn, platform check; invokes the `Confiner` backend for the sandbox probe), time-bounded and fault-isolated | system seam driven by `afkd-app` |

No provider crate gains DSL vocabulary; `doctor` names no vendor. `config` is
untouched. The only genuinely new seam is the OS-free readiness declaration; the
sandbox half reuses the `Confiner` port wholesale.

---

## 10. Surface

| Invocation | Effect |
|---|---|
| `afkd doctor` | validate + probe readiness for `afkd.conf` in the launch directory |
| `afkd doctor PATH` | validate + probe readiness for the config at `PATH` (includes resolve relative to it, per ADR-0002) |

- `doctor` is the third command word; at most one command word per invocation is
  still enforced (ADR-0003), and help stays a flag.
- Like `run` and `validate`, and unlike help/version, `doctor` loads config — so a
  config fault under `doctor` is *expected output* via the structured `ConfigError`
  path (exit 1), never a crash. It is exempt from ADR-0003's no-config protection
  for help/version, the same way `validate` is.

---

## 11. Phasing

- **Slice A — command word + skeleton.** `Route::Doctor`, parser arm, render
  command-row; `afkd-app::doctor` = the `validate` path with an **empty** readiness
  pass (valid config ⇒ exit 0, invalid ⇒ exit 1). Establishes the surface and the
  short-circuit. Ends green + SoC critique.
- **Slice B — the readiness port + first probes.** The OS-free declaration port and
  the system-side runner; the `claude`-resolvable probe and the sandbox `Confiner`
  capability probe; exit-code gating (0/3), collect-all, fault isolation, and
  time-bounding. Indeterminate ⇒ fail.
- **Slice C — report polish.** The unready render (per-probe reasons), and any
  further construct-declared executable probes that real configs need.
- **Deferred (§1 non-goals).** Network/credential checks (Trello board reachability,
  key validity) — `doctor` is their home if ever wanted, but not now; a readiness
  pre-check inside `run`; a remediation/`--fix` mode. Revisit only if real use
  demands them.

---

## 12. Open questions

- **`run` startup readiness.** Should `run` gain an optional readiness pre-check
  (effectively an internal `doctor` pass before arming triggers), or stay as-is and
  fail closed at the spawn chokepoint (ADR-0011 §5)? Out of scope here; `doctor`
  existing as a standalone gate is the first answer, an automatic `run` pre-check a
  possible later one.
- **Probe depth for `claude`.** Resolve-on-`PATH` vs. resolve **and** a benign
  `--version`-class invocation. The latter catches a present-but-unrunnable binary
  at the cost of a spawn; the lean is *resolve + benign run* (a present binary that
  cannot execute is exactly the not-ready case worth catching), but the exact
  invocation is a Slice-B implementation detail.
- **Indeterminate granularity in the report.** §6 collapses indeterminate into
  *fail* for the **exit code**; whether the rendered report visually distinguishes
  *"not ready"* from *"could not determine"* (same exit, different wording) is a
  presentation choice for Slice C. The lean is yes — the operator's next action
  differs (install the tool vs. investigate why the probe could not run).

---

## 13. Consequences

- **A third command word, one new subject.** `run` executes, `validate` checks the
  *config*, `doctor` checks the *host*. Three verbs, three concerns, no overlap in
  what each is responsible for.
- **`validate` stays hermetic, untouched.** Its *"no process spawn"* invariant and
  its tests are unchanged; all host-touching is quarantined in `doctor`, behind
  `doctor`'s own bounded contract (read-only probes; no network, secrets, mutation,
  or service start).
- **The fail-closed sandbox surprise moves earlier.** The condition that today only
  appears as a spawn failing closed mid-`run` (ADR-0011 §5) is now reportable before
  a run, by reusing the `Confiner` port as a readiness probe — no new confinement
  mechanism.
- **Network and credentials are out, on purpose.** `doctor` never touches secrets
  or the network, so it is safe to run anywhere (CI, a dev box) without provisioning
  prod credentials — the property that made credential checks a false-failure
  hazard is designed out, not worked around.
- **Triggers and any host-free construct stay silent.** A construct with no local
  dependency declares nothing and `doctor` says nothing about it — the SoC win: the
  command carries no checklist and learns no construct by name.
- **One new exit code.** `3` = config valid but host not ready, distinct from `1` =
  config invalid, so automation can route the two failures to their two different
  owners.

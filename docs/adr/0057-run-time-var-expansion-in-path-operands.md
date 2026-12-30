# ADR-0057 — Run-time `$VAR` expansion in path operands

Status: Reverted, 2026-07-11 — superseded by the "expand nothing in `$`"
reversal. What shipped (below) was fully reverted the same day:
the `afkd-engine` expander, its `interp.rs` call sites, and the Seam 2 `work_dir`
/ sandbox-bind extension were all removed, so **afkd once again expands nothing
in `$`**. Why reversed: the `$VAR` a real config carries are per-run values
(`$AFKD_SCRATCH_DIR`, `$GITEA_REPO`) that do not exist at config load, so
`@{env:...}` ([0056](0056-env-var-references-in-config-values.md)) cannot source
them and a second afkd-owned expander bought nothing but surface; keeping one env
mechanism avoids afkd growing a substitutor that can leak secrets, since `narrate`
echoes the `[RUN]` line **before** the shell expands it. `$` is now left literal
for the downstream expanders that run after load — `/bin/sh -c` for `run_cmd`, the
agent's own shell for `prompt`. The historical design below is kept as the record.

## Original design (reverted)

A run-time (not load-time) expansion pass that
substitutes `$NAME` / `${NAME}` in the **path operands** a workflow step resolves
through `ctx.resolve_path` / `resolve_prompt`. It exists so that a native predicate
like `is_file "$AFKD_SCRATCH_DIR/plan.ok"` resolves against the per-run scratch dir,
retiring the `run_cmd "test -f $AFKD_SCRATCH_DIR/..."` workaround that shelled out to
`test` only to borrow the shell's `$VAR` expansion.

Scope: one pure expander in `afkd-engine` (`context.rs`), routed through the four
`resolve_path` call sites in `interp.rs` (`path_exists`/`is_file`/`is_dir`,
`delete_file`, `delete_dir`, `create_dir`) plus `resolve_prompt` (`prompt_file`).
No grammar change, no lexer change, no config-crate change, no signature change —
every call site already holds the `RunContext`. (A later **Seam 2** revision, at the
end of this ADR, extends the same expander to `work_dir` and sandbox binds, which
*do* touch the config crate and change `compose`'s signature.)

## Context

afkd expanded **nothing** at run time. `run_cmd` only appears to support `$VAR`
because its string reaches `/bin/sh -c` (`crates/system/src/command.rs`) and the
shell expands it; likewise a `prompt` reaches the agent's own shell. Every other
path-taking value went through `ctx.resolve_path` (`crates/engine/src/context.rs`),
which is pure path arithmetic: absolute passes through, relative joins the working
dir, no substitution.

That asymmetry is why a gate on the per-run scratch dir had to be written
`run_cmd "test -f $AFKD_SCRATCH_DIR/plan.ok"` instead of `is_file`. Shelling out to
`test` costs a process, loses the `[RUN]`/`[ERR]` narration a real step emits, and a
missing file reads as a command failure rather than a failed file predicate.

ADR-0056 chose `@{env:NAME}` for the *load-time* need (credentials named at their use
site, resolved once against a declared environment) and explicitly reserved `$NAME`
for run time: most `$VAR` occurrences in a large config are per-run
values (`$AFKD_SCRATCH_DIR`, `$GITEA_ISSUE_NUMBER`, …) that **do not exist at load**.
This ADR claims that reserved `$` sigil, at run time only.

## Decision — `$NAME` / `${NAME}`, run-time, path operands only

A path operand may contain `$NAME` or `${NAME}`. Immediately before
`resolve_path`/`resolve_prompt` anchors the operand, a single left-to-right scan
substitutes each reference. `resolve_path` itself stays byte-for-byte pure — the
substitution is a separate seam (`resolve_path_expanded`), so its existing "taken
literally, no token rewriting" tests keep holding.

```conf
run {
  if is_file "$AFKD_SCRATCH_DIR/needs-input" { fail "operator input required" }
}
```

### Sigil, and why it cannot collide with `@{…}`

`$NAME`/`${NAME}` is the **run-time** sigil; `@{…}` (ADR-0051/0056) is the
**load-time** one. They run in different phases against different data and cannot
collide: `@{…}` is gone by the time a value reaches the engine, and a const name
cannot contain `:` so the `env` namespace stays disjoint. A value may legitimately
mix both — `@{env:BASE}/$AFKD_SCRATCH_DIR/x` resolves `@{env:BASE}` at load and
leaves `$AFKD_SCRATCH_DIR` byte-for-byte for the engine to expand per fire.

### Scope + precedence — "whatever the child would see"

A variable resolves from `ctx.extra_env` (the service's `env { }` block plus the
afkd-injected run vars like `AFKD_SCRATCH_DIR`, `TRELLO_CARD_ID`) layered over the
process environment, **`extra_env` winning** a name clash. This mirrors exactly what
a spawned child sees — `command.rs` does `.envs(ctx.extra_env)` on top of the
inherited process env — so a path operand and a `run_cmd` in the same service read
the same values from the same place. It is also the cheap implementation: the primary
variable (`AFKD_SCRATCH_DIR`) already lives in `extra_env`.

### Undefined is a hard fault

A *named* but undefined variable (`$MISSING`, `${MISSING}`) is a hard run-time fault
naming the variable — the step faults with `[RUN]` then `[ERR]` narration, exactly
like any other failed predicate. Not sh's silent-empty: a typo'd `$AFKD_SCRATH_DIR`
must not resolve to a path somewhere wrong (the same reasoning ADR-0056 gave for
`@{env:…}`). Validate-time cannot catch it — these values do not exist at load.

### Escaping and grammar

- `$$` → a literal `$` (mirrors the load-time `@@{` doubling convention).
- A `$` that is not `$$`, not `${`, and not followed by a name-start char `[A-Za-z_]`
  passes through as a **literal `$`** (`$5`, `price$`, a trailing `$`). This is
  sh-parity and keeps rare literal-dollar paths working without a new escape.
- `$NAME` matches a greedy `[A-Za-z_][A-Za-z0-9_]*`; `${NAME}` delimits the same name
  so it can abut a following name char (`${A}B`).
- `${}` (empty) and `${NAME` (unterminated) are hard errors.

### Why `run_cmd` and `prompt` stay out

`run_cmd` and `prompt` keep the shell's / agent's `$VAR`, deliberately. Bringing them
under this pass would print secrets into the `[RUN]` line: `ShellCommandRunner`
narrates the command *before* the shell expands it, and that ordering is the only
thing keeping credentials out of the log ring (ADR-0056 "Why not `$NAME`"). No double
expansion. `work_dir` and sandbox binds are also out — both are validated **absolute
at load time** and neither flows through `resolve_path`; supporting a run-time var
there means relaxing two load-time invariants and threading env into the sandbox
algebra. That is a different blast radius, tracked as a follow-up.

## Consequences

- `is_file "$AFKD_SCRATCH_DIR/plan.ok"` (and the other five path-operand steps, plus
  `prompt_file`) resolves against the per-run scratch dir. The `run_cmd "test -f …"`
  gate can retire in favour of a native predicate that narrates `[RUN]`/`[ERR]`.
- `context.rs`'s "performs no I/O" contract gains one thin exception,
  `resolve_path_expanded`, which reads the process env; the grammar itself is factored
  into the pure, injected-lookup `expand_run_vars`, so only that one method touches
  ambient state.
- A path operand narrates its **literal** operand (`[RUN] is_file $AFKD_SCRATCH_DIR/…`),
  not the resolved path — consistent with today's narration and free of path noise.
  Path operands are not secrets, so unlike `run_cmd` there is no leak concern.
- There is no single dispatch point over all `Step` variants, so a *new* path-operand
  step that forgets to call `resolve_path_expanded` is caught by the enumeration
  doc-comment on that method + review, not a compile error. The five existing sites
  are each locked by a test.

## Alternatives rejected

**Expand inside `resolve_path`.** Rejected: `resolve_path` is pure path arithmetic
with tests that assume no substitution, and it is called from contexts (path
comparison) where expansion is wrong. The seam is deliberately two-layer.

**An `EnvLookup`-style injection seam** like ADR-0056's. That purity machinery exists
for `validate` reproducibility at *load* time. At run time it is over-engineering for
one lookup, and the primary variable already lives in `extra_env`.

**Silent-empty on undefined** (sh semantics). Rejected for the typo'd-path hazard
above, matching ADR-0056.

## Revision — Seam 2: `work_dir` + sandbox binds (2026-07-11)

The original scope above covers only the path operands that flow through
`resolve_path`. Two path values bypass it and were validated **absolute at load**:
a service's `work_dir` and the sandbox `read_only` / `read_write` bind lists. This
revision extends the same expander to both, reusing the pure `expand_run_vars`
grammar and its scope/precedence/undefined-var decisions unchanged (no second
grammar). `expand_run_vars` becomes `pub` so two sibling seams inject their own
child-visible lookup:

- **`work_dir` + the per-run scratch anchor** expand together in
  `ServiceRunner::context_for` (`afkd-system`), which becomes fallible: every
  downstream consumer of `ctx.working_dir` (the `run_cmd` cwd, the bwrap-bound
  structural dir, the worker task, `resolve_path` anchoring) and afkd's own scratch /
  `run.log` / exported `AFKD_SCRATCH_DIR` see the one resolved path.
- **sandbox binds** expand inside `afkd_sandbox::compose`, which gains an injected
  `lookup` parameter (`compose(stack, dirs, lookup)`), threaded from the child-visible
  env at the spawn chokepoint (`subprocess::spawn_in_group`). A `$`-free bind passes
  through byte-for-byte (unchanged), so every literal-path caller is unaffected. The
  offline `validate(stack)` path injects **no** lookup: a `$`-bearing bind is opaque
  without a fire, so it is read verbatim with no absolute check (feeding it a
  `None`-lookup expansion would re-fault it at load, undoing the deferral).

**Two deferred load-time invariants.** `reject_relative_service_work_dir` and
`reject_relative_sandbox_paths` (`afkd-config`) skip a value that contains `$`: its
final form is unknown until the fire, so the absolute check moves to run time. A
literal relative value (including `work_dir "."`) still faults at load — no new
`ConfigError` variant, no error-category churn. The run-time absolute check runs only
for values that *contained* `$`; an undefined var or a relative-after-expansion faults
the fire (via `Signal::Fault` for `work_dir`, `PolicyError → io::Error` for a bind),
never a silent no-op / garbage bind.

**Limitations (recorded, not silent).**

- `$AFKD_SCRATCH_DIR` *in* `work_dir` is a **self-reference** — the scratch dir is
  derived from `work_dir`, so the var is not yet minted when `work_dir` expands. The
  `context_for` lookup deliberately excludes it (and does not fall back to a stale
  parent value under nested afkd), so it faults cleanly with an undefined-var message.
  Using `$AFKD_SCRATCH_DIR` in a **bind** is fine (the scratch dir is minted before the
  bind expands at spawn).
- Two roots stay **wiring-fixed**: the worktree adapter's repo root
  (`GitWorktrees::new(&service.root, …)`) and the project-local skill-search root
  (`service.root.join(...)`) are built once at wiring, where no per-fire env exists. A
  `$`-bearing `work_dir` combined with `in_worktree` or project-local skills would
  anchor those at a literal `$` path. Out of this seam's scope (which covers the
  `run_cmd` cwd, sandbox binds, and `run_agent`'s scratch); expanding them would need a
  per-fire adapter/skill-prep rebuild.
- `doctor` may report `Indeterminate` for a `$`-bearing bind whose var is not in the
  process env — honest, since a run-time var cannot be verified offline.

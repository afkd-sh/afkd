# ADR-0023 — Conf-declared environment: `env` baseline and `in_env` scope

Status: accepted. 2026-06-25; amended 2026-11-14 by [ADR-0085](0085-sandbox-environment.md),
under which a sandboxed child inherits only the variables its sandbox's `env` passes.
Adds two config surfaces that fill a spawn's
`extra_env`: a service-level `env { … }` baseline and an
`in_env { <bindings> } { <body> }` scoping step. Each holds `KEY "value"` literal
bindings. Extends [ADR-0003](0003-env-and-cli.md)'s
environment story and follows the scoping-step idiom of
[ADR-0015](0015-sandbox-scoping-and-worktree-union.md).

> **Amended 2026-06-26 — `pass HOST_VAR` passthrough removed.** The original
> design included a `pass HOST_VAR` passthrough shape (a reserved `pass` key, a
> host-env snapshot read in the app layer, and a reachability walk to collect the
> referenced names). It was removed as a **provable no-op**: a child spawn already
> inherits afkd's full process environment (ADR-0003), so forwarding a host var the
> child would already see adds nothing. With no env-scrubbing confined spawn to
> guard against, the entire passthrough machinery — `EnvSource`, the host-env
> snapshot, the reachability walk, the reserved `pass` key, and the "don't restate
> secrets — `pass` it" guidance — was deleted. `EnvBinding` now carries a literal
> `value` directly. `pass` is no longer reserved: `pass FOO` parses as an ordinary
> literal binding `name = "pass"`, `value = "FOO"`. The sections below are retained
> for the historical record and annotated where they describe the removed shape.

**Builds on** [ADR-0003](0003-env-and-cli.md) (afkd passes its environment to
children; declaring values is config-as-data, not env-file loading), the existing
`RunContext.extra_env` → child merge at both spawn paths (`run_cmd` and
`run_agent`), and the `in_*` execution-context wrappers of ADR-0015.

## Context

A child spawn already inherits `RunContext.extra_env`, but nothing in the config
could *add* to it: the only way a var reached a child was for the wiring layer to
inject it (e.g. a trigger stamping credentials onto its base context). A config
author who wanted a service-wide `LANG`, or a per-region `AWS_PROFILE` around one
workflow, had no surface — and re-stating an injected secret in the config to "pass
it along" would be both a footgun and a duplication.

Two needs, then: a **service-wide baseline** (every spawn this service makes sees
it) and a **scoped addition** (only spawns inside one region see it), the latter
composing by lexical nesting exactly as `in_sandbox` does.

## Decision

### Two grammars

- **`env { <bindings> }`** — a service-level property (a sixth service key beside
  `root`/`trigger`/`on_trigger`/`init`/`cleanup`). Empty/absent ⇒ no baseline, so a
  service with no `env` is byte-for-byte today's service.
- **`in_env { <bindings> } { <body> }`** — an execution-context wrapper step
  (`in_` prefix, body = a uniform step list), joining `in_parallel`/`in_worktree`/
  `in_sandbox`. Two **mandatory** blocks (a leading binding block, then the step
  body), so there is no ambiguity between them.

A **binding block** is a *dedicated* grammar, **not** the vendor-blind settings
tree, because its name-shape and duplicate rules differ. One statement shape:

- `KEY "value"` → a **literal**, used verbatim (no interpolation — see below).

The model is an ordered `Vec<EnvBinding>` where
`EnvBinding { name, value: String, line }`.

> *(Superseded 2026-06-26.)* The original design also defined a `pass HOST_VAR`
> passthrough shape and a `source: EnvSource ∈ { Literal, Passthrough }`. `pass` was
> a reserved key. Both were removed — see the amendment note at the top. `pass` is
> now an ordinary identifier.

### `pass` semantics, and where the host env is read *(removed 2026-06-26)*

> This section described the removed passthrough: `pass FOO` resolved `FOO` from
> afkd's process environment, the host read happened once in the app layer (the sole
> `std::env` read), and the engine resolved a `Passthrough` against a host-env map
> injected as read-only data — exactly as it resolves `in_sandbox NAME` against the
> injected sandbox registry. A reachability walk collected the `pass`-referenced
> names reachable from each service (init/on_trigger/cleanup + every
> `run_workflow`-reachable workflow, with a cycle guard). All of this was deleted as
> a provable no-op (a child already inherits afkd's full env), retiring `EnvSource`,
> the host-env snapshot, and the walk. The original rationale is preserved in git
> history.

### Merge order (the contract)

At any spawn inside a service body, `extra_env` is composed lowest-to-highest, each
later layer winning a name clash:

1. the wiring-injected base (e.g. Trello creds on the trigger's base context),
2. the service `env { … }` baseline,
3. each enclosing `in_env { … }` scope, innermost last.

The service baseline is merged **after** the scratch-policy match in
`context_for`, so it reaches both the interval (`PerRunSubdir`) path and the
caller-prepared (`CallerPrepared`/Trello) path — the exact services carrying the
wiring-injected creds this feature composes with. Each `in_env` scope is applied by
the interpreter via `RunContext::with_env` as it descends; leaving the body restores
the prior environment by dropping the child context (pop-by-shadowing, like
`with_pushed_sandbox`).

### Clash with wiring-injected credentials — child wins

A conf `env`/`in_env` binding **overrides** a wiring-injected var of the same name
(it is layer 2/3 over layer 1). This is a deliberate shadowing tool, not an
accident. The secrets guidance is: **don't restate an injected credential in conf**
— simply rely on the inherited base (a child already inherits afkd's full env).
Declaring a literal value is config-as-data; it is not env-file loading, which
ADR-0003 still rejects.

### Validation

A binding walk over all four body lists (`workflow.steps` and each service
`init`/`on_trigger`/`cleanup`) plus each service `env` block checks, at load time:

- **name format** — `[A-Za-z_][A-Za-z0-9_]*` (`BadEnvName`).
- **intra-block duplicates** — the same name bound twice in one block collides
  (`DuplicateEnvKey`).

An empty `env`/`in_env` block is allowed (a no-op).

### v1 scope: no interpolation

A literal value reaches the spawn **verbatim**: `FOO "$HOME/x"` lands `"$HOME/x"`,
unexpanded. Interpolation (`${VAR}` expansion, command substitution) is deliberately
deferred — it would add an expansion grammar and an evaluation order to reason about.
The "I want the host's value" case needs no syntax: the child already inherits
afkd's full environment.

> **Amended by [ADR-0056](0056-env-var-references-in-config-values.md), 2026-07-10.**
> The `$VAR` half stands and always will: `FOO "$HOME/x"` reaches the spawn verbatim,
> because `$` belongs to the shell that runs a `run_cmd` and to the agent that reads a
> `prompt`, both of which expand it long after the config is loaded. What changed is
> that a *different* sigil, `@{env:NAME}`, interpolates an environment variable into
> any config value — an `env` binding's included — at **load** time, so a credential
> can be named without being written down. Unset or empty is a hard `validate` fault,
> never an empty string. This section's closing claim also stands: a child that wants
> the host's value verbatim still needs no syntax, since it inherits afkd's whole
> environment (through bwrap too — it is never given `--clearenv`).

> **Amended 2026-11-14 by [ADR-0085](0085-sandbox-environment.md).** Every claim above that
> a child inherits afkd's full environment holds for an unsandboxed child only. A sandboxed
> one starts with only the daemon's variables its sandbox's `env` lists; the `env` baseline
> and `in_env`, now `env.vars(…)`, still reach it whatever that list names, since they are
> the config's own values. bwrap is still never given `--clearenv`: the spawn chokepoint
> clears the whole launch's environment instead, so no value is put in an argv.

## Relates / extends

- **[ADR-0003](0003-env-and-cli.md)** — extends its environment section: declaring
  literal values is config-as-data (sanctioned), not the env-file loading it
  rejects.
- **[ADR-0015](0015-sandbox-scoping-and-worktree-union.md)** — `in_env` follows the
  same scoping-step shape (`in_` wrapper, push/pop-by-shadowing) as `in_sandbox`.

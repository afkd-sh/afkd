# ADR-0056 — Environment-variable references in config values

Status: accepted, 2026-07-10; amended 2026-11-14 by [ADR-0085](0085-sandbox-environment.md)
(a sandboxed child gets only the daemon's variables its sandbox names). A config-DSL addition that lets any string value read
a named environment variable at config-load time: `@{env:NAME}`. It exists so that
credentials — forge tokens, chat ids — can be named at their use site without ever
being written into the config file, and so that two services can carry two
different tokens without either name being baked into a vendor crate.

Scope: one new reference form resolved by the existing post-merge substitution pass
in `afkd-config` (ADR-0051), one new `ConfigError::UndefinedEnv`, and one new
`EnvLookup` seam on `ConfigLoader`. No grammar change, no lexer change, no vendor
or engine change.

This is the extension ADR-0051 deferred: *"Out of scope: … `const X from_env "…"`
env/secret sourcing (a future extension at the `@`-value seam)."* It lands at that
seam, as a reference rather than a declaration — see **Alternatives rejected**.

## Context

Before this, the DSL was literal-only. ADR-0023 §"v1 scope: no interpolation" said
so explicitly for `env { }` values, and the const pass (ADR-0051) substituted only
const references. A forge token therefore had to be typed into `afkd.conf`.

The obvious workaround — a per-vendor process-env fallback, e.g. the gitea trigger
reading `GITEA_API_TOKEN` when its `token` key is omitted — was implemented and
rejected in review. It bakes one magic variable name into a vendor crate, so a user
running two Gitea instances with two tokens cannot express that; and it makes the
config's meaning depend on a name that appears nowhere in the config.

## Decision — `@{env:NAME}`

A string value may contain `@{env:NAME}`. The substitution pass replaces it with the
value of environment variable `NAME`.

```conf
service work {
  trigger gitea { repo "acme/widgets"; token "@{env:GITEA_TOKEN_WORK}" }
  run { run_workflow handle_issue }
}
service personal {
  trigger gitea { repo "me/blog"; token "@{env:GITEA_TOKEN_PERSONAL}" }
  run { run_workflow handle_issue }
}
```

It is an ordinary `@{…}` interpolation, so it composes with everything already in
ADR-0051: it may sit inside a `const`, be glued to literal text, and appear in any
stringly-typed leaf the pass walks — trigger settings, `env` bindings, `work_dir`,
step operands, sandbox bind lists, agent `skills`. There is no per-key allowlist.

Because sandbox paths are substituted before the semantic pass validates them, a
bind path assembled from `@{env:…}` is absolute (or faults) *before* bwrap ever
sees it. This is a property interpolation has to have.

### Why not `$NAME`

`$` is already spoken for, by two different expanders that both run **after** this
pass:

- `run_cmd` strings reach `/bin/sh -c`, which expands `$VAR` at run time.
- `prompt` strings reach the agent, whose own shell expands `$VAR` later still.

In a large config, most `$VAR` occurrences are per-run values
(`$AFKD_SCRATCH_DIR`, `$GITEA_REPO`, `$GITEA_ISSUE_NUMBER`) that **do not exist at
config-load time** — they are minted per fire by the trigger. Claiming `$` for
load-time expansion would either erase them or force a per-key allowlist saying
which values expand and which do not.

Worse, expanding `$` inside `run_cmd` would leak secrets into the scrollback:
`ShellCommandRunner::narrate` echoes the command into the `[RUN]` log line *before*
the shell expands it. Today `run_cmd "curl -H $TOK"` narrates the literal `$TOK`.
Under load-time `$` expansion it would narrate the token. That ordering is the only
thing keeping credentials out of the log ring, and `in_env` already protects itself
the same way (it emits no narration at all, "its bindings carry secrets").

`@{env:…}` collides with neither expander. A const name cannot contain `:`, so the
const and environment namespaces cannot collide either. `@@{` remains the escape.

The corollary is a rule worth stating: **do not** write `@{env:TOKEN}` inside a
`run_cmd`. It would substitute at load time and print in every `[RUN]` line. Write
`$TOKEN` and let the shell expand it — afkd forwards its whole environment to every
child, including through bwrap, which is not given `--clearenv`.

> **Amended 2026-11-14 by [ADR-0085](0085-sandbox-environment.md).** That holds for an
> unsandboxed child. A sandboxed child gets only the daemon's variables its sandbox's `env`
> lists, so a confined `$TOKEN` expands only where that list names `TOKEN` or the config
> sets it.

### Undefined is a hard fault

An unset **or empty** variable is a `ConfigError::UndefinedEnv`, reported by
`afkd validate` at the reference's line and naming the variable.

Empty counts as unset. `export TOK=` is the same mistake as forgetting to export it,
and this reference exists to carry credentials: a silently-empty one interpolates to
`""` and authenticates as the anonymous user at the first poll — a 401 far from its
cause, or worse, a successful unauthenticated read. Shell `$UNSET` semantics (empty
string) are exactly the failure mode this design forecloses.

There is no `@{env:NAME:-default}` form. If one is ever wanted, it should arrive as
its own decision; a default silently papering over a missing secret is the same
failure this section rejects.

### Purity: the environment is injected, not read

ADR-0051 established that the substitution pass "never stats the live fs/env". That
still holds literally. `crates/config/src/env.rs` defines `EnvLookup`; the pass
resolves through it, and `ConfigLoader::builder().env(…)` decides what sits behind
it — `ProcessEnv` by default, a `HashMap` in tests. A config's meaning stays a
function of its text plus one declared input.

`resolve()` / `resolve_collecting()` take `&dyn EnvLookup` as a parameter rather
than reaching for `std::env`, which also means the pass's ~530 existing tests keep
running against a pinned environment and cannot be perturbed by the CI runner's.

## Consequences

- Credentials leave the config file. `sops exec-env secrets.enc.yaml 'afkd -i'` is
  the intended launch shape.
- Per-service credentials are expressible: a different variable name, nothing more.
- The gitea `token` key stays **required** (`require_present`). Its value may now be
  a reference. No vendor crate learns an environment-variable name; ADR-0023's "no
  process-env fallback" statement stands unamended.
- `afkd validate` gains a failure mode that depends on the ambient environment. This
  is intended — it is the point — but it means `validate` run without the secrets
  exported will report faults that a properly-launched `afkd` would not.
- A secret is now reachable by any config value, including `run_cmd`. That is opt-in
  and visible in the source text, unlike an implicit `$` expansion. See the rule
  above.

## Alternatives rejected

**Per-vendor process-env fallback** (`GITEA_API_TOKEN` when `token` is omitted).
One magic name per vendor; no per-service tokens; the config no longer says where
its credential comes from. Implemented, then reverted in favour of this.

**`$NAME` / `${NAME}` at the use site.** Collides with the shell and the agent, as
above. Would require a per-key allowlist and would leak secrets into `[RUN]`.

**`const TOKEN env "NAME"` — a declaration, not a reference.** Keeps the value
grammar untouched and is otherwise sound. Rejected only because it names the
variable at the top of the file rather than at the use site, which is where the
reader asks "where does this token come from?".

## Amendment (2026-07-23) — the lazy `@{env:…}` is reversed

A follow-up to ADR-0011 §4.3 had made three run-injected names
(`AFKD_SCRATCH_DIR`, `AFKD_INSTANCE`, `AFKD_INSTANCE_COUNT`) **deferred**: the const
pass short-circuited them to a literal (`Lookup::Deferred`) before ever reading the
daemon env, and four surfaces late-bound them at run time. That gave `@{env:NAME}` two
laws — a single-layer load-time resolve for most names, a lazy per-fire resolve for
three — with nothing in the text distinguishing them.

**The deferral is reversed.** `@{env:NAME}` goes back to this ADR's one
invariant — resolved against the daemon env at load, or a hard `UndefinedEnv` fault, **no
name exempt**. `Lookup::Deferred` is deleted; `@{env:AFKD_SCRATCH_DIR}` in a config value
is now an ordinary load fault, carrying a fix-column hint that redirects to
`@{run:scratch_dir}` (below) — the hint rides the existing per-variant fix string, not an
alias, so ADR-0069 has nothing to refuse.

**The env vars themselves do not move.** afkd still injects all three into every child's
environment, so `$AFKD_SCRATCH_DIR` in a `run_cmd` body or an agent prompt works exactly
as before (the shell/agent expands it; afkd expands nothing in `$`, ADR-0057 stays
reverted). Only the *config-value* spelling moved: the deferral is now
`@{run:scratch_dir}`/`@{run:name}` in the run-context namespace (ADR-0064 as amended),
which the const pass leaves literal and the four late-bind surfaces resolve from the
fire's `RunContext`. `instance`/`instance_count` get no config-value spelling — nothing
referenced them from a value — so `@{env:AFKD_INSTANCE}` in a value is simply a load
fault, strictly better than the mid-fire fault it used to give.

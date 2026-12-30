# ADR-0010 — Offline config validation: the `validate` command

Status: accepted; **implemented** as a single CLI slice.

Scope: adds a second command word — `validate` — that loads a config and runs it
through every layer the binary would on a real `run`, **stopping before the
supervisor starts**. It introduces no new config surface and no new I/O: it is a
read-only front-end over the existing `afkd-app` load + construction path. It
touches `afkd-cli` (a new route + render branch) and exposes one public wrapper
in `afkd-app`. It does **not** alter the DSL (ADR-0007), the provider model
(ADR-0006), or the env-handling policy (ADR-0003 §"environment handling").

## Context

afkd can parse and validate a config, but only as a side effect of `run`
(ADR-0003): the validation work happens, then the supervisor immediately starts
polling. There is no way to ask "is this config well-formed?" without launching
the thing. That gap costs us in three places:

- **Operators** editing `afkd.conf` cannot get a fast yes/no before committing
  or deploying — they have to start a run and watch it not crash.
- **Fixtures** (the golden configs) are not CLI-replayable: a fixture's expected
  verdict can only be reproduced by driving the library directly in a test, never
  by the shipped binary. (Recorded as a standing gap.)
- The hermetic load+construct path is already proven to work offline — the test
  `shipped_example_parses_and_validates` (`crates/app/src/lib.rs`) drives exactly
  `load()` → `build_services()` and is commented "a network-free guard." That
  capability exists; it just is not reachable from the command line.

ADR-0003's open question already anticipated "a `--config PATH` override … a
likely future ergonomic addition." A validation command is where that argument
first earns its place: you validate a *named* file, not just the one in the launch
directory.

### What "validation" means here, mechanically

Validation is split across two layers, both already present:

1. **Load-time** (`afkd-config`): lex → grammar → resolve includes →
   `validate::validate`. Catches syntax, name collisions, missing triggers,
   unknown properties, include cycles/depth.
2. **Wire-time** (`afkd-app`): `build_services` → `build_worker_router` +
   per-service trigger construction, which run the vendor factories. Catches
   `UnknownKind` and `InvalidSetting` (bad model, malformed trigger settings).

The second layer is the one `run` reaches and that a load-only check would miss —
and it is where the interesting vendor faults live. So `validate` must go all the
way through `build_services`, not stop at `load`.

## Decision

### A `validate` command that proves structure + construction, hermetically

`afkd validate [PATH]` loads the config at `PATH` (defaulting to the same
`afkd.conf` that `run` uses when omitted) and drives it through **both**
validation layers — load-time and wire-time construction — then **discards the
built services and reports**. It is the `run` path minus the supervisor:

```
run(config)      = build_services(config)? → supervise(...)
validate(config) = build_services(config)? → drop, return Ok(())
```

A clean config exits 0 with a short confirmation; any `ConfigError` is rendered
through the **existing** banner and exits 1; a usage problem (bad arguments) exits
2. These reuse ADR-0003's exit-code table unchanged.

### Scope boundary (the load-bearing decision)

`validate` proves the config **parses, resolves its includes, satisfies core
semantics, and constructs every provider's settings**. It deliberately does
**not** prove any of:

- that credentials are present or valid (Trello `api_key`/`token` are read from
  the config via `opt_scalar(...).unwrap_or_default()` — absent ⇒ empty string,
  never an error at construction; this is correct and intended),
- that a remote resource exists or is reachable (no Trello API call),
- that external tooling is installed (the `claude` CLI is never invoked),
- anything else requiring network, secrets, or a live environment.

Those are **connectivity/liveness** concerns, a different question from
**well-formedness**, and they belong to a future `doctor`-style command — not to
`validate`. We record the non-goals explicitly because the natural pressure on
this command is to "make it actually validate" by pinging the provider; doing so
would silently destroy the property in the next decision.

### Hermeticity is a contract, not a coincidence

`validate` MUST stay offline-safe: no network, no credential requirement, no
filesystem mutation, no process spawn. This holds today because every provider
factory is **pure at construction** — it validates and stores settings and defers
all I/O to run-time:

- `afkd-claude` settings validation is documented "Pure: no I/O, no process";
  the `claude` CLI is invoked only in `Worker::run`.
- `afkd-trello` `board_config` is documented "Pure: no I/O, no network"; the
  `TrelloClient` constructor stores key/token strings and makes no call; all REST
  traffic is deferred to poll/drive-time.

This ADR promotes that property from "happens to be true" to a **maintained
invariant**: provider factories must remain pure at construction, and the
`shipped_example_parses_and_validates` test (plus a new CLI-level test exercising
the `validate` route) is its guard. A change that makes a factory touch the
network at construction is a regression against this ADR, not a feature.

### Name: `validate`, not `check`

`validate` is the established convention for "is this config well-formed"
(`terraform validate`, `caddy validate`, `composer validate`). `check` was
considered — it has its own precedent (`cargo check`) — but the `cargo check`
association is invisible to afkd's users, who do not write Rust.
We standardize on `validate` and consider the matter closed.

### Surface (mechanical; the contract, not the implementation)

| Invocation | Effect |
|------------|--------|
| `afkd validate` | validate `afkd.conf` in the launch directory |
| `afkd validate PATH` | validate the config at `PATH` (includes resolve relative to it, per ADR-0002) |

- `validate` becomes the **second command word** alongside `run`; help stays a
  flag (ADR-0003 unchanged). At most one command word is still accepted.
- Like `run`, and unlike help/version, `validate` loads config — so it is exempt
  from ADR-0003 decision 6 (which only protects help/version/no-args from config
  faults). A config problem under `validate` is the *expected* output, surfaced
  through the structured `ConfigError` path, never a crash.
- Output on success is a single confirmation line (e.g. `afkd.conf: valid`) to
  stdout. Presentation lives in the CLI `render` module; `app`/`config` carry no
  terminal concerns (ADR-0003 §Output, unchanged).

### Separation of concerns

The command reuses, and lightly clarifies, the existing seam between
**constructing** the runtime and **executing** it. `build_services` is already a
pure construction step callable in isolation (the existing test proves it), so
`validate` needs only a thin public wrapper in `afkd-app` (`load` +
`build_services`, discard the result) — the CLI stays dumb (route + render), the
app owns orchestration, the providers own their own settings validation. No
keyword lists or provider knowledge leak into the front-end.

## Open questions

- **`--config PATH` for `run`.** `validate` introduces a path argument; whether
  `run` should accept the same `--config PATH` override (ADR-0003's open question)
  is now adjacent and worth revisiting, but is out of scope for this slice.
  *Resolved by ADR-0018:* `run` takes the same optional positional `PATH` (a
  positional, not a `--config` flag, for consistency with `validate`/`doctor`).
- **A `doctor` command.** The connectivity/liveness checks `validate` excludes
  (credential validity, board reachability, `claude` present) are a coherent
  future command. This ADR fixes only that they are *not* `validate`'s job; their
  own design is deferred.
- **Fixture replay.** `validate PATH` makes the golden fixtures CLI-replayable in
  principle; wiring the fixture harness to drive the binary (rather than the
  library) is a follow-up, not part of this slice.

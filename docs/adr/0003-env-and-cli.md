# ADR-0003 — CLI surface and environment handling

Status: accepted (Phase 1 — first vertical slice). **CLI surface partially
superseded by [ADR-0029](0029-implicit-run-default-command.md)** — running is now
the default action and the no-arguments path runs rather than printing usage; the
environment handling and exit-code table stand, the environment a sandboxed child inherits
amended by [ADR-0085](0085-sandbox-environment.md).

## Context
This slice defines afkd's command-line surface (modes, flags, exit codes, messages)
and how it reads its environment. Two settled decisions constrain it:
- **Decision 6** — `--version`, help, and the no-arguments usage output MUST work
  without loading or validating configuration, and must never fail because of a
  config problem. ONLY the run mode loads/validates config. This deliberately
  *rejects* loading the config before everything, where a broken config makes even
  `--version` fail.
- **Decision 2 (revised)** — afkd provides **no env-file mechanism at all**,
  not even an explicit flag. An `--env-file` override is not an idiomatic Rust
  CLI convention (it is a container/runtime-tool habit, e.g. `docker --env-file`,
  or the implicit Node-ism we already rejected). afkd reads configuration from
  the config file and the **process environment** directly (`std::env`); loading
  a `.env` is the user's responsibility via their shell or a tool like `direnv`.
  No `dotenvy` dependency. (This supersedes the earlier "explicit `--env-file`"
  decision recorded below.)

## Decision: the CLI surface

### Modes and flags
| Invocation | Effect |
|------------|--------|
| `afkd run` | the working mode: load + validate config, then describe services and (later) start the supervisor |
| `afkd --help` / `afkd -h` | print the help screen; exit success |
| `afkd --version` / `afkd -V` | print the bare version string; exit success |
| `afkd` (no args) | print the help screen to stderr; exit "nothing asked" |
| anything unrecognized | print refusal + the offending words; exit "could not route" |

`run` is the only command word. **Help is a flag, not a command.** An earlier
revision also accepted `help` as a mode word; that was dropped (this slice) in favour
of a single, idiomatic help mechanism — the conventional `-h`/`--help` flag. `afkd
help` is now just unrecognized input: it takes the refusal path (exit 2) like any
other unknown word. At most one command word is accepted.

### Startup ordering (the important redesign)
The binary parses arguments **first**, then dispatches:
- `--version`, `--help`/`-h`, and no-args resolve **entirely from the parsed
  arguments and a compile-time version string**. They never touch the
  filesystem, never load config, and cannot fail on a config problem.
- Only `run` proceeds to load and validate configuration (ADR-0002) and to set up
  per-run logging.

This order is the whole point of decision 6.

### Argument parsing: `lexopt`, not `clap`
We parse with **`lexopt`**, following ripgrep's choice and for the same reason:
total control over the surface. The spec demands behaviors clap fights:
- no-args prints the *full usage* but exits **2**, not 0;
- unrecognized input prints a *refusal* (not usage) and exits **2**;
- help/version must be answerable *without* the config-loading side effects clap
  would not know to suppress;
- exit codes are bespoke (2 for usage problems, 130 for forced interrupt).
`lexopt` is a tiny, allocation-light parser that hands us each argument so the
binary decides routing and exit code explicitly. clap's derive would buy a
generated help but cost us a fight with its built-in help/version/error exits.

### Output

Help / no-args (identical screen; differ only in stream + exit code — help to
stdout/exit 0, no-args to stderr/exit 2):
```
afkd <version>
Turn tasks from a configurable source into AI-driven changes.

USAGE
  afkd <command> [options]

COMMANDS
  run            Poll the backlog for the next task and carry it out.

OPTIONS
  -h, --help     Show this help.
  -V, --version  Print the version.

EXAMPLES
  afkd run        Carry out the next task, then wind down.
  afkd --help     Show this help.
  afkd --version  Print the version.

See https://afkd.sh for documentation.
```
The presentation is deliberately polished (this slice): a title line with the
program name (**bold**) and version, the tagline, **bold** section headers, the
aligned two-column layout for commands/options/examples, and a docs footer.
Styling uses **termcolor** with `ColorChoice::Auto`, so it auto-disables on a
non-TTY and honours `NO_COLOR`. Only `run` appears under `COMMANDS`; help is
listed under `OPTIONS`. All styling lives in the CLI's `render` module
(presentation); `app`/`config` carry no terminal concerns.

`--version`: the bare version string on stdout (e.g. `0.1.0`) — deliberately
unstyled and unadorned, the idiomatic `--version` output. The richer
presentation above is for help only.

Run mode with no service configured: a short message that there is no runnable
service configured; exit failure. (Refusal path — confirmed-live in the spec.)

Run mode with services: one descriptive line per service — name, trigger kind,
step count, working location — then (later slice) the concurrent supervisor.

### Errors and signals (rendering owned by the binary)
- A **structured `ConfigError`** (ADR-0001/0002): bold-red banner
  `Could not load configuration:`, then the specific reason; exit failure.
  - **Message policy (this slice).** An error states the problem clearly and,
    *only when the fault is actionable*, appends one **specific** hint — never
    speculative, preemptive boilerplate. The previous two blanket lines
    (`Check that the configuration file exists.` / `Verify the file is valid
    configuration.`) are **removed**: they fired on every fault, including ones
    whose message already pinpoints the problem, which is noise. Concretely:
    - For `unknown property`, `unknown trigger kind`, `unknown definition kind`,
      and `unknown step`, the validation/grammar layer computes the closest
      valid keyword for that context (a small Levenshtein distance, bounded so a
      wild typo earns no guess) and carries it as a `suggestion: Option<String>`
      on the error variant. The renderer formats it as `Did you mean \`x\`?` —
      e.g. `unknown property in agent block: modle (line 1)` →
      `Did you mean \`model\`?`. **SoC:** the set of valid keywords is
      config-domain knowledge, so it lives in the grammar (beside the
      productions that recognize those keywords) and is exposed to the front-end
      only as data via `ConfigError::suggestion()`. The renderer hard-codes no
      key lists.
    - A *missing main config file* keeps the structured fault; its message is
      self-sufficient (it names the file looked for, `afkd.conf`), so it needs
      no extra hint.
    - A genuinely generic fault (e.g. an unexpected internal error) may carry a
      single relevant hint; the two-line boilerplate is not resurrected.
  - A *missing main config file* is routed through this structured path (a clear,
    friendly fault), not the generic stack-trace path, consistent with decision 6's
    spirit.
- An **unexpected internal error** that escapes to the top boundary: bold-red
  `An unexpected error occurred`, a generic suggested fix, and the `anyhow` cause
  chain (the only diagnostic available); exit failure.
- **Interrupt** during run mode: first Ctrl-C asks the supervisor to stop after
  the current task and invites a second; a second Ctrl-C forces immediate exit
  with code 130. (Signal wiring lands with the supervisor slice; the exit-code
  contract is fixed now.)

### Exit codes
| Code | Name | When |
|------|------|------|
| 0 | success | a mode ran and succeeded — version printed, help printed, or run wound down cleanly |
| 1 | failure | run mode failed (e.g. no service configured); config could not be loaded; or an unexpected error reached the top boundary |
| 2 | usage | no mode named (usage shown); or unrecognized words (refusal shown) |
| 130 | interrupt | a second Ctrl-C forced an immediate quit during run mode |

`main() -> std::process::ExitCode`; the binary maps an `app`-level outcome enum
(ADR-0001) to these codes, so exit policy is unit-testable without a process.

## Decision: environment handling

### Process environment, read directly — and nothing else
afkd reads the values it needs (e.g. the run-log directory, credentials passed
through to worker helper scripts) from the **process environment** via
`std::env`, and provides **no file-loading mechanism of any kind**.

Two options were rejected:
- **Implicit `.env` auto-load** from the launch directory — a Node-ism that makes
  behavior depend on an invisible file in the working directory. Rejected.
- **Explicit `--env-file PATH` flag** — closer to idiomatic, but still not a
  conventional Rust CLI feature; it is a container/runtime-tool habit
  (`docker --env-file`) rather than something general-purpose Rust apps expose,
  and it adds a `dotenvy` dependency for a job the user's shell already does.
  Rejected per the revised decision 2.

**Choice:** `std::env` only. A user who wants values from a file loads them into
the environment themselves before launching afkd (`set -a; . ./.env; afkd
run`, or `direnv`). This keeps afkd dependency-free on this axis and matches how
idiomatic Rust CLIs treat the environment: read it, don't manage it.

> **Extended by [ADR-0023](0023-conf-declared-env.md).** The config can now *add* to
> a spawn's environment via a service `env { … }` baseline and an
> `in_env { … } { … }` scope — `KEY "value"` literals. This is config-as-data
> (declaring values), **not** the env-file loading rejected above. (The original
> `pass HOST_VAR` passthrough was removed 2026-06-26 as a provable no-op — children
> already inherit afkd's full env — which also retired the lone app-layer `std::env`
> snapshot, preserving "read it, don't manage it".)
>
> **Amended 2026-11-14 by [ADR-0085](0085-sandbox-environment.md).** A child inherits
> afkd's full environment only when it is unsandboxed; a sandboxed one gets only the
> variables its sandbox's `env` names, beside what the config sets for the run.

## Open questions
- Whether to add a `--config PATH` override (the spec fixes the config to a known
  name in the launch directory). Not added in this slice to stay faithful to the
  spec; noted as a likely future ergonomic addition. *Resolved by ADR-0010
  (`validate`/`doctor`) and ADR-0018 (`run`): the override is an optional
  positional `PATH`, not a `--config` flag.*

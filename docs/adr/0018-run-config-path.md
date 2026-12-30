# ADR-0018 — `run` accepts an optional config path

Status: accepted; **superseded by [ADR-0029](0029-implicit-run-default-command.md)** —
the optional positional `PATH` now attaches to the bare invocation. The deprecated
`run` alias this record assumed was **removed**
([ADR-0069](0069-no-backward-compat-before-1.0.md)): the bare word `run` is now read
as a config path, not a command word (`args.rs::run_word_is_now_a_positional_path`).

Scope: gives the `run` command the same optional positional `PATH` that
`validate` (ADR-0010) and `doctor` (ADR-0014) already carry. It closes ADR-0010's
"`--config PATH` for `run`" open question and ADR-0003's older "config-path
override" open question. It introduces no new config surface, no new I/O, and no
new vendor knowledge: `afkd-app::load` already accepts an arbitrary path, so the
change is confined to the CLI's argument parser, its dispatch, and the help text.
It does **not** alter the DSL, the provider model, or the exit-code table.

## Context

Today `run` is the one command word that refuses a path. `validate` and `doctor`
both take an optional positional `PATH` — omitted ⇒ the `afkd.conf` in the
launch directory, given ⇒ that named file. `run` alone hardcodes the default and
treats any positional as unrecognized input (`crates/cli/src/args.rs`,
`crates/cli/src/main.rs`):

```
afkd run               → loads afkd.conf in the launch directory
afkd run ./foo/myconf  → refused as unrecognized input
```

This asymmetry has no principled basis. The three commands all answer "locate and
load a config"; two let you name the file and one does not. ADR-0010 flagged this
directly as an open question ("whether `run` should accept the same `--config
PATH` override … is now adjacent and worth revisiting"), and ADR-0003 anticipated
a config-path override as "a likely future ergonomic addition." The underlying
capability is already present and proven: `afkd-app::load(path)` takes any path,
and `validate PATH` / `doctor PATH` exercise it from the command line. `run` simply
never wired its positional through.

## Decision

### `run` takes the same optional positional `PATH`

`afkd run [PATH]` loads the config at `PATH` (defaulting to the same
`afkd.conf` that `validate`/`doctor` use when omitted) and proceeds exactly as
before — plan the services, hand off to the supervisor. The path only changes
*which* file is loaded; everything downstream is unchanged.

```
afkd run               → loads afkd.conf in the launch directory   (unchanged)
afkd run ./foo/myconf  → loads ./foo/myconf, then supervises          (new)
```

Includes resolve relative to the loaded file (ADR-0002), identically to
`validate`/`doctor`.

### A positional, not a `--config` flag — for interface consistency

ADR-0010 phrased the open question as a `--config PATH` flag (echoing ADR-0003's
wording). We resolve it as a **positional**, not a flag, because `validate` and
`doctor` already shipped their config selector as a positional. Adding a flag only
to `run` would split the interface: three commands that all locate a config, two
by positional and one by flag. A flag *is* the more conventional choice for a
daemon with a strong default and an occasional override (`nginx -c`, `sshd -f`),
and in isolation `run --config` would be defensible — but matching the two
already-shipped commands is worth more than matching that external idiom, and
retrofitting `validate`/`doctor` to a flag would be a breaking change to a stable
surface for no functional gain. We standardize on the positional and consider the
spelling closed.

### What this is *not*

To keep the change to its one functional effect, this ADR deliberately does not
adopt the larger CLI ideas considered alongside it. They were weighed and set
aside:

- **No default command.** A bare path with no command word (`afkd .`,
  `afkd ./dir`) is **not** introduced. Running still requires the `run` word.
  This preserves ADR-0003's invariant that any bare word which is not a known
  command is a usage refusal — so a typo (`afkd srvices`) still refuses cleanly
  rather than becoming a failed run of a nonexistent path. Especially important
  for a tool that spawns and supervises processes: starting work must stay
  explicit.
- **No rename.** The config file stays `afkd.conf`; dropping the extension (to
  `Afkdfile` or similar) is orthogonal and out of scope.
- **No global/ambient config.** There is no "config next to the executable" and
  no filesystem-state-dependent bare invocation. `afkd` with no arguments still
  prints usage and never loads or runs anything.

### Surface (mechanical; the contract, not the implementation)

| Invocation | Effect |
|------------|--------|
| `afkd run` | load + run `afkd.conf` in the launch directory (unchanged) |
| `afkd run PATH` | load + run the config at `PATH` (includes resolve relative to it) |
| `afkd run A B` | usage refusal — at most one positional, identical to `validate`/`doctor` |

- `run` keeps its existing exit behavior (ADR-0003): a missing/unreadable or
  ill-formed config surfaces through the structured `ConfigError` path → exit 1; a
  config with no runnable service → exit 1 via the run-mode refusal; a clean run
  blocks in the supervisor until shutdown.
- A surplus positional (`run A B`) is unrecognized input → exit 2, the same rule
  `validate`/`doctor` already apply. The parser already collects only the first
  positional and routes the rest to the refusal list, so this falls out for free.
- Help stays a flag; at most one command word per invocation (ADR-0003 unchanged).

### Separation of concerns

The change lives entirely in the CLI's route/render layer. `Route::Run` gains the
`Option<String>` payload that `Route::Validate`/`Route::Doctor` already carry; the
dispatch resolves it with the same `unwrap_or_else(|| DEFAULT_CONFIG_NAME)` the
other two modes use; the help row gains `[PATH]`. `afkd-app` is untouched — its
`load`/`run` entry points already take a path — and no provider or keyword
knowledge enters the front-end. The CLI stays dumb (route + render), the app owns
orchestration.

## Open questions

- **Directory-valued `PATH`.** Whether `PATH` may name a *directory* (resolving to
  the `afkd.conf` inside it, so `afkd run .` works) is a natural follow-up. It
  would belong to a shared resolution step applied uniformly to all three commands,
  not to `run` alone, and is deferred. This ADR keeps `PATH` a file path, matching
  `validate`/`doctor` as shipped.
- **Default command / config rename.** The `afkd .` default-command and the
  `afkd.conf`→`Afkdfile` rename were considered and set aside (see *What this
  is not*); either could be revisited as its own ADR if the ergonomic case grows.

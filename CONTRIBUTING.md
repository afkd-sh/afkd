# Contributing to afkd

## The workspace — 16 product crates

Sixteen product crates, grouped core → effects → backends → vendor → frontend and
anchored to the members list in [`Cargo.toml`](Cargo.toml). The dependency
arrows only point one way, and the rule the layering enforces is that the core
knows no vendor: nothing in `lang`, `engine`, `sandbox` or `system` may name
Claude, Codex, or Bubblewrap. Issue trackers are not in the workspace at all: each is a
plugin an operator installs. `xtask` is dev tooling and sits outside the DAG.

```mermaid
flowchart TD
  subgraph core["core — pure logic, vendor-blind"]
    lang[lang]; lang_derive[lang-derive]; engine[engine]; sandbox[sandbox]
  end
  subgraph effects["effects"]
    system[system]
  end
  subgraph backends["backends"]
    bwrap[bwrap]; netguard[netguard]
  end
  subgraph vendor["vendor — triggers · workers"]
    drive[drive]; claude[claude]; codex[codex]
  end
  subgraph frontend["frontend — the shipped product"]
    tui[tui]; wire[wire]; plugin_host[plugin-host]; client[client]; app[app]; cli[cli]
  end
  core --> effects --> backends --> vendor --> frontend
```

| Crate | Owns |
|---|---|
| [`lang`](crates/lang) | the afk language ([reference](docs/language/reference.md)): lexer to checked program, the runtime config model it lowers onto, and the load |
| [`lang-derive`](crates/lang-derive) | proc-macro: derives `StripSpans` over the runtime config model |
| [`engine`](crates/engine) | the step interpreter, the trigger seam, the supervisor |
| [`sandbox`](crates/sandbox) | the `ResolvedPolicy` algebra and the `Confiner` port (ADR-0011) |
| [`system`](crates/system) | effectful adapters: command, fs, git worktree, clock, signal |
| [`bwrap`](crates/bwrap) | a `Confiner` implementation for Bubblewrap |
| [`netguard`](crates/netguard) | a jail's network walls (ADR-0084): `afkd jail-net`'s Landlock rules, seccomp supervisor and proxy |
| [`drive`](crates/drive) | the unit-drive spine a plugin trigger runs on |
| [`claude`](crates/claude) · [`codex`](crates/codex) | the two `engine::Worker` implementations |
| [`tui`](crates/tui) | the `afk top` view-model and its ratatui shell |
| [`wire`](crates/wire) | the daemon–client contract: the control wire, the answers a daemon serves, and the home files both sides read |
| [`plugin-host`](crates/plugin-host) | the installed-plugin tier: install, update and uninstall, the plugin index and fetch, and the trigger, worker, call and action protocols |
| [`client`](crates/client) | the daemon's clients: the dial the one-shot verbs share, `afk status`, `runs`, `stop`, `reload`, `queue` and `@host doctor`, the calls a run makes to a daemon, and the `afk top` client with its on-attach backfill |
| [`app`](crates/app) | the daemon: the run loop, the control listener, autoscale, reload, status, claims and due; wires config → plan → run and selects the backends |
| [`cli`](crates/cli) | the thin binary and its argument parsing |

## The confinement seam

Every command an agent runs crosses **one** confinement seam: `Confiner::confine`
in [`crates/sandbox/src/lib.rs`](crates/sandbox/src/lib.rs), which is fail-closed
by construction — a policy that asks for confinement on a box with no backend
fails the spawn rather than running it unconfined. `lang`, `engine`, `system` and
`sandbox` name no backend at all; the single place that says the word `bwrap` is
[`crates/app/src/confinement.rs`](crates/app/src/confinement.rs), whose module doc
records why the choice belongs to the wiring crate (ADR-0011).

## Working on the code

[`docs/agents/`](docs/agents/README.md) has the rules for a change: what holds for
all of it, the code, the tests, the commit and the review.

`tools/bcx` is the gate. It runs from a cold tree — a fresh target of its own
in memory, under `${TMPDIR:-/tmp}`, removed when it ends, so the usual `target/`
is left as it was — then `cargo fmt --all --check`,
`cargo clippy … -D warnings`, `cargo build` and `cargo test` under a
600-second group-kill watchdog, each cargo step `--workspace --locked` — and
finishes with a release build. Its test step skips the adversarial cases
(`-- --skip adversarial::`), which CI's still runs, so a green `bcx` predicts a
green CI for everything but them. Those cases measure CPU time, which grows with
the host's load, so `tools/timing-tests` runs them alone, after a green gate and
while the machine is otherwise quiet. `tools/gate` is the same gate warm
(`tools/bcx --warm`), in the usual `target/`, for the work on a change. `tools/tt`
is the test suite alone, `tools/rx` runs afk from the tree, `tools/soak` loop-runs
the concurrency-heavy engine tests, and `tools/README` documents the rest.

CI ([`.github/workflows/ci.yml`](.github/workflows/ci.yml)) runs the same steps in
the same order: Format, Clippy, Docs, Build, Test. The install script's tests need
`curl`, `dash` and `busybox` on `PATH` and fail without them. On Debian and Ubuntu,
`busybox` is the `busybox-static` package, which CI installs before Test.

House rules: `rustfmt.toml` wraps at 100 columns, `unreachable_pub` is warned in
the workspace lints and denied by clippy's `-D warnings`, a Rust file has at most
800 lines without its tests, which `crates/cli/tests/file_length.rs` holds, and
`--locked` is everywhere because `Cargo.lock` is committed. There are
**390+ test files across the workspace**, most of them colocated `#[cfg(test)]`
modules rather than integration tests.

Coverage is not gated. `cargo llvm-cov --workspace --ignore-filename-regex
'(crates/[^/]+/tests/|tests/common/|crates/xtask/)' --summary-only` measures it over
production code and needs `cargo-llvm-cov`. Inline `#[cfg(test)]` modules count with
the file they sit in. On the pinned stable toolchain llvm-cov reports lines and
regions, not branches.

Commits follow [Conventional Commits](https://www.conventionalcommits.org/en/v1.0.0/)
in lower case, as `git log` shows them: `<type>(<crates>): <what it does>`. The
subject is one line of at most 72 characters with no full stop at the end, and
says what the change does. A blank line follows it, then a body of a few lines
on why, wrapped before column 80, when the subject does not say it all; without
that blank line git reads the whole first paragraph as the subject. Trailers
come last, after a blank line of their own. No commit carries a
co-author trailer: `.claude/settings.json` holds any Claude Code session started
in the repo to that, turning off the attribution Claude Code adds and running
`tools/no-co-author`, which refuses a tool call that writes one. `tools/commit-msg`
refuses a message that strays from this; link it in with
`ln -s ../../tools/commit-msg .git/hooks/commit-msg`. What a message says, and the
version each commit raises, are in
[`docs/agents/40-commit.md`](docs/agents/40-commit.md).

The part no contributor guesses: **the prose is under test.**
`crates/cli/tests/config_manuals.rs` drives every `conf` fence in `README.md`, in
both config manuals and in the LLM primer through the *real* `afk validate`
binary; scrapes the CLI pages' commands, options and exit codes against the
binary's own `--help`; and holds `README.md`'s fences and install copy and this
file's counts and graph to the checkout — the crate count, the gallery count, the
test-file floor, the workspace graph, and the install blocks in `README.md`, the
two `curl` lines and the `cargo install` block, that are byte-for-byte copies of
`docs/getting-started.md`'s. Change the shape of a documented surface and
`cargo test` says so.

## The site

[afkd.sh](https://afkd.sh) publishes this repository's manual (`docs/`),
`examples/gallery/`, the LLM primer and `install.sh` (served as it stands),
and uses `crates/lang` (built as WebAssembly into the site's checker module)
and the grammar in `tools/vscode-afkd`. Nothing in this repository builds the
site, so a change that alters what it publishes says so in its commit message.

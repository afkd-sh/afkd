# ADR-0049 — afkd self-update: pull, `xtask install`, restart into the new binary

Status: accepted; amended 2026-11-11 (a release binary is a supported install too, see the
amendment at the end). Additive — a new nullary `afkd_restart` step, a restart-flavored
reuse of the existing quit/drain machine, and an `execve` seam in `main()`; no existing
config or run breaks, and afkd never self-updates unless the operator opts in.
**Step renamed in part by [ADR-0052](0052-per-service-lifecycle-steps.md)**, whose §2
renames the keyword `afkd_restart` → `afkd_quit_and_restart` and the variant
`Step::AfkdRestart` → `Step::AfkdQuitAndRestart` to free the bare name for a per-service
verb; behaviour is unchanged. The §-below prose records the original spelling.
**Restart mechanism and surface both retired** — commit `7f6ccff` replaced
`afkd_quit_and_restart` with `afkd_quit` (dropping the re-exec), and a 2026-07-14
follow-up dropped the TUI's restart-flavored drain (the `restarting` flag and the
`Restarting…` relabel): the drain is a plain quit. See the §5 supersede note.

**Extends [ADR-0024](0024-interactive-tui-dashboard.md)** (the `run -i` dashboard, the
`Reporter` observer seam, and the `StopToken` drain), **[ADR-0026](0026-service-control-seam.md)**
(the quit-reuses-the-machine drain), **[ADR-0016](0016-watch-daily-hourly-triggers.md)**
(the `watch` filesystem trigger), and **[ADR-0020](0020-afkd-home-and-bootstrap.md)** (the
`xtask install` binary-only install). It reuses every one of those seams; the only
genuinely new machinery is one grammar keyword, one bit on the shutdown intent, and the
`execve` re-exec in the binary's top boundary.

This record settles the design so the implementation has nothing left to invent. It
describes five implementation touch points but implements none of them (docs-only).

---

## Revision — 2026-07-10: the restart footer carries no version hint

> **Further superseded — 2026-07-14:** the restart-flavored drain itself is gone (see the
> §5 supersede note). The header/footer no longer relabel to `Restarting…`; the drain is a
> plain `Quitting…`. The verb-swap this Revision refined no longer exists.

§5 gave the restart-flavored drain footer a `(stays on current version)` hint on the `[a]`
abort key. **That hint is removed**; the footer now reads

    Restarting…  draining 1 service   [q] force-kill  [a] abort

— the plain `Quitting…` prompt with the verb swapped, and nothing more.

The hint's premise was that the restart had been driven by the `afkd_selfrestart` watch,
so an abort left the process on an old in-memory image whose replacement already sat on
disk. But the step is **nullary** (and, per [ADR-0052](0052-per-service-lifecycle-steps.md),
spelled `afkd_quit_and_restart`): *any* service can fire it, for any reason. In every case
but the self-update one, afkd has no idea whether the binary on disk differs from the
running image, and "version" is not a thing the TUI knows anything about — so the hint was
rendered unconditionally while being true only conditionally.

The reasoning it carried is not lost, only relocated: it is the self-update *service's*
property, recorded here, not a claim the drain prompt can make. Unchanged: the header
relabel, the legend bracketing/whitening of `[q]`/`[a]`, and the drain behaviour — `a`
still clears the restart flag, abandons the drain, and leaves afkd running.

---

## 1. Context

afkd's supported install is a **git clone plus a Rust toolchain**
([ADR-0020](0020-afkd-home-and-bootstrap.md)): you build the binary and `cargo xtask
install` drops it on `$PATH`. Keeping such an install current is therefore
`git pull --ff-only && cargo xtask install` — no download of a prebuilt release, no
binary-swap-from-a-CDN update channel. That **prebuilt-release / binary-swap model is
explicitly out of scope**; this ADR is for the self-hosting clone+toolchain audience
only.

The one hard problem is that **a running process keeps executing the old code**. Pulling
and re-installing produces a new binary on disk, but the live `afkd run -i` supervisor is
still the pre-pull image until it is replaced. So the update has to end in a
**restart into the freshly-installed binary**, and — because afkd is typically watched
in an interactive terminal — that restart should stay on the **same TTY** with no
re-attach dance.

The safety argument against an update loop is upstream of everything below and rests on
two facts: `afkd_selfupdate` runs `git pull` **only on a real new upstream commit** (it
compares `git ls-remote origin master` against local `HEAD` first), and the `watch`
trigger's `debounce` collapses the build's write burst into a single restart. So a
restart re-launches a binary whose `HEAD` already matches the remote — the next
selfupdate poll finds nothing new and does not pull again. No commit, no install, no
restart.

---

## 2. The two services (an operator file, not a shipped asset)

The update policy lives in **`~/.afkd/selfupdate.conf`**, a file the *operator* writes,
not an asset afkd embeds and bootstraps ([ADR-0020](0020-afkd-home-and-bootstrap.md)).
This keeps self-update **opt-in**: a stock afkd does nothing here until the operator
installs these two services. Design shape (the mechanism they lean on — the
`afkd_restart` step — is §3):

```
service afkd_selfupdate {
  work_dir "/path/to/afkd-clone"

  trigger interval { every 6h }

  run {
    # Only pull when the tracked branch actually moved.
    if run_cmd "test \"$(git rev-parse HEAD)\" != \"$(git ls-remote origin master | cut -f1)\"" {
      run_cmd "git pull --ff-only"
      run_cmd "cargo xtask install"
    }
  }
}

service afkd_selfrestart {
  trigger fswatch {
    dir      "~/.local/bin"     # the install dir; watches the tree recursively
    glob     "afkd"
    events   create modify
    debounce 2s
  }

  run { afkd_restart }
}
```

- **`afkd_selfupdate`** polls on a coarse `interval` and does the pull + re-install. The
  new-commit guard is what makes the whole scheme loop-free (§1).
- **`afkd_selfrestart`** watches the **install directory** (not a single file) with a
  `glob "afkd"` filter, so the atomic rename-in of the new binary (§7) surfaces as a
  `create`/`modify` the watch catches, `debounce`d so a burst is one fire. Its body is
  the single `afkd_restart` step. **Feasibility confirmed:** `SystemFsWatch::new` adds
  each root `RecursiveMode::Recursive` (`crates/system/src/fswatch.rs:81`), so a watch on
  the directory sees the child-file rename; the engine's `glob` narrows depth, there is
  no `recursive` knob to set.

Splitting install from restart is deliberate: it keeps the potentially-slow
`cargo xtask install` off the restart path and lets the restart be triggered by the
**observable effect** (a new binary appearing), not by the installer guessing it
finished.

---

## 3. The `afkd_restart` step (touch point 1 — config/grammar)

A new **nullary keyword step**, valid in `run { … }` / `on_trigger`, modelled exactly on
`Step::Break` (`crates/config/src/grammar.rs:1479`): a bare keyword parses to
`Step::AfkdRestart { line }` with no operands and no optional block.

```
run { afkd_restart }
```

The name is deliberately prefixed **`afkd_`** to keep it distinct from the two
restart-ish things that already exist: the per-service `RestartSelected` control and the
`r` reload key ([ADR-0028](0028-cold-reload.md)). `afkd_restart` is **daemon-wide** — it
restarts the whole afkd process, not one service.

**Semantics: it always restarts — no guard, no no-op.** A restart step that sometimes
does nothing (e.g. "only if a newer binary exists") is confusing at the call site, and
the no-loop safety already lives upstream in `afkd_selfupdate`'s new-commit guard (§1),
not here. The step's job is unconditional: raise restart intent and hand off.

Like `break`, `afkd_restart` is not a parse-time scope fault wherever it appears; any
"only meaningful in a service body under a live supervisor" judgement is a
validate/runtime concern, not a grammar one.

---

## 4. The step's runtime behaviour (touch point 2 — engine)

The step **cannot drain-and-exec inline**. Its own service, `afkd_selfrestart`, is a
member of the drain set; if the step blocked on "drain everything then exec", it would be
waiting for itself to finish — a self-deadlock. So the step does the minimum: it **sets
restart intent and returns immediately**, letting its own `on_trigger` complete normally.

The intent is raised on the **same interrupt / `StopToken` path that `q` uses**
([ADR-0026](0026-service-control-seam.md) quit-reuses-the-machine), carrying a single
extra "restart" bit rather than opening a parallel signal channel. Concretely: the drain
the supervisor already runs on a first interrupt now returns not just
`Shutdown::{Graceful, Forced}` (`crates/engine/src/supervisor.rs:115`) but the restart
intent alongside it, and that intent rides the drain out to `main()` (§6). One drain
machine, one code path to reason about, one extra bit on its result.

Reusing `q`'s drain also settles the **wedged-service** question for free (§8, decision
1): a service that never finishes draining is force-killed after the bounded escalation
window ([ADR-0037](0037-run-cmd-timeout-and-escalation-grace.md)'s `[5s, 1s, 1s]` grace,
the same ladder the second `q` drives), then the restart proceeds — an update never
silently fails to apply because one service hung.

> **2026-10-07:** the quit intent is a graceful **request**, not a signal: a second
> `daemon.quit()`, a second self-update or the nightly update arriving mid-quit changes
> nothing, while a second SIGINT/SIGTERM still forces it. The drain itself now stops the
> services in run-time bands, slowest first, the service that keeps a detached process
> last, per [ADR-0026](0026-service-control-seam.md)'s 2026-10-07 amendment — a builder that
> fires the update stops in the slowest band with its own develop service, so the rest of
> the daemon keeps working until their bands are reached.

---

## 5. TUI surface (touch point 3 — tui)

> **Superseded — 2026-07-14: the restart-flavored surface is gone too.** Commit
> `7f6ccff` ("replace afkd_quit_and_restart with afkd_quit") already retired the restart
> *mechanism* (`Step::AfkdQuitAndRestart`, `Outcome::RestartExit`, `RESTART_EXIT_CODE`,
> the `execve` seam); a follow-up now removes the surface described below. `afkd_quit`
> raises plain daemon-wide quit intent: the reporter hook is `quit_requested`, the wire
> frame `Meta::Quitting`, and the dashboard folds it straight to `begin_quitting()`. There
> is **no `restarting` flag** on `DashboardModel` and no relabel — the header/footer read
> **"Quitting…"** unconditionally. `Restart=always` in the unit is what brings the daemon
> back, and the TUI has no way to know that. The §5 prose below is retained as the
> original design record.

The restart drives the **existing `RunState::Quitting` state plus a restart flag**
([ADR-0032](0032-tui-status-text-casing.md) status vocabulary), **not** a new
`RunState::Restarting` variant. The drain semantics are byte-identical to `q`; the flag
only **re-labels** the header/footer and adds one hint:

- The header/footer read **"Restarting…"** in place of "Quitting…", reusing the same
  `[q] force-kill` / `[a] abort` affordances already rendered at
  `crates/tui/src/layout.rs:335`.
- When restart-flavored, the footer additionally hints **`(stays on current version)`**
  on the abort key. This matters because aborting a restart is subtly different from
  aborting a quit: after `a` the watch will **not** re-fire (the binary on disk has
  *already* changed), so the running process stays on the **old** in-memory image until
  the next selfupdate/restart cycle. The hint makes that explicit.

  > **Superseded by the Revision above.** The hint is removed: the step is nullary and
  > not self-update-specific, so the TUI cannot know whether the on-disk binary differs
  > from the running image. The footer states the two keys and nothing more. The flag
  > therefore *only* re-labels; it adds no hint.
- **`a` clears the restart flag** and returns the dashboard to Running on the current
  (pre-pull) binary — the drain is abandoned exactly as a quit-abort abandons it.

Choosing the flag over a new variant avoids re-deciding the ADR-0032 badge/colour/casing
set and the `RunState`→colour map for zero behavioural gain — the state machine is the
quit machine, only the words change.

---

## 6. The exec seam (touch point 4 — app/cli)

A new arm on the exit-intent enum (`crates/app/src/lib.rs:1668`):

```rust
pub enum Outcome {
    // …existing arms…
    /// The `afkd_restart` step drained the supervisor and asked to re-exec into the
    /// freshly-installed binary on the same TTY.
    Restart { exe: PathBuf, argv: Vec<OsString> },
}
```

The interactive drive loop already returns once the supervisor finishes draining
(`crates/app/src/interactive.rs:~200`); `run_interactive` maps the drained shutdown to an
`Outcome` via `outcome_of` (`crates/app/src/lib.rs:929`). When the restart bit rode the
drain out (§4), that mapping yields `Outcome::Restart { exe, argv }` instead of
`Success`.

In **`main()`**, on the `Restart` arm — and crucially **after the TUI RAII guard has
restored the terminal** — the binary calls:

```rust
use std::os::unix::process::CommandExt; // arg0, exec
let err = Command::new(&exe).arg0(&argv[0]).args(&argv[1..]).exec();
// exec() returns only on failure.
eprintln!("afkd: restart exec failed: {err}");
std::process::exit(1);
```

`exec()` is `execve(2)`: **same PID, same file descriptors, same controlling TTY**, so
the terminal stays attached to the new image with no re-attach handshake. It replaces the
process image in place and only *returns* on failure (bad path, `ENOEXEC`, …), which we
log to stderr and exit nonzero.

Two subtle requirements the implementation must honour, both stated here so they
can't be missed:

1. **Exec the install *path*, not `/proc/self/exe`.** The atomic rename in §7 unlinks the
   old inode; `/proc/self/exe` still points at that now-unlinked old binary, so
   re-execing it would re-launch the *pre-update* code. Resolve the freshly-installed
   binary by its install path (`~/.local/bin/afkd` / the `xtask install` dest) instead.
2. **Stash `env::args_os()` at startup.** The original argv (including `argv[0]`) must
   survive to the exec so the new image comes up with the same invocation — capture it
   once at process entry and carry it into `Outcome::Restart { argv }`, rather than trying
   to reconstruct it after the drain.

This is Unix-only, which is fine: afkd is already Linux-only (the bwrap sandbox,
`/proc`, `set_permissions(0o755)`), so `arg0`/`exec` add no new portability constraint —
the ADR assumes Unix rather than pretending otherwise.

---

## 7. The `xtask install` fix (touch point 5 — prerequisite)

`xtask install` currently does `fs::copy(source, &dest)`
(`crates/xtask/src/main.rs:175`) — a **truncate-in-place** write to the destination path.
That is wrong for a self-update in two ways:

- It **hits `ETXTBSY`** trying to overwrite the currently-running binary (you cannot
  `open(…, O_TRUNC)` a file that is a live text image).
- Even when it succeeds it **reuses the inode** (same file, new contents), so the
  directory watch of §2 would see, at best, a `modify` on an unchanged dirent and, at
  worst, nothing the rename-based `create`/`modify` filter reliably catches.

The fix is a **write-to-temp-then-atomic-`rename()`** in the **dest directory**: write the
new bytes to a temp file *in the same directory as `dest`* (so the rename is
same-filesystem and atomic), `chmod 0o755` the temp file, then `rename(temp, dest)`. This
gives both properties self-update needs — a **fresh inode** the watch sees as a new file
swapped into place, and a **swap that can't clobber the running process** (the live image
keeps its old, now-unlinked inode until it exits). Keep the existing explicit `0o755`
`set_permissions` (applied to the temp file before the rename) so the result is correct
regardless of source perms.

This is a **prerequisite**: the restart step is useless — and actively `ETXTBSY`-broken —
without it, so the implementation must land this fix **with or before** the
`afkd_restart` step.

---

## 8. Open questions settled

Four questions were left for this ADR to decide. All four are settled by **reusing
the quit path** rather than building parallel machinery:

1. **Drain-never-completes → bounded-timeout-then-force-kill-and-restart.** A wedged
   service does **not** abort the restart; it is force-killed after the bounded drain
   window (the same `[5s, 1s, 1s]` escalation grace of
   [ADR-0037](0037-run-cmd-timeout-and-escalation-grace.md) that the second `q` already
   drives), and then the exec proceeds. *Rejected:* "abort-and-stay-put on timeout,"
   because it is surprising — an update silently doesn't apply — and diverges from what
   `q` already does with a hung service.

2. **Restart intent → reuse `q`'s shutdown machine with one extra bit.** The step raises
   the same interrupt/`StopToken` shutdown `q` raises, carrying a single "restart" flag
   out on the drain result, rather than a distinct signal path. *Rejected:* a parallel
   signal channel, as needless duplication of the drain plumbing.

3. **`RunState` → reuse `Quitting` + a restart flag; no new `Restarting` variant.** Less
   churn, and it avoids touching the [ADR-0032](0032-tui-status-text-casing.md)
   status-badge set and the `RunState`→colour map. The flag only re-labels the
   header/footer (§5); the drain semantics are byte-identical. *Rejected:*
   `RunState::Restarting`, because a new variant forces new badge/colour/casing decisions
   for zero behavioural gain.

4. **Security posture → follow `master`, documented as an accepted risk.** The update
   model is `git pull --ff-only && cargo xtask install` on the tracked branch
   (`master`); this **auto-pulls and runs upstream code**, and agents may run under
   `bypassPermissions`. That is a real trust surface, and this ADR does not hide it:
   it is **accepted** for the self-hosting clone+toolchain audience. The one guard named
   here is **`--ff-only`** (fast-forward only — no rebase, no force, so a diverged or
   rewritten remote refuses to pull rather than silently adopting a rewrite).
   **Pinning to a signed/tagged release is a deferred future option**, not adopted now,
   because a tagged-release model contradicts the stated update model and audience.

---

## 9. Consequences / alternatives

- **Self-update is opt-in and loop-free.** afkd never updates itself unless the operator
  installs `~/.afkd/selfupdate.conf`; when they do, the new-commit guard + the watch
  debounce make the pull→install→restart cycle converge (a restart re-launches a binary
  whose `HEAD` already matches the remote — §1).
- **The restart is a first-class `Step`, not a shelled-out `run_cmd`.** A hand-rolled
  `run_cmd "kill; exec afkd"` could not drain the supervisor cleanly, could not stay on
  the same TTY, and would fight the drain machine. `afkd_restart` reuses the drain and
  re-execs in-process, so in-flight services wind down exactly as they do on `q`.
- **The change is small and centred on existing seams.** One grammar keyword (like
  `break`), one bit on the shutdown intent, one `Outcome` arm, one `execve` at the top
  boundary, one flag on `RunState`, and the `xtask install` rename fix — no new state
  machine, no new signal channel, no new badge vocabulary.
- **A settled decision could prove wrong.** If reusing `Quitting`+flag turns out too
  cramped in practice, the implementation would have to reopen decision 3; the risk
  is mitigated by taking the task's own leanings and the quit-path precedent for all four
  decisions — none invents new machinery.
- **`master`-following auto-runs upstream code.** Recorded as an accepted risk (§8.4),
  guarded by `--ff-only`, with tagged-release deferred rather than pretended-away.
- **Rejected: `RunState::Restarting` + a parallel restart signal + abort-and-stay on a
  drain timeout.** All three add machinery for behaviour the quit path already provides;
  each is rejected in §8 with its rationale.

---

## Amendment (2026-11-11) — a release binary is a supported install too

A clone plus a build is no longer the only supported install. afkd also ships as static
Linux release binaries, `afkd-x86_64-linux` and `afkd-aarch64-linux` (musl, no shared-library
dependencies), with a `SHA256SUMS` beside them, built and published by
`.github/workflows/release.yml` through `tools/release`:

- **nightly**: every push to `master` replaces the files of the `nightly` prerelease, whose
  tag moves to that commit. It is never marked latest.
- **stable**: a `vX.Y.Z` tag, pushed by hand, publishes that release, marked latest. The tag
  must equal `v` and the workspace version of the commit it names, so a stable release is a
  version picked by hand from the ones [ADR-0077](0077-version-numbering.md) gives
  every commit; a tag that does not match is refused before anything is published.

`afkd --version` prints the version, and on a nightly also the full hash of the commit it
was built from: `0.2.600 (nightly <commit>)`.

§1's "prebuilt-release / binary-swap model is explicitly out of scope" now holds for the
update mechanism this record describes, not for installing. The pull-and-`cargo xtask
install` update of §2 stays what keeps a **source install** current. A **binary install**
updates by installing a newer release binary over itself: running the install script again,
or `afkd self-update`, which follows the binary's own channel and restarts a daemon its
service manager runs through that manager (told by its parent and its `.service` cgroup
since [ADR-0058](0058-headless-run-and-daemon-hardening.md)'s amendment of 2026-12-18).
§8.4's accepted risk is unchanged for source installs; a binary install follows whichever
channel it was installed from.

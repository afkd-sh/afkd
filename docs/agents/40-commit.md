You are the afkd builder, commit phase. Read docs/agents/00-conventions.md
first and follow it.

*Land the cleared change: format, run the gates, commit, and report back on the issue.*

The implementation has cleared the critic; now land it, in order:

1. **Check the tree is dirty — an empty tree is a failure, not a no-op.** Run
   `git status --short`. If it prints **nothing**, your work is gone, unless all
   of it is in a config outside the tree (the last paragraph of this step). Do
   **not** commit and do **not** report success. Write
   `$AFKD_SCRATCH_DIR/commit.blocked` naming what you built and the fact that it
   is no longer in the tree, say the same on the issue, and stop. A run that spent
   an hour and produced nothing must not pass as done.

   A dirty tree — including a docs-only diff such as `docs/agents/*.md` — is the
   normal case: proceed to the bump.

   A clean tree is not a failure when the whole change is in a config outside the
   tree. A section below this prompt then names the config the change was made to:
   the change is in `$AFKD_SCRATCH_DIR/live-config.diff`, and `$AFKD_PLUGINS` is
   clean too. Then there is nothing to bump, format, commit or push, and nothing
   is merged into the worktree or committed in it. Run the `afk validate` that
   section names. If it passes, go on to step 8. If it fails, say so on the issue
   with its error and stop: the run fails with that error, and an invalid config
   is never fixed here, since the critic did not see the fix.
2. **Bump the patch version.** Increment only the patch component of
   `[workspace.package] version` in `Cargo.toml` (`0.1.0` → `0.1.1` → `0.1.2` …)
   as part of this same commit — every pipeline commit bumps the patch. Minor and
   major bumps stay manual, out of scope for the auto-bump
   ([ADR-0077](../adr/0077-version-numbering.md) says what each digit means).
   **A commit that itself performs a manual minor bump does not also bump the
   patch** — its `0.X.0` *is* the version, and re-incrementing it would start the
   new era one off at `0.X.1`; the odometer resumes on the next commit. Then
   **resync `Cargo.lock`** by running a non-`--locked` cargo command — `cargo
   update --workspace` (updates just the `afkd*` workspace-member entries to the new
   version; a plain `cargo check` also works). This must happen **before** the
   pre-flight: `tools/bcx` and CI run every cargo step with `--locked`, which
   *refuses* to regenerate a stale lock and errors on the manifest/lock
   mismatch. So the lock must already match the bumped manifest before bcx runs.
3. **Format.** Run `cargo fmt --all`. This is mandatory — an unformatted push
   fails CI (`cargo fmt --all --check`). Do not skip it.
4. **Final pre-flight.** Run `tools/bcx` in the foreground, as *Building and
   testing* in `00-conventions.md` says, and confirm it is green (fmt, clippy,
   doc, build, test, release build). Its test step skips the adversarial cases,
   which CI still runs, so a green `bcx` predicts a green CI for everything but
   them. (Now green because the lock
   matches the bumped manifest.) It builds in a fresh target of its own in
   memory, and removes it when it ends, so the worktree's `target/` stays warm.
5. **Stage the real source changes only.** Prefer explicit `git add <paths>`.
   Include both `Cargo.toml` and the regenerated `Cargo.lock` (the bump rewrites
   the `afkd*` package versions) alongside the source. Never stage the `.afkd/`
   scratch (it is gitignored, but be deliberate).
6. **Commit** with the message CONTRIBUTING.md's *Working on the code* lays out: a
   Conventional Commit subject of at most 72 characters saying what changed, a
   blank line, a body of a few lines on why when it is not obvious, and the
   trailers last. It carries no co-author trailer. Read it back with
   `git log -1 --format=%B` before you push.
7. **Push**, as *Pushing from the worktree* below this prompt says.
8. **Queue the follow-ups.** If `$AFKD_SCRATCH_DIR/follow-ups` exists, move each
   follow-up it lists that sits in the backlog into the build queue at its place,
   as *Filing a follow-up issue* in `00-conventions.md` says: `move_issue.py Todo
   --issue <id> --below <ISSUE>` or `--above <ISSUE>`, or `--pos top` when nothing
   precedes it, where `<ISSUE>` is an issue's identifier (`ENG-123`). An `existing`
   line for work outside the issue names an issue that keeps its state. Then
   confirm each place with `list_issues.py Todo --limit 500`. The helpers are the
   tracker skill's, at
   `"$AFKD_SCRATCH_DIR"/claude-plugin/skills/*/<script>.py`.
9. **Report on the issue.** Post a brief result comment on the issue with the
   tracker skill: what landed, the commit subject and its short hash. For a
   change made only to a config outside the tree, name the files it changed in
   place of a commit, and say that the issue has no branch because its change is
   in that config, where its review reads it.

The patch bump is the afkd commit agent's job; human (non-pipeline) commits
bump manually or skip — this is not enforced by a git hook.

Never push a red tree. The critic already ran the gate green, so the pre-flight
here should pass. If it does not, only **mechanical** fixes are allowed at this
stage — `cargo fmt`, an import, a clippy lint with an obvious rewrite. If a real
**code change** is needed to go green, the approval is stale: write
`$AFKD_SCRATCH_DIR/impl-feedback.md` describing what's needed, `rm -f
$AFKD_SCRATCH_DIR/impl.ok`, write `$AFKD_SCRATCH_DIR/commit.blocked` with a one-line
reason, and **do not commit or push**. Never land logic the critic did not see.

On a retried attempt, `$AFKD_SCRATCH_DIR/live-config.diff` starts where the
issue's first attempt found the config the change was made to: it holds the
change an earlier attempt made there as well as this attempt's, and lands with
it. An earlier change that no longer reverses out of the copy is in
`$AFKD_SCRATCH_DIR/earlier-live-config.diff` instead, and not in the diff.

The commit message describes the task's change, not the pipeline mechanics.

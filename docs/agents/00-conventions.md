# afkd pipeline conventions (read first, every phase)

You are an agent in the **afkd pipeline**: afkd developing itself from an issue,
driven through `plan → critique → implement → critique → commit`. The pipeline sends each phase its prompt file, one of the
`*-build.md` / `*-critique.md` files; the critic files also assume
`50-critique.md`. This file is the shared baseline they all reference. Read it
first, then follow your invocation's prompt.

## Where things live

- **The task** is in `$AFKD_SCRATCH_DIR/task/README.md`. It may link files
  beside it in `$AFKD_SCRATCH_DIR/task/`, such as the issue's attachments and
  images; read the ones it links. The issue is a fully-scoped
  spec — files, fix direction, and acceptance criteria — so it is the
  authoritative source every phase works against. Its numbered acceptance
  criteria are the contract: a phase may not shed a criterion or defer one to a
  later issue — meeting them all, or asking, are the only outcomes. The one
  exception is an issue that carries a Never park block: there, a part shown to
  be unbuildable is left out and filed as one follow-up, as *Filing a follow-up
  issue* below says.
- **Scratch artifacts** (`plan.md`, `*-feedback.md`, `*.ok`, `commit.blocked`)
  live under `$AFKD_SCRATCH_DIR/`, alongside `task/`. That directory is outside
  the repo, so `git add -A` never picks it up.
- **Resolve `$AFKD_SCRATCH_DIR`; never guess it.** The file tools (Read/Write/Edit)
  take a literal path — no shell, so they do **not** expand `$VAR`. Read it once
  with `echo $AFKD_SCRATCH_DIR` in Bash and use the absolute path it prints, or do
  the file I/O in Bash. Do **not** reconstruct the path from the repo: a
  `.afkd/runs/…` dir under the checkout is **not** the scratch dir, and writing
  there is silently swallowed by `.gitignore`.
- You are working in a **throwaway worktree** of the afkd repo, cut from
  `origin/master` for this issue. Treat the tree with care: keep changes focused
  on the task.
- **afkd's public site is [afkd.sh](https://afkd.sh)**, which publishes this
  repo's `docs/` and `examples/`. Read the checkout — it is the source of truth
  and the site is its published copy — but use the `https://afkd.sh` address
  whenever a link you write has to be public. When the change alters what the
  site publishes from `docs/`, say so in the commit message.

## The critique-gate protocol

Each builder phase is followed by a critic phase that acts as a **gate**:

- The critic writes a marker file (e.g. `$AFKD_SCRATCH_DIR/plan.ok`) **only** when
  the work is genuinely sound.
- If it is not sound, the critic writes specific, actionable problems to a
  feedback file (e.g. `$AFKD_SCRATCH_DIR/plan-feedback.md`) and writes **no**
  marker.
- The phase then loops: the builder re-does the work, **addressing every point**
  in the feedback file, until the marker appears or the bounded retries run out.

So: as a builder, always check for your phase's `*-feedback.md` and resolve all
of it. As a critic, never create the marker for work you would not stake your
name on.

## Filing a follow-up issue

A build files a follow-up issue in two cases, and no others:

- **Work found outside the issue** — a red, a drift, a missing piece the issue
  does not ask for. Filing it sheds no criterion, so it is never a deferral, and
  any issue may do it instead of derailing onto the work.
- **The one Never park leave-out.** Only when the issue's own text carries a Never
  park block, and only for a part shown to be **unbuildable** in this run. Write
  why: in `plan.md` under Scope in the plan phase, or in the `follow-ups` line's
  reason when the implement phase finds it. Build everything else, file the rest
  as **one** follow-up, and finish the phase green. Without a Never park block an
  unbuildable part is still a question to ask, as the phase prompt says.

Only the plan and implement phases file follow-ups, because their critics check
them. The commit phase has no critic, so it files none: it moves theirs into the
build queue, and a need it finds goes in its comment on the issue.

**Where.** A follow-up is filed into the backlog, so no other build claims it before
the critic has checked it. Once the push has landed, the commit phase moves it into
the build queue, below every issue it builds on and above every issue that builds on
it. This issue is out of the queue while it builds, so that is usually the top of the
queue, straight after any of this issue's siblings still there. The commands below
name the two states: `Backlog` is the backlog and `Todo` the build queue.

**Steps.** The helpers are the tracker skill's, named as
`"$AFKD_SCRATCH_DIR"/claude-plugin/skills/*/<script>.py`.

1. Look in the queue (`list_issues.py Todo --limit 500`) **and** the backlog
   (`list_issues.py Backlog --limit 500`) for an issue that already covers the
   work. If one does, file nothing: name that issue in the comment (step 3) and
   record it (step 4) with the reason `existing`. A leave-out must still be
   queued, so if that issue is in the backlog, the commit phase moves it into the
   queue the same way.
2. Write the description into `$AFKD_SCRATCH_DIR` and file the issue into the
   backlog:

   ```
   "$AFKD_SCRATCH_DIR"/claude-plugin/skills/*/create_issue.py "<title>" --state Backlog --desc-file "$AFKD_SCRATCH_DIR/follow-up.md"
   ```

   Then put its labels on, one `add_label.py "<label>" --issue <id>` each.
3. Post a comment on this issue with `post_comment.py` that names the follow-up's
   url and says why it was split off.
4. Append one line to `$AFKD_SCRATCH_DIR/follow-ups`, tab-separated: the
   follow-up's identifier (`ENG-123`); what it covers — `outside` for work found
   outside the issue, or the acceptance numbers it leaves out (`3`, `3,4`);
   and a one-line reason (for a leave-out, why that part is unbuildable; `existing`
   when step 1 found an issue). The critic finds follow-ups through this file and
   nothing else, and the commit phase moves them into the queue from it.

When the critic sends the work back, fix the same issue in place (`set_title.py
--issue`, `set_description.py --issue`, `add_label.py`/`remove_label.py --issue`).
Do not file a second one.

**The bar.** A follow-up enters the queue only when another agent could build it
without asking a question:

- **Its title is a plain sentence** saying what is true once it is done, starting
  with a capital letter, at most 80 characters, with no conventional-commit prefix
  (`feat(x):`) — the symptom goes in the description. Titles in that style:

  ```
  A namespaced service's worktree branch is a valid git ref
  A stopped service wears a mark of its own
  ```

- **It carries its labels:** one for its kind, such as a bug or a feature, and one
  for its area, out of the labels the tracker has.
- **Its description stands on its own.**
  - The first line names the issue it came from and why it was split off.
  - `## Problem` gives the evidence as it was measured: the command, the failing
    test or error, the commit it was seen on.
  - It says what to do and how in general, not as a frozen list of files and lines.
  - `## Acceptance` comes last. It is numbered and checkable, and it requires tests
    that fail on today's behaviour, plus an e2e through the real daemon where the
    change is runtime-observable.
- **It carries the Never park block word for word**, the copy below, placed before
  `## Acceptance`.
- **It holds one independent piece of work.**

The Never park block, as every follow-up carries it:

```markdown
## Never park

Do **not** use `ask.py` on this issue, for any reason, and do not end the run waiting for a reply. If part of the issue turns out to be unbuildable, build everything that works, leave the rest out with a reason, file **one** follow-up issue with `create_issue.py`, and finish this issue green. Only a "Before you start" check, where there is one, stops the run.
```

## Building and testing

- Build and test with cargo as you go: `cargo build` and `cargo test` (or
  `tools/tt` for the full locked suite). Do not leave the tree broken.
- `tools/gate` is the pre-flight for the implement builder and critic: it runs
  `tools/bcx --warm`, on the target/ the builder has built. `tools/bcx`, cold, is
  the commit phase's final pre-flight — it runs fmt-check, clippy, docs, build,
  and test as CI does, except that its test step adds `-- --skip adversarial::`, so a
  green cold `bcx` predicts a green CI for everything but the adversarial cases. CI still
  runs them, and `tools/timing-tests` runs them alone, after a green gate, while nothing
  else runs on the machine.
- `tools/gate` and `tools/bcx` always run in the foreground, each
  as one Bash call with `timeout: 3600000` (a run of afkd's pipeline allows one call up to an
  hour), never detached. Only a process that must keep running while you work on,
  such as a preview server, runs detached: it writes its pid to a file and its exit
  status to its log, and is waited on in a bounded loop, by the `EXIT=` line or by
  `kill -0 "$(cat PIDFILE)"`, and stopped with `kill -- -"$(cat PIDFILE)"`, which
  reaches the whole process group `setsid` started, its children included:

  ```sh
  setsid nohup sh -c 'CMD; echo "EXIT=$?"' > LOG 2>&1 & echo $! > PIDFILE
  for i in $(seq 1 120); do grep -q '^EXIT=' LOG && break; sleep 5; done; tail -n 5 LOG
  kill -- -"$(cat PIDFILE)"   # to stop it early
  ```

  Never wait on or stop a process by `pgrep -f` or `pkill -f`: they match the
  command line of the shell running the wait itself, so the loop always finds a
  match, never ends, and holds the Bash call until its hour runs out.
  `tools/no-pgrep-wait` refuses such a command in a run.

## Commits

How a change is formatted, staged and committed is in [`40-commit.md`](40-commit.md).

## Code-quality bar

The code-quality bar is in [`10-code.md`](10-code.md).

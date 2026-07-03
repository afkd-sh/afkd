---
name: gitlab
description: Read and post notes on the GitLab issue or merge request this run works on, and open a merge request for the branch it committed. Use it to list what reviewers have already said, to reply once you have addressed feedback (the reply is what marks the round done), and to open an MR linking back to the originating issue — not routine chatter.
allowed-tools: Bash(*/post_comment.py *), Bash(*/open_mr.py *), Bash(*/list_comments.py)
requires-executables: [python3, git]
---

## Read the active issue/MR's notes

Run the bundled reader yourself through the Bash tool, with no argument:

!`"${CLAUDE_PLUGIN_ROOT}/skills/gitlab/list_comments.py"`

It prints each note's author, time, and body. An issue/MR with no notes prints a
single `no comments on …` line and succeeds.

## Post a note to the active issue/MR

Run the bundled helper yourself through the Bash tool, **substituting your real
message** for the placeholder. Never run it with the placeholder text — the helper
rejects it and exits non-zero.

!`"${CLAUDE_PLUGIN_ROOT}/skills/gitlab/post_comment.py" "<REPLACE WITH YOUR COMMENT>"`

## Open a merge request

Once you have committed your changes on a branch, run the bundled helper, passing
the MR title as its single argument:

!`"${CLAUDE_PLUGIN_ROOT}/skills/gitlab/open_mr.py" "your MR title"`

It pushes the current branch to the origin remote (token-authenticated) and opens
a merge request against the target branch, embedding a `Closes #N` line in the
description when the originating issue number is known, so merging the MR
auto-closes it.

## Required environment

All three helpers read the issue/MR number and credentials from the environment
afkd already merged into this run; you do not pass them (the path is passed on the
command line — `CLAUDE_PLUGIN_ROOT` is not exported into Bash subprocesses,
ADR-0017). The helpers need `python3` on the host (and `git`, for `open_mr`):

- `GITLAB_TOKEN` / `GITLAB_BASE_URL` / `GITLAB_PROJECT` — credentials and the target
  project, required by every helper. `GITLAB_BASE_URL` is resolved to the REST API
  base (empty → `https://gitlab.com`; any other value → its `/api/v4` root, cloud or
  self-managed). `GITLAB_PROJECT` is a numeric id or a `group/name` path.
- The active issue/MR number — `GITLAB_MR_NUMBER`, then `GITLAB_ISSUE_NUMBER`,
  falling back to the number under `$AFKD_SCRATCH_DIR/mr/number` or
  `$AFKD_SCRATCH_DIR/issue/number` (read/post use both; the MR helper's `Closes #N`
  linkage uses `GITLAB_ISSUE_NUMBER` then `$AFKD_SCRATCH_DIR/issue/number`).
- `GITLAB_MR_TARGET` — the MR target branch, defaulting to `main`.

## Failure handling

If any helper exits non-zero it has failed — **surface that failure** (report it
as a blocker), do not retry it blindly.

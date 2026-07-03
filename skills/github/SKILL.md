---
name: github
description: Read and post comments on the GitHub issue or pull request this run works on, and open a pull request for the branch it committed. Use it to list what reviewers have already said, to reply once you have addressed feedback (the reply is what marks the round done), and to open a PR linking back to the originating issue — not routine chatter.
allowed-tools: Bash(*/post_comment.py *), Bash(*/open_pr.py *), Bash(*/list_comments.py)
requires-executables: [python3, git]
---

## Read the active issue/PR's comments

Run the bundled reader yourself through the Bash tool, with no argument:

!`"${CLAUDE_PLUGIN_ROOT}/skills/github/list_comments.py"`

It prints each comment's author, time, and body. An issue/PR with no comments
prints a single `no comments on …` line and succeeds.

## Post a comment to the active issue/PR

Run the bundled helper yourself through the Bash tool, **substituting your real
message** for the placeholder. Never run it with the placeholder text — the helper
rejects it and exits non-zero.

!`"${CLAUDE_PLUGIN_ROOT}/skills/github/post_comment.py" "<REPLACE WITH YOUR COMMENT>"`

## Open a pull request

Once you have committed your changes on a branch, run the bundled helper, passing
the PR title as its single argument:

!`"${CLAUDE_PLUGIN_ROOT}/skills/github/open_pr.py" "your PR title"`

It pushes the current branch to the origin remote (token-authenticated) and opens
a pull request against the base branch, embedding a `Closes #N` line in the body
when the originating issue number is known, so merging the PR auto-closes it.

## Required environment

All three helpers read the issue/PR number and credentials from the environment
afkd already merged into this run; you do not pass them (the path is passed on the
command line — `CLAUDE_PLUGIN_ROOT` is not exported into Bash subprocesses,
ADR-0017). The helpers need `python3` on the host (and `git`, for `open_pr`):

- `GITHUB_TOKEN` / `GITHUB_HOST` / `GITHUB_REPO` — credentials and the target
  repo, required by every helper. `GITHUB_HOST` is resolved to the REST API base
  (empty or `github.com` → GitHub cloud; any other host → GitHub Enterprise
  Server).
- The active issue/PR number — `GITHUB_PR_NUMBER`, then `GITHUB_ISSUE_NUMBER`,
  falling back to the number under `$AFKD_SCRATCH_DIR/pr/number` or
  `$AFKD_SCRATCH_DIR/issue/number` (read/post use both; the PR helper's `Closes #N`
  linkage uses `GITHUB_ISSUE_NUMBER` then `$AFKD_SCRATCH_DIR/issue/number`).
- `GITHUB_PR_BASE` — the PR base branch, defaulting to `main`.

## Failure handling

If any helper exits non-zero it has failed — **surface that failure** (report it
as a blocker), do not retry it blindly.

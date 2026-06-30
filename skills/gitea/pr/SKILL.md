---
name: gitea-pr
description: Open a Gitea pull request for the work this run committed. Use it once you have committed your changes on a branch — it pushes the branch and opens a PR linking back to the originating issue with a Closes #N keyword.
allowed-tools: Bash(*/open-pr.sh *)
---

## Open a pull request

Run the bundled helper, passing the PR title as its single argument:

!`"${CLAUDE_PLUGIN_ROOT}/skills/gitea-pr/open-pr.sh" "your PR title"`

It pushes the current branch to the origin remote (token-authenticated) and opens
a pull request against the repository's default base branch, embedding a
`Closes #N` line in the body when `GITEA_ISSUE_NUMBER` names the originating
issue, so merging the PR auto-closes it.

The helper reads the credentials, repo, and base branch from the environment afkd
already merged into this run (`GITEA_TOKEN` / `GITEA_BASE_URL` / `GITEA_REPO`,
the originating issue from `GITEA_ISSUE_NUMBER` with a
`$AFKD_SCRATCH_DIR/issue/number` fallback, and an optional `GITEA_PR_BASE` base
branch defaulting to `main`); you do not pass them (the path is passed on the
command line — `CLAUDE_PLUGIN_ROOT` is not exported into Bash subprocesses,
ADR-0017).

If the helper exits non-zero it has failed — **surface that failure** (report it
as a blocker), do not retry it blindly.

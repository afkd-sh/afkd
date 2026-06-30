---
name: gitea-commenting
description: Read and post comments on the Gitea issue or pull request this run works on. Use it to list what reviewers have already said, and to reply once you have addressed feedback (the reply is what marks the round done) — not routine chatter.
allowed-tools: Bash(*/post-comment.sh *), Bash(*/list-comments.sh)
---

## Read the active issue/PR's comments

Run the bundled reader yourself through the Bash tool, with no argument:

```sh
"${CLAUDE_PLUGIN_ROOT}/skills/gitea-commenting/list-comments.sh"
```

It prints each comment's author, time, and body. An issue/PR with no comments
prints a single `no comments on …` line and succeeds.

## Post a comment to the active issue/PR

Run the bundled helper yourself through the Bash tool, **substituting your real
message** for the placeholder. Never run it with the placeholder text — the helper
rejects it and exits non-zero.

```sh
"${CLAUDE_PLUGIN_ROOT}/skills/gitea-commenting/post-comment.sh" "<REPLACE WITH YOUR COMMENT>"
```

Both helpers read the issue/PR number and credentials from the environment afkd
already merged into this run (`GITEA_PR_NUMBER`, then `GITEA_ISSUE_NUMBER`,
falling back to the number under `$AFKD_SCRATCH_DIR/pr/number` or
`$AFKD_SCRATCH_DIR/issue/number`, plus `GITEA_TOKEN` / `GITEA_BASE_URL` /
`GITEA_REPO`); you do not pass them (the path is passed on the command line —
`CLAUDE_PLUGIN_ROOT` is not exported into Bash subprocesses, ADR-0017).

If either helper exits non-zero it has failed — **surface that failure** (report
it as a blocker), do not retry it blindly.

---
name: trello
description: Read and post comments on the Trello card this run works on. Use it to list what has already been said on the card, and to report a finished plan, a blocker you could not resolve, or a decision that changed the approach — not routine chatter.
allowed-tools: Bash(*/post_comment.py *), Bash(*/list_comments.py *), Bash(*/list_comments.py)
requires-executables: [python3]
---

## Read the active card's comments

Run the bundled reader yourself through the Bash tool, with no argument:

!`"${CLAUDE_PLUGIN_ROOT}/skills/trello/list_comments.py"`

It prints each comment's author, time, and text. A card with no comments prints a
single `no comments on card …` line and succeeds.

Optional flag:

- `--limit N` — how many comments to fetch (default 50).

## Post a comment to the active card

Run the bundled helper yourself through the Bash tool, **substituting your real
message** for the placeholder. Never run it with the placeholder text — the helper
rejects it and exits non-zero.

!`"${CLAUDE_PLUGIN_ROOT}/skills/trello/post_comment.py" "<REPLACE WITH YOUR COMMENT>"`

Both helpers read the card id and board credentials from the environment afkd
already merged into this run (`TRELLO_CARD_ID`, falling back to the card id under
`$AFKD_SCRATCH_DIR/card/id`, plus `TRELLO_API_KEY` / `TRELLO_TOKEN`); you do not
pass them (the path is passed on the command line — `CLAUDE_PLUGIN_ROOT` is not
exported into Bash subprocesses, ADR-0017).

The staged directory is the flattened `trello` (ADR-0021).

If either helper exits non-zero it has failed — **surface that failure** (report it
as a blocker), do not retry it blindly.

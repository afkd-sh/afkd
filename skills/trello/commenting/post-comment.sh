#!/usr/bin/env sh
# post-comment.sh — post a comment back to the active Trello card (ADR-0017 §7).
#
# The bundled card-board skill's helper: it posts a single comment to the card this
# run works on, via the Trello REST API. The agent calls it through SKILL.md with
# the message as the sole argument; on a post failure it exits non-zero so the
# agent surfaces the failure rather than retrying blindly.
#
# It reads the card id and board credentials FROM THE ENVIRONMENT — the env the
# afkd trello trigger already merges into the worker child
# (crates/trello/src/trigger.rs: TRELLO_API_KEY / TRELLO_TOKEN / TRELLO_CARD_ID,
# and AFKD_SCRATCH_DIR holding the per-run scratch dir; the card id is also
# written to <scratch>/card/id). It does NOT read its own path from the env
# (CLAUDE_PLUGIN_ROOT is not exported into Bash-tool subprocesses — ADR-0017
# Revision §5); SKILL.md passes the path on the command line, so this helper owns
# only the API mechanics.

set -eu

# --- The message: the single argument. ---
if [ "$#" -lt 1 ] || [ -z "${1:-}" ]; then
	echo "post-comment.sh: a comment message is required (pass it as the only argument)" >&2
	exit 2
fi
text="$1"

# --- Refuse the SKILL.md placeholder: never post the fill-me-in example. ---
if [ "$text" = "<REPLACE WITH YOUR COMMENT>" ]; then
	echo "post-comment.sh: refusing to post the placeholder text; substitute your real comment" >&2
	exit 2
fi

# --- Credentials: required, from the inherited environment. ---
key="${TRELLO_API_KEY:-}"
token="${TRELLO_TOKEN:-}"
if [ -z "$key" ] || [ -z "$token" ]; then
	echo "post-comment.sh: TRELLO_API_KEY and TRELLO_TOKEN must be set in the environment" >&2
	exit 1
fi

# --- The card id: TRELLO_CARD_ID, else <scratch>/card/id. ---
card="${TRELLO_CARD_ID:-}"
if [ -z "$card" ] && [ -n "${AFKD_SCRATCH_DIR:-}" ] && [ -f "$AFKD_SCRATCH_DIR/card/id" ]; then
	card="$(cat "$AFKD_SCRATCH_DIR/card/id")"
fi
if [ -z "$card" ]; then
	echo "post-comment.sh: no card id (set TRELLO_CARD_ID or AFKD_SCRATCH_DIR/card/id)" >&2
	exit 1
fi

# --- Post the comment. ---
# Trello: POST /1/cards/<id>/actions/comments?text=...&key=...&token=...
# (the same endpoint the trigger's REST client uses,
# crates/trello/src/client.rs::post_comment). curl --data-urlencode encodes each
# query value; --fail makes a non-2xx HTTP status a non-zero exit, so a refused
# post surfaces as a failure the agent must report.
if ! curl --fail --silent --show-error \
	--get "https://api.trello.com/1/cards/${card}/actions/comments" \
	--data-urlencode "text=${text}" \
	--data-urlencode "key=${key}" \
	--data-urlencode "token=${token}" \
	--request POST \
	--output /dev/null; then
	echo "post-comment.sh: failed to post the comment to card ${card}" >&2
	exit 1
fi

echo "post-comment.sh: posted a comment to card ${card}"

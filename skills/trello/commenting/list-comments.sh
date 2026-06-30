#!/usr/bin/env sh
# list-comments.sh — read the active Trello card's comments (ADR-0017 §7).
#
# The read half of the bundled card-board commenting skill: it
# lists the comments on the card this run works on, via the Trello REST API, and
# prints each comment's author, time, and text. The agent calls it through
# SKILL.md with no argument (it reads everything from the environment); on a fetch
# or auth failure it exits non-zero so the agent surfaces the failure rather than
# retrying blindly.
#
# It reads the card id and board credentials FROM THE ENVIRONMENT — the env the
# afkd trello trigger already merges into the worker child
# (crates/trello/src/trigger.rs: TRELLO_API_KEY / TRELLO_TOKEN / TRELLO_CARD_ID,
# and AFKD_SCRATCH_DIR holding the per-run scratch dir; the card id is also
# written to <scratch>/card/id). It does NOT read its own path from the env
# (CLAUDE_PLUGIN_ROOT is not exported into Bash-tool subprocesses — ADR-0017
# Revision §5); SKILL.md passes the path on the command line, so this helper owns
# only the API mechanics.
#
# TRELLO_API_BASE overrides the API host. It defaults to the production host, so
# field behavior is unchanged; the override exists ONLY so tests can point the
# fetch at a local stub listener, mirroring the TrelloClient::with_base testing
# seam (crates/trello/src/client.rs).

set -eu

# --- Credentials: required, from the inherited environment. ---
key="${TRELLO_API_KEY:-}"
token="${TRELLO_TOKEN:-}"
if [ -z "$key" ] || [ -z "$token" ]; then
	echo "list-comments.sh: TRELLO_API_KEY and TRELLO_TOKEN must be set in the environment" >&2
	exit 1
fi

# --- The card id: TRELLO_CARD_ID, else <scratch>/card/id. ---
card="${TRELLO_CARD_ID:-}"
if [ -z "$card" ] && [ -n "${AFKD_SCRATCH_DIR:-}" ] && [ -f "$AFKD_SCRATCH_DIR/card/id" ]; then
	card="$(cat "$AFKD_SCRATCH_DIR/card/id")"
fi
if [ -z "$card" ]; then
	echo "list-comments.sh: no card id (set TRELLO_CARD_ID or AFKD_SCRATCH_DIR/card/id)" >&2
	exit 1
fi

# --- JSON parser preflight: jq parses the actions array honestly (comment text
#     is arbitrary — quotes, newlines, unicode — so a hand-parse would corrupt). ---
if ! command -v jq >/dev/null 2>&1; then
	echo "list-comments.sh: jq is required to parse the comment list (install jq)" >&2
	exit 1
fi

# --- The API host: production by default, overridable only for tests. ---
base="${TRELLO_API_BASE:-https://api.trello.com}"

# --- Fetch the card's comment actions. ---
# Trello: GET /1/cards/<id>/actions?filter=commentCard&key=...&token=...
# (the same endpoint the trigger's REST client reads,
# crates/trello/src/client.rs::card_comments). Capture into a variable so curl's
# exit is checked without relying on `pipefail` (not guaranteed in POSIX sh);
# --fail makes a non-2xx HTTP status (e.g. an auth failure) a non-zero exit the
# agent surfaces.
body=$(curl --fail --silent --show-error \
	--get "$base/1/cards/$card/actions" \
	--data-urlencode "filter=commentCard" \
	--data-urlencode "key=$key" \
	--data-urlencode "token=$token") || {
	echo "list-comments.sh: failed to read comments for card $card" >&2
	exit 1
}

# --- Empty card: a card with no comments is success, not an error. ---
count=$(printf '%s' "$body" | jq 'length')
if [ "$count" = "0" ]; then
	echo "no comments on card $card"
	exit 0
fi

# --- Render: a dumb passthrough, one block per comment (author, time, text).
#     Author degrades best-available → username → opaque id; no watermark or
#     sentinel filtering (that is trigger-internal claim-lock logic, out of
#     scope). ---
printf '%s' "$body" | jq -r '
	.[] | "\(.memberCreator.fullName // .memberCreator.username // .idMemberCreator)  \(.date)\n\(.data.text)\n"
'

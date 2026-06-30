#!/usr/bin/env sh
# read-messages.sh — read recent messages sent to the Telegram bot.
#
# The read half of the bundled `telegram/messaging` skill: it prints the most
# recent incoming messages (sender, time, text), so the agent can check whether a
# human has messaged the bot before deciding how to proceed. The agent calls it through
# SKILL.md with no argument (it reads everything from the environment); on a fetch
# or auth failure it exits non-zero so the agent surfaces the failure rather than
# retrying blindly.
#
# WHAT IT CAN SEE. The Telegram Bot API has no chat-history endpoint. A bot's only
# read primitive is getUpdates, which returns *pending updates* — recent messages
# sent TO the bot that have not yet been consumed. This is not a scrollback, and it
# never includes the bot's own outgoing messages. getUpdates also fails (409) if a
# webhook is configured on the bot; --fail surfaces that as a non-zero exit.
#
# NON-DESTRUCTIVE BY DEFAULT. A plain getUpdates with no confirmed offset does not
# consume anything, so this peek is idempotent and safe to run alongside another
# consumer. Set TELEGRAM_CONSUME_UPDATES=<non-empty> to advance the offset past the
# updates just read (drop them) — use only when this run is the sole consumer.
#
# It reads its values FROM THE ENVIRONMENT: TELEGRAM_BOT_TOKEN (required),
# TELEGRAM_CHAT_ID (optional filter — set ⇒ only that chat's messages are shown),
# TELEGRAM_MESSAGE_LIMIT (how many to print, default 5), TELEGRAM_CONSUME_UPDATES
# (advance the offset when non-empty). It does NOT read its own path from the env
# (CLAUDE_PLUGIN_ROOT is not exported into Bash-tool subprocesses — ADR-0017
# Revision §5); SKILL.md passes the path on the command line.
#
# TELEGRAM_API_BASE overrides the API host. It defaults to the production host, so
# field behavior is unchanged; the override exists ONLY so tests can point the
# fetch at a local stub listener, mirroring the seam in send-message.sh.

set -eu

# --- Credentials: the token is required, from the inherited environment. ---
token="${TELEGRAM_BOT_TOKEN:-}"
if [ -z "$token" ]; then
	echo "read-messages.sh: TELEGRAM_BOT_TOKEN must be set in the environment" >&2
	exit 1
fi

# --- The chat filter (optional) and how many to print. ---
chat="${TELEGRAM_CHAT_ID:-}"
limit="${TELEGRAM_MESSAGE_LIMIT:-5}"
case "$limit" in
'' | *[!0-9]*)
	echo "read-messages.sh: TELEGRAM_MESSAGE_LIMIT must be a positive integer (got '$limit')" >&2
	exit 2
	;;
esac

# --- JSON parser preflight: jq parses the updates array honestly (message text
#     is arbitrary — quotes, newlines, unicode — so a hand-parse would corrupt). ---
if ! command -v jq >/dev/null 2>&1; then
	echo "read-messages.sh: jq is required to parse the update list (install jq)" >&2
	exit 1
fi

# --- The API host: production by default, overridable only for tests. ---
base="${TELEGRAM_API_BASE:-https://api.telegram.org}"

# --- Fetch pending updates. ---
# Telegram: GET /bot<token>/getUpdates. No offset is sent, so nothing is consumed
# (the peek). --fail makes a non-2xx HTTP status (auth failure, or 409 when a
# webhook is set) a non-zero exit the agent surfaces. The token sits in the URL
# path because the API requires it there; it is never echoed.
body=$(curl --fail --silent --show-error \
	--get "$base/bot$token/getUpdates" \
	--output -) || {
	echo "read-messages.sh: failed to read updates" >&2
	exit 1
}

# --- Render: coalesce each update to its message-bearing field, optionally filter
#     to the configured chat, keep the last <limit>, print one block per message
#     (sender, ISO time, text). Sender degrades best-available → username → chat
#     title → numeric id. ---
rendered=$(printf '%s' "$body" | jq -r --arg chat "$chat" --argjson limit "$limit" '
	[ .result[]
		| (.message // .edited_message // .channel_post // .edited_channel_post)
		| select(. != null)
		| select($chat == "" or ((.chat.id | tostring) == $chat))
	]
	| (if length > $limit then .[length - $limit:] else . end)
	| .[]
	| "\(.from.first_name // .from.username // .chat.title // (.from.id | tostring) // "?")  \(.date | todate)\n\(.text // .caption // "")\n"
')

# --- Confirm/advance the offset only when explicitly asked (drops what we read). ---
if [ -n "${TELEGRAM_CONSUME_UPDATES:-}" ]; then
	last=$(printf '%s' "$body" | jq '[.result[].update_id] | max // empty')
	if [ -n "$last" ]; then
		curl --fail --silent --show-error \
			--get "$base/bot$token/getUpdates" \
			--data-urlencode "offset=$((last + 1))" \
			--data-urlencode "limit=1" \
			--output /dev/null || {
			echo "read-messages.sh: failed to advance the update offset" >&2
			exit 1
		}
	fi
fi

# --- Empty is success, not an error. ---
if [ -z "$rendered" ]; then
	echo "no messages pending for the bot"
	exit 0
fi

printf '%s\n' "$rendered"

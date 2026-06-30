#!/usr/bin/env sh
# send-message.sh — send a single notification message to Telegram.
#
# The send half of the bundled `telegram/messaging` skill (its read half is
# read-messages.sh): it posts one message to a Telegram chat via the Bot API, so
# the agent can report a finished plan, an unresolved blocker, or a changed
# approach back to a human. The agent
# calls it through SKILL.md with the message as the sole argument; on a send
# failure it exits non-zero so the agent surfaces the failure rather than
# retrying blindly.
#
# It reads the bot token and chat id FROM THE ENVIRONMENT (TELEGRAM_BOT_TOKEN /
# TELEGRAM_CHAT_ID). Env is the sole source — there is no run artifact to fall
# back to — and the config author wires it via ADR-0023 `in_env`/`env`. It does
# NOT read its own path from the env (CLAUDE_PLUGIN_ROOT is not exported into
# Bash-tool subprocesses — ADR-0017 Revision §5); SKILL.md passes the path on the
# command line, so this helper owns only the API mechanics.
#
# TELEGRAM_API_BASE overrides the API host. It defaults to the production host,
# so field behavior is unchanged; the override exists ONLY so tests can point the
# send at a local stub listener.

set -eu

# --- The message: the single argument. ---
if [ "$#" -lt 1 ] || [ -z "${1:-}" ]; then
	echo "send-message.sh: a message is required (pass it as the only argument)" >&2
	exit 2
fi
text="$1"

# --- Credentials: required, from the inherited environment. Name what is
#     missing so the config author knows which var to wire (ADR-0023). ---
token="${TELEGRAM_BOT_TOKEN:-}"
chat="${TELEGRAM_CHAT_ID:-}"
missing=""
if [ -z "$token" ]; then
	missing="TELEGRAM_BOT_TOKEN"
fi
if [ -z "$chat" ]; then
	if [ -n "$missing" ]; then
		missing="$missing and TELEGRAM_CHAT_ID"
	else
		missing="TELEGRAM_CHAT_ID"
	fi
fi
if [ -n "$missing" ]; then
	echo "send-message.sh: $missing must be set in the environment" >&2
	exit 1
fi

# --- The API host: production by default, overridable only for tests. ---
base="${TELEGRAM_API_BASE:-https://api.telegram.org}"

# --- Send the message. ---
# Telegram: POST /bot<token>/sendMessage with chat_id and text. The token sits in
# the URL path because the API requires it there; chat_id and text go through
# --data-urlencode so arbitrary message text is encoded safely. No parse_mode is
# sent (plain text — it avoids MarkdownV2/HTML escaping footguns). --fail makes a
# non-2xx HTTP status a non-zero exit, so a refused send surfaces as a failure
# the agent must report. The token is never echoed.
if ! curl --fail --silent --show-error \
	--request POST "${base}/bot${token}/sendMessage" \
	--data-urlencode "chat_id=${chat}" \
	--data-urlencode "text=${text}" \
	--output /dev/null; then
	echo "send-message.sh: failed to send the message to chat ${chat}" >&2
	exit 1
fi

echo "send-message.sh: sent a message to chat ${chat}"

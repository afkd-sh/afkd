#!/usr/bin/env python3
# read_messages.py — read recent messages sent to the Telegram bot.
#
# The read half of the bundled `telegram` skill: it prints the most recent
# incoming messages (sender, time, text), so the agent can check whether a human
# has messaged the bot before deciding how to proceed. The agent calls it through
# SKILL.md (optionally with --limit/--consume/--chat-id); on a fetch or auth
# failure it exits non-zero so the agent surfaces the failure rather than
# retrying blindly.
#
# WHAT IT CAN SEE. The Telegram Bot API has no chat-history endpoint. A bot's
# only read primitive is getUpdates, which returns *pending updates* — recent
# messages sent TO the bot that have not yet been consumed. This is not a
# scrollback, and it never includes the bot's own outgoing messages. getUpdates
# also fails (409) if a webhook is configured on the bot; a non-2xx surfaces as a
# non-zero exit.
#
# NON-DESTRUCTIVE BY DEFAULT. A plain getUpdates with no confirmed offset does
# not consume anything, so this peek is idempotent and safe to run alongside
# another consumer. Pass --consume to advance the offset past the updates just
# read (drop them) — use only when this run is the sole consumer.
#
# It reads the token FROM THE ENVIRONMENT (TELEGRAM_BOT_TOKEN, required). The
# chat filter comes from --chat-id with a TELEGRAM_CHAT_ID env fallback (set ⇒
# only that chat's messages are shown); --limit bounds how many to print
# (default 5). It does NOT read its own path from the env (CLAUDE_PLUGIN_ROOT is
# not exported into Bash-tool subprocesses — ADR-0017 Revision §5); SKILL.md
# passes the path on the command line.
#
# Unlike the sh version it replaces, it parses the update list with the `json`
# stdlib module (no jq): message text is arbitrary (quotes, newlines, unicode),
# so a hand-parse would corrupt it.
#
# TELEGRAM_API_BASE overrides the API host. It defaults to the production host,
# so field behavior is unchanged; the override exists ONLY so tests can point the
# fetch at a local stub listener, mirroring the seam in send_message.py.

import argparse
import datetime
import http.client
import json
import os
import sys
import urllib.parse


def connection(base):
    """Open an HTTP(S) connection to the API host parsed from `base`."""
    parts = urllib.parse.urlsplit(base)
    if parts.scheme == "https":
        return http.client.HTTPSConnection(parts.hostname, parts.port)
    return http.client.HTTPConnection(parts.hostname, parts.port)


def get_updates(base, token, query=""):
    """GET getUpdates (optionally with a query string); return (status, body)."""
    path = f"/bot{token}/getUpdates"
    if query:
        path = f"{path}?{query}"
    conn = connection(base)
    try:
        conn.request("GET", path)
        response = conn.getresponse()
        return response.status, response.read()
    finally:
        conn.close()


def message_of(update):
    """Coalesce an update to its message-bearing field, or None."""
    return (
        update.get("message")
        or update.get("edited_message")
        or update.get("channel_post")
        or update.get("edited_channel_post")
    )


def render(message):
    """One block per message: sender + ISO time, then the text.

    Sender degrades best-available first_name → username → chat title → numeric
    id; text falls back to caption then empty. Preserves the sh/jq rendering
    closely enough for the reader's assertions.
    """
    sender = message.get("from") or {}
    chat = message.get("chat") or {}
    who = (
        sender.get("first_name")
        or sender.get("username")
        or chat.get("title")
        or str(sender.get("id"))
    )
    when = datetime.datetime.fromtimestamp(
        message.get("date", 0), datetime.timezone.utc
    ).isoformat()
    text = message.get("text") or message.get("caption") or ""
    return f"{who}  {when}\n{text}\n"


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--consume", action="store_true")
    # type=int makes a non-numeric --limit an argparse error (exit 2) before any
    # network, replacing the sh's hand-rolled check.
    parser.add_argument("--limit", type=int, default=5)
    parser.add_argument("--chat-id")
    args = parser.parse_args()

    # --- Credentials: the token is required, from the inherited environment. ---
    token = os.environ.get("TELEGRAM_BOT_TOKEN")
    if not token:
        print(
            "read_messages.py: TELEGRAM_BOT_TOKEN must be set in the environment",
            file=sys.stderr,
        )
        sys.exit(1)

    # --- The chat filter (optional): --chat-id over a TELEGRAM_CHAT_ID fallback. ---
    chat = args.chat_id or os.environ.get("TELEGRAM_CHAT_ID")

    # --- The API host: production by default, overridable only for tests. ---
    base = os.environ.get("TELEGRAM_API_BASE", "https://api.telegram.org")

    # --- Fetch pending updates. No offset is sent, so nothing is consumed (the
    #     peek). A non-2xx (auth failure, or 409 when a webhook is set) is a
    #     non-zero exit the agent surfaces. The token is never echoed. ---
    status, body = get_updates(base, token)
    if not 200 <= status < 300:
        print("read_messages.py: failed to read updates", file=sys.stderr)
        sys.exit(1)

    updates = json.loads(body).get("result", [])

    # --- Render: coalesce each update to its message-bearing field, drop nulls,
    #     optionally filter to the configured chat, keep the last <limit>. ---
    messages = []
    for update in updates:
        message = message_of(update)
        if message is None:
            continue
        if chat and str((message.get("chat") or {}).get("id")) != chat:
            continue
        messages.append(message)
    if args.limit > 0:
        messages = messages[-args.limit :]

    # --- Confirm/advance the offset only when explicitly asked (drops what we
    #     read). Keyed off the raw updates, so it advances past everything
    #     fetched, not just the filtered subset. ---
    if args.consume and updates:
        last = max(u["update_id"] for u in updates if "update_id" in u)
        advance = urllib.parse.urlencode({"offset": last + 1, "limit": 1})
        status, _ = get_updates(base, token, advance)
        if not 200 <= status < 300:
            print(
                "read_messages.py: failed to advance the update offset",
                file=sys.stderr,
            )
            sys.exit(1)

    # --- Empty is success, not an error. ---
    if not messages:
        print("no messages pending for the bot")
        sys.exit(0)

    print("\n".join(render(m) for m in messages))


if __name__ == "__main__":
    main()

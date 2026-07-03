#!/usr/bin/env python3
# send_message.py — send a single notification message to Telegram.
#
# The send half of the bundled `telegram` skill (its read half is
# read_messages.py): it posts one message to a Telegram chat via the Bot API, so
# the agent can report a finished plan, an unresolved blocker, or a changed
# approach back to a human. The agent calls it through SKILL.md with the message
# as the sole argument; on a send failure it exits non-zero so the agent
# surfaces the failure rather than retrying blindly.
#
# It reads the bot token FROM THE ENVIRONMENT (TELEGRAM_BOT_TOKEN) and the chat
# id from --chat-id or, failing that, TELEGRAM_CHAT_ID. Env is the sole fallback
# — there is no run artifact — and the config author wires it via ADR-0023
# `in_env`/`env`. It does NOT read its own path from the env (CLAUDE_PLUGIN_ROOT
# is not exported into Bash-tool subprocesses — ADR-0017 Revision §5); SKILL.md
# passes the path on the command line, so this helper owns only the API
# mechanics.
#
# Unlike the sh version it replaces, it uses only the Python standard library
# (no curl): a message longer than the Bot API's 4096-char cap is split into
# ordered chunks, and a 429 rate-limit reply is honored (wait `retry_after`,
# retry the chunk).
#
# TELEGRAM_API_BASE overrides the API host. It defaults to the production host,
# so field behavior is unchanged; the override exists ONLY so tests can point the
# send at a local stub listener.

import argparse
import http.client
import json
import os
import sys
import time
import urllib.parse

# Bot API caps a single message at 4096 chars; longer text is split into ordered
# chunks, each sent as its own message.
CHUNK_SIZE = 4096
# A 429 carries `retry_after`; bound the honor-and-retry loop so a misbehaving
# server cannot spin the send forever.
MAX_ATTEMPTS = 5


def connection(base):
    """Open an HTTP(S) connection to the API host parsed from `base`."""
    parts = urllib.parse.urlsplit(base)
    if parts.scheme == "https":
        return http.client.HTTPSConnection(parts.hostname, parts.port)
    return http.client.HTTPConnection(parts.hostname, parts.port)


def post_chunk(base, token, chat, chunk):
    """POST one chunk to sendMessage; return (status, body-bytes).

    The token sits in the URL path because the API requires it there; chat_id and
    text go through urlencode so arbitrary message text is encoded safely. No
    parse_mode is sent (plain text — it avoids MarkdownV2/HTML escaping
    footguns). The token is never echoed.
    """
    body = urllib.parse.urlencode({"chat_id": chat, "text": chunk})
    conn = connection(base)
    try:
        conn.request(
            "POST",
            f"/bot{token}/sendMessage",
            body,
            {"Content-Type": "application/x-www-form-urlencoded"},
        )
        response = conn.getresponse()
        return response.status, response.read()
    finally:
        conn.close()


def send_chunk(base, token, chat, chunk):
    """Send one chunk, honoring a 429 `retry_after`. True on a 2xx, else False.

    A 429 waits the server's `retry_after` (fallback 1s) and retries the same
    chunk, up to MAX_ATTEMPTS. Any other non-2xx fails loud (no blind retry),
    matching the sh version.
    """
    for _ in range(MAX_ATTEMPTS):
        status, data = post_chunk(base, token, chat, chunk)
        if 200 <= status < 300:
            return True
        if status == 429:
            retry_after = 1
            try:
                retry_after = json.loads(data).get("parameters", {}).get(
                    "retry_after", 1
                )
            except (ValueError, AttributeError):
                pass
            time.sleep(retry_after)
            continue
        return False
    return False


def main():
    parser = argparse.ArgumentParser()
    # nargs="?" so argparse does not emit its own error on a missing message;
    # the hand-rolled guard below preserves the sh's exact wording and exit code.
    parser.add_argument("message", nargs="?")
    parser.add_argument("--chat-id")
    args = parser.parse_args()

    # --- The message: the single argument. ---
    if not args.message:
        print(
            "send_message.py: a message is required (pass it as the only argument)",
            file=sys.stderr,
        )
        sys.exit(2)

    # --- Credentials: the token from the environment, the chat from --chat-id
    #     with a TELEGRAM_CHAT_ID env fallback. Name what is missing so the
    #     config author knows which var to wire (ADR-0023). ---
    token = os.environ.get("TELEGRAM_BOT_TOKEN")
    chat = args.chat_id or os.environ.get("TELEGRAM_CHAT_ID")
    missing = []
    if not token:
        missing.append("TELEGRAM_BOT_TOKEN")
    if not chat:
        missing.append("TELEGRAM_CHAT_ID")
    if missing:
        print(
            f"send_message.py: {' and '.join(missing)} must be set in the environment",
            file=sys.stderr,
        )
        sys.exit(1)

    # --- The API host: production by default, overridable only for tests. ---
    base = os.environ.get("TELEGRAM_API_BASE", "https://api.telegram.org")

    # --- Send each chunk in order, one HTTP call per chunk. A short message
    #     yields exactly one chunk. ---
    text = args.message
    chunks = [text[i : i + CHUNK_SIZE] for i in range(0, len(text), CHUNK_SIZE)]
    for chunk in chunks:
        if not send_chunk(base, token, chat, chunk):
            print(
                f"send_message.py: failed to send the message to chat {chat}",
                file=sys.stderr,
            )
            sys.exit(1)

    print(f"send_message.py: sent a message to chat {chat}")


if __name__ == "__main__":
    main()

#!/usr/bin/env python3
# send_file.py — send a single file as an attachment to Telegram.
#
# The file-attachment third capability of the bundled `telegram` skill (its text
# half is send_message.py, its read half is list_messages.py): it uploads one
# local file to a Telegram chat via the Bot API `sendDocument` method, so the
# agent can hand a human the artifact itself — a finished report, a log, a diff —
# instead of describing it or pasting a truncated blob. The agent calls it
# through SKILL.md with the file path as its argument; on a send failure it exits
# non-zero so the agent surfaces the failure rather than retrying blindly.
#
# It reads the bot token FROM THE ENVIRONMENT (TELEGRAM_BOT_TOKEN) and the chat
# id from --chat-id or, failing that, TELEGRAM_CHAT_ID — the same credential
# model as send_message.py; the config author wires them via ADR-0023
# `in_env`/`env`. It does NOT read its own path from the env (CLAUDE_PLUGIN_ROOT
# is not exported into Bash-tool subprocesses — ADR-0017 Revision §5); SKILL.md
# passes the path on the command line, so this helper owns only the API
# mechanics.
#
# Like send_message.py it uses only the Python standard library (no curl) and
# honors a 429 rate-limit reply (wait `retry_after`, retry). Two things differ
# from the sender: it POSTs `multipart/form-data` (the stdlib does not build it,
# so the body is assembled by hand) rather than urlencoded, and it enforces the
# 1024-char CAPTION cap (distinct from the sender's 4096-char message cap) plus a
# ~50 MB file guard that fails early before any upload.
#
# TELEGRAM_API_BASE overrides the API host. It defaults to the production host,
# so field behavior is unchanged; the override exists ONLY so tests can point the
# upload at a local stub listener.

import argparse
import http.client
import json
import os
import sys
import time
import urllib.parse
import uuid

# A 429 carries `retry_after`; bound the honor-and-retry loop so a misbehaving
# server cannot spin the send forever.
MAX_ATTEMPTS = 5
# Bot API caps a document's caption at 1024 chars — NOT the 4096-char message cap
# send_message.py uses; a longer caption is truncated (see main()).
CAPTION_LIMIT = 1024
# The Bot API caps a bot upload at ~50 MB; guard locally so an oversized file
# fails early with a clear message instead of a doomed upload. The server stays
# the ultimate authority — a server-side rejection still surfaces as a loud fail.
MAX_FILE_BYTES = 50 * 1024 * 1024


def connection(base):
    """Open an HTTP(S) connection to the API host parsed from `base`."""
    parts = urllib.parse.urlsplit(base)
    if parts.scheme == "https":
        return http.client.HTTPSConnection(parts.hostname, parts.port)
    return http.client.HTTPConnection(parts.hostname, parts.port)


def multipart_body(fields, filename, content):
    """Build a `multipart/form-data` body by hand; return (content_type, bytes).

    The stdlib does not assemble multipart bodies, so we do: a random boundary
    (`uuid4().hex`, so it cannot collide with the file content), one text part per
    item in `fields` (chat_id, and caption when present), and one file part named
    `document` carrying `content` VERBATIM as application/octet-stream. Text parts
    are UTF-8 encoded; the file bytes are placed unchanged (binary-safe).
    """
    boundary = uuid.uuid4().hex
    marker = f"--{boundary}".encode()
    parts = []
    for name, value in fields:
        parts.append(marker)
        parts.append(f'Content-Disposition: form-data; name="{name}"'.encode())
        parts.append(b"")
        parts.append(value.encode("utf-8"))
    parts.append(marker)
    parts.append(
        f'Content-Disposition: form-data; name="document"; filename="{filename}"'.encode()
    )
    parts.append(b"Content-Type: application/octet-stream")
    parts.append(b"")
    parts.append(content)
    parts.append(f"--{boundary}--".encode())
    parts.append(b"")
    body = b"\r\n".join(parts)
    return f"multipart/form-data; boundary={boundary}", body


def post_document(base, token, chat, caption, filename, content):
    """POST one document to sendDocument; return (status, body-bytes).

    The token sits in the URL path because the API requires it there; chat_id,
    the optional caption, and the file bytes travel in the multipart body. No
    parse_mode is sent (plain-text caption — it avoids MarkdownV2/HTML escaping
    footguns, matching send_message.py). The token is never echoed.
    """
    fields = [("chat_id", chat)]
    if caption:
        fields.append(("caption", caption))
    content_type, body = multipart_body(fields, filename, content)
    conn = connection(base)
    try:
        conn.request(
            "POST",
            f"/bot{token}/sendDocument",
            body,
            {"Content-Type": content_type},
        )
        response = conn.getresponse()
        return response.status, response.read()
    finally:
        conn.close()


def send_document(base, token, chat, caption, filename, content):
    """Upload the document, honoring a 429 `retry_after`. True on a 2xx, else False.

    A 429 waits the server's `retry_after` (fallback 1s) and retries, up to
    MAX_ATTEMPTS. Any other non-2xx fails loud (no blind retry), matching
    send_message.py.
    """
    for _ in range(MAX_ATTEMPTS):
        status, data = post_document(base, token, chat, caption, filename, content)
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
    # nargs="?" so argparse does not emit its own error on a missing path; the
    # hand-rolled guard below preserves a clear wording and a dedicated exit code.
    parser.add_argument("path", nargs="?")
    parser.add_argument("--caption")
    parser.add_argument("--chat-id")
    args = parser.parse_args()

    # --- The file path: the single positional argument. ---
    if not args.path:
        print(
            "send_file.py: a file path is required (pass it as the only positional argument)",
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
            f"send_file.py: {' and '.join(missing)} must be set in the environment",
            file=sys.stderr,
        )
        sys.exit(1)

    # --- Pre-flight file validation, before opening/reading, so a bad path never
    #     reaches the network. Size is read from the stat, so an oversized file is
    #     rejected without reading it into memory and without any upload. ---
    path = args.path
    if not os.path.exists(path):
        print(f"send_file.py: no such file: {path}", file=sys.stderr)
        sys.exit(1)
    if not os.path.isfile(path):
        print(f"send_file.py: not a regular file: {path}", file=sys.stderr)
        sys.exit(1)
    if os.path.getsize(path) > MAX_FILE_BYTES:
        print(
            f"send_file.py: file is larger than the 50 MB Telegram upload cap: {path}",
            file=sys.stderr,
        )
        sys.exit(1)

    # --- The caption is optional; if it exceeds Telegram's 1024-char cap, truncate
    #     it rather than fail the whole send over a cosmetic caption — the file is
    #     the point of the send and still goes through with a shortened caption. ---
    caption = args.caption
    if caption and len(caption) > CAPTION_LIMIT:
        caption = caption[:CAPTION_LIMIT]

    # --- The API host: production by default, overridable only for tests. ---
    base = os.environ.get("TELEGRAM_API_BASE", "https://api.telegram.org")

    # --- Read the file bytes (binary, verbatim) and upload the document. The
    #     recipient sees the basename, not the full path. ---
    filename = os.path.basename(path)
    with open(path, "rb") as handle:
        content = handle.read()
    if not send_document(base, token, chat, caption, filename, content):
        print(
            f"send_file.py: failed to send {filename} to chat {chat}",
            file=sys.stderr,
        )
        sys.exit(1)

    print(f"send_file.py: sent {filename} to chat {chat}")


if __name__ == "__main__":
    main()

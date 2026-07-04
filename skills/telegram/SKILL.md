---
name: telegram
description: Send a Telegram message, send a file, and read the messages the bot has received. Send a message to report a meaningful event — a finished plan, a blocker you could not resolve, or a decision that changed the approach (those events only, not routine chatter). Send a file to attach a report, log, or generated artifact that is the evidence for such an event (those events only, not routine file dumps). Read to check whether a human has messaged the bot before deciding how to proceed.
allowed-tools: Bash(*/send_message.py *), Bash(*/send_file.py *), Bash(*/list_messages.py *), Bash(*/list_messages.py)
requires-executables: [python3]
---

## Send a Telegram notification

Run the bundled helper, passing your message as its single argument:

!`"${CLAUDE_PLUGIN_ROOT}/skills/telegram/send_message.py" "your message text"`

A message longer than Telegram's 4096-char cap is split into ordered chunks,
each sent as its own message; a `429` rate-limit reply is honored (wait, then
retry the chunk).

## Send a file

Run the bundled uploader, passing the path to the file as its argument:

!`"${CLAUDE_PLUGIN_ROOT}/skills/telegram/send_file.py" "/path/to/file"`

It uploads the file to the chat via `sendDocument`, preserving the bytes as-is.
The recipient sees the file's basename.

Optional flags:

- `--caption "text"` — a caption to accompany the document. A caption longer
  than Telegram's 1024-char cap is truncated to 1024 (the file still goes
  through); this cap is distinct from the 4096-char message cap.
- `--chat-id ID` — the recipient chat (overrides the `TELEGRAM_CHAT_ID` env
  fallback).

A file larger than the ~50 MB Bot API upload cap fails cleanly before any
upload; a `429` rate-limit reply is honored (wait, then retry). Attach a file
only as the evidence for a meaningful event, not for routine file dumps.

## Read recent messages sent to the bot

Run the bundled reader with no argument:

!`"${CLAUDE_PLUGIN_ROOT}/skills/telegram/list_messages.py"`

It prints the most recent incoming messages (sender, time, text). With nothing
pending it prints a single `no messages …` line and succeeds.

Optional flags:

- `--limit N` — how many recent messages to print (default 5).
- `--consume` — advance the `getUpdates` offset after reading so seen updates
  are dropped (default: peek, do not advance).
- `--chat-id ID` — filter output to a single chat (overrides the
  `TELEGRAM_CHAT_ID` env fallback).

**What this can and cannot see.** The Telegram Bot API has no chat-history
endpoint. The reader can only fetch *pending updates* via `getUpdates` — that is,
recent messages **sent to the bot** that have not yet been consumed. It does not
show the bot's own outgoing messages, and it is not a scrollback of the chat.
Treat it as "has a human messaged the bot yet", not as a transcript.

By default the read is **non-destructive**: it peeks without confirming the update
offset, so it never drops updates for another consumer and is safe to run
repeatedly. Pass `--consume` only if this run is the sole consumer and you want
already-seen updates dropped after reading.

The staged directory is the flattened `telegram` (ADR-0021), and the path is
passed on the command line because `CLAUDE_PLUGIN_ROOT` is not exported into
Bash-tool subprocesses (ADR-0017 §5).

## Required environment

The helpers read their credentials from the environment; you do not pass them:

- `TELEGRAM_BOT_TOKEN` — the Bot API token. Required by every helper.
- `TELEGRAM_CHAT_ID` — the recipient chat id. Required to **send** a message or a
  file (unless you pass `--chat-id`); for the reader it is an optional filter
  fallback (set ⇒ only that chat's messages are shown).

A helper exits non-zero and names the missing variable when a required value is
unset.

**No provider or trigger stamps these onto the spawn** — the config author must
wire them via ADR-0023 `in_env`/`env`, for example:

```
in_env {
  pass TELEGRAM_BOT_TOKEN
  TELEGRAM_CHAT_ID "123456789"   # or: pass TELEGRAM_CHAT_ID
} { run_workflow "notify-on-done" }
```

Don't restate a secret as a literal — `pass` it through from the host
environment rather than writing the token into the config.

## When to message

Send only for meaningful events: a finished plan, a blocker you could not
resolve, or an approach that changed. Do not send routine progress chatter.

## Failure handling

If a helper exits non-zero it has failed — **surface that failure** (report it
as a blocker), do not retry it blindly. (`getUpdates` also fails if a webhook is
configured on the bot; that surfaces as a non-zero exit too.)

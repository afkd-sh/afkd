---
name: telegram-messaging
description: Send a Telegram message and read the messages the bot has received. Send to report a meaningful event — a finished plan, a blocker you could not resolve, or a decision that changed the approach (those events only, not routine chatter). Read to check whether a human has messaged the bot before deciding how to proceed.
allowed-tools: Bash(*/send-message.sh *), Bash(*/read-messages.sh)
---

## Send a Telegram notification

Run the bundled helper, passing your message as its single argument:

!`"${CLAUDE_PLUGIN_ROOT}/skills/telegram-messaging/send-message.sh" "your message text"`

## Read recent messages sent to the bot

Run the bundled reader with no argument:

!`"${CLAUDE_PLUGIN_ROOT}/skills/telegram-messaging/read-messages.sh"`

It prints the most recent incoming messages (sender, time, text). With nothing
pending it prints a single `no messages …` line and succeeds.

**What this can and cannot see.** The Telegram Bot API has no chat-history
endpoint. The reader can only fetch *pending updates* via `getUpdates` — that is,
recent messages **sent to the bot** that have not yet been consumed. It does not
show the bot's own outgoing messages, and it is not a scrollback of the chat.
Treat it as "has a human messaged the bot yet", not as a transcript.

By default the read is **non-destructive**: it peeks without confirming the update
offset, so it never drops updates for another consumer and is safe to run
repeatedly. Set `TELEGRAM_CONSUME_UPDATES=1` only if this run is the sole consumer
and you want already-seen updates dropped after reading.

The staged directory is the flattened `telegram-messaging` (ADR-0021), and the
path is passed on the command line because `CLAUDE_PLUGIN_ROOT` is not exported
into Bash-tool subprocesses (ADR-0017 §5).

## Required environment

Both helpers read their values from the environment; you do not pass them:

- `TELEGRAM_BOT_TOKEN` — the Bot API token. Required by both helpers.
- `TELEGRAM_CHAT_ID` — the recipient chat id. Required to **send**; for the
  reader it is an optional filter (set ⇒ only that chat's messages are shown).

Optional reader knobs:

- `TELEGRAM_MESSAGE_LIMIT` — how many recent messages to print (default 5).
- `TELEGRAM_CONSUME_UPDATES` — when non-empty, advance the `getUpdates` offset
  after reading so seen updates are dropped (default: peek, do not advance).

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

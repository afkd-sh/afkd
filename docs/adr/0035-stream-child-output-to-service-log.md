# ADR-0035 — Stream child output (run_cmd + run_agent) to the service log

Status: accepted. 2026-06-27. Makes a running step **observable while it runs**:
every line a child emits — both `run_cmd` shell commands and `run_agent` `claude`
runs — streams live into the per-service log between the `[ RUN ]`/`[ OK  ]`
narration boundaries, attributed to its source. For agents this adopts
`claude --output-format stream-json` and decodes its events into readable lines as
they arrive, while still deriving the pass/fail `RunOutcome` from the terminal
result envelope.

**Builds on** [ADR-0027](0027-log-capture-seam.md) (the `LogSink` seam and the
`drain_capturing`/`pump_to_sink` framing this streams through) and the
`engine::narrate` tag column. **Supersedes** ADR-0027's deliberate suppression of
the result envelope from the readable log (see *Result envelope* below).

## Amendment (2026-07-14) — typed frame model; stop dumping raw JSON

This amendment **reverses two of the decisions below** and re-supersedes this ADR's
own *Result envelope* section. The original "raw passthrough so nothing is ever
dropped or filtered" was defensible when the log was a file. It is not, now that the
log is a **bounded 2000-row ring in a TUI pane** (`tui/logring.rs`): a single leaked
frame wraps to ~12 physical rows, so one run that leaks dozens of frames burns
hundreds of the 2000 scrollback rows. Such frames are **provably empty**:
`system/thinking_tokens` counters, `system/init`, `result` (already summarised on the
next line by the engine's `[OK] run_agent: …`), `rate_limit_event`, and `assistant`
turns whose only block is a `thinking` with an **empty** `thinking` field and a
~400-char base64 signature.

What changes:

- `stream.rs` is now a **typed serde frame model** (`Frame`/`Block`, internally
  tagged on `type`, each with a `#[serde(other)] Unknown` arm), not a `serde_json::
  Value` peeker. `decode_event` returns **`Vec<String>`** and walks **all** of
  `message.content`; `single_content_block` is gone, so multi-block turns decode.
- **Noise renders nothing**, not raw: `system` (any subtype), `result`,
  `rate_limit_event`, and `thinking`/`redacted_thinking` blocks emit zero lines.
  This reverses the raw-passthrough decision **and** the *Result envelope* decision
  below (the `result` line is covered by the engine summary at
  `engine/interp.rs:539,554-565`). Consequently the "empty render yields one empty
  tagged line" clause below **no longer holds** — a noise frame emits *no* line.
- **`tool_use` is projected per tool name**, not per field: `Bash`→`command`,
  `Read`/`Write`/`Edit`/`NotebookEdit`→`file_path`, `Grep`→`pattern` (+`path`),
  `Glob`→`pattern`, `Task`→`description`, `WebFetch`→`url`, `WebSearch`→`query`,
  `TodoWrite`→`N items`; an unrecognized/MCP tool renders its first string-valued
  input, else `tool: <name>(…)`. The fallback is always a *line*, never a dump.
- **Array-shaped `tool_result`** content decodes (the `text` of each piece
  concatenated), not just the bare-string form.
- The **one** surviving raw fallback is a line that does not parse as JSON — a
  genuine "we have no idea what this is" case that must stay visible.

`result_envelope`/`classify` are **unchanged**: the result line still exists in the
accumulated raw bytes it is scanned from, it merely no longer prints. `serde` (with
`derive`) is added to `crates/claude/Cargo.toml`.

## Amendment (2026-07-14) — the decoder is now stateful; it emits trace nodes

The typed frame model above is pure and stateless, one line at a time. Pairing an
agent's `tool_use` with its `tool_result` needs **state across lines**, so `stream.rs`
gains a `StreamState` correlator alongside the stateless `decode_event` (which is
untouched — every existing render test stays green). `StreamState::feed(line, now)`
parses each line **once** and returns *two* halves: the same rendered `Vec<String>`
(byte-identical to `decode_event`), and a `Vec<TraceEvent>` (ADR-0068) pairing each
`tool_use` with its `tool_result` **by id** into a `NodeKind::Tool` node — with a
per-tool `OutSize` (`Bash`/`Read` → result-body `Lines`; `Edit`/`Write` → input-derived
`Diff`), a `Failed`/`Ok` status from `is_error`, a civil-time `elapsed_ms`, and
`parent_tool_use_id` sub-agent nesting (a `Task`'s children nest under its node). It
stays **pure and sink-free**: the effectful `drain_decoding` owns the sink, the clock,
and the shared per-service id allocator (drawn from the run's `TraceHandle`), feeds
lines in, and forwards the emitted events. All vendor-specific projection (which `input`
key sizes a tool, the join fields, the diff/line shapes) stays in `crates/claude`; the
engine's `TraceEvent` names no vendor (ADR-0006 §3/§5). `WorkerTask` grows a
`trace`/`trace_parent` pair the interpreter's `run_agent` arm stamps with its own node.

## Context

A `run_agent` step was a black hole. `claude` ran with `--output-format json`,
which buffers a single result envelope emitted only at exit; that envelope drove
`classify` and was **never** streamed (`worker.rs`). Only stderr streamed, and
`claude` is silent there — so a multi-minute agent run printed nothing between its
narration boundaries. `run_cmd` already streamed its child's stdout/stderr live,
but those lines wore only the bare `[service]` prefix, with no indication of which
child produced them.

## Decision

### stream-json adoption (`args.rs`)

The argument vector replaces `--output-format json` with `--output-format stream-json`
and adds **`--verbose`** as a fixed companion: the installed CLI rejects `--print
--output-format stream-json` without it (verified — `"When using --print,
--output-format=stream-json requires --verbose"`). The companion rides in `build_args`
next to `stream-json`; should a future CLI drop the requirement it is a one-line
removal. A *live* `claude` run is checked by hand, so CI proves the arg vector, not
the live stream.

### The decoder (`stream.rs`, pure)

`decode_event(line) -> String` renders one `stream-json` event to one readable
line, best-effort, with **raw passthrough** for anything unrecognized so nothing is
ever dropped or filtered:

- `assistant` + single-block `text` → the text.
- `assistant` + single-block `tool_use` → `tool: <name>(<arg>)`, where `<arg>` is
  `input.command` if present, else `input.file_path` if present, else raw
  passthrough. The argument is keyed on **field presence, not tool name**, so it
  matches `Bash`→`command` and `Read`→`file_path` exactly while generalizing
  honestly; an unknown input shape (e.g. `Grep`'s `pattern`) falls to raw rather
  than inventing a per-tool projection.
- `user` + single-block string `tool_result` → `tool result: <content>`.
- everything else — `system`/`init`, the `result` envelope, unknown types,
  **multi-block content**, unparseable junk — → the raw JSON line verbatim.

`result_envelope(stdout) -> Option<&str>` scans the JSONL stdout for the **last**
`{"type":"result"}` line, so the unchanged `classify` keeps its single-envelope
contract: `classify(result_envelope(stdout).unwrap_or(""))`. A stream with no
result line → `classify("")` → `NoReply`, matching the prior empty-envelope arm.
`classify`'s success/turn-limit/no-reply rules are untouched.

### Source tagging (`prefix::source_prefix`, pure)

Every streamed child line gains a source tag in the narration column:
`[service] [<source>] ` for stdout, `[service] [<source>:err] ` for stderr. The tag
renders in the literal `[source]` form (no leading space, no width-5 padding,
unlike `narrate::tag`), so it shares the column position the narration tags occupy
— both follow the same `[service]` prefix — but not their internal padding.
`source_prefix` is the one place this form is rendered, shared by both runners. The
source token is the **command's first word** for `run_cmd` (`command::first_word`)
and the **agent name** for `run_agent`.

### The drains (effectful)

- `run_cmd` (`command.rs`) builds the two source-tagged prefixes via `source_prefix`
  and streams through the existing `pump_to_sink` on whatever surface it already
  appears (headless `StdioSink` and capture sink alike). So `run_cmd`'s headless
  console output is *not* byte-for-byte unchanged — it gains the `[<first-word>]`
  tag. The narration lines are untouched.
- `run_agent` (`worker.rs`) drains stdout through a new `drain_decoding`: it
  accumulates the untouched child bytes (fed to `result_envelope`/`classify` — the
  pure/effectful boundary) and, **when a capture sink is present**, decodes each
  line and emits the rendered, source-tagged result through `emit_line` as it
  arrives. stderr stays raw through `drain_capturing` with the `:err` tag (claude's
  stderr is not stream-json). `None` headless ⇒ nothing streamed, so the headless
  console stays byte-for-byte unchanged for `run_agent`.

A decoded body containing newlines is split into physical lines, each independently
tagged and stamped (consistent with existing per-line sink framing); an empty render
yields one empty tagged line — nothing dropped.

### Result envelope (supersedes ADR-0027)

The decode fallback emits the `{"type":"result",…}` line **raw** into the readable
log, undoing ADR-0027's deliberate suppression of it. This is intended by the rule
"nothing is dropped or filtered"; this ADR supersedes that earlier decision.

## Pure/effectful boundary

`decode_event`, `result_envelope`, `source_prefix`, and `first_word` are pure and
unit-tested with no sink or process. Only `drain_decoding` (claude) and the
`pump_to_sink`/`drain_capturing` calls (system) touch a sink. The single
line-builder invariant (`prefix::assemble`) is preserved: every streamed line still
flows through `emit_line`/`pump_to_sink`/`drain_capturing`.

## Consequences

- Operators can watch an agent think and a command run, live, in the per-service log.
- The result envelope is now visible (raw) in the log — a reversal flagged above.
- `run_cmd` headless output gains the source tag; only `run_agent` keeps the strict
  no-new-output headless guarantee, because its streaming is gated on the capture
  sink. This asymmetry is intended.
- The decoder is deliberately small: only single-block recognized shapes decode;
  multi-block content and unknown tools fall to raw passthrough.

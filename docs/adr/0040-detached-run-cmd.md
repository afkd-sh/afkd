# ADR-0040 — Detached `run_cmd` (launch-and-do-not-wait)

Status: accepted; **implemented**, 2026-07-01. This was a **design-only** record at
authoring — the ADR came first, the implementation later — `detached` is a
`RUN_CMD_KEYS` prop and `gallery/15-background-service.conf` teaches it, so the
"design-only" sentence below describes the record, not the feature. A `detached true`
prop on `run_cmd` that launches a long-running background process and **returns
immediately** instead of waiting for it — a dev server, a file watcher, a `tailwind
--watch` — whose lifetime the author manages explicitly (typically from `cleanup{}`).
This is a **design-only** record: it settles the syntax, the boolean value, the
runtime semantics and narration, the teardown pattern, and — the load-bearing part —
the six open questions, so the follow-up implementation writes code and a TDD suite
with nothing left to invent.

Scope: a grammar addition in `afkd-config` (one key on the existing `run_cmd`
prop bag) plus one non-waiting spawn path in the `afkd-engine` interpreter. No
provider, no vendor name, no new signal type, no change to `parse_bool`,
`timeout`, the escalation ladder, or `subprocess.rs`. **No code, config, or test
is changed by this ADR** — the sketches below are the design the next change
implements. Addendum-in-spirit to
[ADR-0033](0033-command-steps-as-fallible-operations.md) for the command-step
prop-bag mechanism, extending the same `{ … }` surface
[ADR-0037](0037-run-cmd-timeout-and-escalation-grace.md) opened.

---

## Context

Every afkd step runs to completion before the next one starts, and a `run_cmd`
step completes only when its command exits. That is exactly wrong for a
**long-running background process**: a dev server, a `*-watch`, a queue worker.
Put one in a service `init{}` (the [ADR-0012](0012-service-lifecycle-hooks.md)
lifecycle hook meant for setup) and the step never returns — `init` blocks the
fire forever and the trigger never arms.

The only existing escape hatch is
[ADR-0037](0037-run-cmd-timeout-and-escalation-grace.md)'s `{ timeout }`, which
bounds a wedged command by **killing** it through the deadline →
`kill_group` race. That is a *kill*, not a *launch-and-leave*: it still waits,
just with an upper bound, and it tears the process down rather than letting it
keep running. There is no primitive that spawns a child and hands its lifetime
back to the author.

This ADR adds that primitive: `detached`, a spawn-and-return `run_cmd` whose
teardown is explicit, user-written DSL.

## Decision

### Syntax

```
run_cmd "<cmd>" { detached true }
```

The command string stays **quoted**; the prop *value* is an **unquoted bare
word** (`true`, not `"true"`). This is a hard grammar constraint, not a style
preference. Prop values are read by `read_word`
(`crates/config/src/cursor.rs:163`), which matches **only** a `TokKind::Word`
token and returns `None` for anything else. A quoted `detached "true"` lexes as a
`TokKind::Str`, so `read_word` yields `None` and the value is rejected — the same
`read_word` path `timeout` already uses in the `run_cmd` prop parser
(`crates/config/src/grammar.rs:1089`). `detached` inherits it unchanged.

### Boolean value

The value is parsed by the shared `parse_bool`
(`crates/config/src/settings.rs:334`): the existing lenient, lowercase set
`yes | true | 1 | on` ⇒ true, `no | false | 0 | off` ⇒ false, anything else
⇒ `None`. **No stricter true/false parser is introduced.** That matches
[ADR-0033](0033-command-steps-as-fallible-operations.md)'s "one shared boolean
parser" direction and avoids minting a second boolean vocabulary for one prop.

### Why a prop, not a keyword or a block

`detached` is a `key value` prop on `run_cmd`'s existing prop bag — the same
`{ … }` surface [ADR-0033](0033-command-steps-as-fallible-operations.md)/
[ADR-0037](0037-run-cmd-timeout-and-escalation-grace.md) established. This keeps
the run-a-command surface **singular**: one way to name a command (the quoted
string), background-or-not a one-bit modifier on it. Two alternatives are
rejected:

- A **name-only `{ detach }` flag.** The grammar has no name-only props —
  `parse_run_cmd_props` and the ADR-0033 boolean-prop bags all read `key value`
  pairs. Adding a name-only prop form is a deliberate non-goal (a second prop
  shape to parse, validate, and serialize for one flag).
- A **dedicated `background{}` / `sidecar{}` block.** This duplicates the entire
  run-a-command surface — command string, env, sandbox scoping — for a single
  bit of behaviour, and forks "run a command" into two constructs authors must
  choose between.

### Runtime semantics

`detached true` is **launch-and-return-immediately**. The child spawns through
the same runner chokepoint every `run_cmd` uses, the step narrates **once** at
spawn, and it returns without waiting. **No** OK/ERR/reap tag is ever emitted,
because nobody joins the child for a status.

Position this against `run_cmd_within_deadline`
(`crates/engine/src/interp.rs:955`), which **always** waits: `None` ⇒ the direct
`commands.run` call, `Some(dur)` ⇒ the scoped-thread deadline race. `detached` is
a **third path** — spawn, register, return; it never joins for status. The only
new behaviour relative to the non-detached path is *not waiting* (see open
question 2).

### Explicit teardown

Teardown is **user-written DSL**, kept out of `detached` itself: `detached` stays
"launch, do not wait." The lifetime belongs to the author, who tears the process
down from `cleanup{}` with a pidfile plus a negative-pid process-group kill:

```
init {
  run_cmd "echo $$ > .vite.pid; exec vite --port 5173" { detached true }
}

cleanup {
  run_cmd "kill -- -$(cat .vite.pid)"
}
```

**Why it works.** afkd `setpgid`s every child into its **own** process group at
spawn (`crates/system/src/subprocess.rs`, module doc lines 5–10). The `sh -c`
leader afkd spawns is the group leader, so its pid equals the pgid: `$$` is that
leader pid, so the pidfile captures the **pgid**. `exec vite …` then replaces the
shell with `vite` **in place**, preserving both the pid and the pgid, so the pid
recorded in `.vite.pid` stays the live group's id. `kill -- -<pgid>` — a
**negative** pid — sends the signal to the whole group, so it reaps the process
*and its children* (the watcher, the worker pool), not just the leader. Note that
a `&` background job (`vite & echo $!`) would *not* work here: with job control
off in a non-interactive `sh -c`, the job stays in the leader's group and `$!` is
a **child** pid, not the pgid, so `kill -- -$!` targets a group that does not
exist. Capture `$$` and `exec`. Pidfiles are **relative** (`.vite.pid`); no
`~`-rooted paths are used.

### The six open questions — resolved

**1. Grammar.** `detached` is added to `RUN_CMD_KEYS`
(`crates/config/src/grammar.rs:125`, `["timeout"]` today), its value parsed by
`parse_bool`. Error behaviour **matches `timeout`'s hard-fault strictness**: a
missing, unquoted-but-unparseable, or quoted value is a load-time
`ConfigError::InvalidStepProp { step: "run_cmd", prop: "detached", value,
expected: "boolean", line }`, exactly as the `run_cmd` prop parser faults a bad
`timeout` (`crates/config/src/grammar.rs:1093`). *Justification:* a new
command-lifecycle prop must not silently degrade to a default on a typo — the
same refuse-on-bad-new-surface argument
[ADR-0037](0037-run-cmd-timeout-and-escalation-grace.md) made for `timeout`.

**2. Interp.** The non-waiting spawn is defined **in relation to
`run_cmd_within_deadline`** (`crates/engine/src/interp.rs:955`): where that method
always waits — direct call or deadline race — `detached true` selects a **sibling
spawn-and-return path** that launches the child through the same runner
chokepoint, is registered under `ctx.run_token` at that chokepoint (see 5),
narrates once (see 6), and returns `Flow::proceed()` **without joining**.
*Justification:* it reuses the existing spawn and registration machinery
verbatim; the only new behaviour is *not* waiting for a status.

**3. `detached` + `timeout` on the same `run_cmd`.** **Rejected at load time.** A
`run_cmd` carrying both `detached true` and `timeout` is a `ConfigError` (a
mutually-exclusive-props fault), not a silent precedence. *Justification:*
`timeout` is enforced **only** by the waiting deadline race; a detached step never
waits, so the deadline can never fire — the two together are dead config.
Consistent with the strict-new-surface stance
([ADR-0037](0037-run-cmd-timeout-and-escalation-grace.md)), surfacing the
contradiction beats silently honouring one prop and dropping the other.
Reject-or-ignore was genuinely open; this ADR chooses **reject**.

**4. Fault semantics.** A **spawn failure faults the step** — afkd narrates the
error tag and the step returns `Signal::Fault`, exactly as a spawn failure does
on the waiting path — while a **later unexpected death is invisible**: no waiter,
so no reap or exit tag ever appears. *Justification:* symmetric with "launch and
do not wait." The launch is the only thing afkd observes, so it is the only thing
that can fault; once the child is running, afkd has, by design, stopped looking.

**5. Process-group tracking / `kill_all`.** Detached children **are** registered
under the run token, because that registration is **inherent to the spawn
chokepoint** — [ADR-0005](0005-agentic-runtime.md) decision 7 /
[ADR-0008](0008-agent-isolation.md): every child is `setpgid`'d into its own
group and recorded as `(run token, pgid)` (`subprocess.rs` module doc lines
5–10); there is no chokepoint path that spawns *without* registering. So the
forced-shutdown `kill_all` backstop (`crates/engine/src/supervisor.rs`, the
second-interrupt `Forced` path) SIGKILLs a still-running detached group even with
no `cleanup`. The ADR frames this as a **safety net, not lifetime management**:
nothing kills the group at normal fire-end, so the process keeps running as
intended, and graceful teardown remains explicit user DSL (per 6 / the teardown
section). This mirrors [ADR-0012](0012-service-lifecycle-hooks.md)'s note that a
forced `kill_all` also reaps anything `cleanup` started. *Justification:* it is
the truthful architectural outcome (registration cannot be opted out of) and it
prevents an orphan surviving a force-quit. One consequence is disclosed rather
than hidden: a detached child that dies on its own is **not** reaped by any
waiter, so it lingers as a zombie until afkd exits — acceptable and documented.

**6. Narration tag.** A successful spawn narrates one **`[ BG ]`** line carrying
the command (a "backgrounded" line); a spawn failure narrates one **`[ ERR ]`**
line. Exactly one line, in the existing narration column; **no** completion or OK
line ever follows. *Justification:* `[ BG ]` reads distinctly from `[ RUN ]`
(which implies an awaited run and gets an OK/ERR counterpart) and needs no reap
tag of its own, since there is nothing to reap-narrate. This spawn-boundary tag is
separate from [ADR-0035](0035-stream-child-output-to-service-log.md)'s
`[<source>]` line-streaming tags, which continue to carry the child's own output
if it is captured.

## Consequences

- The DSL can express a long-running background process; a bare `run_cmd` stays
  the awaited default (opt-in, one prop).
- A detached `run_cmd` has **no** completion narration — its only line is the
  `[ BG ]`/`[ ERR ]` spawn boundary — so an author reads "did it launch?", never
  "did it finish?".
- Teardown is the author's job: without a `cleanup{}` kill the process keeps
  running past fire-end by design; the `kill_all` backstop only fires on a forced
  shutdown, and a self-dying detached child lingers as a zombie until afkd exits.
- `detached` and `timeout` are mutually exclusive at load time — a contradiction
  refuses to load rather than silently dropping a prop.
- The follow-up implementation wires `detached` into `RUN_CMD_KEYS` with a
  `parse_bool` value, adds the non-waiting sibling spawn path beside
  `run_cmd_within_deadline`, the `[ BG ]`/`[ ERR ]` narration, and the
  reject-on-`timeout` and reject-on-bad-value faults, with a red-first TDD suite
  covering each. This ADR changes no code, config, or test.

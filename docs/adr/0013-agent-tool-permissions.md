# ADR-0013 — Agent tool permissions (`tools`/`allowed_tools`/`disallowed_tools`)

Status: accepted; **implemented**; amended 2026-11-08 (two lists, `allow` and `deny`, see the
amendment at the end). Three new optional keys in the Claude `worker { …
}` settings block — `tools` (the available tool universe), `allowed_tools`
(auto-approved), and `disallowed_tools` (blocked) — surfacing the `claude` CLI's
`--tools` / `--allowed-tools` / `--disallowed-tools` flags so a config can scope what
an agent may do.

**This ADR records a feature, not a novel architecture decision.** It introduces
no seam, no provider, no composition rule, and touches neither `afkd-config` nor
`afkd-engine`. It reuses ADR-0006's vendor prop bag (worker settings the provider
validates) and ADR-0007's call-site override merge **wholesale**. The substance below is
mostly *where the three keys land and why nothing else moves.*

Scope: a Claude-provider settings addition. It **consumes** ADR-0006 (the `worker { }`
prop bag is vendor-shaped and validated in the provider crate), ADR-0007 §4/§5 (call-site
overrides on `run_agent`, recursive per-key merge), and ADR-0005's `run_agent → claude`
invocation. It changes none of them.

---

## 1. Context — the problem

afkd runs `claude` unattended against real repositories (ADR-0005, ADR-0008 §1). Today
an agent's only behavioural knob over what the LLM *decides* to do is `permission_mode`
(`crates/claude` settings: `model`/`effort`/`permission_mode`/`skills`). That is coarse:
it picks a posture (`plan`, `acceptEdits`, …) but cannot say *which tools* this particular
agent may use, nor scope a tool to a pattern.

The `claude` CLI already exposes exactly this, verified against v2.1.168 (the same way
ADR-0005 pinned its flags):

| Need | Real flag | Notes |
|---|---|---|
| the available tool universe | `--tools <names…>` | `"default"` = all; or an explicit set |
| auto-approve (no prompt) | `--allowed-tools <rules…>` | rule grammar, e.g. `Bash(git *)` |
| block | `--disallowed-tools <rules…>` | rule grammar; **deny wins over allow** |

These are three distinct axes, not one:

- **`--tools`** bounds which tools the agent has loaded *at all* — removing one means the
  agent never sees it (smaller surface, less context), not merely "it would be denied."
- **`--allowed-tools` / `--disallowed-tools`** are permission *rules* over whatever is in
  the universe, carrying Claude's own rule grammar (`Bash(git *)`, `Read(...)`).

A useful agent-level scoping that's missing today. That is the whole feature.

### Why this is *not* the sandbox, and *not* ADR-0011

ADR-0008/0011 confine what a spawned **process can reach** at the OS level, and ADR-0011
makes every sandbox attachment a **ceiling that composes** (the meet down
`service → agent → run_agent → run_cmd`). It is tempting to mirror that here. We do not,
for two reasons:

1. **There is no containment chain to compose over.** Tool permissions are a property of
   the **worker** (the agent). They exist in exactly two places: the agent *definition*,
   and a *call-site* `run_agent` override (ADR-0007 §4). There is no service-level tool
   policy and no nested re-attachment, so there is never a second attachment to take a meet
   against. Agent-default vs. call-site is **plain override** — the same recursive per-key
   merge ADR-0007 §5 already defines for `worker { }` — full stop. Composition was never on
   the table.
2. **It is scoping, not a security boundary.** The OS sandbox holds *against the agent*
   because the agent cannot edit the config that confines it (ADR-0008 §1 threat model).
   Tool permissions are enforced by the *agent runtime on itself* and are one of several
   inputs Claude merges (the CLI flags here, plus settings.json `permissions`). They are a
   first line and a cost/scope control — **the sandbox remains the confinement layer.** §6
   records this so no one mistakes an allowlist for a guarantee.

Non-goals: any vendor-blind "tools" vocabulary in the core (the rules are Claude-shaped —
§4); a service-level or workflow-level tool policy (none — §2); modelling or validating
the rule grammar (`Bash(git *)` is passed through verbatim — §4).

---

## 2. Decision — three keys inside the Claude `worker { }` block

The three flags surface as three optional keys **inside** the `worker { }` settings block,
beside the existing `model`/`effort`/`permission_mode`/`skills` — not as a new agent-level
block:

```
agent coder {
  worker claude {
    model            sonnet
    permission_mode  acceptEdits
    tools            "Read" "Edit" "Bash" "Grep" "Glob"   # --tools: the universe
    allowed_tools    "Bash(git *)" "Bash(cargo *)"        # --allowed-tools: auto-approved
    disallowed_tools "Bash(rm *)" "WebFetch"             # --disallowed-tools: blocked
  }
}
```

All three are list-valued, all optional, all default to "unset → flag not emitted" (an
agent with none behaves exactly as today). They are list props, identical in shape to
`skills`, so they need **no new grammar** — `worker` is already a space-list-bearing
settings block (ADR-0007 §2).

This placement is the load-bearing decision, and it is forced by ADR-0006: `worker` is the
**vendor prop bag** the core carries opaquely and the provider validates. Tool permissions
are Claude-shaped (they carry Claude's rule grammar, §4), so they belong *in* the vendor
block, exactly like `permission_mode`. Putting them there — rather than in a new
agent-level `tools { }` block — is what keeps `afkd-config`'s fixed-key core
(`AGENT_KEYS = {timeout, worker}`) vendor-blind and untouched (§5).

---

## 3. Decision — call-site override is free and per-key

Because the keys live inside `worker { }`, and `worker` is already an override key
(`AGENT_OVERRIDE_KEYS` includes `worker`, ADR-0007 §4.1) whose merge is **recursive,
touching only the inner keys named** (ADR-0007 §5, `crates/config/src/settings.rs`), a
call-site retune is automatic:

```
run_agent coder {
  prompt """Review only — do not modify anything."""
  worker { disallowed_tools "Write" "Edit" "Bash" }   # overrides just disallowed_tools; rest kept
}
```

The call-site `disallowed_tools` list **replaces** the definition's `disallowed_tools`
value (override of a value, not a union); every other `worker` key the override does not
name is kept. This is the "override at the agent call," and it requires **no
new merge logic** — it is the existing recursive `worker` merge applied to three more keys.

---

## 4. Decision — pass the rule strings through verbatim

`allowed_tools` / `disallowed_tools` entries are Claude permission *rules*, not bare tool
names: `"Bash(git *)"`, `"Read(src/**)"`. afkd does **not** parse, validate, or model
this grammar — it forwards each list entry to the CLI flag exactly as written, the way
`model` already passes through an open name set (`crates/claude/src/args.rs`). Validating
the rule grammar would couple afkd to Claude's permission DSL for no benefit; an invalid
rule is Claude's to reject. The provider validates only the **key names** (recognized vs.
unknown, via `ALLOWED_KEYS`), as it already does for `effort`/`permission_mode`.

---

## 5. Decision — crate placement: the provider only

| Concern | Home |
|---|---|
| recognize `tools`/`allowed_tools`/`disallowed_tools` as worker keys; reject unknowns; carry their list values into `ClaudeAgentConfig` | `crates/claude/src/settings.rs` (extend `ALLOWED_KEYS` + the config struct) |
| emit `--tools` / `--allowed-tools` / `--disallowed-tools` beside `--model`/`--effort`/`--permission-mode`, values forwarded verbatim | `crates/claude/src/args.rs` |
| one agent showing a `worker { … tools/allowed_tools/disallowed_tools }` block, plus a call-site `disallowed_tools` override | `examples/agents.conf` / `examples/afkd.conf` |
| the two behavioural caveats (§6) | doc comments in `settings.rs` |

**`afkd-config` and `afkd-engine` are untouched.** Config already carries `worker` as
an opaque settings block (it enumerates only `AGENT_KEYS = {timeout, worker}`), so three new
keys inside that block need no grammar, no new `AGENT_KEYS`/`AGENT_OVERRIDE_KEYS` entry, and
no parse arm. The engine builds the `WorkerTask` from the opaque settings unchanged. This
zero-core-footprint is the SoC evidence that the keys are correctly placed in the vendor
prop bag — and the reason this is a feature, not an architecture change.

---

## 6. Caveats to record (behaviour, not decisions)

These belong in the `settings.rs` doc comment, not as ADR decisions, but the ADR names them
so they are not lost:

- **Scoping, not confinement.** Tool permissions are enforced by the Claude runtime on
  itself and merge with settings.json `permissions`; afkd sets only the flags. The OS
  sandbox (ADR-0008/0011) is the security boundary. Do not present an allowlist as a
  guarantee. (§1.)
- **`allowed_tools` *grants* capability under `-p`.** afkd spawns `claude`
  non-interactively (`--print`, ADR-0005), so there is no human to answer a permission
  prompt. A tool that is in `tools` but matches neither `allowed_tools` nor
  `disallowed_tools` will not prompt — depending on `permission_mode` it effectively stalls
  or is denied. So in unattended mode `allowed_tools` is what actually *enables* a
  capability, and it must be reasoned about together with `permission_mode`.

---

## 7. Phasing

- **Slice A — provider keys.** Add the three keys to `ALLOWED_KEYS` and `ClaudeAgentConfig`
  in `crates/claude/src/settings.rs`; emit the flags in `args.rs` (verbatim pass-through);
  unit-test arg construction (set / unset / call-site-overridden). Update `examples/`.
  Ends green + SoC critique.
- **Deferred** — revisit only if real configs need it: a vendor-blind tool vocabulary in
  the core; a service- or workflow-level tool policy; modelling the rule grammar.

---

## 8. Open questions

- **Ship `tools` (the universe) in v1, or just `allowed_tools`/`disallowed_tools`?** The
  universe knob is the least-used of the three; allow/deny cover most scoping. Defer `tools`
  if it earns its place only later.
- **Default `permission_mode` interaction.** Given §6, should the docs recommend a specific
  `permission_mode` to pair with `allowed_tools` for unattended runs, or stay silent and let
  the author own it? **Answered by
  [ADR-0081](0081-untrusted-work-item-text.md) §3:** afkd stays silent — it emits no
  tool-permission flag and no `--permission-mode` the operator did not write — but says so
  deliberately, on the record and in the manual, rather than leaving it an unremarked
  default. No floor covers both workers (`codex` has no tool-permission keys at all), a
  silent default is not opt-outable without new grammar, and a floor here would dress a
  non-boundary as one (§6).

---

## 9. Consequences

- **A real agent-level scoping knob.** An agent (or one call-site) can be pinned to exactly
  the tools it needs, with Claude's rule grammar — finer than `permission_mode` alone.
- **Zero core footprint.** Three keys inside the existing vendor prop bag; `afkd-config`
  and `afkd-engine` are untouched, and call-site override is the existing recursive
  `worker` merge. This is why it is a feature, not an architecture change.
- **No composition, by construction.** Tool permissions attach only at the worker, so
  agent-default vs. call-site is plain override; there is nothing to compose, and the
  sandbox-ceiling model (ADR-0011) stays the sandbox's alone.
- **The sandbox stays the boundary.** This layer is scoping above the OS confinement, not a
  replacement for it; the caveats keep that line visible.

---

## Amendment (2026-11-08) — two lists: `~allow` gives, `~deny` takes away

The three keys are now two named arguments of the call that makes an agent,
`claude.agent(allow=[…], deny=[…])` (`docs/lang-design.md` §9.1, decision 210). An agent runs
with `-p`, where nobody can answer a permission prompt, so in every permission mode but
`bypass_permissions` a call that no rule allows is refused anyway: `tools` (the universe)
and `allowed_tools` (the auto-approved rules) said one thing twice.

- **`allow` is what the agent has and may use.** Each item is a tool's name, `"Edit"`, or a
  rule in Claude's grammar, `"Bash(make *)"`, whose tool is the text before its `(`. afkd
  splits the list itself: each item's tool goes to `--tools` once, however many rules name
  it, and the item as written to `--allowed-tools`. So `[ "Read", "Bash(make *)" ]` gives
  `--tools Read Bash --allowed-tools Read "Bash(make *)"`, a Bash that runs make and nothing
  else. No `allow` emits neither flag, so the agent has every tool of its kind, as an unset
  `tools` did; `allow=[ ]` emits `--tools ""`, none.
- **`deny` is what it may never use**, forwarded as `--disallowed-tools` as written, and
  wins over `allow` in every mode, `bypass_permissions` included: `allow=[ "Bash" ],
  deny=[ "Bash(glab *)" ]` runs every command but `glab`.
- **Three load errors keep the two lists honest.** A rule in `allow` under
  `bypass_permissions` bounds nothing, since that mode runs anything; a bare name in `deny`
  whose tool `allow` gives takes back what `allow` says it gives; and a plugin worker kind
  that declares `allow` or `deny` takes tool names alone, since the rule grammar is
  Claude's. A local agent whose values are known only when its call runs fails the run with
  the same messages.
- **§4 still holds for the rules.** afkd reads a rule only up to its `(`, to find the tool
  for `--tools`; what it matches stays Claude's, passed through verbatim.
- **The old names go.** `tools`, `allowed_tools` and `disallowed_tools` are no parameters of
  an agent; given a list of strings, each is refused with a hint that writes the list into
  `allow=[…]` or `deny=[…]`. That frees `tools` for the procs an agent may call. The
  lowered settings carry `allow` and `deny` under their own names, and
  `crates/claude/src/args.rs` does the split. No migration and no compatibility
  ([ADR-0069](0069-no-backward-compat-before-1.0.md)).
- **`tools` takes procs.** `claude.agent(tools=[ run_check ])`, and `codex.agent(…)` alike,
  hands the agent procs of the config it may call as tools (`docs/lang-design.md` §9.8, decision
  213): each tool is named for its proc and described by its `///` lines, its input the
  proc's parameters and its result the proc's value. It has nothing to do with the own tools
  `allow` and `deny` bound, and a list of strings given it is still the refusal above.

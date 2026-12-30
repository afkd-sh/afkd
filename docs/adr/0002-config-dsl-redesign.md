# ADR-0002 — Config DSL redesign

Status: accepted (Phase 1 — first vertical slice). **Guard grammar superseded in
part by [ADR-0038](0038-remove-bare-string-if-guard.md)**, which removes the
bare-string `if "CMD"` guard form: a guard must begin with a command keyword
(`if run_cmd "CMD"`). The §-below guard row and the `if "test -f plan-good"`
illustration are marked inline.

## Context
The first draft of the configuration is a brace-delimited DSL. This redesign
keeps it simple and readable, and improves it where that helps. The four concept
categories — **workflows, services, triggers, agents** — must all be expressible.

> Examples below use illustrative placeholders (`"/path/to/repo"`, a placeholder
> board URL, elided credentials) rather than real paths or secrets.

### Lexical structure
- **Comments**: `#` to end of line.
- **Whitespace** (including newlines) separates tokens but is otherwise
  insignificant, except that a statement ends at a newline or `}`.
- **Bare words**: identifiers, kind names, durations (`1s`, `10m`, `1h`),
  integers, and unquoted single-token values.
- **Quoted strings**: `"..."` for values containing spaces or special
  characters (URLs, list names, shell commands). Standard `\"` / `\\` escapes.
- **Blocks**: `{ ... }`.
- **Prompt text**: a `"""…"""` triple-quoted block (may span lines; leading
  indentation common to all lines is stripped). This replaces the draft's
  pipe-prefixed prompt lines and the `\` line-continuation, both removed.

### Top-level grammar (prose)
A file is a sequence of **statements**. A top-level statement is one of:

- `include "PATH"` — splice another file's definitions in at this point. PATH is
  resolved **relative to the directory of the file containing the `include`**
  (decision 4), never the launch directory. Includes may nest. A cycle (a file
  that, directly or transitively, includes itself) is a validation error.
- A **definition**: one of four category keywords followed by a name and a block:
  - `workflow NAME { <steps> }`
  - `service NAME { <service-body> }`
  - `agent  NAME { <agent-body> }`
  - (triggers are not top-level; they appear inside a service — see below)

A top-level statement that is neither `include` nor a recognized definition is a
validation error ("unexpected at top level"). A definition with an unrecognized
category keyword is "unknown definition kind".

The draft's `def NAME KIND { … }` header is replaced by **category-first** `KIND
NAME { … }` (`workflow plan {`, `service work {`, `agent planner {`). The draft
agent's third header token (the launcher kind) becomes an explicit `worker
claude-cli` property inside the block, defaulting to `claude-cli`.

### Workflows
`workflow NAME { <step>* }`. A **step** is one of (renamed for clarity where it
helped; semantics preserved):

| Step | Form | Meaning |
|------|------|---------|
| run agent | `run_agent NAME { prompt """…""" }` or `{ prompt_file "PATH" }` | invoke a named agent with a prompt |
| run workflow | `run_workflow NAME` | invoke another workflow as a sub-procedure |
| run command | `run_cmd "CMD"` | run a shell command |
| file exists | `file_exists "PATH"` | succeed iff the file exists |
| delete file | `delete_file "PATH"` | delete a file |
| break | `break` | break out of the enclosing `repeat` |
| worktree | `worktree from REV { <step>* }` | cut an isolated working copy from a base revision and run a nested body in it |
| guard | `if "CMD" { <step>* }` | run the nested body only when CMD/condition holds — *superseded by [ADR-0038](0038-remove-bare-string-if-guard.md): a guard must begin with a command keyword (`if run_cmd "CMD"`)* |
| repeat | `repeat N { <step>* }` | repeat the nested body up to N passes |

**Key simplification.** The draft's anonymous nested `workflow { … }` sub-block
is removed. Bodies that take steps (`worktree`, `if`, `repeat`, and the service's
`steps`) take a step block **directly**. `repeat`'s bound and `worktree`'s base
move into the header (`repeat 3 { … }`, `worktree from origin/main { … }`)
instead of an inner property, so a body is always just a list of steps.

### Services
```
service NAME {
  root "PATH"                 # working location; default: current directory
  trigger KIND { … }          # exactly one trigger; required
  steps { <step>* }           # workflow body run each time the trigger fires
}
```
`steps { … }` replaces the draft's nested workflow wrapper; to delegate to a
named workflow, write `steps { run_workflow plan }`.

### Triggers (inside a service)
Two kinds. The draft's keyword `driver` is renamed **`trigger`** ("the thing that
fires a service") and `tick` is renamed **`interval`**:

```
trigger interval { every 1s }              # clock-style; default every = 1s
```
```
trigger trello {                           # task-tracker backed by a remote board
  board         "https://trello.com/b/BOARDID/myboard"
  api_key       "…"
  token         "…"
  pick_from     "Up for Grabs"             # source list; default empty
  max_attempts  3                          # attempts per task; default 1
  poll_interval 10s                        # default 10s
  on_start  move_to "In Progress" { at top }
  on_finish { mark_complete  move_to "Review" { at top } }
  on_fail   move_to "Backlog"
}
```
A lifecycle action (`on_start`/`on_finish`/`on_fail`) is one of `mark_complete`,
`archive`, or `move_to "LIST" { at top|bottom }` (default `top`); an action slot
may also hold a `{ … }` block of several actions.

### Agents (the referenced file)
```
agent NAME {
  worker          claude-cli      # launcher kind; default claude-cli
  model           opus            # plain value, interpreted by the worker layer
  effort          high
  permission_mode acceptEdits
  max_turns       30              # default 50
  timeout         10m             # default 1h
  skills          trello/commenting, code/review   # default: none
}
```

## Before / after

Draft shape (paths/credentials elided):
```
def plan workflow {
  run_agent planner { prompt | Read the task file and write a plan… }
  repeat {
    max_repeats 3
    workflow {                      # a property-assignment shorthand
      run_agent critic { prompt | Critique the plan hard… }
      if run_cmd "test -f plan-good" { break }
    }
  }
}
def work service {
  root "/path/to/repo"
  driver trello { board "https://…"  poll_interval 10s  … }
  workflow { git_worktree { base origin/main  workflow { run_workflow plan } } }
}
```

Redesigned:
```
workflow plan {
  run_agent planner { prompt """Read the task file and write a plan…""" }
  repeat 3 {
    run_agent critic { prompt """Critique the plan hard…""" }
    if "test -f plan-good" { break }   # ADR-0038: now `if run_cmd "test -f plan-good"`
  }
}
service work {
  root "/path/to/repo"
  trigger trello { board "https://…"  poll_interval 10s  … }
  steps { worktree from origin/main { run_workflow plan } }
}
```

**What was simplified and why**
1. `def NAME KIND` → `KIND NAME`: reads as English; the category is the first
   thing you see.
2. Removed the anonymous nested workflow wrapper everywhere — bodies take steps
   directly. This deletes the single most confusing construct in the draft.
3. `repeat`'s bound and `worktree`'s base moved into their headers, so a body is
   uniformly "a list of steps."
4. `driver` → `trigger`, `tick` → `interval`: names that say what they do.
5. Multi-line prompts use `"""…"""` instead of pipe-prefixed lines and `\`
   continuations: one quoting rule for all long text.
6. Quoting is required only when a value contains spaces/special characters, so
   short values (`opus`, `high`, `3`, `10m`) stay bare and uncluttered.

## Validation rules and their messages
Validation reports the **first** problem it meets and stops (it does not
accumulate). Messages are concrete and name the offending token/line/path.

Structural (shape of the text):
- Unbalanced braces — block opened but never closed → `unclosed block opened at
  line N`.
- A `}` that closes nothing, or a `{` where a statement is expected →
  `unexpected brace at line N`.

Meaning (while resolving definitions):
- Top-level statement that is not a definition → `unexpected statement at top
  level: WORD (line N)`.
- Unrecognized definition category → `unknown definition kind: WORD (line N)`.
- Service with no trigger → `service NAME has no trigger`.
- Unrecognized trigger kind → `unknown trigger kind: WORD (line N)`.
- Unrecognized step → `unknown step: WORD (line N)`.
- Unreadable include → `referenced file could not be read: PATH`.
- Include cycle → `reference cycle through: A -> B -> A`.
- **Duplicate top-level definition name (decision 3)** → `duplicate definition:
  NAME first defined at line N, redefined at line M`. This is a **hard error**,
  not "last-one-wins" shadowing.

Each structured fault renders (in the binary) as the bold banner
`Could not load configuration:` + the specific reason + the suggested-fix lines.

## Defaults (applied when a setting is absent)
- Service `root` → current directory.
- Agent `worker` → `claude-cli`.
- Agent `max_turns` → 50 (also when the value is not a number).
- Agent `timeout` → 1h (also when not a valid duration).
- Agent `model`/`effort`/`permission_mode` → unset/empty (worker layer
  interprets).
- Agent `skills` → none.
- `interval` trigger `every` → 1s.
- `trello` trigger: `poll_interval` → 10s, `max_attempts`
  → 1, `pick_from`/credentials → empty; board identity derived from the address
  (segment after the board marker, falling back to the raw address).
- `move_to` lands `at top` unless `bottom` is named.
- `repeat` bound → 1 when absent/unreadable.
- `run_agent` prompt → empty when neither `prompt` nor `prompt_file` is given.

## Open questions
- **Board-identity derivation** for the `trello` trigger (segment after the board
  marker, fallback to raw address) is specified by meaning but its behavior on
  malformed addresses is unverified; we implement the described rule and revisit
  if a malformed-address case surfaces.
- Whether `skills` should be a comma list (chosen here) or repeated `skill X`
  lines; comma list chosen for brevity, easy to change.
- Whether `worktree from REV` should default `REV` when omitted; the draft always
  supplied a base. Left **required** for now (no silent default for a
  version-control base).

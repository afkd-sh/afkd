# Configuration / DSL reference

afkd is configured by one small declarative config file. By default that file
is `~/.config/afkd/afkd.conf`, but any path can be passed positionally to the bare
invocation, `validate`, or `doctor`.

afkd keeps its files in two XDG base directories (ADR-0075): the **config**
directory (`$XDG_CONFIG_HOME/afkd`, else `~/.config/afkd`) holds `afkd.conf`, any
fragments it `include`s, and your `skills/`; the **state** directory
(`$XDG_STATE_HOME/afkd`, else `~/.local/state/afkd`) holds the run lock, the control
socket, `status.json`, `claims.json`, `due.json`, `codex-sessions.json`, the daemon
log and the run corpus in `runs/` — a transcript history, which is what the XDG spec
files under state. Use `runs_dir` below to put the corpus somewhere else on its own.
Setting `$AFKD_HOME` to an absolute path collapses both into that one directory,
used verbatim — it names afkd's own directory, not a `$HOME` stand-in — and wins over
both `$XDG_*` and `$HOME`. A relative or blank value of any of them counts as unset.

A config may begin with a `#!/usr/bin/env afkd` shebang: `#` is a line comment,
so the line is invisible to the DSL, and a bare path is a run — so with the
executable bit set (`chmod +x afkd.conf`) the file runs directly (`./afkd.conf`).
The shebang also lets editors detect the filetype by content rather than name.

This page is the reference for the config vocabulary. It is **vendor-blind by
construction**: the config layer names no model, tool, or backend and reads no
secret. The body of a `trigger`, `worker`, or `sandbox` block is a generic
settings tree that the matching provider validates and interprets later.

A **list-valued key may be written on several lines inside one block**, and the
lines fold in source order — `read_write "/a"` then `read_write "/b"` reads exactly
as `read_write "/a" "/b"`. That holds for every list key in the DSL (`paths`,
`glob`, `events`, `at`, `days`, `tools`, `skills`, `read_only`/`read_write`, …), so
a long list can be split one-per-line with a comment on each. A key that takes a
**single** value (`network`, `model`, `debounce`, `every`, `between`) is not a
list: written twice it is a **load error** naming the key, the repeated line, and
the line that already set it — never a silently-kept first occurrence. So the one
rule about cardinality reads both ways: a list key may be split across lines, and a
single-valued key must appear at most once.

The exception is a lifecycle body (`on_claim`/`on_done`/`on_fail`/`on_park`),
which is a **sequence of actions** rather than a set of settings: every key there
may repeat, so two `label_add` lines add two labels and two `comment` lines post
two comments, in source order.

> **Verify before you depend on it.** `afkd validate <conf>` loads and
> constructs the config offline; `afkd doctor <conf>` adds a host-readiness
> probe. Use them to catch typos — unknown keys are rejected with a
> "did you mean …?" hint, not silently ignored.

---

## Top-level shape

A config file is a flat list of definitions plus a couple of top-level directives:

| Definition          | Purpose                                                        |
|---------------------|---------------------------------------------------------------|
| `service NAME { … }`| a long-running supervised unit: a work_dir, a trigger, lifecycle |
| `agent NAME { … }`  | a named, pre-tuned worker that workflows invoke by name       |
| `workflow NAME { … }`| a reusable, named sequence of steps                          |
| `sandbox NAME { … }`| a named confinement policy referenced by `in_sandbox`         |
| `queue NAME`        | a named lane; services on it take turns, one job at a time (or `{ parallelism N }`, where `0` **pauses** the lane) |
| `include "file"`    | pull in another config file, or a `conf.d/*.conf` folder of them (path relative to the includer) |
| `runs_dir <path>`   | the central root every service's run tree lives under          |
| `const NAME value…` | name a value once and reference it everywhere with `@NAME`     |
| `map NAME { … }`    | a keyed data table; one entry per line, first atom is the unique key |
| `foreach k v… in NAME { … }` | stamp a definition/step block once per map entry, binding one variable per atom |
| `bind { … }`        | host-side: expose this daemon's dashboard over TCP             |
| `top { … }`         | client-side: where `afkd top` attaches, and with what password |
| `plugin NAME { … }` | settings for an installed companion plugin the daemon runs alongside itself |

A definition's **name is its identity, and identity ignores case.** `service Afkd::Develop`
and `service afkd::develop` are the same name, so declaring both is a load error naming
both spellings and both lines — and so is spelling one namespace two ways across two files
(`service Afkd::a` beside `service afkd::b`), which would otherwise draw two dashboard
groups for one namespace. That holds for every kind in the table above and for `const` and
`map` names too, so a reference may be written in any case and still resolve: `run_agent
afkd::coder` finds `agent Afkd::Coder`. What is **not** folded is data: a `map`'s keys, an
environment variable name in `env { … }` or `@{env:NAME}` (POSIX environments are
case-sensitive), a `@{run:key}` fact, a path, a glob, and an agent's `model`.

afkd keeps showing the spelling you authored — on the wire, in `afkd top`, and in every
diagnostic — but the places a name becomes a **path** are lowercase: a service's run
directory is `<runs_dir>/afkd__develop/`, and its worktree branch is
`afkd/run/afkd__develop/<token>`. So renaming a service's case is cosmetic: it keeps its
run corpus and its branches rather than starting a second set beside them.

`runs_dir` is a process-global directive naming the central root every service's run
tree lives under:

```conf
runs_dir "/var/lib/afkd/runs"
```

Each fire's per-run directory — its `run.log` and scratch dir — is written under
`<runs_dir>/<service>/<run-name>/`, so run traces collect in one place rather than
scattering a `.afkd/runs/` dir across every service's `work_dir`. The path may be
bare or quoted and honours `@{HOME}` expansion like a `work_dir`; when omitted it
defaults to the state directory's `runs/`. Declaring it more than once — in one file or
across an `include` — is a hard error.

Relocating it and reloading drifts **every** service, since it decides where each one's
next run is written: a stopped service writes its next run under the new base with no
gesture beyond the start it always needed, and a running one is marked stale and adopts
the new base when you restart it.

---

## Including other files

`include "agents.conf"` splices another config in at that exact point, as if its text
had been written there. The target resolves **relative to the file the directive is
written in**, never to the working directory, so a fragment beside the main config is
named bare and one in a subdirectory is named by its relative path:

```text
~/.config/afkd/afkd.conf         include "agents.conf"
~/.config/afkd/agents.conf       ← resolves here, beside the includer
```

### A folder of fragments

When the target's **file name** carries a `*` or a `?`, it is a pattern: every matching
file in that directory is spliced, at the directive's point of reference. That is the
drop-in shape a config takes once it outgrows one file — adding a service means adding a
file, with nothing to edit in the main config:

```conf
include "conf.d/*.conf"
```

```text
~/.config/afkd/
  afkd.conf          include "conf.d/*.conf"
  conf.d/
    10-agents.conf   ← spliced 1st
    20-watch.conf    ← spliced 2nd
    2-services.conf  ← spliced 3rd   (byte order: '1' sorts before '2')
    .draft.conf      ← skipped, hidden
    notes.md         ← skipped, does not match
    nested/          ← skipped, not a file
```

Four rules govern it:

- **The order is byte-wise ascending on the file name, not numeric.** `10-agents.conf`
  sorts *before* `2-services.conf`, because `1` is less than `2` — the same rule systemd
  and nginx drop-in directories follow, and the reason their fragments carry fixed-width
  numeric prefixes. Name yours `10-`, `20-`, `30-` and the order reads the way it looks.
  The order is fixed by afkd, never by the filesystem's own listing order.
- **Only the file name may be patterned.** A `*` or `?` anywhere in the directory part —
  `conf.*/x.conf` — is a hard error ("Wildcard in a directory name"), not a search:
  expansion lists one directory and never walks a tree.
- **A file whose name starts with `.` is never picked up**, whatever the pattern —
  `*.conf`, `*.txt` or a bare `*`. So a `.draft.conf` can sit in the directory while you
  work on it. Naming a dotted file literally still includes it.
- **A pattern that matches nothing is a warning, not an error.** An empty drop-in
  directory is a perfectly good starting state and still validates `✓ valid`, but a
  typo'd pattern says so instead of doing nothing forever. A pattern whose *directory*
  does not exist is the ordinary missing-include error.

A bare `include "*.conf"` written beside its own siblings is fine: the including file
matches its own pattern and is simply skipped.

### A pack of fragments you installed

A **conf pack** is a plugin whose whole payload is config fragments — a working service
recipe, a sandbox policy, a set of named agents — with no executable, no protocol and
nothing to build ([CLI](cli.md#afkd-install-source--fetch-a-plugin-and-place-it)). Its
fragments land under the plugin's own directory in your plugins root, which sits beside
the config that will include them:

```text
~/.config/afkd/
  afkd.conf              include "plugins/notes/*.conf"
  plugins/
    notes/
      afkd-plugin.toml   the manifest — read, never run
      10-agents.conf     ← spliced 1st
      20-services.conf   ← spliced 2nd
```

So the line you write is one relative pattern:

```text
include "plugins/<name>/*.conf"
```

Relative on purpose: the plugins root and the main config hang off the same directory, so
that one line reads identically whether afkd is anchored at `$AFKD_HOME` or under XDG, and
there is no absolute path to rewrite when it moves. A pack that groups its fragments one
level down is named one level down (`plugins/<name>/conf.d/*.conf`) — only the file name
may be patterned, so that is one directive per directory.

**afkd never writes that line for you.** The main config is yours, and a verb that edited
it would be rewriting a file afkd does not own. Installing a pack places the fragments and
stops there; uninstalling one *refuses* while your config still includes them, naming the
file and the line to edit
([CLI](cli.md#afkd-uninstall-name--remove-an-installed-plugin)). Packaging one of your own is
[Writing an afkd plugin](plugins.md#the-three-shapes).

### Each file is spliced at most once

However many paths reach it, a file is read and spliced **once**. Two fragments may both
`include "shared-agents.conf"` without their shared definitions colliding with
themselves — sharing a fragment from two places is the ordinary reason to have `include`
at all. A genuine loop (`a.conf` including `b.conf` including `a.conf`) is still a hard
error naming the chain.

Every file is merged into one config before validation, so a name defined in an included
file collides with the same name in the root file. `runs_dir` may still be declared only
once across the whole graph. Config is read once at startup; a file dropped into
`conf.d/` is picked up by the next reload (`ctrl-r`), with no restart.

---

## Constants

A `const` names a value once so it can be referenced everywhere else, instead of
repeating it — an install prefix that appears in dozens of paths, a Trello token
duplicated across services, a trust-root list written out at each sandbox.

```conf
const NAME value…
```

The value is the same `value := atom+` production as any other right-hand side:
one atom is a **scalar**, several space-separated atoms are a **list**. A `const`
is legal only at the **top level** (never inside a `service`/`agent`/`sandbox`/
`trigger`/`worker` block, where it stays an unknown key), and it needs a value —
a bare `const NAME` with nothing after it is an error.

```conf
const MODEL   opus
const POLL    6h
const TOKEN   "abc123…"
const TOOLS   Read Edit Bash
const TRUST   "/usr" "/bin" "/etc/ssl"
```

### References — one sigil, three forms

There is a single reference sigil, `@`:

- **`@NAME` — a whole atom at value position.** Replaced by the const's value
  with its type preserved: `every @POLL` stays a duration, `model @MODEL` an
  identifier, `read_only @TRUST` a list of paths. A reference fires **only on a
  whole atom** exactly equal to `@` + a name; a glued atom (`@NAME/x`,
  `git@github.com`, `path/@N`) is a literal word, left untouched.
- **`@{NAME}` — interpolation inside a string.** `work_dir "@{HOME}/afkd"`
  substitutes the const's text, then `/afkd`. **Every string is scanned** — there
  is no opt-in marker. `@{NAME}` requires a **scalar** const; interpolating a list
  into a string is an error (a list has no single string form).
- **`@@{` — an escape for a literal `@{`.** The rare string that genuinely needs
  the two characters `@{` (e.g. a git revision `@@{upstream}`) writes `@@{` and
  gets a literal `@{` back.

### Lists splice, flatten, and compose

A bare `@NAME` that names a list **splices** its atoms into the surrounding
sequence, so lists compose and never nest:

```conf
const TRUST_SYS   "/usr" "/bin" "/etc/ssl"
const TRUST_USER  "@{env:HOME}/.config" "@{env:HOME}/.cache"
const TRUST_BASE  @TRUST_SYS @TRUST_USER            # a list built from two lists
sandbox repo {
  read_only @TRUST_BASE "/etc/group" "/etc/passwd"  # splice + append literals
  network   none
}
```

`@TRUST_BASE` splices its five atoms in place and the two literals append — one
flat, seven-entry `read_only` list. A scalar spliced by `@NAME` is just a
length-1 splice, so scalar and list composition are the same operation. The same
splice applies to an agent's `skills @CODE_SKILLS`.

### Semantics

- **Global, but declared before use.** All consts from every `include`d file are
  collected into one namespace, so a const is visible across the whole config. A
  config **body** (a service / workflow / agent / sandbox / bind / top / runs_dir),
  however, must reference a const **already declared** in merged order — after the
  include walk has spliced every file in; a forward reference is a hard error (the
  same rule `map` follows, ADR-0061 §7). Declaring across an `include` is fine as
  long as the declaring file is spliced *before* the use. The **definition** surface
  stays order-free: a `const` may reference a later const, and so may a `map` value.
- **Namespaced, and resolved from the inside out.** A const may be named
  `const ns::NAME`, and namespaces **nest to any depth** — `const a::b::c::NAME` is
  the name `NAME` in the namespace `a::b::c` (everything before the last `::`). Every
  `::`-separated segment must be non-empty; `::x`, `x::` and `a::::b` are hard
  errors. A **qualified** `@a::b::NAME` / `@{a::b::NAME}` is **absolute**: it names
  exactly that one const from anywhere and never falls back. An **unqualified**
  `@NAME` written *inside* a namespace **walks outward**: from inside `a::b::c` it
  tries `a::b::c::NAME`, then `a::b::NAME`, then `a::NAME`, then the global `NAME`,
  and takes the first that is declared. "Inside" means the namespace of the
  definition whose text is being substituted — a `const foo::A "@{B}"` resolves `B`
  in `foo` no matter who reads `foo::A`. The price of the shortcut: declaring
  `ns::X` **captures** every unqualified `X` inside `ns` and below it, and there is
  no way to spell "the global `X`" from in there — qualify the const, or do not
  shadow the name. Both the const's name and every namespace segment ignore **case**,
  like any other name: an unqualified `@PROMPTS` inside `service Afkd::Develop` resolves
  `const afkd::PROMPTS`, and `@{AFKD::PROMPTS}` names it too.
- **Immutable — a duplicate name is a hard error**, in one file or across
  includes. There is no shadowing. Two consts in one namespace whose names differ only
  in case are one name, so that pair is the same error.
- **An undefined `@NAME`/`@{NAME}` is a hard error**, with a "did you mean …?"
  hint. A `const` may reference another const; a reference **cycle** (a self- or
  mutual reference with no fixpoint) is reported, never looped on.
- **Everything is static.** Resolution is pure text substitution over the parsed
  config — it touches no filesystem or environment — so every const fault
  surfaces at load time, on `validate`, exactly like any other config error.

---

## Maps and foreach

A `const` names a repeated *value*; a `map` plus a `foreach` name a repeated
*block*. Where a real config once wrote the same three services out once per
repo — twenty-one near-identical blocks differing only in a slug and a secret —
a `map` holds the rows as data and a `foreach` stamps the block once per row. The
config shrinks to the block plus a table, and adding a row adds one line instead
of copying a block.

### map — a keyed table

<!-- validate: sketch -->
```conf
map NAME {
  <key> <atom>…      # one entry per line
  <key> <atom>…
}
```

- The **first atom is the key**, unique within the map — a duplicate key is a
  hard error against the second entry's line. The remaining atoms are the value,
  read with the same `value := atom+` reader as any right-hand side.
- Entries are stored **raw**, before substitution: an entry may hold `@{env:…}`
  or `@{OTHER_CONST}`, and those ride through expansion as literal text to be
  resolved later by the const pass, not at map time.
- **Strict arity.** Every entry has exactly N atoms, where N is the variable
  count of the `foreach` that consumes it; a mismatch in either direction is an
  error against the entry's line. There are no list-valued entries and no greedy
  tail — the extra or missing atom is caught, not absorbed.
- A `map` is **top-level only**. A map with **zero entries** is an error (a
  `foreach` over nothing is almost certainly a mistake), and a **bare key with no
  value** is an error. Two maps with the same name is a hard error.

```conf
map repos {
  blog            "@{env:AFKD_HOOK_BLOG}"
  api             "@{env:AFKD_HOOK_API}"
  docs-site       "@{env:AFKD_HOOK_DOCS_SITE}"
}
```

### foreach — stamp a block per entry

<!-- validate: sketch -->
```conf
foreach k v… in NAME { <body> }
```

`foreach` binds one loop variable per atom, **positionally** — the first variable
binds the key, the rest bind the value atoms — and repeats `body` once per entry,
in map order. `in` is a keyword only in this operand position. Inside the body a
loop variable is referenced with the **same `@{var}` sigil as a const**; a name
that is not a loop variable **falls through to the const namespace**, so
`"@{OWNER}/@{repo}"` mixes a const and a loop var freely.

`foreach` is legal in **two positions**, the same directive and the same
expansion in both — only the body's node type differs:

- **Top level**, where the body is definitions → N definitions:

  ```conf
  foreach repo hook in repos {
    service "@{repo}" {
      work_dir "@{REPOS}/@{repo}"
      trigger gitea { repo "@{OWNER}/@{repo}"; source_label "@{LBL_READY}" }
      run { run_workflow handle_issue }
    }
    service "@{repo}_hook" {
      trigger webhook { id "@{hook}"; listen "@{HOOK_LISTEN}" }
      run { afkd_trigger "@{repo}" }
    }
  }
  ```

- **Inside a workflow body**, where the body is steps → N inline steps:

  ```conf
  workflow deploy_all {
    foreach repo hook in repos {
      run_cmd "deploy @{repo}"
    }
  }
  ```

**A templated name must be quoted.** `@{…}` is meaningful only inside a string,
so a definition name that interpolates a loop variable is written
`service "@{repo}_pr"`; a bare `service @{repo}` mis-lexes and is unsupported.

The remaining faults are all hard errors:

- an **undefined map** in a `foreach` (with a "did you mean …?" hint);
- a **map used before it is declared** — a `map` must precede its `foreach` in
  merged order, the same declare-before-use rule a `const` body reference follows;
- a **loop variable whose name equals a defined const** (the const namespace
  stays no-shadowing);
- a top-level body item that is **not a definition**;
- a `break` that binds to a `foreach` (real `break` semantics are not offered);
- a **nested `foreach`**.

### @{MAP:key} — reading a map outside a loop

A map is also readable outside any `foreach`, with the same namespaced shape as
`@{env:NAME}`:

```conf
map repos { blog "https://example.com/blog.json" }
service mirror {
  trigger interval { every 1h }
  run { run_cmd "curl @{repos:blog}" }
}
```

`@{MAP:key}` resolves to that entry's value atoms — well-defined precisely because
the key is unique. An **undefined key is a hard error**, with a "did you mean …?"
hint.

A map may be namespaced too — to any depth — and reads the same way a const does:
`@{a::b::MAP:key}` names exactly that map, while an unqualified `@{MAP:key}` written
inside a namespaced definition **walks outward** from the enclosing namespace to the
global one, taking the first `MAP` that is declared. An entry's own value resolves in
the map's namespace.

The one non-error fault lives here: a **`map` named `env` is legal but warns**,
because its keys shadow the `@{env:…}` environment namespace (the map is consulted
first, then the real environment). Rename it to avoid the confusion. The same warning
fires for a **`map` named `run`**, which shadows the `@{run:…}` run-facts namespace
below.

### @{run:…} — the finishing run's facts in a lifecycle comment

A lifecycle `comment` on a terminal moment can name what the run just did:

<!-- validate: moment -->
```conf
on_done { comment "done in @{run:duration} — @{run:cost}, @{run:turns} turns" }
```

`run` is a **reserved namespace** alongside `env`. Unlike every other reference, it
is **not** resolved at config load — a run has not happened yet, and the load-time
resolver is vendor-blind, so it leaves `@{run:…}` intact. The vendor substitutes it
**at run end**, against the attempt's own facts. Four keys are readable:

- `@{run:duration}` — the run's wall-clock span (`5.00s`, `2m48s`);
- `@{run:cost}` — the summed agent cost, with a leading `$` (`$1.50`);
- `@{run:turns}` — the summed turn count as a bare integer (`0` for a run with no
  agent — you write the literal ` turns` after it);
- `@{run:name}` — the name of the run directory this fire wrote under the runs tree's
  `<service>/` (`260722-141802-card-IZBI0GeQ-1`; see [`runs_dir`](#top-level-shape)),
  so a comment can point a reader at the run's own `run.log` / `trace.jsonl`. The
  first three say *how* the fire went; this one says *which* fire it was, and it is
  unique per fire — two attempts on one claim render two different values.

<!-- validate: moment -->
```conf
on_done { comment "landed in @{run:duration} — log: runs/groom/@{run:name}/run.log" }
```

Legality is checked at load, stamped `path:line`: a `@{run:…}` reference is **only**
valid in a moment that has a run behind it — `on_done`, `on_fail`, and the `on_park`
that `gitea` and `trello` also have. In the pre-run `on_claim`, where no run has
happened, it is a **hard error**, never a silent empty string; so is an **unknown
key** (only `duration`, `cost`, `turns`, `name` are valid). Because the escape `@@{`
is collapsed before the vendor sees the text, a literal `@{run:…}` cannot be written
into a comment body.

### Semantics

- **Everything is static.** Expansion is pure text substitution at load time: a
  `foreach` over a static map needs no runtime loop, and after expansion the
  config holds ordinary services, workflows, and steps that every downstream
  consumer treats like hand-written ones. Every map/foreach fault surfaces on
  `validate`, exactly like any other config error.
- **Templated names are not greppable.** After expansion a service is named
  `blog_pr`, but that string appears nowhere in the config — only `"@{repo}_pr"`
  does. `@{MAP:key}` at least keeps the *keys* greppable.

---

## Service block

A service is the unit of supervision. Recognized keys (any other is rejected):

| Key            | Value                          | Notes                                          |
|----------------|--------------------------------|------------------------------------------------|
| `work_dir`     | `"<dir>"`                      | working directory; defaults to `.`             |
| `trigger`      | `<kind> { … }`                 | exactly one; required                          |
| `init`         | `{ <steps> }`                  | runs once at service start                     |
| `run`          | `{ <steps> }`                  | runs on every trigger fire                     |
| `cleanup`      | `{ <steps> }`                  | runs once at service stop                      |
| `env`          | `{ <bindings> }`               | service-level environment baseline             |
| `autostart`    | `yes`/`no` (bool)              | run at boot; defaults to `true`. `false` seeds the service `Stopped` — it exists but does not fire until manually started (`s`). Boot-only: a service added by a **hot reload** is parked regardless, and is started with `s` |
| `persist_runs` | `yes`/`no` (bool)              | keep each run's `runs/<service>/<stamp>/` dir; defaults to `true`. `false` mints the run's scratch under the OS temp dir instead — `$TMPDIR/afkd/runs/<service>/<stamp>/`, so it rides tmpfs and `runs/<service>/` is never created — deleting it at run end on **success**, and **moving a faulted one** onto `runs/<service>/` (or `runs_dir`) so a failure stays debuggable. For a high-frequency probe whose successful runs hold nothing worth reading. It covers every body the runner executes, `init` and `cleanup` as well as a fire, and once the last run dir under a temp `<service>/` root is reaped that root is removed too |
| `stop_on_error`| `yes`/`no` (bool)              | stop the service on its **first** faulted `run` fire; defaults to `false` (today's service: the fault is reported and the next fire comes anyway). The faulting fire finishes, `cleanup` runs, and the service parks in the same `Stopped` an `afkd_stop self` gives — re-armable with `s`. Covers the `run` body only: an `init` fault still crashes the service outright and a `cleanup` fault is still logged and ignored |
| `instances`    | `N` (1–10) or `auto`           | materialize N independent copies `name, name+1 … name+(N-1)` — the first keeps the authored name, unsuffixed; each copy's `env` gets `AFKD_INSTANCE` (matching its own suffix, `0` on the unsuffixed one) and `AFKD_INSTANCE_COUNT`; defaults to `1` (no suffix, no vars). `auto` instead grows an **elastic pool**: the authored service is the always-warm base, afkd mints the next suffixed copy the moment no copy is idle, and stops-then-drops a spare that has been idle **10 minutes** while another copy is idle, up to the same ceiling of 10 including the base. Stopping the base parks the pool: it mints nothing more, and every copy retires on its own 10-minute clock — the last one included — so stopping the service stops the work. `auto` takes no number, and injects `AFKD_INSTANCE` only (a `hash % COUNT` shard cannot be sound over a pool that resizes). It only adds *capacity* behind a claim-bearing trigger (the forge/board pollers) — on a timer or an event trigger each copy runs its own schedule, which is a load **warning**, as is `auto` beside a `queue` of parallelism 1 or 0 (the lane serializes the copies, so the pool buys no capacity — and a lane paused at `0` never fires at all). A copy waiting at a lane's door is never counted as capacity and never minted against, so the pool stops at the door instead of walking to the ceiling: on a lane of `N` it settles at N running copies plus one waiting, and a lane paused at `0` grows nothing at all. Narrowing a lane at run time therefore throttles the pools on it rather than growing them. A copy's name is an ordinary identifier, so it is a legal git branch and path segment — and **any** service **reserves** every `name+<digits>` beside it, whatever its count, so a hand-written one is a hard error. The base name addresses the whole family on the lifecycle verbs: `afkd_restart name`, and `afkd restart name` from the shell, reach every live copy |
| `sandbox`      | `NAME`                         | optional; confine the *whole* service under a top-level [`sandbox`](#sandboxes) policy — strict sugar over wrapping every lifecycle body in `in_sandbox NAME`. Absent ⇒ unconfined |
| `queue`        | `NAME { priority … }?`         | optional; put the service's `run` fires on a top-level [`queue`](#queues) lane, so no more fires run at once across that lane's members than the lane's declared `parallelism` (1 by default, and `0` holds the lane shut so every fire waits). The optional same-line bag names the level this service waits at — `high`, `normal` or `low`, defaulting to `normal` — which decides who a freed lane goes to next. `init`/`cleanup` are not on the lane. Absent ⇒ no lane |
| `icon`         | `"<string>"`                   | optional service icon in `afkd top`, rendered `<icon> <name>`; interpolable; any string ≤ 8 display cells, no control chars. Absent ⇒ 🔹. Measured with `unicode-width`. An **ambiguous-width** glyph may still render one cell off from the reserved column on a terminal that resolves it the other way. A **VS16** glyph (e.g. `⚙️`) is pinned to the measured width in every frame, so the row keeps its columns on any terminal that agrees with the crate. The residual caveat is the one `crates/tui/src/layout.rs` already records for afkd's own ▪️/🕸️ — a terminal that *ignores* VS16 paints one cell where afkd reserved two, and afkd never repaints the second — redrawing the row does not cover it — so ink from an earlier view can linger there. The row's own columns still hold. The default 🔹 is VS16-free |
| `description`  | `"<string>"`                   | optional one-sentence description of what the service is *for*, shown as the full-width `About` band at the top of its info page in `afkd top` (`i` from the list); interpolable; 1–200 characters, no control chars. Absent ⇒ no band, and no row spent on it. Quote it: the value is one token, so an unquoted multi-word description strands its tail as unknown service properties. Cosmetic like `icon` — editing one and reloading repaints the card with no restart asked for |

**Every key above is single-instance.** Writing one twice in a service keeps the
first occurrence and is a duplicate fault naming the property and both lines. That
includes `env`: a second `env { … }` block neither merges with nor replaces the
first, so extra bindings belong inside the one block. (A repeated binding *name*
inside one block is its own fault.) The same rule covers the `agent` block's
`timeout` and `worker`.

The lifecycle trio `init` / `run` / `cleanup` each holds a step block (see
[Workflow steps](#workflow-steps)). All are optional.

A service's **dashboard bucket in the `afkd top` tree view is its namespace**: a
namespaced `service ops::backup` groups under `ops`, and a bare, non-namespaced
`service backup` renders at the top level, in no bucket. There is no separate
bucket key. A **nested** namespace draws a **nested tree**: a
`service a::b::backup` renders one header per segment — `a`, then `b`
connector-indented under it, then the member under that — each header spelling only
its own segment, since its ancestors are the indent. Collapsing a header hides its
whole subtree, its rollup cells summarise every service below it at any depth, and a
group operator key (`s`/`x`/`r`) on it acts on that same set — which the footer words
as `· N services ·` while the header is selected. Because a namespace is a name, two
definitions that spell one differently (`service Afkd::a` beside `service afkd::b`) would
split one bucket into two; that is a load error instead, so a half-finished rename across
files fails loudly rather than quietly drawing two trees.

```conf
service rebuild_docs {
  work_dir    "/path/to/repo"
  description "rebuilds the published docs whenever a source page changes"

  trigger fswatch {
    paths  "docs" "README.md"
    glob   "**/*.md"
  }

  init    { run_cmd "echo 'doc watcher up'" }
  run     { run_cmd "make docs" }
  cleanup { run_cmd "echo 'doc watcher down'" }
}
```

> **Removed keys.** A `steps` block (now `run`) no longer
> exists — it faults as an unknown service key. The per-service `sandbox NAME`
> property, once removed, is **back** (ADR-0015 §2) as strict sugar over an
> outermost `in_sandbox NAME` around each lifecycle body; it introduces no new
> confinement mechanism, so `in_sandbox` remains the one way confinement is applied.

---

## Triggers

There are fourteen trigger kinds. `interval`, `daily`, `hourly`, `monthly`,
`fswatch`, `webhook`, and `none` are **core** triggers; `trello`, `gitea`,
`gitea_pr_review`, `gitlab`, `gitlab_mr_review`, `github`, and `github_pr_review`
are **provider** triggers. Exactly one trigger per service.

Each kind and the gallery lesson to copy from. The three review variants —
`gitea_pr_review`, `gitlab_mr_review`, `github_pr_review` — have no lesson of their own
and are documented in their own sections below.

| Trigger        | Fires when…                                   | Copy from |
|----------------|-----------------------------------------------|-----------|
| `interval`     | a fixed period elapses (`every 1h`)           | [`02-interval-job.conf`](../examples/gallery/02-interval-job.conf) |
| `hourly`       | a chosen minute of each hour arrives          | [`04-hourly-window.conf`](../examples/gallery/04-hourly-window.conf) |
| `daily`        | a wall-clock time each day arrives            | [`03-daily-schedule.conf`](../examples/gallery/03-daily-schedule.conf) |
| `monthly`      | a day-of-month + time arrives                 | [`19-monthly-report.conf`](../examples/gallery/19-monthly-report.conf) |
| `fswatch`      | watched paths change (debounced)              | [`05-watch-rebuild.conf`](../examples/gallery/05-watch-rebuild.conf) |
| `webhook`      | an inbound HTTP request rings the doorbell    | [`21-webhook-doorbell.conf`](../examples/gallery/21-webhook-doorbell.conf) |
| `none`         | you force it by hand (on-demand only)         | [`22-on-demand.conf`](../examples/gallery/22-on-demand.conf) |
| `trello`       | a card lands in a watched list                | [`01-trello-workflow.conf`](../examples/gallery/01-trello-workflow.conf) |
| `gitea`        | a Gitea issue / PR needs work                 | [`11-gitea-workflow.conf`](../examples/gallery/11-gitea-workflow.conf) |
| `gitlab`       | a GitLab issue / MR needs work                | [`18-gitlab-workflow.conf`](../examples/gallery/18-gitlab-workflow.conf) |
| `github`       | a GitHub issue / PR needs work                | [`17-github-workflow.conf`](../examples/gallery/17-github-workflow.conf) |

The grammar is vendor-blind: it accepts any `trigger <kind>` word and hands the
block's body on as a generic settings tree. The wiring layer (the provider
registry) is what maps a kind to a provider, so the **supported** set is the
registered kinds listed here plus any an installed plugin provides (below) —
naming a kind nothing provides is a config error (answered with a "did you mean …?"
hint).

#### A kind can come from a plugin

The fourteen trigger kinds above and the two worker kinds
([Agents and workers](#agents-and-workers)) are compiled into the binary. A kind can
also come from a **plugin** you install beside your config, one directory per
plugin, each holding a manifest:

```text
~/.config/afkd/plugins/
└── linear/
    ├── afkd-plugin.toml     the manifest: who it is, and which kinds it provides
    └── afkd-linear          the executable the manifest names
```

The manifest declares each kind's settings vocabulary, which of those are required,
which may repeat, which hold a duration, and what the kind needs on the host. afkd
reads all of that as data, so a plugin kind's block is checked exactly as a built-in
one is — a misspelled setting gets the same "did you mean …?", a missing required
one points at the block, and `afkd doctor` probes the tools the manifest names.

afkd **reads** the manifest and never runs the plugin to ask, so `afkd validate` and
`afkd doctor` stay offline and spawn nothing. A plugin may not take a kind afkd
already has, and a manifest afkd cannot read, parse or believe is a named load fault
rather than a directory quietly passed over. `afkd plugins` lists what is installed
([CLI](cli.md#afkd-plugins--what-is-installed)).

If the whole `plugins` directory is absent, nothing is installed and nothing is
reported — it is opt-in, and afkd never creates it.

Writing one is a separate manual: [Writing an afkd plugin](plugins.md) is the author's
side — the manifest field by field, the two protocols a provider speaks, and what a
failure does to the service.

Not every plugin provides a kind. A **conf pack** provides none at all — its payload is
config fragments you splice yourself with one `include`; see
[A pack of fragments you installed](#a-pack-of-fragments-you-installed).

**A provider trigger's text is untrusted input.** A core trigger carries no
content — a clock fires, a file changes, a webhook rings a doorbell and its body is
never read. A provider trigger fetches an item somebody else wrote and writes it
into the run's scratch directory as `task.md`, which a `run_agent` step's
`prompt_file` override normally hands to an agent as its prompt. Anyone who can
file or comment on a work item afkd polls is therefore writing into that prompt.

afkd writes `task.md` under a header naming the item's source and marking
everything below the `---` rule as data rather than instruction, so the boundary is
visible to the agent and to you reading the file. **That is legibility, not a
defence** — a model can still be talked around it, and afkd neither filters nor
refuses hostile text. What actually bounds the blast radius is what you scope the
run with: wrap the body in `in_sandbox` for OS confinement
([Sandboxes](#sandboxes)), and give the agent the `disallowed_tools` /
`allowed_tools` / `tools` rules its job needs
([Agents and workers](#agents-and-workers)). afkd sets no floor of its own under
either ([ADR-0081](adr/0081-untrusted-work-item-text.md)).

### Durations

On the repeating-wait keys `every` and `poll_interval`, a `<dur>..<dur>` range
(e.g. `2m..3m`) picks a fresh duration in `[lo, hi]` on **each** cycle, so
multiple service `instances` stop firing in lockstep. `lo < hi` is required (an
equal or inverted range is a config error naming the key). A plain `<dur>` is a
fixed duration, unchanged.

The two keys differ in when the first wait happens. `poll_interval` is the gap
**between** checks: a poller checks the moment it is armed — at boot, after a
reload, on a hand start, or when an `instances auto` pool mints a copy — and only
then falls into its cadence. `every` is the gap **before** every run, first one
included: an `interval` service waits out its duration before it runs at all. The
one exception is [`catch_up`](#catch-up): with it set, a restart resumes the
*remainder* of the period it was already waiting out, and a period that fell due
while afkd was down fires once, immediately.

### `interval`

Fires when a fixed duration elapses.

| Key        | Value         | Notes                          |
|------------|---------------|--------------------------------|
| `every`    | `<duration>`  | e.g. `every 1h`; a range `2m..3m` jitters (see [Durations](#durations)); absent ⇒ `1s` |
| `catch_up` | boolean       | remember when this service is next due, across restarts; absent ⇒ `no` (see [`catch_up`](#catch-up)) |

**Cadence.** `every` is the **gap between** runs, not a firing rate: the next
wait only begins after a run finishes, so runs are strictly serialized and never
overlap. The **first fire is after one full period**, not at startup — firing
immediately at startup is `init`'s job. With `catch_up` set the first fire after a
restart comes after the *remaining* period, not a fresh one — and at once if that
period already elapsed while afkd was down. A **manual fire counts as a run**:
the `t` key or an `afkd_trigger` step starts a fresh full period — a fresh
jitter draw for a range — measured from that run, so poking an `every 24h`
service postpones its next fire by a whole new day.

An unrecognized key inside the block is a load error with a "did you mean …?"
hint, like every other trigger kind.

<!-- validate: trigger -->
```conf
trigger interval { every 1h }
```

### `daily`

Fires at wall-clock times, on chosen weekdays.

| Key        | Value                          | Notes                                       |
|------------|--------------------------------|---------------------------------------------|
| `at`       | `"HH:MM"` (one or more)        | required; 24-hour wall-clock times          |
| `days`     | `mon tue wed thu fri sat sun`  | absent ⇒ every day                          |
| `timezone` | IANA zone name                 | e.g. `"America/Chicago"`; absent ⇒ system-local |
| `catch_up` | boolean                        | make up one instant missed while afkd was down or the host asleep; absent ⇒ `no` (see [`catch_up`](#catch-up)) |

**Cadence.** Wall-clock scheduled and **edge-triggered with no catch-up**: a
target that passed unrun is skipped, not replayed — unless `catch_up` is set, in
which case one missed instant is made up at the next start, or on the first beat
after the host wakes from sleep. Each target fires
once on its first real occurrence (so an instant skipped or duplicated by a DST
shift fires once), and runs are serialized.

<!-- validate: trigger -->
```conf
trigger daily {
  at       "09:00"
  days     mon tue wed thu fri
  timezone "America/Chicago"
}
```

### `hourly`

Fires at a minute-past-the-hour, optionally within a window, on chosen weekdays.

| Key        | Value                          | Notes                                       |
|------------|--------------------------------|---------------------------------------------|
| `at`       | `":MM"` (one or more)          | required; minute(s) past the hour           |
| `between`  | `"HH:MM" "HH:MM"`              | optional active window, half-open `[start, end)`; absent ⇒ all day |
| `days`     | `mon tue wed thu fri sat sun`  | absent ⇒ every day                          |
| `timezone` | IANA zone name                 | e.g. `"Europe/Lisbon"`; absent ⇒ system-local |
| `catch_up` | boolean                        | make up one instant missed while afkd was down or the host asleep; absent ⇒ `no` (see [`catch_up`](#catch-up)) |

**Cadence.** As `daily`: wall-clock scheduled, **edge-triggered with no
catch-up** unless `catch_up` is set (then one missed instant is made up at the
next start, or on the first beat after the host wakes), fires once on each
target's first real occurrence, runs serialized.

<!-- validate: trigger -->
```conf
trigger hourly {
  at      ":15"
  between "09:00" "17:00"
  days    mon tue wed thu fri
}
```

### `monthly`

Fires at wall-clock times, on chosen day(s)-of-month.

| Key        | Value                          | Notes                                       |
|------------|--------------------------------|---------------------------------------------|
| `day`      | `1`..`31`, `last`, and/or `<ordinal>-<weekday>` — a named weekday or the `weekday` class (one or more) | required; `last` = each month's real last day |
| `at`       | `"HH:MM"` (one or more)        | required; 24-hour wall-clock times          |
| `timezone` | IANA zone name                 | e.g. `"Asia/Kolkata"`; absent ⇒ system-local |
| `catch_up` | boolean                        | make up one instant missed while afkd was down or the host asleep; absent ⇒ `no` (see [`catch_up`](#catch-up)) |

**Cadence.** As `daily`: wall-clock scheduled, **edge-triggered with no
catch-up** unless `catch_up` is set (then one missed instant is made up at the
next start, or on the first beat after the host wakes), fires once on each
target's first real occurrence, runs serialized.

**Ordinal weekdays.** A `day` token may also name an occurrence of a weekday within
the month: `<ordinal>-<weekday>`, where the ordinal is one of `first` `second`
`third` `fourth` `fifth` `last` and the weekday is one of `mon` `tue` `wed` `thu`
`fri` `sat` `sun` (the same words `daily`'s `days` uses). So `first-mon` is the first
Monday of each month and `last-fri` the last Friday. The spelling is **one way only**
— lowercase word ordinal, hyphen, three-letter weekday — so `1st-mon`, `mon-first`,
`first-monday`, and `first_mon` are all rejected, each with a "did you mean …?" hint.

**Business days.** The weekday half also accepts one **class** word, `weekday`, meaning
any of Mon–Fri. So `first-weekday` is the month's first business day — the 3rd in a
month that opens on a Saturday, the 1st in one that opens on a Monday — and
`second-` … `fifth-weekday` are the 2nd … 5th, `last-weekday` the last. It is the one
word `daily`'s `days` does **not** share: write `days mon tue wed thu fri` there. The
same one-way spelling rule applies, so `first-workday`, `first-business-day`,
`1st-weekday` and a bare `weekday` are rejected with a hint naming `first-weekday`.

`day` is a **set**: the month's firing days are the union of every token, sorted and
de-duplicated. On a month whose 1st is a Monday, `day 1 first-mon first-weekday` fires
once, not three times.

**`last`, `last-fri` and `last-weekday` are three different tokens** and do not
interact. `last` is the month's real last day, whatever weekday that falls on;
`last-fri` is the last Friday; `last-weekday` is the last Mon–Fri day. The last one
always *coincides* with one of the other two — but which one flips month to month, so
neither of them tracks it. May 2026 ends on a Sunday: `last` is the 31st and
`last-weekday` the 29th. June 2026 ends on a Tuesday: `last` is the 30th and so is
`last-weekday`, while `last-fri` is the 26th.

**Overshoot.** A numeric `day` above 28 (`29`/`30`/`31`) is accepted but does not
occur in every month: it earns a load-time **warning** and at runtime simply fires
only in the months where that day exists — **no clamp, no shift**. So `day 31` runs
seven months a year and silently skips Feb/Apr/Jun/Sep/Nov. Use `day last` when you
mean "the last day of every month" — it fires every month (28/29/30/31 as
appropriate) and never warns.

A `fifth-<weekday>` overshoots the same way: not every month has a fifth Monday, so it
warns at load and at runtime fires only in the months that do. `first-` … `fourth-`
always occur, and `last-<weekday>` always exists, so none of them ever warns — use
`last-mon` when you mean "the last Monday of every month".

**`fifth-weekday` is the exception that never warns.** The shortest possible month is 28
days = exactly four weeks = exactly 20 business days, and every longer month holds at
least that, so all of `first-` … `fifth-weekday` and `last-weekday` occur in every month
of every year. The class ordinals never overshoot and never earn the warning
`fifth-mon` does.

<!-- validate: trigger -->
```conf
trigger monthly {
  day      1 last first-mon last-fri last-weekday
  at       "09:00"
  timezone "Asia/Kolkata"
}
```

### Catch-up

The four **time** kinds — `interval`, `daily`, `hourly`, `monthly` — each take a
`catch_up` boolean beside their schedule keys. It is off unless written, and with it
off nothing about the trigger changes and nothing is written to disk for that service.

<!-- validate: trigger each -->
```conf
trigger interval { every 24h; catch_up yes }
trigger daily    { at "02:00"; catch_up yes }
trigger hourly   { at ":15"; catch_up true }
trigger monthly  { day 1; at "06:00"; catch_up yes }
```

With it **on**, afkd remembers when the service is next due and restores that on the
next arm, and a running wall-clock timer separately notices an instant its host slept
across. Together they buy two things:

- **One missed run is made up.** A `daily at "02:00"` service on a host asleep from
  midnight to 08:00 fires once at 08:00, then next at 02:00 tomorrow — whether the
  host was powered off, afkd was stopped, or the laptop was merely suspended with
  afkd still running. The make-up lands at the next start or on the resume, whichever
  comes first. **At most one** fire is made up, whatever the gap — ten missed
  occurrences still produce one run. There is no count and no age window; a backlog
  is a job queue's job, not a timer's.
- **A restart stops resetting an `interval` countdown.** `every 24h` normally starts
  its period over each time the service arms, so a daemon restarted more often never
  reaches its first fire; with the record restored it waits out the remainder instead.
  The wall-clock kinds never had that problem — they recompute the next civil instant
  every beat — so for them the record is only the missed/not-missed answer.

A made-up run is an **ordinary run**: same run directory, log, reporter events and
`stop_on_error` handling, and nothing in the environment or the log distinguishes it.
Several overdue services all fire at start-up; nothing spreads them out.

Only afkd *not running* — or *not awake* — earns a make-up. An instant missed while
afkd **was** awake is not made up: a queue wait spanning it, or a run overrunning it,
scheduled or `[t]`-forced. And a service **you** stopped — even when the stop lands
while a run is in flight — one afkd parked itself (a `stop_on_error` park, a faulted
`init`), one seeded parked by `autostart no`, and a retired `instances auto` copy each
forget their record, so the next start anchors a fresh period. A `[r]` restart and a
config reload keep it. A **faulted** fire still counts as "it ran", so a service whose
body keeps failing does not accumulate a backlog.

The record lives in `~/.local/state/afkd/due.json`, one entry per opted-in service, and
is per-home like the run lock — two hosts running the same config coordinate nothing.

### `fswatch`

Fires when files change under one or more paths. Depth is the glob's job
(`*.md` is top-level, `**/*.md` is any depth) — there is **no** `recursive` key.

| Key        | Value                          | Notes                                              |
|------------|--------------------------------|----------------------------------------------------|
| `paths`    | one or more `"<path>"`         | required, non-empty; a relative entry is resolved against the service root, an absolute one is used as is |
| `events`   | `create modify delete`         | absent ⇒ every kind                                |
| `glob`     | one or more `"<glob>"`         | admitting path globs; absent ⇒ everything, any depth |
| `ignore`   | one or more `"<glob>"`         | exclude even an admitted event                     |
| `debounce` | `<duration>`                   | collapse a burst into one fire; default `500ms`    |

**Cadence.** Fires on a filesystem change under `paths`, filtered by
`events`/`glob` and excluded by `ignore`; a burst of changes is **collapsed into
a single fire once the tree has been quiet for `debounce`** (default `500ms`).

<!-- validate: trigger -->
```conf
trigger fswatch {
  paths    "docs" "README.md"
  events   create modify
  glob     "**/*.md"
  ignore   "**/node_modules/**" "*.tmp"
  debounce 500ms
}
```

**Watching outside the service root.** A `paths` entry may be **absolute** — it is
used exactly as written, whatever `work_dir` says — and `@{env:HOME}/.local/bin` is
how you name something in your home, since the [`@{env:NAME}`
substitution](#constants) runs before the trigger is built and a missing variable is a
load error. A leading `~` is **rejected at load**: afkd expands
no tilde anywhere, so `~/.local/bin` would be a literal directory named `~` under the
service root and the watch could only ever fail to arm. A directory genuinely named
`~` is written `./~`.

**An entry may name a single file.** `paths "docs" "README.md"` watches both: a `glob`
beside it matches a file entry against that file's **own name** (so `**/*.md` admits
`README.md`), and afkd watches the file's **containing directory** under the hood, so
an editor's save-and-rename — which replaces the file — does not silently kill the
watch. Nothing else in that directory reaches the service: a sibling of a file entry is
not a change to it. An entry naming a **symlink** watches the link itself, not what it
points at — name the target if that is what you mean.

**A watch that cannot arm parks the service.** The watched paths are checked when the
service arms, not when the config loads (offline `validate` touches no filesystem). A
root that is absent or unreadable then **crashes** that service with the reason on its
own card, rather than leaving it looking armed and idle forever. Fix the path and
restart it with `r`; the retry is real, not a replay of the first verdict.

### `webhook`

Fires when an **authenticated inbound HTTP request** arrives — the way to trigger a
service from the outside on demand, exactly as `interval` fires on a timer. It is a
**doorbell**: a valid request fires the service's `run` body and the request
body is **ignored entirely**, so no external data ever reaches the agent.

| Key      | Value              | Notes                                                     |
|----------|--------------------|-----------------------------------------------------------|
| `id`     | `"<secret>"`       | required, non-empty; **the secret** (see below)           |
| `listen` | `"<host>:<port>"`  | address to bind; default `127.0.0.1:8787`                 |

**Authentication — the `id` *is* the secret.** afkd generates nothing. A request to
`POST /hook/<id>` (a `GET` works too) whose `<id>` matches the configured `id` fires
the trigger; the id is compared in constant time and any non-match is a uniform `404`
with no side effect. Security therefore rests entirely on the id being a long,
unguessable, random string — a **capability URL**. An id shorter than 32 characters
earns a `validate` warning, because a weak id is an unauthenticated trigger anyone who
guesses the path can fire. Choose something like `openssl rand -hex 32`.

**Exposure & TLS.** The default bind is loopback (`127.0.0.1:8787`), but `listen` binds
the `host:port` you name **as-is** — a `listen` such as `0.0.0.0:8787` binds publicly, so
securing exposure is the operator's job. afkd speaks plain HTTP —
put a reverse proxy (nginx/caddy) in front to terminate TLS and expose it publicly, so
the secret path never crosses the network in cleartext. Configure the proxy **not to
log** the request path for the hook location (e.g. nginx `access_log off;`), since the
id travels in the URL. afkd itself logs no id.

Services that share a `listen` address share one bound port (routed by `id`); naming
different addresses gives each its own server. An address that cannot be bound — or an
endpoint that later dies under the port — parks the services behind it **crashed** with the
reason, rather than leaving them armed behind a doorbell nobody can ring; starting such a
service again retries the bind. A request that is never finished is dropped after a couple
of seconds, so a client that connects and stops talking cannot tie the endpoint up.

```conf
service deploy {
  trigger webhook {
    id     "b7c1…64-random-hex-chars…9f2a"   # openssl rand -hex 32
    listen "127.0.0.1:8787"
  }
  run { run_cmd "./deploy.sh" }
}
# fire it:  curl -X POST https://your-proxy.example/hook/b7c1…9f2a
```

### `none`

A service with **no native trigger source** — it never fires on a schedule or a
poll. A `none` service arms and sits idle until the operator fires it by hand with
the **`t`** key on the selected service in the live dashboard (`afkd top`,
ADR-0060). This is the way to express "run only when I say so, on no schedule at all":
every other trigger needs *some* cadence, whereas `none` has none.

`none` takes **no settings** — the block is optional, so both forms are legal:

<!-- validate: each -->
```conf
service deploy { trigger none         run { run_cmd "…" } }   # braceless
service deploy { trigger none { }     run { run_cmd "…" } }   # empty block
```

An empty block is valid; any key inside `none { }` is rejected. `autostart` still
applies: an `autostart false` `none` service is parked `stopped` at boot (start it
with `s`, then fire with `t`); by default it is armed and idle, waiting for `t`.

The **`t`** key is not limited to `none` services: it force-runs **any** started,
idle service. The forced run is always *inserted* — no scheduled run is
dropped — and what happens to the schedule after it depends on the kind: an
`interval` service starts a fresh period from that run (a fresh jitter draw for
a range), a provider poller likewise re-bases its next check, while `daily`,
`hourly` and `monthly` keep their civil target untouched. The `t trigger` hint
appears in the footer whenever the selected service is idle.

### `trello`

Fires when a card lands in a watched list, and moves cards across the board as
work starts, finishes, or fails. This is a provider trigger; its secrets stay in
the provider layer.

| Key             | Value                | Notes                                  |
|-----------------|----------------------|----------------------------------------|
| `board`         | `"<url>"`            | board address                          |
| `api_key`       | `"<key>"`            | Trello API key                         |
| `token`         | `"<token>"`          | Trello token                           |
| `base_url`      | `"<url>"`            | API base; defaults to the public Trello API (a test seam) |
| `pick_from`     | `"<list>"`           | list new cards are drawn from          |
| `require_member` | `self \| "<username>"` | only claim cards this member is already on; default unset (the head card is claimed) |
| `require_label` | `<name>` | only claim cards carrying the named label; default unset (no label filter) |
| `without_label` | `<name>…` | never claim cards carrying any of these labels (deny mirror of `require_label`, deny wins); default unset |
| `discuss_with`  | `anyone \| <member>…` | claim a card on first sight (afkd never commented) or when an allowed author comments after afkd last did; default unset (today's behavior) |
| `min_age`       | `<duration>`         | don't claim a card younger than this, measured from card creation; default `0` (no filter) |
| `max_attempts`  | `<n>`                | retries per card; default `1`          |
| `poll_interval` | `<duration>`         | default `10s`; a range `2m..3m` jitters (see [Durations](#durations)) |
| `on_claim`       | `{ <actions> }`      | card-lifecycle actions when work starts |
| `on_done`       | `{ <actions> }`      | card-lifecycle actions when work finishes |
| `on_fail`       | `{ <actions> }`      | card-lifecycle actions when work fails |
| `on_park`       | `{ <actions> }`      | optional extras when a run parks for a reply |

The actions inside an `on_claim` / `on_done` / `on_fail` / `on_park` block are:

| Action                              | Effect                                  |
|-------------------------------------|-----------------------------------------|
| `move_to "<list>" { at top \| bottom }` | move the card to a list, at top/bottom |
| `mark_complete`                     | mark the card complete                  |
| `archive`                           | archive the card                        |
| `add_label "<name>"`                | add a named label to the card           |
| `remove_label "<name>"`             | remove a named label from the card; idempotent (removing a label not on the card is a no-op) |
| `add_member "<name>" \| self`       | add a member to the card (`self` = the member the trigger's credentials authenticate as); additive and idempotent |
| `remove_member "<name>" \| self`    | remove a member from the card (`self` = the member the trigger's credentials authenticate as); idempotent (removing a member not on the card is a no-op) |
| `comment "<text>"`                  | post a comment on the card; `@{run:…}` interpolates run facts in `on_done`/`on_fail`/`on_park`, rejected in `on_claim` |

**Repeating an action.** The label and member verbs are all idempotent, so a
retried card cannot fault on its own lifecycle: `add_label` and `add_member` are
additive — attaching what is already attached is a no-op — and `remove_label` and
`remove_member` succeed against a card that never carried the label or the member.
The asymmetry to know is board-level: `add_label` **creates** the named label on the
board when it does not exist yet, while `remove_label` never does (a name the board
does not know simply has nothing to remove); a *member* who is not on the board is
an error either way. `move_to` is the one action whose effect is positional rather
than additive — it re-lists the card at the target's `top` or `bottom` — so two
`move_to`s leave the card wherever the last one put it.

**Cadence.** **Polls** the board every `poll_interval` and fires for cards in
`pick_from`; a service works **one card at a time, to completion**, and
`max_attempts` bounds the retries per card. The lifecycle blocks move, complete,
or archive the card as work starts, finishes, or fails.

**Intake.** By default the poll claims the card at the head of `pick_from`. With
`require_member` set, it claims the **first eligible** card instead — the first
one the named member is already on — so an unassigned card at the top of the list
does not block the ones under it. `require_label` is the label mirror: it claims
only cards carrying a label of that exact name, and composes with `require_member`
(both must hold), so a grooming service and an implementer can share one list — the
implementer building only the labelled cards. `without_label` is the negative gate —
a card carrying any of the named labels is left in place (a lighter opt-out than
unassigning or moving lists), and it accepts one or many labels; **deny wins** over
`require_label`, so a card carrying both a required and an excluded label is skipped.
`min_age` is the one gate about **time** rather than card content: a card younger
than it is left alone — long enough for a human to finish typing one — and, like the
others, it *skips* rather than blocks, so a brand-new card at the top does not hold
up the settled ones under it. Age is measured from the card's **creation** and
nothing else: a comment or an edit on an old card does not reset it, and `min_age`
never delays a `discuss_with` tail. The gate is evaluated at claim time only, and it
is not the claim lock.

**Grooming.** With `discuss_with` set, a card is claimed on **first sight** — afkd
has never commented on it, so a freshly-assigned card with a description and **no
comments** is groomed on the next poll (assignment is the opt-in) — or, once afkd
has spoken, when its **tail** (the comments posted after afkd's own last comment on
that card) carries a comment from an allowed author. `discuss_with anyone` allows
any author but afkd itself; `discuss_with alice bob` allows only those named members
(member refs, resolved the same `self`-or-username way as `require_member`, with
`self` always excluded); on first sight the allow-list does not apply — both fire
the moment the card is seen. This turns a card into a comment-driven back-and-forth
in place, with no list moves: it **fires on first sight**, then **goes quiet** after
afkd comments, and **re-fires** only when an allowed author comments again after
afkd's last word — several human comments in one tail collapse into a single turn.
The allow-list only gates *re*-firing after afkd's first comment. The tail boundary
is decided by comment **author**, not marker text, so a comment posted as afkd never
re-fires the card — with one exception, afkd's own **claim marker**, which is the
lease rather than speech: one left behind by a run whose release never reached the
board would otherwise become the boundary and silently stop the card being picked at
all. Omitting the key leaves the claim path unchanged;
`anyone` is an explicit value, not the same as omitting it. Every turn ends with
afkd as the last speaker: if the agent posts nothing, the engine posts one terse
backstop comment so the card does not re-fire on the next poll.

**The clarification gate.** A run on a card has a third outcome between finish and
fail: when the card is too ambiguous to build — or its premise does not hold at all
— the agent can **ask first**. Give a worker the bundled `trello` skill (see
[Skills](#skills)); its **ask** action posts the agent's message on the card and
writes the marker `park` into the run's scratch dir (`$AFKD_SCRATCH_DIR`). The
trigger reads that marker at the end of the run and *parks* the card instead of
failing it: it adds the `Awaiting Reply` label, releases the claim, and **moves
nothing** — the card keeps its place, its list, and its unspent attempts. `on_fail`
does not run, no `[afkd-attempt]` marker goes up, and the poll goes on to the next
card. The label is managed by the trigger itself, so the gate holds with no
`on_park` block; `on_park` is only for extras (`on_park { move_to "Discussion" }`
for a board that wants parked cards gathered somewhere).

The badge is also how afkd **finds the card again**. Once a beat, before it reads
`pick_from`, the trigger asks the board which of its open cards carry
`Awaiting Reply`; a badged card whose thread has gained a comment afkd did not
write, newer than afkd's own last word, is claimed again right there — wherever it
sits on the board, ahead of anything queued — the badge comes off, and the reply
arrives under **New comments** in the fresh brief. A badged card nobody has answered
is left alone. Badge it with a `without_label` name to veto it; archive it and it
stops being scanned at all. An idle beat costs exactly one extra board request.

A parked card goes back to the **service that parked it** — any instance of it,
so a pool copy resumes what its base asked, and no other service's sweep takes
it. A card parked by a service you have since renamed or removed is nobody's, so
it is picked up by whoever can take it, with one line in the log naming the
service that let go of it. While the service that parked a card is still
configured, no other service takes that card, **in any list** — dragging it into
another service's `pick_from` changes nothing. Answer the question, or take the
badge off by hand.

**Stop the run at the ask, yourself.** The marker is read whatever signal the run
ended with, but the engine does not halt the workflow for you. A single-step
workflow needs no gate — the run ends at the ask. A **multi-step** one must gate the
rest on the marker, so nothing runs past the question:

<!-- validate: steps -->
```conf
run_agent builder { prompt "build the card; run the trello skill's ask action if it is unclear" }
if run_cmd "test -f $AFKD_SCRATCH_DIR/park" { fail "parked: awaiting a human reply" }
# reviewer / commit steps below never run when the agent asked
```

The `fail` aborts the run; the trigger reclassifies that fault into the park. The
scratch dir is **outside** any `in_worktree` copy, so the marker survives the copy
being torn down and agent, gate, and trigger all name the same file.

**The badge is a lock**, held by the service that parked the card — it is the
findability too, but only its holder takes it off. A service whose `on_claim` does
not move the card out of `pick_from` will re-claim **its own** parked card on the
next beat, exactly as an `on_done`-less config re-fires today — drag it elsewhere, or
give the service an `on_claim { move_to … }`, as the example below does. A human who
drags a badged card back into the parking service's own `pick_from` gets it claimed
and unbadged there, answered or not.

<!-- validate: trigger -->
```conf
trigger trello {
  board     "https://trello.com/b/REPLACE_ME/board"
  api_key   "REPLACE_ME"
  token     "REPLACE_ME"
  pick_from "To Do"

  on_claim { move_to "In Progress" { at top } }
  on_done { move_to "Review"      { at top } }
  on_fail { move_to "Backlog"     { at bottom } }
  on_park { comment "parked after @{run:duration} — waiting on you" }
}
```

### `gitea` (issues)

Fires for open issues on a Gitea repository — or every repository of an org —
and reflects progress back through the issue's assignee, labels, and state. A
provider trigger; its token stays in the provider layer.

An issue is **up for grabs** when it is **assigned to the bot** — the user the
`token` authenticates as (e.g. a dedicated `workerbot` account) — *or* when it
carries the optional `source_label`. Assignment is the seamless path: point the
bot's user at an issue and the next poll picks it up, no label to remember. The
`source_label` remains as a classic label gate for those who want it; either
signal suffices.

| Key             | Value             | Notes                                              |
|-----------------|-------------------|----------------------------------------------------|
| `base_url`      | `"<url>"`         | the Gitea instance base URL                        |
| `repo`          | `"owner/name"`    | a single repository; **exactly one** of `repo`/`org` |
| `org`           | `"<org>"`         | every repository of an org; **exactly one** of `repo`/`org` |
| `token`         | `"<token>"`       | personal access token                              |
| `source_label`  | `"<label>"`       | optional label gate; alternative to assigning bot  |
| `discuss_with`  | `anyone \| <login>…` | claim an issue on first sight (afkd never commented) or when an allowed author comments after afkd last did; default unset (today's behavior) |
| `follow_comments` | `<duration>`    | re-read the issue this often **while its run is in flight**, delivering new comments to the working agent; a range jitters (see [Durations](#durations)); default unset (no mid-run watch) |
| `max_attempts`  | `<n>`             | retries per issue; default `1`                      |
| `poll_interval` | `<duration>`      | default `30s` (note: *not* trello's `10s`); a range jitters (see [Durations](#durations)) |
| `on_claim`       | `{ <actions> }`   | issue-lifecycle actions when work starts           |
| `on_done`       | `{ <actions> }`   | issue-lifecycle actions when work finishes         |
| `on_fail`       | `{ <actions> }`   | issue-lifecycle actions when work fails            |
| `on_park`       | `{ <actions> }`   | optional extras when a run parks for a reply       |

**Exactly one** of `repo` (a single `owner/name`) or `org` (every repo of an org)
is required — naming neither or both is rejected. `author_me` is **not** a key
here; it belongs to `gitea_pr_review`. The lifecycle actions only manage the
issue's *status* — its assignee, labels, and state. The **claim** itself is a
`[afkd-claim]` marker comment the trigger posts and releases on its own; nothing
here holds or releases it. afkd keeps that marker **alive while the run is**,
editing it every few minutes, so a run past an hour still holds its issue and a
second instance loses the race rather than double-claiming it; only a marker
nobody is renewing any more ages out. Opening the PR and posting the
reply comment are the **agent's** job, done through the bundled `gitea` skill
(see [Skills](#skills)), not through lifecycle verbs.

**The claim label.** The trigger holds its re-pick gate in `afkd/claimed`: it adds
the label itself when a claim is won, and an issue carrying it is never picked up
again (a human removes it to retry). It **creates that label** — and
`afkd/awaiting-reply` — in the repository when they are missing, as plain
non-exclusive labels. Do not redefine either as an **exclusive** scoped label: Gitea
strips an exclusive label the moment another label in the same scope is added, so
the gate would vanish under your own `on_claim` and the issue would be claimed again
on every poll. A trigger that finds `afkd/claimed` already defined exclusive refuses
to run and says so. Relatedly, a `label_add` naming a label the repository does not
define is an **error** (Gitea silently ignores such names rather than failing), and
it aborts the rest of that lifecycle block.

The actions inside an `on_claim` / `on_done` / `on_fail` block are a different
vocabulary from trello's — they act through Gitea's native primitives:

| Action                  | Effect                                  |
|-------------------------|-----------------------------------------|
| `assign_me`             | assign the issue/PR to the bot          |
| `unassign`              | remove the bot from the assignees (a human's stays) |
| `label_add "<name>"`    | add a named label                       |
| `label_remove "<name>"` | remove a named label                    |
| `close`                 | close the issue                         |
| `comment "<text>"`      | post a comment on the issue/PR; `@{run:…}` interpolates run facts in `on_done`/`on_fail`/`on_park`, rejected in `on_claim` |

**Mind the spelling.** All three forges — `gitea`, `github`, `gitlab` — write their
label actions verb-last, `label_add` and `label_remove`; `trello` writes the same
two verb-first, `add_label` and `remove_label`. Neither spelling is accepted by the
other vendor, and the mistake is easy to make when converting a config from one to
the other.

**Cadence.** Polls the forge every `poll_interval` for open issues **assigned to
the bot** (or carrying `source_label`, if set) across a single `repo` or every
repo of an `org`; a service works **one issue at a time, to completion**, and
`max_attempts` bounds the per-issue retries. The `on_*` actions are applied to the
issue as work begins, finishes, or fails.

<!-- validate: trigger -->
```conf
trigger gitea {
  base_url "https://gitea.example.com"
  repo     "acme/widgets"
  token    "REPLACE_ME"

  on_claim { assign_me; label_add "afkd/working" }
  on_done { label_remove "afkd/working"; close }
  on_fail { label_remove "afkd/working"; unassign }
}
```

**The clarification gate.** A run has a third outcome between finish and fail:
when the issue is too ambiguous to implement, the agent can **ask first**. Give a
worker the bundled `gitea` skill (see [Skills](#skills)); its **ask** action posts
the agent's questions on the issue and writes the marker `park` into the run's
scratch dir (`$AFKD_SCRATCH_DIR`). The trigger reads that marker at the end of
the run and *parks* the issue instead of failing it — drops the claim, labels it
`afkd/awaiting-reply`, removes the bot from the assignees, **without closing it**.
The label is managed by the trigger itself, so the gate holds even with no
`on_park` block; `on_park` is only for extras (a custom label, say). A parked issue
is **re-claimed automatically on a later poll once a human replies** with a comment
newer than the bot's last word — a fresh run starts with the answer in the thread
(read it via the `gitea` skill).
The exchange repeats until the agent has what it needs, then it proceeds to
`on_done` as usual.

The marker lives in scratch, not the working dir, so the gate works the same
in-repo and under `in_worktree` (scratch is outside the copy the engine tears down),
and a fresh scratch dir per attempt means no marker can outlive the run that wrote
it. One requirement remains:

- **Stop the run at the ask, yourself.** The marker parks the issue, but the engine
  does not halt the workflow for you — so in a multi-step workflow, gate the rest on
  the marker so nothing runs after the ask:

  ```conf
  run_agent fixer { prompt """… run the gitea skill's ask action if unclear …""" }
  if run_cmd "test -f $AFKD_SCRATCH_DIR/park" { fail "parked: awaiting a human reply" }
  # reviewer / commit / PR steps below never run when the agent asked
  ```

  The `fail` aborts the run; the trigger reclassifies that fault into the park. A
  single-step workflow (the ask is the last thing) needs no guard — the run simply
  ends.

**Grooming.** Without `discuss_with`, an issue that stays assigned to the bot (or
keeps its `source_label`) is a candidate on **every** poll — so a run that finished
cleanly re-fires, and the bot ends up answering itself. `discuss_with` is the reply
gate that stops that. With it set, an issue is claimed on **first sight** — afkd has
never commented on it, so a freshly-assigned issue with a description and **no
comments** is picked up on the next poll (assignment is the opt-in) — or, once afkd
has spoken, when its **tail** (the comments posted after afkd's own last comment)
carries a comment from an allowed author. `discuss_with anyone` allows any author but
the bot itself; `discuss_with alice bob` allows only those Gitea logins (the bot's own
login is struck from the list however it is written, so it can never answer itself);
on first sight the allow-list does not apply. The tail boundary is decided by comment
**author**, not marker text, so any comment posted as the bot bounds it, and the whole
tail is scanned — a drive-by comment from a disallowed author cannot mask a
still-unanswered allowed one. The retained replies are what the regenerated brief
hands the agent, filtered by the same allow-list.

Every gated turn ends with afkd as the last speaker: if the agent posts nothing, the
trigger posts one terse backstop comment (`reviewed, nothing to add`, `awaiting a
human reply`, or `run did not complete: …`) so the issue does not re-fire on the next
poll. A `comment` in `on_done`/`on_fail`/`on_park` counts as afkd speaking and
suppresses it. Omitting the key leaves the claim path unchanged — no comments are read
at all outside the `afkd/awaiting-reply` re-arm above; `anyone` is an explicit value,
not the same as omitting it. `discuss_with` is an **issue-trigger** key:
`gitea_pr_review` rejects it, because a review loop already re-fires off its own
feedback watermark.

**Talking to a run in progress.** Everything above happens *between* runs: the brief
is a snapshot taken at claim time, so a comment posted while the agent is working is
invisible to the run it is about — and on a repo whose `on_done` closes the issue, it
is invisible for good. `follow_comments <duration>` closes that window. With it set,
afkd re-reads the claimed issue on that interval for the extent of the run and hands
any new comment to the agent **that is already working**, as another turn in the same
conversation:

<!-- validate: trigger -->
```conf
trigger gitea {
  base_url        "https://git.example.com"
  repo            "acme/widgets"
  token           "REPLACE_ME"
  poll_interval   4m..6m
  follow_comments 60s          # the agent hears you mid-run
}
```

Every delivered message is **also appended to the run's `task.md`**, which matters
whenever a run is more than one agent. The live delivery goes to whichever agent is
running at that moment — that may be a reviewer rather than the implementer — so the
written brief is what carries it across the handover: the next agent reads the
correction in the task itself instead of seeing only a reviewer asking for something
the task never mentioned. It survives a retry too: a second attempt writes a fresh
`task.md` from claim-time data, and afkd restores what earlier attempts were told on
top of it.

The agent picks a delivered message up at its next tool boundary, so a long-running
run reacts within a tick or two rather than at the end. Comments are delivered once
each, oldest-first, attributed exactly as a brief's `## New comments` section is;
afkd's own comments and `[afkd-claim]` markers are never delivered back.

A comment that lands after the last tick — or after the agent's input closed — is
picked up by the **run-end sweep**: when the agents have stopped, and before the
`on_done`/`on_fail` moment touches anything, afkd reads the unit once more whatever
the interval was. Anything it finds, plus anything still undelivered in the run's
inbox, earns the unit another round of the same fire with that text already in the
brief. Only what lands after the sweep waits for the unit's next fire — and on a unit
whose lifecycle closes or moves it there is no next fire, which is why the sweep
exists. The rounds are capped, and hitting the cap says so in the service's log.

Cost: one extra comment read per interval **per running unit**, plus one at the end of
each run, and nothing at all while no run is in flight.

**Every unit trigger takes it**, reading whatever its forge calls a comment: `gitea`
and `github` issue comments, `gitlab` notes, `trello` card comments, and the three
review kinds over their PR/MR threads. The decision half — what counts as new, what is
afkd's own, how it reaches the brief — is shared, so the six cannot drift; only the
fetch differs.

**A webhook reaches a run in progress.** A trigger's fire — an inbound `webhook`, an
`afkd_trigger` step, or the operator's `[t]` key — already wakes an *idle* trigger to
poll at once. On a **busy** one it could previously do nothing but queue one follow-up
fire behind the run in flight; it now also wakes that run's watch. So with a
webhook-backed forge the comment reaches the working agent in the time the HTTP request
takes, rather than at the end of the interval — and `follow_comments` can then be set
generously (`5m`, say) as a safety net rather than as the delivery mechanism. No payload
is read: the delivery still says only "something changed, look again".

### `gitea_pr_review` (pull-request review)

Fires on open pull requests — optionally only the bot's own — and re-fires when a
human leaves feedback newer than the bot's last word, for an automated
review loop.

It takes the **same shared keys, lifecycle blocks, and `repo`/`org` "exactly one"
rule and defaults** (`max_attempts` `1`, `poll_interval` `30s`) as
[`gitea`](#gitea-issues) above. The one difference is the key it adds in place of
`source_label`:

| Key         | Value    | Notes                                                       |
|-------------|----------|-------------------------------------------------------------|
| `author_me` | (flag)   | restrict to the bot's own PRs; `source_label` is **not** a key here |

**Cadence.** Polls the forge every `poll_interval` for open PRs, optionally
narrowed to the bot's own via `author_me`, across a single `repo` or every repo
of an `org`. Concurrency, retries, and the `on_*` lifecycle actions behave as for
`gitea`.

<!-- validate: trigger -->
```conf
trigger gitea_pr_review {
  base_url  "https://gitea.example.com"
  repo      "acme/widgets"
  token     "REPLACE_ME"
  author_me

  on_done { unassign }
}
```

### `gitlab` (issues)

Fires for open issues on a single GitLab project and reflects progress back through
the issue's assignees, labels, and state. A provider trigger; its token stays in
the provider layer. Independent of the Gitea provider — its own vocabulary, no
shared forge abstraction (ADR-0041).

| Key             | Value             | Notes                                              |
|-----------------|-------------------|----------------------------------------------------|
| `base_url`      | `"<url>"`         | optional; empty → `https://gitlab.com` (API under `/api/v4`) |
| `project`       | `"<id-or-path>"`  | **required**: a numeric id or a path-with-namespace (`group/widgets`) |
| `token`         | `"<token>"`       | personal/project access token (`PRIVATE-TOKEN`)    |
| `source_label`  | `"<label>"`       | optional; restrict to issues carrying this label   |
| `max_attempts`  | `<n>`             | retries per issue; default `1`                      |
| `poll_interval` | `<duration>`      | default `30s`; a range jitters (see [Durations](#durations)) |
| `on_claim`       | `{ <actions> }`   | issue-lifecycle actions when work starts           |
| `on_done`       | `{ <actions> }`   | issue-lifecycle actions when work finishes         |
| `on_fail`       | `{ <actions> }`   | issue-lifecycle actions when work fails            |

There is no `group`/org key — a GitLab trigger polls a single `project` (required,
non-empty). `author_me` is **not** a key here; it belongs to `gitlab_mr_review`. A
path-with-namespace `project` is URL-encoded to its `:id` (`group/widgets` →
`group%2Fwidgets`); a numeric id passes through. The lifecycle actions only manage
the issue's *status* — its assignees, labels, and state — through one `PUT` per
action. The **claim** itself is a `[afkd-claim]` marker note the trigger posts and
releases on its own; nothing here holds or releases it, and an issue a human is
assigned to is still claimable (a person is not a competing claimant). afkd keeps
that marker **alive while the run is**, editing it every few minutes, so a run
past an hour still holds its issue and a second instance loses the race rather
than double-claiming it; only a marker nobody is renewing any more ages out. GitLab's
assignee write replaces the whole set, so `assign_me`/`unassign` read it first and
write it back changed by one row — neither touches an assignment afkd did not make:

| Action                  | Effect                                          |
|-------------------------|-------------------------------------------------|
| `assign_me`             | add the bot to the assignees (`assignee_ids`, unioned in) |
| `unassign`              | remove **only** the bot from the assignees (a human's stays) |
| `label_add "<name>"`    | add a named label (`add_labels`)                |
| `label_remove "<name>"` | remove a named label (`remove_labels`, by name) |
| `close`                 | close the issue (`state_event=close`)           |
| `comment "<text>"`      | post a comment on the issue/MR (a note); `@{run:…}` interpolates run facts in `on_done`/`on_fail`, rejected in `on_claim` |

<!-- validate: trigger -->
```conf
trigger gitlab {
  base_url "https://gitlab.example.com"
  project  "group/widgets"
  token    "REPLACE_ME"

  on_claim { assign_me; label_add "afkd::working" }
  on_done { label_remove "afkd::working"; close }
  on_fail { label_remove "afkd::working"; unassign }
}
```

### `gitlab_mr_review` (merge-request review)

Fires on open merge requests — optionally only the bot's own — and re-fires when a
human leaves a note newer than the bot's last word, for an automated review loop.

It takes the **same shared keys, lifecycle blocks, and defaults** (`max_attempts`
`1`, `poll_interval` `30s`), the required single `project`, and the same
`[afkd-claim]` marker-note claim as [`gitlab`](#gitlab-issues) above — a claim
marker is bookkeeping, so it never counts as the bot's last word and never re-fires
a review round. The one difference is the key it adds in place of `source_label`:

| Key         | Value    | Notes                                                       |
|-------------|----------|-------------------------------------------------------------|
| `author_me` | (flag)   | restrict to the bot's own MRs; `source_label` is **not** a key here |

Feedback is read from the MR's **notes** (GitLab has no separate review list).

<!-- validate: trigger -->
```conf
trigger gitlab_mr_review {
  base_url "https://gitlab.example.com"
  project  "group/widgets"
  token    "REPLACE_ME"
  author_me

  on_done { unassign }
}
```

### `github` (issues)

Fires for open issues on a single GitHub repository and reflects progress back
through the issue's assignees, labels, and state. A provider trigger; its token
stays in the provider layer. Independent of the Gitea provider (ADR-0041).

| Key             | Value             | Notes                                              |
|-----------------|-------------------|----------------------------------------------------|
| `host`          | `"<host>"`        | optional; empty/`github.com` → the cloud API, any other host → GitHub Enterprise `…/api/v3` |
| `repo`          | `"owner/name"`    | **required**: a single repository                  |
| `token`         | `"<token>"`       | personal access token (`Authorization: Bearer`)    |
| `source_label`  | `"<label>"`       | optional; restrict to issues carrying this label   |
| `max_attempts`  | `<n>`             | retries per issue; default `1`                      |
| `poll_interval` | `<duration>`      | default `30s`; a range jitters (see [Durations](#durations)) |
| `on_claim`       | `{ <actions> }`   | issue-lifecycle actions when work starts           |
| `on_done`       | `{ <actions> }`   | issue-lifecycle actions when work finishes         |
| `on_fail`       | `{ <actions> }`   | issue-lifecycle actions when work fails            |

There is no `org` key — a GitHub trigger polls a single `repo` (required,
non-empty). `author_me` is **not** a key here; it belongs to `github_pr_review`.
The lifecycle actions only manage the issue's *status* — its assignees, labels,
and state. The **claim** itself is a `[afkd-claim]` marker comment the trigger
posts and releases on its own; nothing here holds or releases it, and an issue a
human is assigned to is still claimable (a person is not a competing claimant).
afkd keeps that marker **alive while the run is**, editing it every few minutes,
so a run past an hour still holds its issue and a second instance loses the race
rather than double-claiming it; only a marker nobody is renewing any more ages
out.
GitHub assignment is additive, so `assign_me`/`unassign` add/remove only the bot;
label removal is by name (never GitHub's all-clearing `…/labels` path):

| Action                  | Effect                                          |
|-------------------------|-------------------------------------------------|
| `assign_me`             | assign the issue/PR to the bot (add assignee)   |
| `unassign`              | remove the bot from the assignees               |
| `label_add "<name>"`    | add a named label                               |
| `label_remove "<name>"` | remove a named label (by name)                  |
| `close`                 | close the issue (`state=closed`)                |
| `comment "<text>"`      | post a comment on the issue/PR; `@{run:…}` interpolates run facts in `on_done`/`on_fail`, rejected in `on_claim` |

<!-- validate: trigger -->
```conf
trigger github {
  host  "github.com"
  repo  "acme/widgets"
  token "REPLACE_ME"

  on_claim { assign_me; label_add "afkd/working" }
  on_done { label_remove "afkd/working"; close }
  on_fail { label_remove "afkd/working"; unassign }
}
```

### `github_pr_review` (pull-request review)

Fires on open pull requests — optionally only the bot's own — and re-fires when a
human leaves feedback newer than the bot's last word, for an automated review loop.

It takes the **same shared keys, lifecycle blocks, and defaults** (`max_attempts`
`1`, `poll_interval` `30s`), the required single `repo`, and the same
`[afkd-claim]` marker-comment claim as [`github`](#github-issues) above — a claim
marker is bookkeeping, so it never counts as the bot's last word and never
re-fires a review round. The one difference is the key it adds in place of
`source_label`:

| Key         | Value    | Notes                                                       |
|-------------|----------|-------------------------------------------------------------|
| `author_me` | (flag)   | restrict to the bot's own PRs; `source_label` is **not** a key here |

<!-- validate: trigger -->
```conf
trigger github_pr_review {
  host  "github.com"
  repo  "acme/widgets"
  token "REPLACE_ME"
  author_me

  on_done { unassign }
}
```

---

## Workflow steps

The body of a `workflow`, or of an `init` / `run` / `cleanup` block, is a
sequence of steps. The complete set of step keywords:

| Step                          | Does                                                       |
|-------------------------------|------------------------------------------------------------|
| `run_agent NAME { … }`        | invoke a named agent; optional call-site override block    |
| `run_workflow NAME`           | call another workflow                                      |
| `run_cmd "<cmd>"`             | run a shell command                                        |
| `run_plugin NAME VERB { … }`  | invoke a verb an installed plugin declares; optional prop bag |
| `if run_cmd "<cmd>" { … }`     | run the body if the command succeeds                       |
| `if <expr> { … }`             | guard on a boolean expression: `&&`, `\|\|`, `not`, `( … )` |
| `… } else { … }`              | branch run when the preceding `if` body is skipped          |
| `fail` / `fail "reason"`      | abort the sequence with an explicit fault (optional reason) |
| `times <n> { … }`             | repeat the body `n` times                                  |
| `break`                       | break the enclosing `times`                                |
| `sleep <duration>`            | wait                                                       |
| `path_exists <path>`          | predicate: succeeds if the path exists (file or directory) |
| `is_file <path>`              | predicate: succeeds if the path is a regular file          |
| `is_dir <path>`               | predicate: succeeds if the path is a directory             |
| `delete_file <path>`          | delete a file; faults if absent unless `{ force true }`    |
| `delete_dir <path>`           | remove a dir (`rmdir`); `{ recurse true }` / `{ force true }` |
| `create_dir <path>`           | create a dir (`mkdir`); `{ create_parents true }` for `mkdir -p` |
| `in_worktree <rev> { … }`     | run the body in a throwaway git worktree cut from `<rev>`  |
| `in_sandbox NAME { … }`       | confine the body under a named sandbox (Linux/bwrap)       |
| `in_parallel { … }`           | run each direct child as a concurrent branch (fail-fast join) |
| `in_env { <bindings> } { … }` | scope environment bindings around a body                   |
| `afkd_start <name>`           | re-arm a stopped service, and every live copy of it        |
| `afkd_stop <self\|name>`      | drain, clean up, and park a running service (and its copies) |
| `afkd_restart <self\|name>`   | stop a service **and every live copy of it** and re-arm each |
| `afkd_trigger <self\|name>`   | force one run per live copy, as pressing `[t]` does per row |
| `afkd_quit`                   | drain the **whole daemon** and exit 0; the process manager relaunches it |
| `afkd_reload`                 | reload the config in place — re-read + reconcile, keeping the process (and other runs) alive |
| `afkd_queue NAME { parallelism <n> }` | set a declared lane's width for the rest of this daemon's life (in memory only) |
| `foreach k v… in NAME { … }`  | stamp the body once per entry of map `NAME` (see [Maps and foreach](#maps-and-foreach)) |

Notes:

- `in_sandbox NAME` is a **reference** to a top-level `sandbox` block — an inline
  policy block here is rejected.
- `in_worktree` takes a revision directly: `in_worktree origin/main { … }`. There
  is no `from` keyword and no bare `worktree` step.
- `run_workflow` calls a named top-level `workflow`, whose steps then run **inline**
  in the calling run: same `work_dir`, same `env`, same enclosing sandbox or
  worktree, and its agent cost and turns fold into the caller's totals. It is a
  call, not a fork — a `break` inside the callee still breaks the caller's `times`.
- `run_workflow` and `run_agent` take a **name that must exist**: an undefined one is a
  load error with a "did you mean …?", exactly like an unknown `sandbox`. The name
  resolves through namespaces like any other top-level name, and from the namespace of
  the definition it is *written in* — so a bare `run_agent coder` inside
  `workflow ops::deploy` finds `agent ops::coder` first and a global `agent coder`
  otherwise, whichever service calls the workflow.
- `in_parallel` runs each **direct child** of its body as a concurrent branch, then
  joins fail-fast: the first branch to fault cancels the others and becomes the
  step's fault. Only the direct children fan out — nesting inside one of them is
  sequential, as written. An empty body proceeds.
- `sleep` takes a duration, and is the one step that waits without running a child
  process or an agent. The wait is interruptible: stopping the service, or draining
  the daemon, wakes it immediately, and being cut short that way is **not** a
  fault — the sequence simply proceeds from there.
- The three filesystem verbs that mutate take a same-line boolean prop bag, and each
  flag relaxes exactly one refusal: `force` on `delete_file` (an absent file is no
  longer a fault) and on `delete_dir` (likewise), `recurse` on `delete_dir` (remove
  a non-empty tree, not just an empty one), and `create_parents` on `create_dir`
  (`mkdir -p` rather than plain `mkdir`). All three default to false, so the strict
  behaviour is what you get by writing nothing.
- `run_cmd "<cmd>"` takes an optional same-line prop bag: `{ timeout <duration> }`
  bounds an awaited command, and `{ detached <bool> }` (see below) launches it in
  the background. The two are **mutually exclusive**.
- An `if` guard is a **boolean expression** over command steps, combined with `&&`,
  `||`, `not`, and `( … )`. Precedence is `not` > `&&` > `||` (parens override) and
  `&&`/`||` are left-associative, so `is_dir x && not is_file y` reads as
  `is_dir(x) AND (NOT is_file(y))`. A guard is one logical line; wrap a long
  one with a trailing `\`.
- `&&` and `||` **short-circuit**, and a guard may be a side-effecting command, so
  that is a feature: `run_cmd A || run_cmd B` runs `B` only when `A` fails, and
  `run_cmd A && run_cmd B` runs `B` only when `A` succeeds. A guard command that
  fails is a *false condition*, never a run fault — that holds anywhere in the
  expression.
- A command inside `&&`/`||`/`not`/parens may **not** carry a `{ … }` prop bag: in
  an expression a `{` only ever opens the `if` body. Prop bags stay legal on a
  single-command guard (`if delete_dir "p" { force true } { … }`). To gate on a
  bagged command's *failure*, use `else` — `if run_cmd "c" { timeout 5s } { } else { … }`.
- A trailing `else { … }` — placed directly after the body's `}` — runs when that
  body was skipped. `fail` aborts the sequence outright, with an optional `"reason"`
  string for the fault message.
- The four **per-service** lifecycle verbs — `afkd_start`, `afkd_stop`,
  `afkd_restart`, `afkd_trigger` — take a required operand: `self` (the
  service running the step) or the name of a defined `service`. `afkd_start` takes a
  name only — a `self` start is meaningless, and rejected at load, as is an operand
  naming no service. Don't confuse them with **`afkd_quit`**, which takes
  no operand and quits *afkd itself* (the process manager relaunches it).
- A named operand addresses the service **and every live copy of it**. A service
  declaring `instances` is materialized as `bosse, bosse+1 …`, and the base name means
  the whole family: `afkd_restart bosse` restarts all of them, and
  `afkd_trigger bosse` forces one run **per live copy**. A service with no copies is a
  family of one, so nothing changes for it. The suffixed names stay unwritable in
  config (they name no *authored* service, so an operand naming one is still a load
  error) — they are addressable from the shell, where the daemon's live list is what
  the name is checked against. `self` never fans out: it is one copy naming itself.
- **`afkd_reload`** is nullary too, but the light, config-only sibling of
  `afkd_quit`: instead of draining and bouncing the process it re-reads the config
  and reconciles it in place (the same reconcile a SIGHUP or `afkd top`'s `ctrl-r`
  drives), keeping the process and every other service's in-flight run alive. Reach
  for it after a run edits its own config with no binary change; reach for
  `afkd_quit`/`afkd_restart` only when the binary itself changed. The reload is
  enqueued and applied **between fires** — the in-flight run finishes against the
  config it started with, and the next fire sees the new one.
- A `self` action **defers**: it is queued and runs once the current body has
  returned, so `afkd_stop self` finishes the run (through `cleanup`) and then parks
  the service. A parked service stays parked across a reload, until an `afkd_start`.
- Each verb takes an optional same-line `{ wait <bool>; timeout <duration> }` bag.
  `wait` defaults to **`true`** when the operand names a service the step is not itself
  part of, and to **`false`** for `self`, for the step's own service named explicitly,
  and for the **base of the family this copy belongs to** — where a wait could only ever
  block on the running copy's own join. A
  `wait true` step blocks until the supervisor confirms the action completed — the
  service reached `Stopped` for a stop, was re-armed for a start/restart — so
  `afkd_stop db; afkd_start db_new` in one body observes the ordering. `wait false`
  queues the command and returns.
- `timeout` bounds a wait; on expiry the step **fails**, exactly as a `run_cmd` timeout
  does. A `timeout` with no wait to bound is a load error, as is a `wait true` on the
  service running the step (that wait could only ever observe its own body). A wait
  never blocks the daemon — only the waiting service's own thread parks, and a
  shutdown releases it. Note that `afkd_start`/`afkd_restart` complete when the service
  is **re-armed**, not when its `init` has finished, and `afkd_trigger` completes when
  the fire is *delivered*, not when the forced run ends.
- **`afkd_queue`** — `afkd_queue NAME { parallelism <n> }` sets a **lane's** width from a
  body, in the same syntax the lane declares it with. `NAME` must name a declared `queue` — an
  unknown lane is a load error, never a fresh lane — and `parallelism` is required and
  ranges 0–32, where `0` **pauses** the lane for the rest of the daemon's life; there is no
  read form, because a step has nowhere to print a number to.
  It is daemon control like `afkd_reload`, not a per-service verb: the lane is shared by
  every service on it.

The change is **immediate and in memory only** — exactly the change `afkd top`'s `+`/`-`
makes. Nothing is written back to the config, so a restart or any reload puts the declared
width back. Narrowing never interrupts a fire already holding the lane; the lane simply
admits nobody new until it is back under the new width. So a body may hold a lane down
around a step it must not share:

```conf
queue build { parallelism 3 }

service ci {
  queue build
  trigger interval { every 10m }
  run { run_cmd "cargo test --workspace" }
}

service release {
  trigger none
  run {
    afkd_queue build { parallelism 1 }   # hold the lane down for the swap
    run_cmd "./scripts/swap-release.sh"
    afkd_queue build { parallelism 3 }   # and put it back
  }
}
```

Pairing the two steps is **yours**: there is no scope guard, so a body that widens a lane
and then ends leaves it wide — that is the point — and a body that faults between the two
steps leaves the narrow width behind until the next reload.

<!-- validate: run -->
```conf
run {
  in_worktree origin/main {
    times 3 {
      run_agent fixer { prompt """Make `cargo test` pass.""" }
      if run_cmd "cargo test" { break }
    }
  }
}
```

Guards, negation, and `fail` compose into a gate — refuse to proceed unless the
preconditions hold, and branch on the outcome:

<!-- validate: run -->
```conf
run {
  if not run_cmd "git diff --quiet" {
    fail "working tree is dirty; commit or stash before releasing"
  }
  # The `||` short-circuits: the network build runs only if the offline one failed.
  if run_cmd "cargo build --offline" || run_cmd "cargo build" {
    if run_cmd "cargo test" && not is_file ".skip-release" {
      run_cmd "./scripts/release.sh"
    } else {
      fail
    }
  }
}
```

### `run_cmd "<cmd>" { detached true }`

A `detached` prop launches a long-running child (a dev server, a `*-watch`) and
**returns immediately** instead of waiting for it. The value is an **unquoted
bare-word boolean** (`true`, not `"true"`); it accepts the same vocabulary as
every boolean prop (`yes | true | 1 | on` / `no | false | 0 | off`). A detached
step narrates exactly one `[ BG ]` line and **no** completion line — you read
"did it launch?", never "did it finish?". `detached` and `timeout` cannot both be
set on one `run_cmd` (a detached step never waits, so a deadline could never
fire); the contradiction is a load-time error.

Teardown is **your** job — without an explicit kill the process keeps running past
fire-end by design. Capture the process group's id in a **relative** pidfile at
launch and tear the whole group down from `cleanup{}`:

<!-- validate: lifecycle -->
```conf
init    { run_cmd "echo $$ > .vite.pid; exec vite --port 5173" { detached true } }
cleanup { run_cmd "kill -- -$(cat .vite.pid)" }
```

`$$` is the `sh -c` leader's pid, and afkd puts every child in its own process
group, so that pid **is** the group id; `exec vite …` replaces the shell in place,
preserving both the pid and the group. `kill -- -<pgid>` — a **negative** pid —
signals the whole group, so it reaps `vite` and any children it spawned. (A `&`
background job would not work: with job control off, `$!` is a child pid, not the
group id.)

This is an **unsandboxed** pattern. Under a [sandbox](#sandboxes) each step gets its own
pid namespace, so the recorded pid is namespace-local and means nothing to the `cleanup`
step that reads it back (nor would a `pkill -f` from a later step reach it) — but the
teardown is not needed there anyway: a sandboxed detached child dies with its own step's
sandbox.

### `run_plugin NAME VERB { … }`

An installed [plugin](plugins.md) can supply **commands** — verbs you place in a body
yourself, wherever you want them: post a comment, move a card, set a label. `NAME` is the
plugin, `VERB` one of the verbs its manifest declares, and the optional bag is the verb's
arguments, spell-checked at load against exactly the settings it declared.

`run_plugin` is afkd's own keyword, not the plugin's — the grammar is fixed, so a config
naming a plugin this host has not installed parses identically everywhere and is refused
at **load**, with a "did you mean …?" over the installed names (or over that plugin's
declared verbs). It is never a parse error, and `validate` and `doctor` resolve it without
spawning anything.

<!-- validate: run -->
```conf
run {
  run_agent triager { prompt "triage the デプロイ report" }
  run_plugin tracker comment {
    text "handled by afkd in @{run:name}"
    label "triaged"
  }
}
```

It is a **command step** like `run_cmd` and `is_file`, so it is fallible and may stand as
an `if` guard. The plugin answers each call yes or no: as a step, a "no" **faults** with
the plugin's own reason; as a guard leaf, the same "no" is simply false and faults nothing
— the collapse every command guard already has.

<!-- validate: run -->
```conf
run {
  if not run_plugin tracker is_stale {
    run_cmd "./scripts/publish.sh"
  }
}
```

A guard leaf inside `not`, `&&`, `||` or parens may **not** take a prop bag: inside an
expression a `{` only ever opens the `if` body, so there is nowhere to read one. That is
the rule every command verb is held to (`delete_dir` included), not one this step invents.
A bagless verb is legal anywhere.

The command's child runs under the **step's** confinement: a `run_plugin` inside an
`in_sandbox` body is sandboxed exactly as the `run_cmd` beside it is, and fails closed on
a host with no backend.

---

## Agents and workers

An `agent` is a named, pre-tuned worker. Recognized keys:

| Key       | Value             | Notes                                     |
|-----------|-------------------|-------------------------------------------|
| `timeout` | `<duration>`      | per-run deadline; defaults to `1h`        |
| `worker`  | `[<kind>] { … }`  | the worker; kind word optional            |

```conf
agent reviewer {
  timeout 15m
  worker claude { model opus; effort high }
}
```

### `worker claude { … }`

`claude` is the default worker provider (an agent naming no kind gets it).
Recognized keys:

| Key                | Value                                                                 |
|--------------------|----------------------------------------------------------------------|
| `model`            | free scalar (no enum), e.g. `opus`, `sonnet`                          |
| `effort`           | one of `low`, `medium`, `high`, `xhigh`, `max`                       |
| `permission_mode`  | one of `acceptEdits`, `auto`, `bypassPermissions`, `dontAsk`, `manual`, `plan`; `default` is the pre-2.1.220 spelling of `manual` and still loads |
| `tools`            | the tool universe the agent loads (`--tools`)                        |
| `allowed_tools`    | permission rules that enable a tool (`--allowed-tools`)              |
| `disallowed_tools` | permission rules that block a tool (`--disallowed-tools`)            |
| `skills`           | space-separated reusable capabilities, e.g. `code/review git/commit` |
| `session`          | a resumable-conversation key; absent = a cold session per fire       |

`tools` / `allowed_tools` / `disallowed_tools` carry Claude permission rules such
as `"Bash(git *)"`. afkd forwards them verbatim and never parses the rule
grammar — they **scope** what a tool may do, but they are **not** the security
boundary. OS confinement (`in_sandbox`) is the security boundary; keep the two
distinct.

**Unset means afkd emits nothing, and that is deliberate.** With none of the three
keys — and no `permission_mode` — afkd passes no permission flag at all, so the
vendor CLI's own default stands. afkd states **no floor of its own** and will not
invent one: the other worker has no tool-permission keys to set a floor with, a
silent default could not be turned off without new grammar, and a rule afkd
authored would look like a boundary while not being one. The agent's authority is
yours to set, and the sandbox is what holds against it
([ADR-0081](adr/0081-untrusted-work-item-text.md) §3).

`session "<key>"` names a conversation the agent **resumes** instead of starting
cold: the same key always resolves to the same conversation. **Absent** ⇒ a fresh
cold session every fire (the default, unchanged). A **constant** key (`session
"digest"`) is one durable conversation forever. `session "@{run:thread}"` is one
conversation **per claimed unit** — the reference resolves to the fire's stable
claimed-unit thread, so each card/issue keeps its own thread, resumed each poll.
afkd derives a deterministic session id from the service, agent, and
resolved key, so nothing is persisted; each fire tries `--resume` first and
cold-starts under that same id on a miss. Two caveats: `@{run:thread}` is legal only
under a unit-claiming trigger (a keyless trigger has no thread — it is a hard
config error), and because a claude session is scoped to its working directory, a
service that gets a fresh `work_dir` every fire (an `in_worktree` pipeline) can only
resume *within* one fire, never across fires — `session "@{run:thread}"` pays off
where `work_dir` is stable.

afkd starts claude with its **background tasks off** and its Bash command ceiling at
**one hour**, set in the child's environment rather than as flags. A headless run
cannot be woken once it writes its final result, and claude kills whatever it left
running in the background at that moment, so a run that backgrounds its build and
ends its turn would otherwise read as finished with the work undone. With
backgrounding off, a long command runs in the foreground instead, for up to an hour
(the agent's default `timeout`) rather than claude's own ten minutes. A service
`env { … }` naming `CLAUDE_CODE_DISABLE_BACKGROUND_TASKS` or `BASH_MAX_TIMEOUT_MS`
overrides afkd's value. Whatever the setting, a run that still ends with background work
pending does not finish: its step faults and the fire takes `on_fail`.

```conf
agent critic {
  worker claude {
    model            opus
    effort           high
    disallowed_tools Edit "Bash(git commit *)" "Bash(git push *)"
  }
}
```

### `worker codex { … }`

`codex` is the second worker provider: OpenAI's `codex` CLI, run non-interactively
(`codex exec`). Recognized keys:

| Key       | Value                                                                |
|-----------|----------------------------------------------------------------------|
| `model`   | free scalar (no enum, and no unknown-model warning), e.g. `gpt-5.1-codex` |
| `effort`  | one of `minimal`, `low`, `medium`, `high`, `xhigh`                   |
| `skills`  | space-separated reusable capabilities, e.g. `code/review git/commit` |
| `session` | a resumable-conversation key; absent = a cold conversation per fire   |

The `effort` levels are **codex's**, not Claude's: `minimal` is legal here, `max` is
not. There are no tool-permission keys at all — codex has no analogue of Claude's
per-tool rule grammar, so `tools` / `allowed_tools` / `disallowed_tools` /
`permission_mode` are unknown settings on a codex agent (rejected with a
did-you-mean hint). Codex's own sandbox and approval switches are not exposed
either: afkd fixes them open and lets OS confinement be the single boundary, so
`in_sandbox` bounds a codex agent exactly as it bounds a Claude one.

`session "<key>"` behaves identically to the claude spelling above — same key, same
`@{run:thread}` resolution, same one-conversation-per-claimed-unit result. What
differs is underneath: codex mints its own conversation id and cannot be told one,
so afkd remembers each key's id in `~/.local/state/afkd/codex-sessions.json`, beside the run
lock, the status snapshot and the claim journal. A conversation the CLI has pruned
is not a fault — that fire starts cold and the fresh id replaces the stale one. The
`in_worktree` caveat holds here too: a service with a fresh `work_dir` every fire
resumes *within* a fire, not across them.

Skills reach a codex agent through a per-fire config home. afkd stages the agent's
resolved skills under the run's scratch and points `CODEX_HOME` at that directory,
which is where codex itself looks for skills. Two consequences: the operator's own
`~/.codex` configuration deliberately does **not** apply to afkd's agents, and
authentication has to reach the new home — an `OPENAI_API_KEY` (or `CODEX_API_KEY`)
in the daemon's environment is inherited by the child and needs nothing further,
while a saved CLI login is symlinked in rather than copied (codex refreshes that
token in place). The symlink puts a credential inside a directory the agent can
read, so prefer the environment key for a confined service. A service `env { … }`
naming `CODEX_HOME` overrides afkd's choice.

```conf
agent codexer {
  timeout 20m
  worker codex {
    model   gpt-5.1-codex
    effort  high
    skills  code/review
    session "@{run:thread}"
  }
}
```

### `run_agent` call-site overrides

A `run_agent NAME { … }` block may override the agent for that call. Recognized
override keys:

| Key           | Effect                                                  |
|---------------|---------------------------------------------------------|
| `prompt`      | the call-site prompt (inline string)                    |
| `prompt_file` | the call-site prompt, read from a file                  |
| `timeout`     | replace the agent's deadline for this call              |
| `worker { … }`| a **kindless** prop bag of worker-setting overrides     |

Worker settings deep-merge; `skills` and `timeout` replace. The worker **kind**
cannot be changed at a call site — naming a kind word here is a hard error. Any
worker-setting key overrides this way, including `session` (`worker { session
"@{run:thread}" }`), so a shared agent can resume a per-call conversation.

<!-- validate: steps -->
```conf
run_agent reviewer {
  prompt  """Summarize what changed since the last run."""
  timeout 30m
  worker  { effort max }
}
```

---

## Sandboxes

A `sandbox` names an OS confinement policy. It is referenced by the `in_sandbox`
step. On Linux the backend is Bubblewrap (`bwrap`). Recognized keys:

| Key          | Value                                  | Notes                                  |
|--------------|----------------------------------------|----------------------------------------|
| `network`    | one of `none`, `loopback`, `host`      | secure default is `none` when unset    |
| `read_only`  | one or more absolute paths             | bound read-only                        |
| `read_write` | one or more absolute paths             | bound read-write                       |

A `read_write` path at or under `/dev` is bound so the node still works as a
**device** — `bwrap`'s `--dev-bind` rather than a plain bind — which is what lets a
confined step open, say, a GPU node instead of finding an unopenable file. The same
path under `read_only` is bound as a plain file, with no device access. Every sandbox
already gets `bwrap`'s own synthesized minimal `/dev`; no **host** device node beyond
that set is reachable unless the policy names it, by path.

**A sandbox confines processes, not just a filesystem.** Every confined step runs in its
own **pid namespace**, so two things hold. First, when the step ends — normally, faulting,
on its deadline, or on a forced quit — the step's *whole* process tree is torn down:
nothing it backgrounded, daemonized or `setsid`'d survives it. Second, while it runs it
sees only **its own** processes: `ps` and `/proc` list the sandbox's handful, never the
host's. The consequence to plan for is that pids and process groups inside a sandbox are
**namespace-local**, and every spawn gets a fresh namespace — so a pid recorded in one
step means nothing in another (see the [`detached` teardown
idiom](#run_cmd-cmd--detached-true-), which is therefore an *unsandboxed* pattern).

Paths must be **absolute** — relative paths are rejected. Policies compose by a
**meet** algebra: nesting or attaching more only ever tightens the ceiling, never
loosens it.

**Naming the per-run scratch dir.** A `read_only`/`read_write` value may reference the
per-run scratch dir with the run-context reference `@{run:scratch_dir}` (or its last
component, `@{run:name}`). Such a reference is **deferred**: it is left literal at load
(so it is exempt from the absolute-path rule, since it is not yet a path) and resolved to
the fire's real value when the spawn's policy is composed — see
[run-context references](#run-context-references-late-bind-everywhere) for the general
rule. Name the scratch dir with `read_write "@{run:scratch_dir}"` — this is the **only**
way a confined step reaches it. Omit it and the scratch dir is unreachable like any other
path the policy does not name, so a step that writes its run artifacts there fails at run
time; `afkd validate` warns (non-fatally — a sandbox around steps that never touch scratch
is perfectly valid). A `@{run:…}` naming any *other* key is a load-time error (there is no
such run value), and an `@{env:NAME}` resolves against the daemon environment at load as
usual (an unset one is an error).

```conf
# The agent the service below calls. Minimal, so this snippet validates on its own.
agent fixer { worker claude { model sonnet } }

sandbox repo_only {
  network    none
  read_write "/path/to/repo"
  read_write "@{run:scratch_dir}"        # the per-run scratch dir, resolved at spawn
  read_only  "/usr" "/etc/ssl"
}

service fix_flaky {
  work_dir "/path/to/repo"
  trigger interval { every 2h }
  run {
    in_sandbox repo_only {
      run_agent fixer { prompt """Fix the failing test.""" }
    }
  }
}
```

---

## Queues

A **queue** is a named mutual-exclusion lane spanning services — the way to say "these
two share one expensive thing". Declare it at the top level, join it with the service key:

```conf
queue heavy

service builder {
  work_dir "/path/to/repo"
  queue heavy
  trigger fswatch { paths "src" }
  run { run_cmd "./build.sh" }
}

service reindexer {
  work_dir "/path/to/repo"
  queue heavy
  trigger interval { every 30m }
  run { run_cmd "./reindex.sh" }
}
```

The declaration is **bodyless by default**, and that default is a lane of one: at most
one fire holds it at a time, and it covers **every fire of `run`**. A fire that comes due
on a full lane **waits** and runs when a holder finishes; nothing is ever dropped.

```conf
queue heavy { parallelism 2 }
queue light
```

Two fires now hold the heavy lane at a time and the third waits. The number is a whole
number from 0 to 32; `queue heavy` and an empty `queue heavy { }` both mean
`parallelism 1`, so
every config written before this existed behaves exactly as it did. Changing it and
reloading moves the live lane: **widening** lets a waiting fire straight in, and
**narrowing** never cuts a running one — the in-flight fires run to their own end and the
lane simply admits nobody new until it has drained to the new width.

### Pausing a lane

`parallelism 0` is that narrowing taken to its limit: the lane grants nothing, so it is
**paused**.

```conf
queue heavy { parallelism 0 }
```

Every member's fire that comes due now waits, announced exactly as a wait on a full lane
is — the `▷ Queued` badge in `afkd top`, `queued (heavy)` in the daemon log. Nothing is
lost and nothing is cut: fires already holding the lane run to their own end, and putting
the width back to 1 or more releases the waiters at once, in the usual priority-then-arrival
order. Pausing and unpausing is an edit plus a reload — the same motion that widens and
narrows a live lane — or `afkd queue heavy 0` for a hold that lasts until the next reload.
`afkd validate` prints a non-fatal warning naming a paused lane, so a hold is never a
silent one; it does not change the exit code.

**It does not bank a fire per missed beat.** A service is one thread with a single
coalescing pending slot, so it can have at most **one** fire waiting on a lane. Pausing a
lane for six hours with an hourly member therefore does not queue six fires: each member
runs **once** when the lane reopens, and the line never grows past one fire per member.

Two consequences worth planning for, both of which are what a pause wants:

- **A paused lane takes no claims.** A claim-bearing (forge) trigger takes the lane
  *above* its poll, so a member of a paused lane never reaches the remote side at all —
  the board sees nothing, rather than seeing work claimed and then stalled.
- **Members still arm, reload and restart.** `init`/`cleanup` never take the lane, so a
  paused lane's services come up, accept an `r` restart and follow a reload exactly as
  they would on a free one. Only their fires wait.

The lane covers the *jobs*, not the brackets around them: a service's `init` and
`cleanup` never take it, so a service on a busy lane arms as fast as an unqueued one and
a restart (`r`) — the way you reload one service's config — completes at once instead of
sitting behind a lane-mate's build.

A service names **at most one** queue, and the name must be declared — an undeclared
name is a load error with a "did you mean …?", exactly like an unknown `sandbox`. The
declaration is what makes that possible: a bare string with no declaration would let a
typo silently buy the service a private lane of one, and the exclusion would stop
working with no diagnostic. The name resolves through namespaces like any other
top-level name, so `queue ops::heavy` is reachable bare from inside `ops` and as
`ops::heavy` from anywhere.

Three consequences to plan for:

- **A blocked fire eats its own schedule.** `interval` re-anchors after the run, so its
  gap is measured from the late finish; `daily`/`hourly`/`monthly` are edge-triggered
  with no catch-up, so a wait spanning the next civil instant **skips** it (`catch_up`
  does not help here — it makes up an instant missed while afkd was *down or the host
  asleep*, not one a queue wait ate). Do not put a `daily` service on a busy queue.
- **Setup and teardown are not protected.** A service's `init`/`cleanup` runs the moment
  it comes due, so it may run while a lane-mate is mid-fire. If your teardown drops a
  lock or your setup warms an index the shared resource cares about, the lane will not
  hold the other service off while it does.
- **The lane is process-local**: an in-memory lock, so two daemons on one host share
  nothing.

### Priority

By default every service on a lane is equal and the lane is granted in plain arrival
order. When a lane carries more than one kind of job, say which matters more with a
**same-line bag** on the service's own `queue` line:

```conf
queue heavy

service reindexer {
  work_dir "/srv/search"
  queue heavy { priority low }
  trigger interval { every 30m }
  run { run_cmd "./reindex.sh" }
}

service builder {
  work_dir "/srv/app"
  queue heavy
  trigger fswatch { paths "src" }
  run { run_cmd "./build.sh" }
}

service hotfix {
  work_dir "/srv/app"
  queue heavy { priority high }
  trigger none
  run { run_cmd "./ship-hotfix.sh" }
}
```

Three levels, `high` > `normal` > `low`. A bare `queue heavy` — and an empty
`queue heavy { }` — means `normal`, so every config written before this existed keeps
behaving exactly as it did. The value may be bare or quoted; anything that is not one of
the three words (a `medium`, a number, a missing value) is a load error naming the
`priority` line.

The priority belongs to the **reference**, not to the declaration: a lane whose every
member has one level says nothing, and a service on no lane has no priority to have.
The lane's `parallelism` goes the other way — it is a property of the shared thing
itself, so it belongs to the declaration and no member can talk it up.

When the lane frees it goes to the waiting fire with the **highest** level, ties broken
by **arrival order**:

```
lane `heavy` is held by `builder`; three fires arrive while it is held

  arrival   service      priority
  1         reindexer    low
  2         hotfix       high
  3         docs         low

  builder finishes    ->  hotfix     (highest priority, however late it arrived)
  hotfix finishes     ->  reindexer  (both low; the earlier arrival wins)
  reindexer finishes  ->  docs
```

Four rules go with that, and they are the whole of it:

- **Nothing is preempted.** Priority decides who goes *next*, never who is interrupted.
  A `low` fire that takes an hour holds the lane for an hour.
- **A free lane is taken by whoever asks**, at any level. An uncontended fire never pays
  for being polite.
- **Only lane-mates are compared.** There is no global scheduler: a `high` on one lane
  means nothing to a service on a different one.
- **Priority is strict, so a `low` service can wait indefinitely** behind a lane-mate
  that is always ready at a higher level — a busy board poller is the realistic way to
  get there, since its beat re-joins the line after every poll. There is no ageing rule
  that eventually lets a long wait win. That is what asking for priority buys; if a
  `low` service must eventually run, do not put it behind an always-ready `high` one.

An `instances N` copy — and every copy of an `instances auto` pool — inherits the base's
level, since they are minted from the one definition. Changing a service's level marks
the running service stale on reload, exactly as re-queueing it does, and the new level
takes effect when it re-arms. To read a service's level off a running daemon, open its
info view in `afkd top` — the `Queue` row names the lane and the level together (below).

For a **claim-bearing** trigger — `trello` and the six forge issue/PR/MR kinds — the
lane covers the **poll and the claim** as well as the run. Such a trigger takes a unit
on the vendor's side (a claim comment, an `on_claim` list move, a member added) before
any step runs, so gating only the run would let a service claim work it then waits
minutes to start. Instead, a beat that comes due on a held lane blocks at its
configured level and touches the vendor **not at all**: no poll, so no claim, so no
card sitting in "In Progress" for the length of someone else's run. The block is
stop-aware — a `stop`/drain during the wait ends the beat with nothing claimed and
nothing finished — and the lane is released between beats, so waiters get their turn.

While a service waits for the lane its `afkd top` row reads `▷ Queued <elapsed>` — its
own state, with the wait's age beside it and a blank `Next Run`. It is not `▶ Busy`:
nothing has run, and the run clock starts at the instant the lane is taken, so
`Busy 0s` is what you see the moment a fire begins. `afkd status` prints the same
service as `queued` with a trailing `[queue heavy]`, and neither surface bills the wait
as run time — the reported fire duration is the body's. A `Queued` service is stoppable
(`x`) like any other live one, and the stop abandons the wait; it cannot be force-fired
(`t`), since its turn is already pending.

That reads the same whether the wait is a keyless trigger's fire queueing behind
another, or a claim-bearing service's beat parked before its poll — waiting for a turn
is one fact, and which side of the poll it falls on is not something you have to care
about. A claim-bearing service's wait additionally writes one line into its stream —
`afkd: waiting for queue heavy` — visible in the scrollback, under `run -i`, and in
every attached `afkd top`. Because that wait happens before the poll, the service may
take the lane and then find nothing to claim: winning the lane moves the row to
`◎ Checking <elapsed>` (`checking` in `afkd status`) for as long as the poll and the
claim take — tens of seconds against a busy board — and from there to `▶ Busy` if it
claimed something, or back to a plain `● Idle` with a fresh `Next Run` countdown if it
did not.

Which lane a service is on — and where it stands in it — is on the page too: `afkd top`'s
info view (`i`) names both on a `Queue` row in the **Overview** block, right under
`Group`, reading `ops::heavy (high) · parallelism 2`. The lane is the *resolved* name, so a
service inside `ops` writing the bare `queue heavy` and one outside writing
`queue ops::heavy` both read `ops::heavy` — two cards showing the same string are on the
same lane. The level in parentheses is the config word, and it is always there: a bare
`queue ops::heavy` reads `ops::heavy (normal)`, since that is the level it actually waits
at. The parallelism after it is how many fires the lane admits at once, read off the
running daemon rather than off the file — so it shows a runtime widen (below), not the
declared number. A service that joined no queue has no `Queue` row at all.

### Widening a lane from the dashboard

A lane's parallelism is also a **runtime** lever, for the 2am case where you want to let
one more through for the next hour while you watch.

Every lane the board knows about is listed in its own small **queue table** under the last
service row — separated from the services by one blank line — with a header row naming its
five columns and then one row per lane:

```text
Service       State                 Trigger

🔹 render     ▶ Busy 12s            Every 1h

Queue         Slots              Parallelism   Held   Waiting
🧵 ops::gpu   ▮▮▯ ╎ ∙            3             2      1
🧵 ops::cpu   ▮▮ ╎ ∙∙∙∙∙         1             2      5
🧵 ops::io    ▮ ╎ ∙∙∙∙∙∙∙∙∙      1             1      9
🧵 ops::nfs   ╎ ∙∙∙∙∙            0             0      5
🧵 bulk       ▯▯▯▯ +28           32            0      0
```

Under `Slots`, a tall solid cell is a **held** slot and a tall hollow one a free slot; past the
`╎` fence — the lane's door, drawn only when somebody is standing at it — each round `∙` is one
service **waiting** at the lane, the line outside, which the bar itself says nothing about.
There is one solid cell per fire **holding** the lane, so the bar can run past the lane's own
width while a narrowed lane drains — the second row above is one slot wide and holding two —
and the solid run always matches the `Held` count beside it. Two lanes reading `▮▮` are told
apart by the exact `Parallelism` figure, never by the picture.

Both runs are **fitted to the column**: the bar draws one cell per slot and the dots one per
waiter for as many as the field holds, and a run the field cannot hold whole ends in ` +N`
naming exactly how many it could not draw (the last row above, on a narrow board). Both can be
cut in the same row — the fence is what keeps the two counts from reading as one run. The three
numbers to the right are never fitted to anything and always give the exact figure.

The section is its own table, laid out independently of the service list above it: its `Slots`
column takes whatever the terminal's width leaves past the other four — so the section fills
the screen rather than stopping where the longest lane name ends, and the bar still opens one
gutter right of the longest lane name. Nothing in either table can move a cell in the other,
because a lane name sizes only the section's first column, never anything in the list, and a
service name reaches nothing here. Every column starts under its
own header on every row, so the parallelism and the two counts stand whatever the widths and
the waits are. Two lanes have nothing to picture and so draw no bar: a **paused** lane
(`parallelism 0`, the fourth row above) that is also **holding nothing**, and one whose width
the daemon has not sent and holds nothing either, which reads a `?` where its number would be.
A paused lane with a fire still in flight is neither — it draws that fire's cell, because a
narrowing never evicts a live guard. Neither of the two loses its picture: with nothing inside,
the field **opens** on the door and stacks the waiters behind it, which is the whole story of a
paused lane. The field is blank in exactly one case: no bar **and** nobody waiting.

Put the cursor on a lane row and press `l` to widen it by one, `h` to narrow it (the arrow
keys work too), bounded by 32 above and 0 below, where a width of zero pauses the lane. The
section ignores the `/` filter and the busy lens, so a lane is reachable even when nothing on
it matches what you typed.
A board with no lane at all draws no section.

The second way is from a **service**: select any service that names the lane and press
`+` to widen it, `-` to narrow it. All four keys are rebindable — the lane row's under
`keys { queues { … } }`, the service row's under `keys { overview { … } }`. Pressing any
of them at the lane's bound changes nothing and flashes the parallelism the lane already
has.

The change takes effect at once — widening admits a fire waiting at the lane's door
immediately — and **narrowing never stops a running fire**: every fire already in the lane
runs to its own end, and the lane simply admits nobody new until it is back under the new
parallelism.

It lives **only in the daemon's memory**. Nothing is written to the config, to
`status.json`, or to any state file, and a daemon restart — or any config reload — puts
the declared parallelism back on the lane and tells every attached dashboard. Which
service you had selected does not matter: the parallelism is the lane's, so every card on
it reads the same number, on every attached dashboard, the moment either one presses.

---

## Environment

Environment bindings appear in a service-level `env { … }` block (the baseline)
and in the `in_env { <bindings> } { <body> }` step (scoped to a region). `in_env`
takes **two** blocks — the bindings, then the body — and its additions layer over
the service `env` for the body's duration only; a nested `in_env` layers again, and
a binding that names an existing key shadows it rather than appending. One
binding shape:

| Shape              | Meaning                                                          |
|--------------------|------------------------------------------------------------------|
| `KEY "value"`      | a literal value                                                  |

```conf
service deploy {
  work_dir "/path/to/repo"
  env {
    DEPLOY_ENV "staging"
  }

  trigger interval { every 30m }
  run {
    in_env { DEPLOY_ENV "production" } {
      run_cmd "./deploy.sh"
    }
  }
}
```

### Run-context references late-bind everywhere

The per-run scratch directory is not knowable at load — a fresh one is minted per fire —
so afkd exposes it (and its last component) as a **run-context** reference in the
`@{run:…}` namespace:

| Reference             | Value                                                        |
|-----------------------|--------------------------------------------------------------|
| `@{run:scratch_dir}`  | the run's own scratch directory (an absolute path)           |
| `@{run:name}`         | that directory's last component — the fire's run name        |

A `@{run:…}` reference is **deferred**: left literal at load, and resolved at the moment
the construct is used, against that run's actual context. That happens **wherever the
reference sits** — a filesystem verb's path (`is_file`, `path_exists`, `is_dir`,
`create_dir`, `delete_file`, `delete_dir`), a `run_cmd` command line, a `run_agent`
`prompt` or `prompt_file`, an `env` binding's value, a service's `work_dir`, and a sandbox
`read_only`/`read_write` path.

```conf
# The agent the service below calls. Minimal, so this snippet validates on its own.
agent architect { worker claude { model sonnet } }

service design {
  work_dir "/path/to/repo"
  trigger  interval { every 30m }
  run {
    run_agent architect { prompt "Write your design to @{run:scratch_dir}/design.md" }
    if is_file "@{run:scratch_dir}/design.md" {
      run_cmd "cp @{run:scratch_dir}/design.md docs/"
    } else {
      fail "the architect wrote no design"
    }
  }
}
```

A `@{run:…}` naming a key that is **not legal at that position** is a **load-time error**
naming the keys that are (a map access to a nonexistent key never reaches a child as
literal text). At run time, a reference that resolves nowhere **fails the step** with a
diagnostic naming the key — never quietly read as its own literal text.

**Two spellings, two mechanisms.** afkd also injects the scratch dir into every child's
**environment** as `$AFKD_SCRATCH_DIR` (alongside `$AFKD_INSTANCE` / `$AFKD_INSTANCE_COUNT`
for an `instances N` service, and `$AFKD_INSTANCE` alone under `instances auto`). afkd
expands nothing in `$…`. So the rule is:

- **In a config value** (a sandbox path, a `work_dir`, an `env` value, a step operand):
  write `@{run:scratch_dir}` — afkd resolves it. `@{env:AFKD_SCRATCH_DIR}` there is a plain
  unset-variable error (the var lives in the child env, not the daemon env at load).
- **Inside a `run_cmd` body or an agent prompt**: write `$AFKD_SCRATCH_DIR` — the shell or
  agent expands it.

Every `@{env:NAME}` is a single-layer, load-time reference: it resolves against the
daemon's environment at load, and an unset one is a load-time error.

---

## Skills

A `skills` list inside a `worker` block names reusable agent capabilities,
space-separated (e.g. `code/review git/commit`). Each name is resolved before the
fire and the resolved directory is **copied** under the run's own scratch, which the
interpreter already grants the agent — so a skill needs no grant of its own, and a
skill a run mutates dies with that run rather than poisoning its source.

```conf
agent helper {
  worker claude { model sonnet; skills code/review git/commit }
}
```

**Where a name is looked up.** Each name is a **relative path**, resolved in
order against four tiers — first hit wins:

| # | Tier | Looked for |
|---|------|------------|
| 1 | the service's own project root | `<work_dir>/.afkd/skills/<name>/SKILL.md` |
| 2 | your afkd config directory | `~/.config/afkd/skills/<name>/SKILL.md` |
| 3 | an installed plugin, under its own name | `~/.config/afkd/plugins/<plugin>/skills/<skill>/SKILL.md` |
| 4 | the skills bundled into the binary | a bundled skill named exactly `<name>` |

So a project or home copy always **shadows** a plugin's skill or a bundled one of the
same name.

**A plugin supplies a skill under its own name.** Tier 3 is reached only by a name whose
first segment is an installed plugin's name: a plugin installed as `inbox/` shipping a
skill directory `skills/triage/` is written `skills inbox/triage`, and a scoped plugin
carries its scope too —
`skills @examples/web-ui/board-tour`. The prefix is the plugin's path under the plugins
root, so two plugins can never collide, and a plugin can never shadow a bundled name
(a bundled name carries no plugin prefix). Nothing auto-attaches: a plugin's trigger being
in use hands its skill to no agent — your `skills` list does. See
[Shipping a skill](plugins.md#shipping-a-skill) for the plugin author's half.

**A namespaced name is a path, not a sub-skill.** `trello/commenting` does *not*
mean "the `commenting` part of the bundled `trello`" — there is no such thing. It
is the path `trello/commenting`, and it resolves only if some skills root actually
holds `<root>/trello/commenting/SKILL.md`. (Once resolved, it is *staged* under
the flattened segment `trello-commenting`, because a plugin discovers skills only
as direct children — but that is internal, and the config spelling never changes.)

**A name that resolves nowhere is dropped silently at run time** — nothing is
staged and the agent simply runs without the helper. Both checking surfaces catch
it before that:

- `afkd validate` **warns**. It is config-only and never touches the filesystem,
  so it can prove a name *is* bundled but not that it is *absent* — a skills root
  on the machine that will run the config may well supply it. A name outside the
  bundled set therefore earns a nudge naming the skill and the agent, not an error.
  A name an **installed plugin** supplies raises no nudge: what is installed is already
  in hand, so a correct plugin-skill name is silent while a typo in either half of it
  still warns.
- `afkd doctor` **fails** it. Checking the config against *this* machine is its
  job, so it stats every tier — the installed plugin's own `skills` directory included —
  and reports `✗ skill  <name>` (exit 3) when every one of them misses, naming each place
  it looked.

A skill you keep in `~/.config/afkd/skills` is thus warned about by `validate` and passed
by `doctor` — that pair is intended.

**Provider write-back skill.** One bundled `gitea` skill lets an agent push
results back to Gitea, exposing several actions: it opens a pull request for the
branch the run just committed (linking `Closes #N` back to the originating
issue), lists and posts comments on the active issue or PR, reads and posts
attachments, and — for the [clarification gate](#gitea-issues) — asks a question
that parks the issue until a human replies. List it in a worker's `skills` so an
agent driven by a `gitea` trigger can complete the loop:

<!-- validate: agent -->
```conf
worker claude { model sonnet; skills gitea }
```

See [`examples/gallery/11-gitea-workflow.conf`](../examples/gallery/11-gitea-workflow.conf)
for the full issue → PR workflow.

---

## Keybindings: the `keys` block

A top-level `keys { … }` block rebinds the `afkd top` TUI's keys. It is always a
**patch** on the stock defaults: it lists only what it changes, and an action it
does not mention keeps its built-in chord. Any file may carry one — the root
config, an `include`d fragment, or the same file twice — and they merge in load
order, last definition per action wins. So a real config's `keys` block is
usually two lines:

```conf
keys {
  global   { quit "Q" }          # `q` no longer quits by accident
  overview { service_stop d }    # stop is `d`, not `x`
}
```

Bindings are grouped by **scope** — the view a key is live in. Naming a scope
the parser does not know is an error.

| Scope          | Live in                                                       |
|----------------|---------------------------------------------------------------|
| `global`       | every view                                                    |
| `overview`     | the service list                                              |
| `queues`       | the service list's `Queues` rows, while the cursor is on one   |
| `output`       | the output view's frame, whichever pane is shown              |
| `output.tree`  | the output view's tree pane, while it is shown                |
| `output.log`   | the output view's log pane, while it is shown                 |
| `info`         | the service info view                                         |
| `confirm`      | the yes/no modal                                              |

`output.tree` and `output.log` are written as `tree { … }` / `log { … }`
sub-blocks inside `output { … }`; no other scope has sub-blocks.

`queues` is a top-level scope of its own, not a sub-block of `overview`. A lane row lives
inside the service list, so the two scopes are live at the same instant — but `queues` is
consulted **first** and `overview` only on a miss, so a `queues` binding **shadows** the
`overview` one on the same key rather than colliding with it. That is how the stock
`queues { narrow h left }` coexists with `overview { group_collapse h left }`: on a lane
row `h` narrows the lane, everywhere else it folds a group.

Each scope binds a closed set of actions, and an action outside its scope's set
is an error. The full table, with the stock chord each action ships with:

| Scope | Action | Stock keys | Does |
|-------|--------|------------|------|
| `global` | `quit` | `q ctrl-c` | detach from the daemon and quit `afkd top` |
| `global` | `reload` | `ctrl-r` | cold-reload the config in place |
| `global` | `help` | `"?"` | toggle the help overlay |
| `overview` | `service_start` | `s` | arm the stopped service at the cursor |
| `overview` | `service_stop` | `x` | stop it (a second stop force-stops a wedged one) |
| `overview` | `service_fire` | `t` | force one run now |
| `overview` | `service_restart` | `r` | stop, then re-arm |
| `overview` | `service_peek` | `enter space` | on a group, collapse/expand it; on a service, peek its recent activity |
| `overview` | `show_output` | `o` | open the output view on the log |
| `overview` | `show_info` | `i` | open the service info view |
| `overview` | `group_collapse` | `h left` | collapse the group at the cursor |
| `overview` | `group_expand` | `l right` | expand it |
| `overview` | `group_collapse_all` | `H` | collapse every group |
| `overview` | `group_expand_all` | `L` | expand every group |
| `overview` | `view` | `v` | switch to the grouped tree, or back to the flat (no group headers) list |
| `overview` | `up` / `down` | `k up` / `j down` | move the cursor |
| `overview` | `first` / `last` | `g` / `G` | jump to the first / last row |
| `overview` | `filter` | `"/"` | start filtering the list |
| `overview` | `filter_clear` | `esc` | clear the filter |
| `overview` | `filter_busy` | `b` | show only the services that are busy or crashed |
| `overview` | `queue_widen` | `"+"` | let the selected service's queue lane admit one more fire at once |
| `overview` | `queue_narrow` | `"-"` | let it admit one fewer |
| `queues` | `narrow` | `h left` | let the queue lane at the cursor admit one fewer fire at once |
| `queues` | `widen` | `l right` | let it admit one more |
| `output` | `focus_next` | `tab` | switch the output view between the log and the tree |
| `output` | `scope` | `s` | scope the log to the tree cursor's node and show it |
| `output` | `back` | `o esc` | return to the overview |
| `output.tree` | `up` / `down` | `k up` / `j down` | move the tree cursor |
| `output.tree` | `toggle` | `enter space` | collapse/expand the node |
| `output.tree` | `collapse` / `expand` | `h left` / `l right` | collapse / expand it |
| `output.tree` | `first` | `g` | jump to the first node |
| `output.tree` | `follow` | `f` | toggle follow mode |
| `output.tree` | `follow_frontier` | `G` | jump to the frontier and follow |
| `output.tree` | `expand_all` / `collapse_all` | `L` / `H` | expand / collapse the whole tree |
| `output.log` | `up` / `down` | `k up` / `j down` | scroll a line |
| `output.log` | `half_up` / `half_down` | `ctrl-u` / `ctrl-d` | scroll a half page |
| `output.log` | `page_up` / `page_down` | `pageup` / `pagedown` | scroll a page |
| `output.log` | `top` | `g` | jump to the top |
| `output.log` | `bottom` | `G` | jump to the bottom and follow |
| `output.log` | `follow` | `f` | toggle follow mode |
| `info` | `back` | `i esc` | return to the overview |
| `confirm` | `accept` | `y` | confirm the action |
| `confirm` | `cancel` | `n esc` | dismiss the modal |

The value grammar reuses the list grammar of `tools "Bash" "Edit"` — one atom
per alternative, and **either** key fires the action:

- A bare printable char is itself (`quit Q`); quote it when it is a glyph the
  DSL would otherwise read as syntax (`help "?"`, `filter "/"`).
- A named key is a bare word, from the closed set `up down left right enter
  space esc tab pageup pagedown backspace`.
- `ctrl-` is the **only** modifier prefix (`half_up ctrl-u`), and its key is
  written **lowercase**: `ctrl-U` is a load error. Ctrl+Shift+letter cannot be
  bound at all — the terminal sends it as the same byte as Ctrl+letter, so afkd
  never sees the difference. There is no `shift-`: `H` and `L` are plain
  uppercase chars.
- Single-step only — one key or one chord per atom. A quoted sequence like
  `"g g"` is rejected.
- An action written with **no** key at all (`overview { service_restart }`)
  leaves it unbound; the footer and the `?` overlay then show it as unbound
  rather than inventing a glyph.

Validation is static, so `afkd validate` catches all of it:

- Two actions bound to one key in one scope, in one block, is an **error**. The
  grain is the dispatch context, so an `output` frame key collides with both
  `tree` and `log`, while `tree` and `log` never collide with each other (focus
  is exclusive) — which is why the stock defaults can bind `k` under both.
- A later block stealing a key an earlier one bound to a *different* action is a
  **warning** (`KeySteal`); the later binding wins.
- An unknown scope, an unknown action for its scope, an unknown key token, or a
  multi-key sequence is an **error**.

[`examples/keys.conf`](../examples/keys.conf) is the copy-paste reference: every
action at its stock binding, one per line, with a comment saying what it does.

---

## Daemon and client: `bind` and `top`

Two top-level blocks configure the `afkd top` dashboard's daemon/client split
(see [ADR-0060](adr/0060-client-server-split-and-afkd-top.md) for the transport itself). `bind`
is read by the daemon and exposes its dashboard over TCP; `top` is read by the
client and says where to attach.

| Key                  | Block  | Purpose                                            |
|----------------------|--------|----------------------------------------------------|
| `listen "host[:port]"` | `bind` | the address the daemon binds its TCP endpoint on |
| `password "…"`       | `bind` | the shared secret an attaching client must present |
| `endpoint "host[:port]"` | `top` | the daemon to attach to; omit for the local socket |
| `password "…"`       | `top`  | the secret to present, instead of being prompted   |
| `color ansi \| truecolor \| auto` | `top` | how deep a palette the dashboard paints in |

**The `:port` is optional on both ends and defaults to 8788.** One number backs the
daemon and the client, so a portless address means the same thing on each side:

```conf
bind { listen "0.0.0.0"; password "s3cret" }   # binds 0.0.0.0:8788
top  { endpoint "198.51.100.39" }              # dials 198.51.100.39:8788
```

`afkd @198.51.100.39 top` does the same from the command line, and wins over a
configured `endpoint`. Write an explicit port when you want one — `listen
"0.0.0.0:9000"`, `afkd @198.51.100.39:9000 top` — and bracket an IPv6 address to
give it one (`@[::1]:9000`); a bare `::1` takes the default, as `[::1]:8788`.

The daemon's `listen`, by contrast, wants a numeric address — it binds one, so it
does not resolve a name.

A TCP `bind` **requires** a `password`: a missing or empty one leaves the endpoint
disabled rather than open. The single way out is the bare word `password none`,
which binds deliberately unauthenticated — a quoted `password "none"` is a literal
four-letter password, so an interpolation can never open an endpoint by accident.
A local `afkd top` attaches over the per-home socket and needs neither block.

The daemon binds its endpoint **once, at startup**. A reload notices a changed `bind`
block and says so — a line on the operator's stderr and in the daemon log — but only
restarting afkd binds the new address or password.

### The dashboard's colour depth

By default `afkd top` paints from the 16-colour ANSI palette, so every hue it shows is
one your terminal theme defines. `color truecolor` switches it to a 24-bit palette that
spells afkd's own colours instead — the `▶ Busy` accent becomes the terminal blue
`#2eb8f8`, the same blue the 🔹/🔷 row icons already carry:

```conf
top { endpoint "198.51.100.39"; color truecolor }
```

Three values. `ansi` is the default and today's render. `truecolor` is the 24-bit
palette. `auto` picks `truecolor` when `COLORTERM` says `truecolor` or `24bit`, and
`ansi` otherwise. Nothing changes but the hues: the same glyphs, the same bold/dim
weights, the same widths — so the switch cannot move your layout.

The 24-bit palette is tuned for a **dark** terminal background, which is why it is
opt-in: a light theme remaps a named ANSI colour to something legible, but it cannot
remap an explicit RGB triple.

The switch is **client-local**. `afkd top` reads it from the config on the machine you
are sitting at, so a session attached over TCP takes its colours from there and not from
the daemon's file — and the daemon ignores the key entirely, the way it ignores
`keys { }`. Precedence runs `NO_COLOR` → `top { color }` → `ansi`: a present, non-empty
`NO_COLOR` still means no colour at all, whatever the config asks for.

A value that is not one of the three is **not** fatal. `afkd top` prints one
`<config>:<line>: …` line on stderr — before the dashboard takes the screen — and runs
on at `ansi`, because a colour is not worth refusing to start over.

---

## Companions: the `plugin` block

A `plugin NAME { … }` block configures one **companion** plugin — a program the daemon
runs alongside itself for as long as it runs, like a web UI on a port or a notifier. The
name is the installed plugin's own, and the keys are the plugin's, not afkd's:

```conf
plugin webui {
  port 8770
  log_lines 500
}
```

afkd recognises no key inside the block. The vocabulary is declared by the plugin's
manifest, in a `[config]` table that says which settings it takes, which it requires, which
may be repeated and which hold a duration — see the [plugin authoring
guide](plugins.md) for the manifest side. A companion that declares no settings at all
still takes a block, but only an empty one.

Only a companion takes a `plugin` block, because a block says "run this, with these
settings" and a companion is the one shape the daemon runs. A `provider`'s settings are
per *use* — two services may drive the same kind with different ones — so they go in the
`trigger` or `worker` block that names its kind; a conf pack's fragments are reached by an
`include` line instead.

Four ways to get it wrong, each answered at `afkd validate` with the plugin's name and the
line, and none of them ever spawning the plugin:

- **Nothing of that name is installed.** The fault names what you wrote and suggests the
  nearest installed name, if one is close.
- **It is installed, but it is a `provider` or a conf pack.** The fault names the shape it
  actually is, and says where that shape's settings are written instead.
- **A key its manifest never declared.** The same unknown-setting fault a `trigger` block's
  typo gets, with the same "did you mean …?" hint out of the declared names.
- **A required key is missing.** The fault points at the block's own opening brace.

Two blocks for the same plugin are a duplicate-definition error naming both lines. A
plugin's name is a directory name rather than a config name, so — unlike every other name
in this manual — it is **not** case-folded: `plugin WebUI` and `plugin webui` name two
different plugins. For the same reason a companion may share its name with a service that
watches it; the two live in separate namespaces.

---

## See also

- [`examples/afkd.conf`](../examples/afkd.conf) — a full multi-service config.
- [`examples/agents.conf`](../examples/agents.conf) — named agents and worker knobs.
- [`examples/keys.conf`](../examples/keys.conf) — every TUI action at its stock
  binding, as a copy-paste `keys` block.
- [`examples/gallery/`](../examples/gallery/) — twenty-nine focused,
  single-feature configs, plus the `shared-agents.conf` include fragment.
- [Architecture Decision Records](adr/README.md) — the design rationale behind
  each construct.

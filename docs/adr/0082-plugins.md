# ADR-0082 — Plugins: an out-of-tree trigger, worker or companion is an executable afkd installs and speaks JSON to

Status: accepted (design only).

Scope: this ADR is design only. It decides the three plugin shapes, the one installer,
the two protocols, the manifest, discovery, the four verbs and the security posture, so a
later session can execute the work in independently gate-able slices. **No implementation
code is changed by this ADR.**

Extends [ADR-0006](0006-provider-architecture.md) (the vendor-blind registry this one
opens), [ADR-0060](0060-client-server-split-and-afkd-top.md) (the control wire a
companion plugin attaches to), [ADR-0011](0011-sandbox-composition.md) §5 (fail-closed
confinement), [ADR-0014](0014-doctor-host-readiness.md) §7 (declared host needs),
[ADR-0017](0017-skill-resolution-and-linking.md) (the `skills` leaf this one is modelled
on), [ADR-0029](0029-implicit-run-default-command.md) (first-word-wins),
[ADR-0075](0075-xdg-base-directories.md) (the config family) and
[ADR-0081](0081-untrusted-work-item-text.md) (the frame that stays afkd's).

---

## 1. The three shapes, and the one installer

Nothing that is not afkd can extend afkd, and nothing that is not afkd can be installed.
`ProviderRegistry::builtin` (`crates/app/src/factories.rs`) hard-codes **14 trigger kinds**
and **2 worker kinds** as sixteen `insert` calls into factories in that same file, each
built from a workspace member; its own doc comment says it — "Adding a vendor is one more
`insert` here." A new trigger costs a workspace member, a `workspace.dependencies` entry,
that `insert` line, a row in `TRIGGER_DURATION_KEYS` (the second vendor-aware table,
beside the registry it mirrors, kept in step by
`every_registered_kind_declares_its_duration_keys`), and a release. And there is no
install concept at all: afkd's own install is a git clone plus a Rust toolchain
(`docs/getting-started.md`), ADR-0049 §1 puts the prebuilt-release / binary-swap model
**explicitly out of scope**, and `afkd unpack-skills` is the only verb that writes into
the operator's own directories.

A plugin is a directory holding a manifest and an executable. There are exactly three
shapes, and one installer serves all three:

| Shape | What it is | Extension point |
|---|---|---|
| **A companion plugin** | a web UI on a port, a notifier, an exporter — a program the daemon runs **alongside itself**, for as long as it runs | the control socket, as a client |
| **A provider plugin** | a new `trigger <kind>` or `worker <kind>` | the registry (§4, §5) |
| **A conf pack** | pre-made config the operator `include`s | none |

**A companion plugin needs no *protocol* extension point**, and this is the load-bearing
half of why it is cheap: the daemon already binds a control socket any process can attach
to, and `afkd top` and every scripted control verb are merely clients of it (ADR-0060).
`afkd top` stays built in, and a companion's extension point is that same socket — it is a
client, and afkd grows no new wire for it. What it needed beyond distribution and a
documented wire was a **lifecycle**: something has to start it, keep it alive, tell it which
socket to attach to, and stop it. That is §7's companion half, and it is why the row above
reads "the control socket, as a client" rather than "none".

> **Amended 2026-09-17 — shape 1 is a *companion*, run by the daemon and configured by a
> `plugin` block.** As first recorded, shape 1 was a **front-end**: "a program that
> administers a running daemon", which afkd placed on the operator's `PATH` and then never
> ran. That is the wrong design, and the word said something false — the shape covers a
> notifier or an exporter with no front end at all. The shape is renamed **`companion`**
> and redefined: it is a program the daemon runs alongside itself for as long as it runs,
> and — like everything else afkd runs — it is configured from the `.conf`, by a top-level
> `plugin NAME { … }` block whose vocabulary the manifest's new `[config]` table declares
> (`settings`/`required`/`repeatable`/`durations`, the four a kind's table carries, read by
> the same code). `[config]` is legal only on a companion, exactly as `exec` is
> shape-conditional: a provider's settings are per *use* and live in the `trigger`/`worker`
> block naming its kind, and a conf pack's fragments are reached by an `include` line. Per
> [ADR-0069](0069-no-backward-compat-before-1.0.md) the old spelling is **refused**, not
> aliased — a manifest saying `shape = "front-end"` is the same unknown-variant load fault
> any other misspelling gets. The block is inert in the change that lands the vocabulary: it
> validates, and the change after it makes the daemon spawn what it names.

> **Amended 2026-09-17 — the daemon runs the companion set, and nothing is placed on
> `PATH`.** The amendment above left §10's entry point standing as "the operator's own
> handle on an installed companion"; **that sentence is retracted.** A companion is loaded
> with afkd, not run by a person: the daemon starts one child per `plugin` block after it
> binds its control socket, hands the child that socket path and the block's settings over a
> one-line `hello` (§6's framing, §7's lifetime), restarts it on a backoff, parks it if it
> will not stay up, and closes its stdin on the way down. So `~/.local/bin/afkd-<name>` is
> **gone**, not deprecated: nothing afkd installs is reachable as a command, which is what
> keeps §12's "the install path is never a silent code-execution channel" true of a shape
> the daemon now executes. **Installing a companion does not run it; naming it in the config
> does** — the one extra line of config that buys that property.

> **Amended 2026-09-17 — a plugin of any shape may supply skills, named
> `<plugin>/<skill>`.** As first recorded, a plugin could supply a kind, a companion
> program or config fragments and nothing else — so a work source's other half, the
> [skill](0017-skill-resolution-and-linking.md) the agent uses to answer an item, had no
> way out of the binary. A plugin may now carry a flat `skills/` directory, and each child
> of it holding a `SKILL.md` is reachable from a config's `skills` list as the plugin's own
> name followed by the skill's — `inbox/triage`, and `@examples/web_ui/board-tour` for a
> scoped plugin. That spelling is already legal config (a `skills` name is a relative path),
> so the grammar is unchanged.
>
> **The tree is the declaration.** There is no manifest key: a skill directory already
> describes itself through its `SKILL.md`, and a second declaration in the TOML would be a
> source of truth that could disagree with the tree. A child of `skills/` without a
> `SKILL.md` is skipped in silence — §9's editor-backup rule one level down — and a plugin
> whose manifest is refused supplies nothing, because the read happens only after the
> manifest is believed.
>
> **Why the name carries the plugin's.** Two plugins can never collide, because a plugin's
> name *is* its path under the plugins root; an operator can always override, because the
> two physical roots are searched first; and a plugin can never shadow a bundled or a
> project skill, because a bundled name carries no plugin prefix. Precedence becomes
> project → user → **installed plugin** → embed: below the user tier so the override above
> holds, above the embed because an installed plugin is the operator's choice while the
> embed is afkd's default.
>
> **Skills are data**, so the shape rules that gate `exec` (§1) do not apply: a provider, a
> companion and a conf pack may each ship them — a conf pack shipping a service recipe plus
> the skill that recipe names is the obvious bundle, and refusing it would be arbitrary.
> `afkd plugins`'s `KINDS` column is accordingly renamed **`SUPPLIES`** and lists
> `skill <name>` beside any kinds: a skill is not a kind, and the column is no longer
> provider-only.
>
> **Nothing auto-attaches, and no new trust boundary opens.** A plugin's trigger being in
> use hands its skill to no agent; the operator names it in a `skills` list like every
> other skill, and `skills` stays the typed agent fact ADR-0017 §3 made it. A resolved
> plugin skill is copied into the run's scratch and needs no grant of its own (ADR-0017
> Revision, ADR-0062 amendment) — exactly a bundled skill's posture, over code the operator
> already chose to install (§12). `afkd unpack-skills` is unchanged: it writes the embed
> into the user tier, and a plugin's skills are already on disk and are not afkd's to copy.
> §9's no-rescan rule is unchanged too.

**A conf pack has no protocol**: `install` places files, the operator writes one
`include` line, and the DSL is unchanged. It is here because it shares the installer,
not because it shares a mechanism.

Only shape 2 needs a protocol. Shapes 1 and 3 are served entirely by §10 and §13.

## 2. The mechanism: an executable, never a loaded library

**A plugin is a separate process afkd spawns and exchanges JSON with. Dynamic loading is
refused, permanently and not merely deferred.**

Rust has no stable ABI. A `Box<dyn Trigger>` crossing a `dlopen` boundary from a `cdylib`
built by a different rustc — a different version, different target features, different
`-C` flags, a different `std` — is undefined behaviour, not a compatibility risk: the
vtable layout, the allocator and the panic machinery are all unspecified across that
boundary. It would also put a stranger's code in the supervisor's own address space,
where a segfault in a third-party trigger ends every service on the host.

Each escape from that is refused with its reason:

- **A hand-written `extern "C"` ABI.** It buys a sound boundary and costs a second
  hand-maintained surface — every type on both seams re-expressed as repr-C, versioned by
  hand, with the Rust types drifting from it silently. The pipe gives the same isolation
  for one serializer afkd already depends on.
- **Pinning plugin authors to afkd's exact rustc.** It makes every afkd upgrade a
  simultaneous re-release of every plugin, and it forecloses shape 1 entirely (a Python
  web UI has no rustc to pin).
- **A wasm host.** A trigger needs the network and the filesystem, so the host bindings
  become a second product with its own capability model, its own versioning and its own
  bugs — larger than the thing it would host.
- **An embedded scripting layer.** It chooses one language for everyone and adds an
  interpreter to the supervisor's address space, which is the objection to `dlopen`
  restated.

The consequence is stated because it is the point: a plugin is written in **any**
language, and a Rust binary and a Python script look identical to afkd — a manifest and a
program that reads stdin and writes stdout.

## 3. Trigger and worker are the only extension points

A provider plugin provides a `trigger` kind, a `worker` kind, or both. Nothing else in
the product is an extension point, and each exclusion carries its reason:

- **Not workflow steps.** A step is *grammar*: `run_cmd`, `in_sandbox`, `if`, `parallel`
  are keywords the parser knows, each with typed operands and an interpreter arm. A
  plugin-provided step would mean the config language's shape depends on what is
  installed — a file that parses on one host and fails on another. The vendor seam is
  deliberately the opposite: the grammar is vendor-blind and only the *wiring* knows a
  vendor exists (ADR-0006 §6), which is exactly what makes §4 possible.
- **Not sandbox backends.** Confinement is a guarantee afkd must own end to end. ADR-0011
  §5 is that a sandboxed service on a host with no backend **fails closed** rather than
  running unconfined; a plugin-supplied backend would put the decision "is this policy
  actually applied" behind a third party's process, and the one failure mode that must
  never be silent becomes the one afkd cannot see.
- **Not TUI panes.** The dashboard is `afkd top`, which stays built in — and is itself
  only a client of the control socket (ADR-0060). A third party that wants a different
  view writes shape 1 and owns its whole surface, which is more freedom than a pane slot
  gives it and costs afkd no seam.

### Amendment: a plugin may supply a *command*, through afkd's own `run_plugin` keyword

The refusal above stands **for plugin-provided steps**, and a single afkd-owned keyword is
not one. `run_plugin <name> <verb> { … }` joins `STEP_KEYWORDS` and `COMMAND_KEYWORDS` as
afkd's word: it is a command step (ADR-0033 §2), so it is fallible and may stand as an `if`
guard (ADR-0038), and its operands are an installed plugin's name and a verb that plugin's
manifest declares in a `[[command]]` table.

That satisfies the reason §3 gives rather than overruling it, on each of its clauses:

- **The grammar is still fixed and closed.** One keyword is added here, once, by afkd. No
  plugin adds a word, and the keyword set does not depend on what is installed.
- **Every host parses the same file.** `run_plugin` is always known to the parser, so a
  config naming a plugin a host has not installed parses *identically* there and fails at
  **load** with a registry-shaped fault naming the plugin — exactly what
  `trigger linear { … }` already does (§4). "A file that parses on one host and fails on
  another" is precisely what does not happen.
- **Only the wiring knows a vendor exists.** The parser stores two opaque words and a
  settings tree; resolution against the installed manifests is the app's, as it is for
  every kind (ADR-0006 §6).

The motivation is that the verbs a forge trigger owns — post a comment, move a card, set a
label — were reachable only as *its own* lifecycle settings, dispatched at `finish`, and
never as a step an operator places where they want it.

The command child takes the **worker's** lifetime, not the trigger's: one child per
invocation, `hello` then one `command` call, ended on every exit path. Unlike the trigger
child §7 leaves unconfined, it is spawned through `ChildProcessGroups::spawn_in_group` with
the **step's own** `SandboxStack`, so a `run_plugin` inside an `in_sandbox` body is confined
and fails closed on a host with no backend (ADR-0011 §5) — a step has a stack, an arming
does not. The bag is validated at load against the verb's declaration through the same
`validate_plugin_settings` a `trigger` block goes through, so `validate` and `doctor` spawn
nothing for any of it (§8, §12).

The other two exclusions are untouched: a sandbox backend and a TUI pane stay refused.

## 4. The trigger protocol, and the division of labour

### The config block already parses

The grammar is open today. `parse_trigger` (`crates/config/src/grammar.rs`) takes *any*
bare word as the kind and keeps the block as an opaque `SettingsTree`; its own comment
calls the grammar vendor-blind and defers a required key to "that provider's later
validation". `parse_worker_block` does the same for `worker <kind>`. So this config
parses at HEAD:

```conf
agent coder {
  worker claude { model sonnet }
}

service tickets {
  work_dir "/srv/app"
  trigger linear { api_key "…"; team "ENG"; poll_interval 30s }
  run { run_agent coder }
}
```

It is refused **later**, at wire time in `build_services`, because `ProviderRegistry` has
no `linear`. `afkd validate` on that file at HEAD says exactly:

```text
  ✗ tickets.conf:7  Unknown trigger kind `linear`
✗ tickets.conf: invalid — 1 error, 0 warnings
```

— a **registry** fault carrying the block's own line, not a grammar fault, which is the
fault `run_with_unknown_trigger_kind_is_reported` (`crates/cli/tests/cli.rs`) pins.
**The config language does not change.** A plugin supplies the behaviour the registry is
missing and nothing else.

### The three calls

A trigger plugin is an in-afkd `Trigger` implementation whose poll closure talks to a
child process over newline-delimited JSON on its stdin and stdout. There are three calls,
and afkd makes all three:

```text
→ {"call":"hello","proto":1,"kind":"linear","settings":{"api_key":"…","team":"ENG"}}
← {"ok":true,"proto":1}

→ {"call":"poll"}                        (once a beat, on afkd's cadence)
← {"fire":false}                                          … nothing to do
← {"fire":true}                              … a bare scheduler: run now
← {"fire":true,"unit":{"id":"ENG-421","key":"linear:ENG-421",
     "env":{"LINEAR_ISSUE":"ENG-421"},
     "files":[{"path":"task/README.md","text":"<the issue body>"}]}}

→ {"call":"finish","id":"ENG-421","outcome":"clean","facts":{…}}  (after the run)
← {"ok":true}
```

`hello` hands over the settings block the grammar kept opaque, once per arming. `poll`
answers one of three ways: nothing to do; fire with no unit, which makes the plugin a
bare scheduler; or fire with a **unit** — an id, a claim key, environment values for the
fire, and the unit's text as **files to be written**. `finish` reports the terminal
disposition, and its `outcome` is `UnitOutcome`'s three values (`crates/forge/src/drive.rs`)
— `clean`, `park`, `failed`, the `on_done` / `on_park` / `on_fail` moments — so the plugin
runs its own remote lifecycle (a comment, a label, a state transition) and **afkd never
learns the vendor's verbs**.

> **Amended 2026-09-28 — hooks are config code, a manifest may name a main kind, and
> plugins are imported per file ([ADR-0083](0083-config-language-v2.md)).** Under config
> language v2 a tracker kind's `on_claim`, `on_done`, `on_park` and `on_fail` are code
> slots in the service that names the kind. afkd runs the hook's body and sends each
> plugin action it calls (`trello.move_to(...)`) to the plugin over a new wire request, so
> the remote lifecycle `finish` leaves to the plugin above becomes the operator's to
> write. The claim stays the plugin's: taking the lock, releasing it, `max_attempts`, and
> the held/release retry of `finish`
> ([ADR-0059](0059-headless-observability-and-claim-reaper.md)). afkd does not retry a
> hook action; the plugin's implementation of the action owns its retries. A provider
> manifest may also mark one of its kinds as main, and install refuses more than one: the
> main kind is the bare leaf (`service(trello)`, `service(gitea)`), and the other kinds,
> and every kind of a plugin with no main, are `<leaf>.<kind>` with no platform prefix
> (`service(gitea.pr)`, `service(gitlab.mr)`, `service(github.pr)`), replacing today's
> prefixed names (`trello_card`, `gitea_issue`, `gitea_pr`, …). A config file imports each
> plugin it uses, per file, as `import "@scope/name"`, and calls it by its leaf (`as` only
> on a leaf clash); an unscoped install becomes `@local/<name>`, installed plugins may
> share a leaf, and install checks leaf uniqueness for no shape — companions, providers
> and conf packs alike. This lands with steps 16 to 19 of ADR-0083's build order.

> **Amended 2026-09-29 — the `call` request ([ADR-0083](0083-config-language-v2.md) step
> 17).** A proto 2 trigger plugin answers one more request, which it does not list at
> `hello`: `→ {"call":"call","action":"move_to","args":{"list":"In Progress","at":"top"},"key":"kanban:42"}`,
> answered `← {"ok":true}` or `← {"ok":false,"error":"no such list"}`. `action` is the
> action's own name in the manifest, never the local name a config file imported the
> plugin as. `args` is an object keyed by parameter name, bound by afkd against the
> manifest: positionals in declaration order, named by name, an absent parameter its
> manifest default or left out; a string or enum word is a JSON string, an `int` a
> number, a `bool` a bool, a `duration` whole milliseconds, a `list` an array and a `map`
> an object. `key` is the unit's claim key, `null` for a bare scheduler's run. The reply
> becomes the call's `result`: `ok`, `error` (the plugin's text, or `the plugin refused
> the action` when it sends none), `code` 0 or -1, and an unused failure fails the hook
> as `<install>.<action>: <error>`. A call that misses its deadline or answers malformed
> is handled like every other call on the wire. The `hello` reply may carry
> `"values":{"me":"afkd-bot"}`, the plugin's values, each read by its manifest type when
> a hook reads it. The four hooks run at fixed moments: `on_claim` after the plugin's
> claim transition (its `poll`) and before the first attempt, and `on_done`, `on_park`
> or `on_fail` — the one the outcome picks — after the plugin's own `finish`, whatever
> its verdict. A failing `on_claim` fails the run: no attempt runs, `finish` is not sent,
> and the claim is given back **through the plugin's `release` call** — so a plugin
> that lists no `release` leaves it claimed on the remote (afkd says so and drops its
> journal entry), and a bare run has nothing to release. A failing post-run hook is
> logged and never changes the outcome. afkd never retries a hook action; the claim lock,
> `release`, `max_attempts` and the held/release retry of `finish`
> ([ADR-0059](0059-headless-observability-and-claim-reaper.md)) are unchanged.

> **Amended 2026-09-29 — manifests declare slot signatures, action parameter types and
> handle types; actions take handles explicitly ([ADR-0083](0083-config-language-v2.md)).**
> A manifest declares each code slot's parameter list (the run first, then the plugin's
> handle, then `outcome` on the post-run hooks `on_done`, `on_park` and `on_fail`), every
> action's parameter types, handle types included, its handle types (`Ada_Case`:
> `trello.Card`, `gitea.Pull_Request`) with their read-only fields, and the reply types of
> its worker kinds. A handle is opaque: config code reads its fields, passes and compares
> it, and never builds one from a literal. An action that acts on an item takes that item's
> handle as its first argument, `trello.move_to(card, "Review", at=top)`, so there is no
> implicit current item: the call acts on the handle passed, not on the unit the run
> claimed. How a handle crosses the wire is the implementation's to settle. A handle of
> the wrong type is a load error, the call's reply is an `afkd.Result`, and no plugin may
> take the leaf `afkd`. This amends the 2026-09-28 paragraph's `trello.move_to(...)` and
> the `call` block's "`key` is the unit's claim key".

> **Amended 2026-09-30 — the manifest tables for handles and slots, and a handle on the
> wire ([ADR-0083](0083-config-language-v2.md)).** A proto 2 manifest declares each handle
> type as a `[[handle]]` table, `name` and its read-only `[[handle.field]]`s beyond the two
> core fields every handle has: `id`, the plugin's own id for the item, and `key`, afkd's
> claim key, both strings. A trigger kind declares each run slot as a `[[kind.slot]]`
> table, `name`, `when` (`"pre"` or `"post"`, and none on `on_run`) and its `param` list,
> and it declares `on_run` too, since the kind owns every run slot's signature. afkd passes
> a slot its arguments by position, so the list's types are fixed and install refuses any
> other: `afkd.Run`, then the item's handle on a kind that claims work, then
> `afkd.Outcome` after the run; every slot of one kind names the same handle type. An
> action or withable that acts on an item takes that item's handle as its **first
> parameter, positional and required**, with no default; install refuses a slot or
> parameter naming a handle type the manifest does not declare, and a handle type shares
> the plugin's one namespace with its kinds, actions, values and withables. The checker
> binds a declared action's call against these parameters, so a handle of the wrong type
> is a load error, and a handle field reads as its declared type. On the wire a handle
> argument is the item the plugin handed over in `poll`, as the object
> `{"id":"42","key":"kanban:42"}`, carrying both so the plugin may use either, and the
> `call` request has no top-level `key`:
> `→ {"call":"call","action":"move_to","args":{"card":{"id":"42","key":"kanban:42"},"list":"Review","at":"top"}}`.
> This supersedes the `[[kind.hook]]` table, whose slots had no declared parameters, and
> the 2026-09-29 `call` block's `key`.

> **Amended 2026-10-08 — a slot run before the run takes no run.** A `when = "pre"` slot,
> such as `on_claim`, runs after the claim and before the run's first attempt exists, so
> there is no run to pass it: the `afkd.Run` it was handed was the service's runs root,
> the same for every item. afkd now passes such a slot the claimed item's handle on a kind
> that claims work, and nothing on one that does not, and install refuses any other shape
> for it; `on_run` and the `"post"` slots keep the run first. This amends the 2026-09-29
> and 2026-09-30 paragraphs' "the run first" and "`afkd.Run`, then the item's handle".
> Staged until 2026-10-21: the tracker releases current when this landed (`@afkd/trello`
> 0.3.0 among them) declared a `"pre"` slot as `(afkd.Run, item)`, and a leading
> `afkd.Run` on one was dropped silently. The staging ended once `@afkd/trello` 0.5.0 and
> `@afkd/gitea`, `@afkd/gitlab` and `@afkd/github` 0.6.0 shipped `on_claim` with the item
> alone; a leading `afkd.Run` is now refused at install and load like any other shape.

> **Amended 2026-10-08 — a plugin exposes no values.** The language has
> no static variables, and a plugin's values were exactly that: filled
> by the trigger child's `hello`, readable only in a service of its trigger kind. The
> manifest's `[[value]]` and the `hello` reply's `"values":{…}` are gone, and the plugin's
> one namespace holds its kinds, actions, withables and handle types. A `values` key in a
> `hello` reply is ignored like any unknown key. Install and update refuse a `[[value]]`.
> Staged until 2026-10-21: a manifest installed before this loaded with a warning that the
> table is ignored, until `@afkd/trello` 0.5.0 shipped without one; a `[[value]]` is now
> refused at install and load like any other manifest fault.
> "Myself" is an action parameter's `default`, as `@afkd/trello`'s `add_member(card)`
> defaults `member` to Trello's own `"me"`, or an action that takes no argument. This
> amends the 2026-09-29 `call` paragraph's `values` sentence and the 2026-09-30
> paragraph's namespace.

> **Amended 2026-10-08 — `as` on any plugin import.** A file may import any plugin under
> another name, `import "@afkd/trello" as board`, whether or not another plugin it imports
> shares the leaf; there it calls the plugin `board`, and the leaf names nothing. This
> amends the 2026-09-28 paragraph's "`as` only on a leaf clash"; the rule is
> [ADR-0083](0083-config-language-v2.md)'s, amended the same day.

> **Amended 2026-11-16 — an action returns a list of handles, takes a handle in any
> parameter, and a `call` reply may run to 8 MiB.** A tracker's API lists many items at
> once, relates one item to another, and takes an item's handle after its credentials, so
> three rules give way (row 247 of [lang-design](../lang-design.md) §22.110). An
> action's `returns` may name a list of one of its manifest's handle types,
> `returns = "list[Issue]"`: its call gives `result[list[<leaf>.Issue], <leaf>.Error]`, and
> the plugin's ok reply carries the items as `"handles"`, an array of handles each held to
> the rules one handle is (`id`, `key`, and `fields` of the declared types), so one element
> that breaks the manifest makes the whole reply malformed. An action or withable takes a
> handle in any parameter, positional or named-only, of any handle type its manifest
> declares, so one action may take handles of several types,
> `tracker.relate(team, issue, .blocked_by, lead)`: a positional one is required, a
> named-only one may be optional and is left out of `args` when absent, and none takes a
> `default` or `values`. Each still crosses as `{"id":…,"key":…}`, and a handle of another
> type is still a load error. And the reply to a `call` may run to 8 MiB with its newline
> (`MAX_CALL_REPLY`, `crates/plugin-host/src/plugintrigger.rs`), so a page of handles with
> their fields fits, while every other line of a plugin's wire keeps the 64 KiB cap:
> raising every line's cap would let any line of a long-lived child hold that much. This
> amends the 2026-09-29 paragraph's "takes that item's handle as its first argument", the
> 2026-09-30 paragraph's "first parameter, positional and required", and §6's "One line is
> capped at 64 KiB".

> **Amended 2026-11-20 — a unit's brief is the folder `task/`, and a file may come `from` a
> path.** An item's brief is its text and the files it links, an attachment or an image, and
> a 1 MiB attachment does not fit a 64 KiB poll line. So a `files` entry carries
> exactly one source: `text`, inline as before, or `from`, an absolute path to a file the
> plugin has written or can read, which afkd copies into each attempt's scratch, so it must
> stay readable until `finish`. An entry with both or neither, or a `from` that is not
> absolute or holds a NUL, is a malformed reply. Every entry's `path` must lie under `task/`
> (`TASK_DIR`), and one outside it is a malformed reply too, so a plugin still sending the
> old single-file brief fails loudly rather than landing an unframed brief. `task/README.md`
> (`TASK_FILE`) is the item's text and the one entry afkd frames
> ([ADR-0081](0081-untrusted-work-item-text.md)), read as UTF-8 and framed the same whether
> it came as `text` or `from`; every other file is written beside it byte for byte.
> `from` gives the trigger child nothing it lacked: it already runs unconfined, as the
> daemon's uid. This amends the example's `files` entry above.

> **Amended 2026-12-05 — a plugin's structs nest, and a `call` request and a unit may run
> to 8 MiB.** A chat API sends a message that holds a chat and the message it replies to,
> and a keyboard that is a list of rows (row 302 of [lang-design](../lang-design.md)
> §22.165). So a `[[struct.field]]` or a `[[handle.field]]` may be one of the manifest's
> structs, the struct's own type included, or a `T?` or `list[T]` of one, and a `list[…]`
> may hold a list wherever a type is written. A nested struct crosses as a nested JSON
> object typed at every depth, and a value of the wrong type is a malformed reply or unit
> that names its path (`message.chat.id`). A `secret` field is masked wherever it sits.
> Still refused at install: a struct that reaches itself through bare struct fields only, a
> `default` on a struct field whose type holds a struct, a `[config]` setting or a map typed
> as a struct, a struct field typed as a handle, and a reply field whose struct holds a
> secret. Nesting makes a request and a unit as large as a reply, so the 8 MiB cap is now
> `MAX_CALL_LINE`, the bound on a `call` request, a `call` reply and a `poll` reply
> (`crates/plugin-host/src/plugintrigger.rs`), and every other line keeps 64 KiB. This
> amends the 2026-09-29 paragraph's struct fields of a scalar type, the 2026-09-30
> paragraph's handle fields, the 2026-11-16 paragraph's "a `call` reply may run to 8 MiB",
> and §6's line cap.

### What stays afkd's

afkd already owns the loop a trigger needs. `drive_poll_loop`
(`crates/engine/src/trigger.rs`) is "the shared claim-and-run poll loop every provider
trigger drives": it takes a `tick: impl FnMut() -> PollBeat` closure and owns everything
around it. The forge spine's `UnitTrigger::drive` (`crates/forge/src/drive.rs`) is
nothing but a `tick` closure over that loop, and a plugin trigger is another one. So:

| Stays afkd's | Where it lives |
|---|---|
| the poll cadence, its jitter, the zero re-poll after a working beat, and the first-beat-is-immediate rule | `drive_poll_loop` |
| the operator `[t]` force-fire and the stop token | the `FireGate` / `StopToken` seam inside `drive_poll_loop` |
| the dashboard countdown | `drive_poll_loop`'s `report` handle (ADR-0070) |
| the **queue lane**, taken *first*, before anything remote happens | `UnitTrigger::drive` |
| the claim journal and the run-name mint | the spine (ADR-0059, ADR-0050) |
| the per-agent timeout | core-guaranteed, ADR-0006 OQ1 |
| the attempt bound and its terminal classification | the spine |
| **the scratch write, and its untrusted-text frame** | `crates/forge/src/brief.rs`, applied at `UnitTrigger::write_layout` |

That last row is load-bearing. **The plugin returns unit text as *data*, and afkd writes
the files.** The frame around a work item's own prose — the header naming the source and
marking everything below the rule as data rather than instruction (ADR-0081) — is one
string applied once at the spine's write site, "so all seven unit-claiming triggers are
framed and none can forget to be". That text is `docs/security-review.md`'s adversary 1. A
plugin that wrote the task file itself would route the one input the product treats as
untrusted around the only frame that exists to contain it, so it does not get to.

### Why this surface, and not all of `ForgeUnits`

`ForgeUnits` (`crates/forge/src/drive.rs`) is request/response over data throughout, and
a larger version of this protocol is writable directly from it. It is deliberately not
the first cut. Its methods include per-attempt marks (`attempt_failed`), claim renewal
(`renew_claim`), stale-claim reaping (`release_stale`, `release_stale_claim`), thread
derivation (`unit_thread`) and identity resolution (`resolve_me`) — vendor-lifecycle
detail that exists because seven in-tree vendors share one spine, not because a work
source needs it to be a work source. `hello` / `poll` / `finish` is the smallest set that
carries a work source across a pipe, and §6's forward-compatibility rule is what makes it
safe to be small: a later slice adds a call, and a plugin that does not know it answers
with an unknown-message reply and keeps working.

### Amendment: the optional calls

The later slice this section promised has landed, for the reason it anticipated: the
in-tree trackers are moving out to plugins, and a tracker is more than a work source. It
shares its queue with rival agents, so it needs its stale claims released and its long
claims renewed; it is a conversation, so it needs a human's mid-run comment heard; and it
has a clarification gate and per-attempt marks. Five calls carry exactly that, each a thin
forward from one `ForgeUnits` member:

| `ForgeUnits` member | Call | Request → reply |
|---|---|---|
| `release_stale`, and a stop between `poll` and the fire | `release` | `{key}` → `{"released":true\|false\|null}`, mapped to `Some(true)` / `Some(false)` / `None` |
| `renew_claim` | `renew` | `{key, renewal}` → `{"ok":…}`, best-effort |
| `watch_unit` | `comments` | `{key}` → `{"comments":[{id, author, author_name, body, at}]}`, or `null` for "could not look" |
| `classify` | `classify` | `{key, scratch, outcome}` → `{"outcome":"clean"\|"park"\|"failed"}` |
| `attempt_failed` | `attempt_failed` | `{key, n, max, reason}` → `{"ok":…}`, best-effort |

**Capabilities, not the unknown-message reply.** The paragraph above assumed a plugin
would answer a call it did not know with an unknown-message reply. The slice does better:
a plugin lists the calls it answers in its `hello` reply (`"calls":[…]`), and afkd sends a
call **only** if it was listed. So a plugin written against the first cut sees a
byte-identical wire — it is never sent a line it has to recognise as foreign — and
`PLUGIN_PROTO` stays `1`: this is §6's additive growth. A listed name this afkd does not
know is ignored, so the rule holds in the other direction too.

**What stays afkd's is unchanged.** `comments` is only the fetch under the spine's own
`CommentWatcher`: the cursor, the claim memory, the self-filter, the brief record and the
follow-up rounds are afkd's, exactly as they are for an in-tree vendor. `classify` is handed
afkd's own verdict and the attempt's scratch directory, so a plugin reads its own park
marker there and afkd never learns its name. The unit gains three optional fields — its
`thread` (the ADR-0067 session key, defaulting to `key`), the comment ids already in its
brief (`seen`), and the author afkd posts as (`self`) — and the block gains one more key
afkd reads itself, `follow_comments`, the watch's cadence. The calls share the arming's one
child and its lock, so the renewal and watch threads queue behind the lane, and §7's
terminal rule covers them all: a call answered `{"ok":false}` is diagnosed, a broken or
late reply to any call latches the child dead.

> **Amended 2026-10-17 — the comment watch is always on.** It has no
> knob: one short range suits every service, and a watch a service has to ask for leaves
> the run of one that does not deaf to a comment made during its build.
> The key is gone: afkd reads it from no block, declares it for no claiming kind and sends
> it in no `hello`, and a config that writes it gets the ordinary unknown-setting error. A
> plugin that lists `comments` is read every 25-35 s while a unit runs, a fresh draw in
> that range for each read, and once more after its last agent stops; one that does not
> list it gets no watch and no sweep, as before. At that pace a running unit costs about
> two reads a minute, inside every shipped tracker's rate limits, so nothing is left for a
> setting to tune. This amends the paragraph above's "one more key afkd reads itself".

**The claim race stays in `poll`.** No call exists for it: a plugin whose queue has rival
claimers posts its marker, lets it settle, re-reads and hands the unit over only if it
won — about a second, well inside the call deadline.

> **Amended 2026-11-02 — a claim settles for three seconds.** A second is too short: a
> re-read sent 0.98 s after a rival's claim has been posted may not yet show it, so both
> racers would win. A tracker can be slow to show a claim another client has just posted,
> so the shipped tracker plugins let a claim settle for three seconds before they re-read, and
> the plugin guide recommends the same. Three seconds is still well inside the call
> deadline. This amends the paragraph above's "about a second".

**The one spine widening: `run_kind`.** A plugin kind's runs were all named `…-unit-…`,
because the run-name word was the associated const `ForgeUnits::RUN_KIND`, and a const
cannot carry a manifest value. `ForgeUnits` gains a defaulted `run_kind(&self)` accessor
returning `RUN_KIND`, read where the const was (the run-name mint and the brief's source
line); `engine::runname::RunKind` borrows its word instead of requiring `'static`. No
in-tree vendor changes, and leaking the manifest string to get a `'static` was refused
because every reload re-discovers plugins. The manifest's `[[trigger]]` table gains
`run_kind` beside two presentation keys the dashboard reads — `display_name` (the card's
noun) and `info_keys` (the info view's rows, in order) — and every plugin trigger kind now
counts as a poller, since it runs on `drive_poll_loop`.

## 5. The worker protocol

The seam is one method: `Worker::run(&WorkerTask) -> Result<RunOutcome, WorkerError>`
(`crates/engine/src/worker.rs`). A worker plugin receives the task as one JSON object and
answers with one outcome envelope carrying `RunOutcome`'s four variants — `finished`
(with `turns`, `cost` and `tokens`, each present only when the child's own envelope
confirmed it), `unfinished`, `no_reply`, `cut_short`.

`WorkerTask` has **eighteen** fields. Twelve cross the pipe as data; six do not, and each
of those six has a disposition rather than a gap:

| Field | Crosses | Disposition |
|---|---|---|
| `agent_name` | yes | a `String` — the agent this unit runs as |
| `worker_kind` | yes | a `String` — the kind that routed the task here |
| `prompt` | yes | a `String` — the fully resolved prompt text |
| `working_dir` | yes | a path — where the work runs |
| `run_token` | yes | a `String` — the run's name, or inside a `parallel` branch the branch's derived token `<run>+<n>`, still prefixed by the run's name; the plugin stamps it into its own logs, and afkd keys the process group by it |
| `extra_env` | yes | a string map, merged onto the child's environment by afkd at the spawn |
| `granted_dirs` | yes | a path list — the structural read-write grant (ADR-0015 §5) |
| `scratch_dir` | yes | an optional path — the agent-reachability fact (ADR-0050) |
| `read_only_carveouts` | yes | a path list — read-only islands inside the grant (ADR-0015 §6) |
| `skill_staging_dir` | yes | an optional path — where the engine staged this agent's skills (ADR-0017); a plugin with no skills concept ignores it |
| `sandbox` | **no** | a `SandboxStack`. afkd applies it, at the spawn (below) |
| `sandbox_context` | **no** | the run-context map a deferred `@{run:KEY}` policy path late-binds against (ADR-0011 §4.3); it is an input to afkd's own composition, never to the child |
| `log_capture` | **no** | a live sink handle. afkd tees the plugin child's stdout and stderr into the service sink exactly as it does for an in-tree worker (ADR-0027, ADR-0063) |
| `trace` | **no** | a live in-process `TraceHandle` (ADR-0068). **Out of the first cut**: a plugin worker projects no tool nodes into the run tree |
| `trace_parent` | **no** | the enclosing node id, meaningless without `trace`; out for the same reason |
| `inbox` | **no** | a live message producer. **Out of the first cut**: a plugin worker receives no mid-run comments |
| `thread` | yes | an optional `String` — the stable claimed-unit thread id (ADR-0067) |
| `service_name` | yes | an optional `String` — the service this fire runs under (ADR-0067) |

**Confinement is applied by afkd, and the plugin cannot opt out.** The plugin child is
spawned through the **same sole chokepoint** the in-tree workers use,
`ChildProcessGroups::spawn_in_group` (`crates/system/src/subprocess.rs`; `crates/codex`'s
worker is the live call), handed `task.sandbox` unchanged. Three properties follow from
that and not from the plugin's cooperation: confinement wraps the plugin *and everything
it spawns*, because the backend's `LaunchPlan` is prefixed to the program and its
arguments, so the plugin itself runs *inside* the confinement and anything it forks
inherits it; a sandboxed service on a host with no backend still **fails closed**
(ADR-0011 §5); and the
`run_token` process group still gives the engine its per-agent deadline kill (ADR-0006
OQ1). An empty stack means unconfined, which is the existing deliberate default, not a
plugin-specific hole.

**`trace` and `inbox` are the honest edge.** Both are live in-process handles with no
data form, so a first-cut plugin worker is blind to the inbox and invisible in the run
tree. Projecting trace nodes over the pipe (a node-open / node-close message family) and
delivering inbox text mid-run (a server-initiated message on the same wire) are both
writable later; they are a slice, not a property of the design.

## 6. Framing and skew

The plugin wire is **newline-delimited JSON on the child's stdin and stdout**, one
message per line. **stderr is not protocol**: it is teed to the service log, which is
what makes a plugin debuggable without a second channel and what makes a plugin that
prints a Python traceback legible instead of fatal.

The posture is the control wire's, verbatim, because the product has one protocol idiom
and not two (`crates/app/src/proto.rs`):

- **A version integer in the handshake.** The plugin declares it in the manifest *and*
  echoes it in `hello`. Compatibility is **equality**; a disagreement is a hard refusal
  with a clear message, never silent partial behaviour.
- **Unknown fields on a known message are ignored** — no `deny_unknown_fields` — and
  **unknown message types are tolerated**, decoding to a catch-all. A newer afkd adds a
  field or a call without breaking an older plugin, and the reverse.
- **One line is capped at 64 KiB** (*amended 2026-11-16* in §4: a `call` reply may run to
  8 MiB; *amended 2026-12-05* in §4: so may a `call` request and a `poll` reply), as `MAX_LINE` caps the control wire. A peer that sends an unbounded line with no
  newline is a memory-exhaustion vector; the cap is read in bounded chunks rather than
  buffered whole.

**The plugin protocol version is its own integer, starting at `1`, and is deliberately
not the control wire's `PROTO_VERSION`.** The two wires describe different contracts with
different peers and version independently: a breaking change to a `top` frame has no
business invalidating every installed trigger plugin. The manifest's declared version is
checked at **discovery** (§9), so a skewed plugin is refused without ever being spawned —
which is what keeps `validate` and `doctor` hermetic (§8).

## 7. Lifetime and failure

**A trigger plugin is one long-lived child per armed service.** It is spawned when the
service arms, handshook once with its settings, polled on afkd's cadence for the life of
the arming, and drained when the service stops. Its settings live in the child, so a poll
costs one line in and one line out.

**A worker plugin is one child per task**, as `crates/claude` and `crates/codex` behave: a
worker is a single shared `Arc<dyn Worker>` with no per-service state, and a task-scoped
child is what makes the per-agent deadline's process-group kill precise.

**A companion plugin is one long-lived child per `plugin` block, for the life of the
daemon.** *Amended 2026-09-17 — the companion lifecycle.* It is started **after** the
control socket is bound and before the supervisor runs, handshook once with its name, that
socket's path and its block's settings, and then never spoken to again on that pipe: its
work is on the socket, as a client. The specifics, each with the reason it exists:

- **No socket, no companions.** A daemon whose UDS bind failed degrades to running none,
  and says so in the daemon log by name — a companion whose whole purpose is the socket
  would otherwise spin against a path that does not exist.
- **A child that exits is restarted**, on a 1 s backoff doubling to a 60 s ceiling, and the
  backoff resets once it has stayed up 60 s. A web UI whose port is taken must not become a
  fork bomb; one killed by an OOM sweep must come back.
- **A child that keeps failing is parked.** Five consecutive failures with no 60 s survival
  between them stop the restarts, with one daemon-log line naming the plugin, the count and
  that a reload re-arms it. A silently absent web UI is bad; a log line a minute forever is
  worse.
- **A reload restarts the companions whose block changed**, and only those. This is
  **not** ADR-0028's restart-to-adopt exception: that rule protects a running service's
  in-flight work, and a companion has none — its state is a page a browser will re-fetch.
  Settings are compared **by value** through the manifest's `durations` list, so
  `refresh 1m` against `refresh 60s` is not a change.
- **Shutdown closes stdin first.** EOF on stdin is the companion's signal to close its
  listener and its streams; after a 5 s grace the tracked group is ended, and `kill_all` at
  process exit stays the backstop.
- **Both its streams are the debug channel** after the handshake, pumped line-by-line into
  the daemon log under the plugin's own tag — a companion has no service, so the daemon log
  is its sink.

Failure is a matrix, and every row ends somewhere named:

| What the plugin does | What happens |
|---|---|
| a **trigger** child exits mid-drive | the beat returns `PollBeat::Faulted(reason)`, which `drive_poll_loop` turns into `DriveOutcome::Faulted` verbatim, parking the service **Crashed** with that sentence in the service sink and the `crashed` alarm |
| a **trigger** child replies malformed, or replies to a call it was not asked | the same fault. A protocol violation is not recoverable by retrying it, and a trigger that is guessing is worse than a stopped one |
| a **trigger** child hangs | the call deadline below fires, the child's process group is ended, and afkd restarts it on the next beat, doubling to 10 min while it keeps missing; each miss counts as a failed fire (*amended 2026-09-27*) |
| a **worker** child crashes or replies malformed | a `WorkerError`, faulting the `run_agent` step exactly as an in-tree vendor worker's fault does |
| a **worker** child hangs | the existing per-agent deadline (ADR-0006 OQ1) fires and ends the `run_token` group — no new bound is needed |
| a **companion** child refuses `hello`, replies malformed or skewed, closes its stdout, or hangs past the same 60 s deadline | a **start** failure: its group is ended and one daemon-log line names the plugin and the reason, then the backoff/park ladder above runs. The daemon itself is unaffected — a companion is not a service, and nothing it does can park one |
| a **companion** child exits or is killed | restarted on the backoff, parked after five consecutive failures — above |

> **Amended 2026-09-27 — a missed reply restarts the trigger child instead of crashing the
> service.** As first recorded, a trigger child that did not answer inside the deadline
> faulted the service like any other broken wire. But a missed reply is the one failure that
> is often not the plugin's fault: a network-backed call can be slow for a minute, and the
> next fresh child would answer. A crashed service stays down until someone re-arms it by
> hand, long after a brief outage of the tracker has passed. So the child's group is still
> ended, but the next beat restarts it: the first wait is the default poll interval (30 s), and each further
> consecutive miss doubles it, up to 10 min. Every miss counts as a failed fire — the fail
> count and the last-error line — so a plugin that keeps missing is visibly failing, not
> quietly idle. Only a decoded reply to a call *after* `hello` resets the count, so a child
> that greets and then hangs keeps backing off rather than restarting every 30 s forever.
> Unchanged: every other row above is still terminal (a respawn cannot fix a broken plugin),
> nothing parks the service after N misses, and the 60 s bound below is the same.

**A hung trigger plugin is bounded by one constant: every call gets a 60 s response
deadline** — `hello`, `poll` and `finish` alike. It is a constant rather than the poll
interval because the interval is the gap between *checks* and runs to hours, and a wedged
child must not hold a service armed and silent for one. 60 s is generous against a
network-backed `poll` and brisk against a wedged child; the implementing slice moves the
number if measurement says so, and the decision here is that the bound exists, is
per-call, and is not derived from the cadence.

> **Amended 2026-12-16 — the bound is 600 s.** A call that waits out the rate limit of the
> service it calls has to fit inside the deadline: Trello asks for up to 10 s between
> requests, and at 60 s a plugin that makes several requests in one call gives up on a 429
> and leaves its work half done, such as a claim comment nobody held. Every call now gets 600 s,
> `hello`, `poll`, `finish` and actions alike; a wedged child is still ended, ten minutes in.

**The trigger child and the companion child are both spawned unconfined in the first cut,
and confining them is deferred rather than refused.** The reason is precise: **no seam
carries a confinement stack to a trigger's poll.** A policy reaches a spawn through exactly
one construct, an `in_sandbox` body step (ADR-0015 §2), and the whole-service
`sandbox NAME` property desugars into that same step at **build** time —
`wrap_service_sandbox` (`crates/app/src/lib.rs`) wraps `on_trigger`, `init` and `cleanup`
in a `Step::InSandbox` before anything arms. A
trigger's own poll is not a body step, so nothing in that chain reaches it: **every
in-tree trigger's network client runs unconfined inside afkd's own process today**, and a
plugin trigger child is therefore no worse than the built-in kind it replaces. The child
is still spawned through `ChildProcessGroups::spawn_in_group` with an **empty** stack, so
it lands in a tracked process group and the forced-shutdown reap still finds it. A
companion's child takes the same posture for the same reason, under the group token
`plugin:<name>`, and runs with the plugin's own directory as its working directory.

Confining the trigger child under the service's stack is a **later slice**, and what it
takes is known: thread `service.sandbox` to the trigger factory's construction context
(the name is already on the config service, and the resolved name→policy registry is
already built once in `build_services`), and decide whether a poll takes the service's
own stack or one of its own. A **worker** plugin is not in this position at all — it
carries `task.sandbox` to the same chokepoint and cannot opt out (§5).

## 8. The manifest, field by field

Every plugin directory holds `afkd-plugin.toml`. It declares what afkd needs to know
about the plugin **without running it**:

| Field | Meaning |
|---|---|
| `name` | the plugin's name; it is the path it lives at under the plugins root — `webui`, or a scoped `@scope/leaf` — and `uninstall`/`update`'s argument |
| `version` | the plugin's own version, shown by `afkd plugins` and compared by `update` |
| `proto` | the plugin protocol version (§6), an integer; equality with afkd's is compatibility |
| `shape` | `companion`, `provider` or `conf-pack` |
| `source` | the git URL, tarball URL or local path it was installed from, recorded by `install` so `update` can re-resolve it |
| `exec` | the executable to run, relative to the plugin directory |
| `[[trigger]]` / `[[worker]]` | one table per kind the plugin provides — **provider shape only** |

*Amended 2026-10-24*: the `build` row is gone. `build` — "optional: the command that builds
`exec` from source" — is retired, since afkd never builds a plugin (§10): `install` and
`update` refuse a manifest that declares it, and discovery ignores it on a plugin already
placed, so a daemon keeps the plugins an older afkd built until they are updated.
*Amended 2026-12-20* (ADR-0069): the field itself and its refusal are removed from the
reader. A `build` line is now an unknown top-level key, tolerated like any other and never
run.

Each provided kind carries three things beyond its name, and they exist because **the
settings keys are the plugin's, not the grammar's**, and four in-tree readers need them
and degrade silently otherwise:

| Reader | Where | What the manifest feeds it |
|---|---|---|
| the "did you mean …?" hint over the registered kinds | `ProviderRegistry::trigger_kinds` / `worker_kinds` (`crates/app/src/factories.rs`) | the kind **name**, so a typo'd `linaer` suggests the installed `linear` instead of only the fourteen built-ins |
| unknown-setting rejection inside the block | `SettingsTree::reject_unknown` (`crates/config/src/settings.rs`) | the kind's **settings schema** — the allowed keys, which are repeatable, which are required — so a misspelled `team_name` is a load fault with a suggestion, not a key the plugin silently never reads |
| `doctor`'s host probe | `HostRequirement` / `DeclaresHostNeeds` (`crates/engine/src/readiness.rs`; ADR-0014 §7) | the kind's **host requirements**, as the same declared data an in-tree provider returns at construction, so `doctor` reports a missing tool the plugin needs |
| the reload's settings comparison | `TRIGGER_DURATION_KEYS` (`crates/app/src/factories.rs`) | the kind's **duration-typed keys**, so a reload compares `poll_interval 1m` against `poll_interval 60s` by value rather than by spelling and does not restart a service that did not change |

The consequence is the decision: **the schema is static in the manifest and is never asked
of the running plugin.** `validate` and `doctor` therefore stay hermetic — they read
files, they never spawn a stranger's binary, and a host with a broken plugin still
validates a config that does not name it.

**Amendment: the declared schema is a tree, not a flat list.** A settings key may carry a
block of its own — the shape every forge lifecycle body uses — so a `[[trigger.block]]` /
`[[worker.block]]` / `[[config.block]]` table names one **dotted path** into the kind's
settings and carries the same `settings`/`required`/`repeatable` the kind carries. A dotted
path rather than TOML nesting, so the tables are order-free and each is independently
checkable; depth is bounded by the DSL's own nesting cap rather than a new limit. Every
level is then validated and lowered by the vocabulary declared for it: a typo inside
`on_done` is a load fault with a suggestion, and a `repeatable` key is an array at any
count at **any** depth rather than a last-wins overwrite one level down. `durations` is
deliberately absent from a `[[block]]` — canonicalization is top-level only, because a
nested key of the same spelling is a different key, and built-ins behave the same way. A
nested block written under a key no `[[block]]` declares is a load fault, not a
pass-through, which is the unknown-setting rejection above extended downward. None of it
changes the hermeticity above: it is still read entirely from the file.

One worked manifest:

```toml
name = "linear"
version = "0.3.1"
proto = 1
shape = "provider"
source = "https://github.com/example/afkd-linear"
exec = "afkd-linear"

[[trigger]]
kind = "linear"
settings = ["api_key", "team", "poll_interval", "label", "on_done"]
required = ["api_key", "team"]
repeatable = ["label"]
durations = ["poll_interval"]

  [[trigger.requires]]
  executable = "git"
  probe_args = ["--version"]

  [[trigger.block]]
  path = "on_done"
  settings = ["add_label", "comment", "move_to"]
  repeatable = ["add_label", "comment"]

  [[trigger.block]]
  path = "on_done.move_to"
  settings = ["at"]
```

## 9. Discovery

The plugins root is a `plugins` leaf on the **config** family:

```text
<config dir>/plugins/webui/afkd-plugin.toml              name = "webui"
<config dir>/plugins/@testplugs/webui/afkd-plugin.toml   name = "@testplugs/webui"
```

`<config dir>` is whatever the one existing precedence resolves (`Family::Config`,
`crates/app/src/paths.rs`): `$AFKD_HOME` verbatim when set, else `$XDG_CONFIG_HOME/afkd`,
else `~/.config/afkd`. **No new environment variable, and no hard-coded `~/.config`** — so
`Environment=AFKD_HOME=/var/lib/afkd` in a systemd unit carries the plugins too, exactly
as it carries the config and the user skills tier. That tier is the model: `skills` is a
leaf on this same family (`SKILLS_SUBDIR_LEAF`; ADR-0017 search root 2) because it is
hand-edited content the operator owns, and a plugin is the same kind of thing. It is
**not** a state directory: ADR-0075's correction retired the data family, and afkd's state
family holds machine-local files afkd rewrites every few seconds, which an installed
plugin is not.

**A name is one directory segment, or a scoped `@scope/leaf` pair of them**, and it is
exactly the path the plugin lives at under the plugins root. A directory there whose name
begins with `@` is a **scope**, never a plugin: discovery descends exactly one level into
it and no further, so `@testplugs/webui` is a plugin and `@a/b/c` is nothing at all. The
reason is §11's: a public index that hands out bare words is first-come — the first
`linear` listed owns that word forever, and the entry says nothing about who published it
— which is the hole every registry that has met it closes by scoping the name (npm
`@scope/pkg`, Docker `org/image`, Actions `owner/repo`). A scope is **provenance** and
nothing more: it does not scope the kind vocabulary, so `@a/inbox` and `@b/inbox` both
declaring `trigger inbox` still collide, naming the plugin that holds it.

**Discovery is strict, and a built-in kind is never shadowed.** A directory under the
plugins root with **no** `afkd-plugin.toml` is not a plugin and is skipped silently — an
editor backup or a half-cloned directory is not a fault, and that holds one level down
too: an empty scope, and a scope holding only manifest-less directories, are silent. A
manifest that is **present but broken** is a **load-time fault** that names the plugin's
directory and the problem:

- it does not parse, or a declared field is missing or ill-typed;
- it declares a `proto` afkd does not support (§6's equality rule);
- it declares a kind `ProviderRegistry::builtin` already owns;
- it sits **directly inside a scope** — a plugin placed where a scope goes, which is a
  real mistake rather than an editor backup, so it is named rather than passed over.

**Shadowing is refused rather than resolved by precedence** because the alternative is a
config whose meaning depends on what is installed: `trigger github { … }` would mean one
thing on one host and another on the next, and a plugin that shadowed
`interval` would silently take over most of the tree. The escape is `afkd uninstall
<name>`, or the plugin author picking a name nobody else has.

A load fault surfaces **identically in `validate`, in `doctor` and at daemon start**,
before any service arms — because all three build the same tree, and a half-read plugin
degrades all four of §8's readers at once.

**A running daemon never rescans.** Discovery happens at load and at reload only (ADR-0028
cold reload), so `install`, `update` and `uninstall` never change what a live daemon is
doing under it; the operator reloads deliberately. And a reload is not enough on its own:
ADR-0028 is restart-to-adopt — "A running service adopts new config in exactly one way: it
is (re)started. There is no path by which a reload alone changes a running service's
behaviour." So a reload **stages** the new plugin set, and an armed service keeps the
child it handshook at arm time until it is restarted. A missing or skewed manifest fails
the reload's validation, which gates the swap atomically, so the live tree is not replaced
and the armed service runs on undisturbed. This is §12's "no install-on-reload" seen from
the other side, and it is what makes §10's "a live config names this kind" check a
refusal rather than a race.

*Amended 2026-12-28* (ADR-0069, which keeps no compatibility with an older form before 1.0):
a plugin lives at `@scope/name` only, an unscoped one at `@local/<name>`. The
`plugins/webui/` line of the layout above, and "exactly the path the plugin lives at", no
longer hold for a one-segment name. A manifest directly in `plugins/<name>/` joins the load
faults: it is not read, and the recovery is to note its `source`, delete that directory and
install the plugin again. The amendment covers §8's `name` row and §10's verbs, which take
the install name; a one-segment name stays valid in a manifest and as an index key.

## 10. The four verbs

| Invocation | Takes | What it does |
|---|---|---|
| `afkd install <source>` | a git URL, a tarball URL, a local path, or a name — flat or scoped `@scope/leaf` (§9) — resolved through the index (§11) | fetches it, validates the manifest, places it under the plugins root, creating the scope directory a scoped name needs — and **nothing else**, on `PATH` or anywhere; **refuses if that name is already installed** |
| `afkd update [name]` | an installed name, flat or scoped, or nothing | re-resolves the recorded `source` and advances one plugin, or all of them |
| `afkd uninstall <name>` | an installed name, flat or scoped | removes its directory under the plugins root, and the scope directory too once it holds nothing else |
| `afkd plugins` | nothing | lists what is installed, with version and source, in `status`'s voice |

**All four are host-local, and a target refuses.** They read and write the plugins root of
the machine they run on, and no wire command carries them. ADR-0079 §2j settles that none of
them ever joins the target-consuming set — with the reasons, and with the refusal's `→`
line, which names that rule instead of rejecting the word mute.

**`install`/`uninstall`, never `add`/`remove`.** `add` reads as registering something you
already have, where this verb goes to a remote source, fetches, validates and writes
files. `add`/`remove` also leave no natural word for advancing a version, which `update`
is. And `cargo`, `pipx` and `npm` all spell the pair this way, so it is the pair operators
already expect.

**`install` deliberately does not upgrade.** A plugin is a live service's trigger
provider, and a silent swap would change what a running daemon does under a command that
reads like a first install. `update` is the verb that advances, and it owns the "a live
config names this kind" check — as does `uninstall`. Both **refuse** while the
config-of-record names a kind the plugin provides, naming the service that uses it, and
both exit `1`; the operator edits the config, or stops the service, and the refusal is
honest precisely because §9 makes the plugin set stable under a running daemon.

**Neither verb ever compiles.** This is a property of **any verb that places code**, so it
is stated once over both `install` and `update`: a plugin arrives finished, holding only
what it runs, and what the source holds is placed as it is. A compiled plugin publishes
one archive per platform behind a `{platform}` URL (§11), its binary built static so it
runs on any Linux of that CPU, and no toolchain is needed on the operator's host. A
manifest that declares `build` is refused by both verbs, and afkd does not infer a build
system from what it finds in a directory. *Amended 2026-10-24*: a plugin is downloaded, never
built. This supersedes "Neither verb ever compiles unless
the manifest says how to build itself": a source with a `build` line was built with it, on
the operator's host, and the placed plugin kept its source, tests and build output.
*Amended 2026-12-20* (ADR-0069): the refusal is removed with the field it read. A `build`
line is now an unknown top-level key, tolerated and never run.

**A bare `afkd update` means *update your installed plugins*, not *update afkd*.** afkd's
own update is a different thing entirely — a git pull and a rebuild (ADR-0049) — and the
collision is real enough that the word carries that sentence in `docs/cli.md` where it is
documented, or takes a name.

**Exit codes spend the existing table (`docs/cli.md`); no new code is minted.** `0` on
success. `1` on failure: a fetch that failed, an invalid manifest, an unknown name, an
`install` onto a name already present, or an `update`/`uninstall` refused because a live
config names one of its kinds. `2` on usage: a missing source or name, or a surplus
positional. `3` stays `doctor`'s alone.

**The four join the reserved words.** `crates/cli/src/args.rs` reserves fourteen today in
the one first-word-wins match (ADR-0029): `validate`, `doctor`, `status`, `top`,
`unpack-skills`, `trace`, `start`, `stop`, `restart`, `fire`, `force`, `reload`, `runs`,
`queue`. These four make **eighteen**, and take the same consequence every existing verb
takes: a config file named `install` is spelled `./install`, the escape hatch that already
exists for `./stop` and `./validate`.

**There is no `afkd <plugin>` launcher, and there will not be one.** ADR-0029's
first-word-wins rule reads an unreserved bare word as the positional config **PATH**, so
`afkd web` means "supervise the config file named `web`" — and reserving the *installed*
set instead would make the CLI grammar depend on what is installed, which is §9's
shadowing objection wearing a different hat. *Amended 2026-09-17*: the stronger form now
holds — **there is no plugin command on `PATH` at all.** afkd writes nothing into
`~/.local/bin`, for any shape. A companion is run by the daemon once a `plugin` block names
it (§1, §7), which is both the feature and the security property (§12): the operator is not
supposed to have to run it, and the install path stays free of anything executable by name.
An `afkd-*` link left by a pre-companion build is the operator's own to delete, and
`uninstall` does not look for one.

**The name a verb takes is §9's whole grammar** (*amended 2026-09-17*). A scoped
`@scope/leaf` is a name everywhere a flat one is: `install` places it — creating the scope
directory, since a scope is a path component nobody else creates — `update` and `uninstall`
take it, and the unknown-name fault suggests the nearest **whole** installed spelling rather
than a leaf. `uninstall` also **reaps a scope it emptied**: the directory is removed only if
nothing else is in it, so a sibling plugin's scope survives untouched. Two scopes may share a
leaf, because with no plugin command on `PATH` nothing outside the plugins root is keyed by
one. The *kind* vocabulary is unaffected and stays global and first-come (§9): a scope is
provenance, not a namespace for the word a config writes.

Typing a scoped name at the CLI needed one concession from ADR-0079: a `@…` value holding a
`/` is a plugin scope rather than the invocation's `@host[:port]` target, since a target can
never hold a `/`. See [ADR-0079 §2i](0079-at-host-target-selector.md) — which also records
that a plugin name, unlike a target, is therefore **not** position-free.

## 11. Sources, and the index

`install` takes a **source**: a git URL, a tarball URL or a local path. The source is
recorded in the manifest, which is the whole reason `update` can work without a registry.

**afkd hosts names, not code.** The index is one static file on afkd.sh, mapping a plugin
name to wherever its author publishes it. afkd stores no binaries, serves no artifacts, and
needs no subdomain; a name resolves to a
source and the source is fetched from its author's host. The trust consequence is stated
in §12 and is deliberate: the index is a phone book, not a gatekeeper.

The index is a **later slice**. `install <url|path>` is the primitive, and a named install
resolves down to it. *Landed 2026-09-16*: the file is served at
`https://afkd.sh/plugins.json`, and a bare word is looked up only after a URL and an
existing path have each been used as typed — so an index outage never blocks an install
somebody can spell. `update` never re-resolves through it, for any plugin: it advances the
source recorded at install time, which is what stops an edited entry re-pointing a plugin a
daemon is already running.

> **Amended 2026-10-24 — one bounded lookup for a plugin installed as source, and the
> `{platform}` placeholder.** A tarball URL may hold `{platform}`, which afkd fills with the
> host's `<arch>-<os>` from `std::env::consts` (`x86_64-linux`, `aarch64-linux`) just before
> the GET. The URL as written is what is recorded, so `update` keeps re-fetching one fixed
> address and reaches each new version through the release's fixed tag, as before. A 404 on
> a filled URL is its own fault, naming the plugin as the operator gave it and the platform,
> and nothing is placed. The index format is unchanged: an entry is still one `source`.
>
> The sentence above has one exception. A plugin an older afkd installed as source still
> declares `build`, and its recorded archive (`…/download/trello/afkd-trello.tar.gz`) is
> gone once the release is per platform. For such a plugin only, and only when its recorded
> source is an `http(s)` tarball URL, `update` looks its name up once, and takes the answer
> only if it names an archive in that URL's own directory: the same scheme, host and path
> up to the last `/`, byte for byte, with no `?` or `#` in either — for a GitHub release,
> the same tag of the same repository. It records the answer, so the plugin never asks
> again. Any other answer, or no listing, and the recorded source is used; any other index
> fault fails that plugin's update in the index's own words. A recorded git URL or path
> makes no request at all. The bound is what keeps this sentence's reason intact: an edited
> entry can rename the asset inside a release the operator already trusted, never re-point
> the plugin at another host, repository or tag, and a private `git@forge.acme:…` plugin is
> never handed to whoever later gets its name listed.
>
> *Amended 2026-12-20* (ADR-0069, which keeps no compatibility with an older afkd before
> 1.0): the bounded lookup is removed with the `build` field it keyed on, so `update`
> fetches the recorded source with no exception for a plugin installed as source.

> **Amended 2026-11-23 — a plugin whose manifest records no readable `source` is looked up by
> the name the operator types.** A plugin whose placed manifest this afkd refuses is still
> installed, by its directory, and `update` restores it from the `source` that manifest
> records, read for that line alone. When even that cannot be read, `afkd update NAME` looks
> `NAME` up in the index, as `afkd install NAME` would: the operator typed the name, so the
> act is the same. A sweep never does. A bare `afkd update` fails such a plugin, leaves it as
> it was and hints at `afkd update NAME`. The reason of the sentence above is kept: an index
> entry cannot re-point a plugin nobody named, and a private plugin is never handed to
> whoever later gets its name listed.

**An index key is a plugin name** — §9's grammar, flat or scoped (*amended 2026-09-17*). The
key is what an operator types *and* the directory the plugin is placed at, so it is held to
the placement grammar, exactly as a manifest's own `name` is. A key that is not one can never
be looked up and could never be placed, so it is a **malformed index** naming the key, not an
unlisted name — the same class of fault as an entry sourced at a local path.

## 12. Security

Installing a plugin runs a stranger's executable with the daemon's privileges. That is a
**new adversary** and the honest framing of it is this:

**A plugin is trusted the way the config is trusted.** `docs/security-review.md` states
that assumption explicitly — the config is operator-authored and is therefore not an
untrusted input — and a plugin sits on the same side of that line: the operator chose it,
fetched it and placed it, exactly as they wrote the config that spawns arbitrary commands.
afkd **neither signs nor verifies anything** in the first cut; there is no trust chain, no
checksum pinning and no publisher identity, and pretending otherwise would be worse than
saying so.

What the design does guarantee is that **the install path is never a silent
code-execution channel**:

- **No install-on-reload and no config-triggered fetch** (*amended 2026-11-11*, below). A
  config naming an uninstalled kind is a load fault, never an implicit download. Installing
  is a verb the operator types.
- **Installing a companion does not run it; the config naming it does** (*amended
  2026-09-17*). The daemon runs a companion's executable, so the install verb deliberately
  leaves it inert: a `plugin NAME { … }` block is what arms it, and that is the same trust
  boundary the config already is. Nothing is placed on `PATH`, so there is no command an
  operator could be talked into typing either.
- **`validate` and `doctor` never spawn a plugin.** §8's static manifest schema is what
  buys this: every fact those two commands need about a plugin-provided kind is read from
  a file.
- **A running daemon never rescans** (§9), so nothing that lands on disk changes what is
  already armed.
- **A worker plugin is confined by the service's own stack** and cannot opt out (§5), at
  the same chokepoint and with the same fail-closed behaviour as an in-tree worker.
- **The untrusted-text frame stays afkd's** (§4): a plugin returns unit text as data and
  afkd writes the file, so ADR-0081's frame cannot be routed around.

**The trigger child is the weak point, and it is recorded rather than dressed up.** It
runs unconfined, with the daemon's privileges, for the reason §7 gives: no seam carries a
confinement stack to a trigger's poll, and every in-tree trigger already polls unconfined
inside afkd's own process. Confining it under the service's stack is a deferred slice, not
an impossibility.

**`docs/security-review.md` gains its row when the code lands, not here.** That ledger is
appended per audit pickup and is "true as of its last entry", so a row describing an
adversary that does not yet exist on the host would be a false entry. The row is assigned
to the install slice (§14), which writes it, since that is where a stranger's executable
first reaches a host.

### Amendment (2026-11-11): a joined machine installs what its configuration imports

The guarantee above still holds, word for word, for a daemon on its own files. Its config is
the operator's, and installing is still a verb the operator types; §9's "a running daemon
never rescans" and §1's companion passage still describe that daemon.

A machine joined to an organization runs a configuration the server sends it, held in memory,
as `docs/cli.md`'s *What a joined machine runs* describes; no ADR records the join itself.
Before it loads that configuration, on being put in it, on each saved change and when its
daemon restarts, it installs every plugin the configuration imports that it lacks, through
the same `install_plugin` an operator's `afkd install <name>` runs: the same index, the same
fetch, staging, validation and placement. A plugin installed already is left as it is. Each
plugin is tried once per assignment, so a failing fetch is not retried in a loop.

The trust boundary for such a machine moves. Whoever can save the organization's
configuration already authors the commands that machine runs, so a plugin adds no capability
beyond the config's own `$` lines. What is new is that they also choose which listed plugins
it fetches and places, with no verb typed on the machine. Joining, `afkd cloud join`, is the
operator's act that grants this, and leaving ends it. A plugin already placed stays installed
after a leave, inert unless a config of the operator's own imports it.

A plugin that cannot be fetched, or a config that does not load once it is installed, refuses
that configuration's config, and the config that ran before keeps running; `afkd cloud` names
why, and the machine sends the same line to the server for its row on the Machines page. The
ledger row for this path, *Joined machine installs* in `docs/security-review.md`, is
added with this amendment, as the paragraph above asks of a new adversary.

## 13. The authoring guide

`docs/plugins.md` — **one page, for humans and agents alike.** There is no separate
LLM-facing document, because the manual already *is* the agent-facing text: `llms.txt`
points at `docs/` and `docs/README.md` indexes it, so a second copy would be a second copy
to rot.

It must contain, one section each: the three shapes and which one the reader wants; the
manifest, field by field, with a complete worked example of each shape; the trigger
protocol's three calls with a full transcript; the worker protocol with the field table
and the six that do not cross; the framing and skew rules; what a fault does to a service;
the layout on disk and how `install` places it; and, for a companion plugin, **the control
wire itself** — the socket path (`~/.local/state/afkd/sock`), the handshake, the frame
families and the skew rule.

**That control-wire documentation is prose describing JSONL, and the Rust types are not
widened for it.** `crates/app/src/proto.rs`'s handshake half stays `pub(crate)`: a plugin
is written in any language (§2), so a published Rust API would serve exactly one of them
while freezing a type layout the product still moves. The wire is the contract; the types
are an implementation of it.

The page's contents belong to the authoring-guide slice (§14). This section
calls for it and settles the one question it would otherwise have to decide for itself.

## 14. The seven slices, in landing order

Each waits on this record.

| Slice | What it lands |
|---|---|
| 1 | the manifest, the plugins root and discovery, the registry widened to carry plugin-provided kinds through §8's four readers — plus `afkd plugins` |
| 2 | the worker protocol: the child, the task envelope, the outcome, and the spawn through the confinement chokepoint |
| 3 | the trigger protocol: the long-lived child, `hello`/`poll`/`finish`, the call deadline, and the `tick` closure over `drive_poll_loop` |
| 4 | `install`, `update` and `uninstall` — the fetch, the validation, the placement, the live-config refusal, and the `security-review.md` row |
| 5 | the conf pack shape |
| 6 | `docs/plugins.md`, the authoring guide |
| 7 | the name index on afkd.sh, and `install <name>` resolving through it |

### Amendment (2026-09-26): the core ships no tracker

The four issue trackers leave the binary. `ProviderRegistry::builtin` registers the seven
vendor-blind triggers — `interval`, `daily`, `hourly`, `monthly`, `fswatch`, `webhook`,
`none` — and the two workers, `claude` and `codex`, and nothing else. Trello, Gitea,
GitLab and GitHub ship from [afkd-sh/afkd-plugins](https://github.com/afkd-sh/afkd-plugins)
as `@afkd/trello`, `@afkd/gitea`, `@afkd/gitlab` and `@afkd/github`, each a provider
plugin carrying its kinds (`gitea`/`gitea_pr_review`, `gitlab`/`gitlab_mr_review`,
`github`/`github_pr_review` in pairs), and each is listed in the index beside
`@afkd/web-top`, so `afkd install @afkd/<name>` resolves through it (§11). The four workspace crates and their bundled skills are deleted; a tracker's
write-back skill ships inside its plugin under the plugin's own name, `@afkd/<name>/<name>`
(§1's skills amendment), and `telegram` is the one skill still bundled.

`crates/forge` keeps only the spine a plugin trigger runs on — the unit drive, the claim
decision, the comment watch and the brief frame — and loses the HTTP client, the unit
vocabulary and the lifecycle-action parser that only the in-tree trackers used.

One consequence is accepted rather than fixed: §8 keeps `validate` from ever spawning a
plugin, so it checks a tracker block's keys and nesting against the manifest but not
their values. A malformed value — an unknown lifecycle action, a `@{run:…}` fact in a
pre-run moment — is reported when the trigger arms, not at `validate`.

### Amendment (2026-11-11): the spine crate is `drive`

`crates/forge` is renamed `crates/drive`, package `afkd-drive`. The name "forge" reads as a
code forge, GitHub or GitLab, but the crate is the unit drive every tracker plugin runs on,
Trello and Linear too. Its `drive` module is `spine`, so a path reads
`afkd_drive::spine::UnitTrigger`, and the trait a plugin trigger implements, `ForgeUnits`, is
`UnitsHalf`, the units half of a trigger. The crate's place in the graph is unchanged: it
depends on `lang` and `engine`, and `plugin-host` and `app` depend on it. The `crates/forge`
paths written above are left as they were written.

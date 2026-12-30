# ADR-0083 — Config language v2: adopt docs/lang-design.md

Status: accepted (design only), 2026-09-28; amended 2026-09-28, 2026-09-29, 2026-10-01, 2026-10-03, 2026-11-08, 2026-11-15.

Scope: this ADR is design only. It adopts [`docs/lang-design.md`](../lang-design.md) as the spec of
the config language's second version, records the points settled where the spec's first
draft disagreed with the tree or was silent, and fixes the order of the 24 steps that
build it. **No implementation code is changed by this ADR.** It amends
[ADR-0029](0029-implicit-run-default-command.md) (`run` is reserved again) and
[ADR-0082](0082-plugins.md) (hooks are config code, a manifest may name a main kind, and
plugins are imported per file), and it applies
[ADR-0069](0069-no-backward-compat-before-1.0.md): nothing converts a v1 config, and
nothing renames a v1 run directory.

---

## 1. Context

The v1 language ([`configuration.md`](../configuration.md), `llms.txt`) grew one keyword at
a time, and its gaps are the ones the spec's §1.1 names as goals. There are no values: a
command, an agent or a workflow cannot hand anything back, so a config branches only on
success. A workflow is a macro, not a function: it takes no parameters and returns nothing,
so near-identical workflows are copied rather than parameterised. Bare words are strings
(`model opus`), so a misspelling can pass as a value instead of failing as a name. And
several things have more than one spelling — `include` beside namespaces for modules, the
guard steps (`is_file`, `path_exists`) beside a `run_cmd` condition, `in_sandbox` /
`in_worktree` / `in_env` for scopes — each with its own rules.

The spec lands in the tree as `docs/lang-design.md`, and every later change cites it by
section number.

Reading the first draft against the tree settled the points in §3. The largest
concerns tracker hooks. Today the plugin runs a claim's whole remote lifecycle itself:
`finish` in `crates/app/src/plugintrigger.rs` "runs its own remote lifecycle — afkd never
learns the vendor's verbs", and `outcome_word` maps the run's outcome to the plugin's
`on_done`/`on_park`/`on_fail` moment. v2 makes those moments code the operator writes.

## 2. Decision

**Adopt [`docs/lang-design.md`](../lang-design.md) as the spec of config language v2.** Its §22
lists the choices the spec made on its own; they are accepted as
written, except where §3 below changes them, and the landed text already carries every §3
change. The spec's section numbers are stable: a change or a later amendment cites
`lang-design.md` §N, and an edit that adds a section appends a number (as §16.6 and §21.3 did
here) rather than renumbering.

The file carries a status banner. Until step 15, afkd loads only v1, and
`configuration.md` stays the manual of what afkd actually reads.

## 3. Settled points

Each landed in `docs/lang-design.md`; the section named is where.

- **Plugin kinds and the main kind (§16.3, §22.2 #15, §13.8, §24).** A provider manifest
  may mark one of its kinds as main, and install refuses more than one. The main kind is
  the bare leaf; every other kind, and every kind of a plugin with no main, is
  `<leaf>.<kind>`, with no platform prefix, because the leaf supplies it. A plugin's kinds,
  actions and values share one namespace, and install refuses a collision. The trackers
  mark their issue kind main: `service(trello)`; `service(gitea)` + `service(gitea.pr)`;
  `service(gitlab)` + `service(gitlab.mr)`; `service(github)` + `service(github.pr)`. The
  prefixed kind names the trackers ship today (`trello_card`, `gitea_issue`, `gitea_pr`,
  `gitlab_issue`, `gitlab_mr`, `github_issue`, `github_pr`) go. A plugin shipping both a
  trigger and a worker kind still has at most one main kind.
- **Hooks (§13.8).** afkd runs a hook's body like any code slot and sends each plugin
  action it calls (`trello.move_to(...)`) to the plugin as its own request over a new
  plugin-wire request; step 17 names it. afkd does not retry a hook action; the plugin's
  implementation of that action owns its retries. The claim stays the plugin's and is not
  configurable: taking the lock, releasing it, `max_attempts`, and the held/release retry
  of `finish` ([ADR-0059](0059-headless-observability-and-claim-reaper.md)).
- **`on_park` (§13.8, §14.7, §24).** A fourth hook beside `on_claim`, `on_done` and
  `on_fail`, run when a run ends parked waiting on a human reply. Like `on_done` and
  `on_fail` it is post-run, so `run.duration`, `run.cost` and `run.turns` are valid in it.
- **No migration tooling (§20.4, §20.6, §21.2, §23).** Per ADR-0069 there is no
  `afkd migrate`: §20 stays a guide a person or an agent applies by hand, and §20.6 is
  now "No converter". Run directories are not renamed: a service's history starts fresh
  under its v2 identity (`runs/afkd.develop/`), and the v1 `runs/afkd__develop/` is left
  for the operator to keep or delete. §23's "transition window" item is closed by §21.3.
- **Companions (§16.1, §16.4, §20.3).** Installing a companion is the opt-in: it runs
  whenever it is installed, with the manifest's defaults when `plugins/@scope/name.conf` is
  absent. Today it runs only once a `plugin NAME { … }` block names it
  (`docs/plugins.md`), so an installed companion no v1 block named starts running under
  v2; §20.4 step 4 says so.
- **Conf packs (new §16.6; §3.3, §3.4, §3.5, §16.2, §18.2).** A `shape = "conf-pack"`
  plugin ships `.conf` files declaring `package <leaf>`, directly in its install directory.
  It is imported like any plugin, `import "@scope/name"`; its definitions are reached under
  the leaf or `as` name, and their identities stay `<leaf>.name`. The package scan does not
  read pack directories, and the pack's package obeys §3.1's one-name-one-directory rule. A
  pack's subdirectories are not read, which keeps §3.1's one directory, one package.
- **`afkd force` becomes `afkd stop --abandon` (§1.4, §20.2, §21.2).** `afkd force`
  force-abandons a service wedged in a stop (`ControlVerb::Force`,
  `crates/app/src/control.rs`) and has nothing to do with running, so it becomes a flag on
  `afkd stop`, not on `afkd run`.
- **`run` is reserved again (§1.4, §21.2).** `afkd fire SERVICE` becomes
  `afkd run SERVICE`, so `run` is a command word once more and a config file named `run`
  is spelled `./run`. This amends ADR-0029.
- **Smaller fixes (§5.7, §14.1, §14.3).** Absence is "unset or empty" everywhere; §5.7
  had said only unset. `sh`'s `timeout` is an optional named parameter whose absence means
  no limit: there is no `none` value, and the signature no longer says `= none`. `svc.*`'s
  `wait`, omitted, takes the context-dependent default of §14.3's prose. §14.1 states the
  std exception once, and user procs keep §8.1's rule that a named-only parameter without
  a default is required.
- **Build strategy (new §21.3).** v2 is built as a new crate, `crates/lang`, which the
  daemon does not use until step 15. From step 15 an entry file whose first line that is
  not blank, a comment or `#!` starts with `package` loads as v2; any other loads as v1,
  until step 23 deletes v1. This is a staging path for building v2, not a user-facing
  compatibility window.

> **Amended 2026-09-28 — plugins are imported per file.** The spec changed after
> it landed. A file imports each plugin it uses as `import "@scope/name"`, and a leading
> `@` always means plugin. Code uses the plugin's leaf; `as` is allowed only on a plugin
> import whose leaf clashes in that file. Using a plugin the file does not import is an
> error with the import hint, and importing an uninstalled one gets the install hint.
> Within a file, a plugin name equal to an imported package or a std namespace is an
> error; the "package named like a plugin leaf" load error is gone. An unscoped install
> becomes `@local/<name>`, installed plugins may share a leaf, and no plugin shape has a
> leaf-uniqueness rule. The main kind is optional and install refuses more than one; a
> plugin's kinds, actions and values share one namespace. Companions are never imported
> and run whenever installed. A conf pack is imported by `@scope/name`. A plugin's config
> file is named by its full install name, `plugins/@scope/name.conf`. `lang-design.md` changed
> in §3.3-§3.5, §9.2, §9.5, §13.8, §16, §18.2, §20.1-§20.4, §21.2, §22.2 #14 and #15, and
> §24.

> **Amended 2026-09-29 — v2 files take an extension of their own.** Every file written in
> the v2 language carries the language's extension, `.afk`, so its name says which
> language it is in, for afkd and for an editor alike. The entry file is `main.afk`,
> matching its `package main`, and is the default when `afkd` is given no path; the first
> run seeds the starter config there. The client file is `top.afk`, and a companion's
> settings file is `plugins/@scope/name.afk`, beside its install directory. The package
> scan and a conf pack's files are `.afk` files only. The language switch is the entry
> file's extension (a `.afk` entry is v2, any other v1), and the first-line sniff on
> `package` is gone; a `#!/usr/bin/env afkd` first line still opens a v2 file. Two
> transition rules last until step 23 deletes v1, and go with it: when a config directory
> holds no `main.afk` but an `afkd.conf`, the default entry is that `afkd.conf`, loaded
> as v1 (a daemon started without a path keeps its v1 config, and nothing is seeded
> beside it); and a leftover root `top.conf` or `plugins/@scope/name.conf` is not read,
> but `afkd validate` warns once per file, naming its `.afk` spelling. A v2 starter
> seeded as `afkd.conf` before this amendment now loads as v1 and fails; per
> [ADR-0069](0069-no-backward-compat-before-1.0.md) nothing renames it, so the operator
> renames it to `main.afk`. `lang-design.md` changed in §2.1, §3.1-§3.3, §16.1, §16.4, §16.6,
> §17.2, §18.1, §20.1-§20.4, §21.2, §21.3, §22.2 #12, §22.4 #37 and §24.

> **Amended 2026-09-29 — slots take parameters, run data is passed in, built-in types live
> in `afkd`, structs.** The spec was amended again after it landed.
> Every slot is written with parentheses: the
> base service owns `on_start()` and `on_stop()`, which take nothing, and each trigger kind
> owns its run slots and their signatures. Run data is passed in, never ambient: every run
> slot receives `run: afkd.Run` (`id`, `scratch_dir`) first, then the kind's payload
> (`card`, `changes`, `request`), and `on_done`, `on_park` and `on_fail` get
> `outcome: afkd.Outcome` (`ok`, `duration`, `error`) last; cost and turns live only on
> agent replies. There is no `run` namespace anywhere, settings included, and so no
> deferred values; a proc that needs the run takes it as an argument, and none can be
> called from `on_start` or `on_stop`. Plugin actions take their item's handle explicitly,
> `trello.move_to(card, …)`: there is no implicit current item. `self` is lexical, valid
> only inside a service's own slots. `session` is the enum `none | per_item | shared`,
> replacing `session run.claim`. Every sandbox binds the run's scratch dir, so none lists
> it. Built-in types live in the reserved namespace `afkd` (`afkd.Run`, `afkd.Outcome`,
> `afkd.Result`, `afkd.Process_Result`, `afkd.Claude_Reply`, …) with no subtyping,
> replacing the lowercase `result`, `reply(kind)`, `scope` and definition types; declared
> types are `Ada_Case`, and plugin handle types (`trello.Card`) are opaque with read-only
> fields. No package or plugin may be named `afkd`, so the spec's example package is
> `selfdev`. User structs arrive with the keyword `struct`: `Repo :: struct { … }`,
> literals `Repo{ path: … }`, every field required and no defaults. `afkd migrate` stays
> gone. This supersedes two §3 bullets above: `on_park` reads `outcome.duration`, not
> `run.duration`, `run.cost` or `run.turns`; and afkd still renames no run directory, but a
> service's history starts empty only if the operator does not rename the v1 directories by
> hand (§20.4). The `.afk` decision stands. The code landed under steps 5 to 20 predates
> this amendment; the steps after this one bring it in line. `lang-design.md` changed in §1.2, §1.4, §2.4-§2.6, §3.4-§3.6,
> §4.1-§4.4, §5.1, §5.2, §5.4, §6.3, §6.5, §7.2, §7.9, §7.11, §8, §8.4, §9.1, §9.3, §9.4,
> §10, §10.1, §11, §12, §12.1, §12.5, §13.1, §13.4, §13.7, §13.8, §14.1-§14.7, §15.1,
> §16.2-§16.4, §17.1, §18.1-§18.3, §19.1, §19.2, §20, §20.2, §20.4-§20.6, §21.1, §21.2,
> §22.2 #13, §22.3 #17, #28 and #30, §23 and §24, and gained §5.8-§5.10 and §12.6.

> **Amended 2026-09-29 — the daemon's entry file is `daemon.afk`.** With standalone
> scripts coming, whose entry is a `main` proc, `main.afk` read like a script; the daemon's
> config is named for what it is. `afkd` with no path loads
> `<config dir>/daemon.afk`, and the first run seeds the starter config there. The file
> still declares `package main`; only its name moved. `main.afk` has no special meaning
> and no alias ([ADR-0069](0069-no-backward-compat-before-1.0.md)): a leftover one is a
> file of package main, so the operator renames it to `daemon.afk`. The `afkd.conf`
> fallback is unchanged: with no `daemon.afk` and an `afkd.conf`, that loads as v1, and
> seeding happens only when neither exists. This supersedes the entry name in the `.afk`
> amendment above. `lang-design.md` changed in §3.1, §3.2, §20.1, §20.4, §21.3 and §24.

> **Amended 2026-10-01 — a package is its directory.** Packages follow
> Odin's way. A package's name was written once per file and could disagree with
> its folder, and the loader scanned the whole config tree to find packages by name. Now a
> directory is a package and its name is the directory's last path segment, which must be a
> `lower_snake` identifier and not a reserved word; a file has no `package` line. The entry
> file's directory is the config root and package `main`, whatever it is called, with every
> `.afk` file directly in it but `top.afk`. Any other package is one directory, its
> `.afk` files directly in it, and subdirectories are packages of their own. Imports are
> `/`-separated paths from the config root, whichever file imports them —
> `import "clients/acme"` binds `acme` — and an absolute path, a `..`, `.` or empty
> segment, a trailing `/`, an empty path or a first segment `plugins` is an error, as is a
> missing directory or one with no `.afk` file, which lists the importable directories
> under the root. There is no scan: only the root and the directories imports reach are
> read, so the scan's skip rules, its unreachable-package warning and the "one package in
> two directories" rule are gone. In their place, two loaded packages with one name are an
> error at the later import, since identities stay `pkg.name`; a conf pack's package, its
> leaf, joins that check. Identities, run directories, worktree branches, the CLI and
> dashboard groups are unchanged for a config whose folders already matched their package
> lines. `package` stays a reserved word. Until the changes after this one land, a `package`
> line is still read as scheduled staging, not a compatibility window
> ([ADR-0069](0069-no-backward-compat-before-1.0.md)): one naming the package its
> directory gives warns that it is not needed, and one naming anything else is an error
> saying the directory names the package; either way the file joins its directory's
> package. The fourth change of the series makes every `package` line an error and strips
> them from the spec's code blocks and the manuals' fences. `lang-design.md` changed in §1.1,
> §1.4, §2.1, §2.5, §3, §3.1-§3.4, §3.6, §16.6, §17.2, §18.2, §18.3, §20.1-§20.4, §21.1,
> §21.2 and §22.2 #10 and #12.

> **Amended 2026-10-01 — a `package` line is an error.** The staging above is over: there
> is no `package` line. One anywhere a line starts in a file — before the imports, between
> declarations, in a settings file, or as a line of a body, a code block or a template
> `for` — is an error whether or not it names the file's directory: `a file's package is
> its directory; delete this line`, under the keyword and the name after it, with a hint
> quoting the line the file goes on with once it is gone. It is the only error that line
> gets, and the file still joins its directory's package, so nothing cascades. Inside one
> bracketed expression, such as a list or a map literal, `package` is no line and keeps the
> parser's own "expected …" error. `package` stays a reserved word, so this error is always
> the one a stray line reports. No fence, fixture or example in the repo or in
> afkd-plugins carries a `package` line any more, and the spec's code blocks show none.
> `lang-design.md` changed in §2.1, §3.1, §3.4, §16.6, §17.1, §18.2, §20.5 and §24.

> **Amended 2026-10-01 — a slot writes its whole signature.** The language is
> explicit, so a slot's parameter types are required. They
> were optional, taken from its kind, and a slot could name a prefix of
> what the kind passes, so a reader of `on_done(run, card, outcome)` had to know the
> kind's manifest to know what `card` was; nowhere else is a type implied. Now a slot
> writes its signature like a proc: every parameter the kind declares for it, in the
> kind's order, each with exactly the declared type, under a free `lower_snake` name; `_`
> skips one and is typed too, and an unread parameter is simply unused. `on_start()` and
> `on_stop()` keep their empty lists. A missing type, a missing parameter, an extra one or
> a wrong type is a load error, one per slot at its first fault, whose hint writes the
> whole signature to copy, `write on_run(run: afkd.Run, changes: list[string])`. The parser
> still reads an untyped parameter so the checker can give that hint, and a forced run
> still passes no payload at run time. This supersedes the 2026-09-29 amendment's optional
> types and prefix rule; every slot in the repo, in afkd-plugins and in the starter config
> is written in full. `lang-design.md` changed in §12.6, and in the slot heads of §4.3, §4.4,
> §7.11, §8.4, §11, §12, §13.1, §13.4-§13.8, §16.3, §20.2, §20.4, §20.5 and §24.

> **Amended 2026-10-03 — an empty environment variable is a value.** An empty
> environment variable is a value, not absent:
> with empty counted as unset, a config could not tell a variable deliberately set to `""`
> from one never set, and `??` silently replaced the empty one. Now only an unset variable
> is absent. `env.NAME` with `NAME=""` reads `""` at load, `env[name]` does the same at run
> time, and `??` falls back only on an unset variable or a missing map key; reading an
> unset one without `??` is still an error, "environment variable NAME is not set", and the
> "is empty" error is gone. This reverses the absence rule of §3's "Smaller fixes"
> decision; v1's `@{env:NAME}` keeps ADR-0056's rule. `lang-design.md` changed in §5, §6.4,
> §14.6 and §18.

> **Amended 2026-10-03 — std imports.** There are no
> reserved namespaces: everything is imported, modelled on Odin's
> collections. What the language provides outside its keywords and the prelude now comes
> from afkd's `core` collection and is imported per file like a package or a plugin:
> `import "core"` for the runtime's types, which were `afkd.*` and are now `core.Run`,
> `core.Outcome`, `core.Process_Result` and the rest; `import "core:fs"`, `"core:git"`,
> `"core:env"` and `"core:daemon"` for those namespaces; and one package per compiled-in
> service kind, `import "core:interval"` to `"core:manual"`, `"core:fswatch"` and
> `"core:webhook"` (one package per kind since 2026-10-09, lang-design decision 156), with
> `webhook.Request` in place of `afkd.Webhook_Request`. `as` renames any std import, so a
> package of your own named `fs` sits beside `import "core:fs" as std_fs`. `afkd`, `fs`,
> `git`, `env`, `daemon` and the kind names stop being reserved. A std name used without
> its import still loads, with one warning per file and missing import, until configs
> carry their imports; a later change makes it an error. Plugin manifests keep spelling slot
> parameters `afkd.Run`, the protocol's word. `lang-design.md` changed in §2.5, §3.4, §3.5,
> §5.1, §5.4, §5.10, §13, §14, §16.2, §18, §20, §21, §22 (rows 14, 38 and 71, and the new
> §22.11) and §24.

> **Amended 2026-10-04 — time.sleep.** `sh` stays top-level, but `sleep`
> and `read_line` do not. The top level keeps what a config reaches for
> constantly, `sh`, and the language's own helpers, `sandbox`, `len`, `delete_key`, `int`
> and `float`. Waiting is neither, so it moves to a std package, `import "core:time"`,
> whose one function is `time.sleep(d)`, after Odin's and Go's `time`; it waits, is a
> statement only, and a stop or drain wakes it, as `sleep` did. `sleep` leaves the
> prelude and the reserved words, and a bare `sleep` that names nothing is an error,
> the unknown name it is, whose hint writes the call over and adds the import the file
> lacks. `time` is not reserved: like every `core:` namespace it is bound where it is
> imported, and `time.` without the import loads with the staging warning. `lang-design.md`
> changed in §2.5, §3.4, §3.5, §7.5, §8, §12.3, §14, §14.1, the new §14.8, §18.2, §19.7,
> §20.2 and the new §22.14.

> **Amended 2026-10-07 — `env.get(name)` is the one read.** A review of the
> language found its most surprising rule in §14.6: `env.NAME` was a `string` read at load,
> unset an error unless `??` followed, and `env[name]` a `string?` read when evaluated, so
> the access syntax silently picked the evaluation phase. There are no
> load-time reads: a value wanted at load is a top-level constant, `MY_VAR ::
> env.get("whatever")`. A variable is now read one way, the call
> `env.get(name: string) -> string?`, evaluated like any expression: in a constant, a
> setting or a parameter default at load, in code when the line runs. Unset is `nil`,
> empty is `""`, and there is no implicit "required at load": a config that needs a
> variable gives it a default with `??` or checks it. The settings-only files read it
> without an import, as they read `env.NAME`. `env[name]` is an error whose hint writes
> `env.get(…)`. `env.NAME` was staged for one step, and is now an error whose hint writes `env.get("NAME")`. `lang-design.md` changed in §2.6, §3.4, §4.1, §4.3, §4.4, §5.7, §5.11, §6.1, §6.4,
> §8.1, §13.5, §14.6, §16.4, §17, §18.2, §18.3, §19.1, §19.4, §20.2, §22 (rows 53 and 81,
> and the new row 124) and §24.

> **Amended 2026-10-08 — plugins expose no values.** The language
> avoids statics. `<leaf>.<name>` read as a value is a
> load error, whether or not the plugin has a schema: where it fills an action parameter
> with a manifest `default` its hint says to leave the argument out, and elsewhere to pass
> the data in as a constant of the config's own or `env.get`. A plugin's kinds, actions,
> withables and handle types share its namespace; there are no values in it. No manifest
> table for plugin constants is added, since no plugin needs one. `lang-design.md` changed in
> §2.4, §13.8, §16.1, §16.3, §21.2, §24 and the new §22.23 (row 137).

> **Amended 2026-10-08 — `as` on every import.** This reverses the
> 2026-09-28 rule above that `as` is allowed only on a plugin import whose leaf clashes in
> that file. `import "<path>" as <name>` is now allowed on every import, package, plugin
> (conf packs included) or std, clash or not: `import "clients/acme" as acme_client`,
> `import "@afkd/trello" as board`. In that file the import binds only the `as` name, the
> rename is per file, and a package's identity stays `pkg.name`, so CLI names, `afkd top`
> groups, run directories and branches do not change; `as` does not let two packages with
> one directory name load. An `as` equal to the default name is a warning, not an error.
> A clash of bound names is still an error, now fixed by renaming either side, and the
> parser's "a package import cannot be renamed" and the resolver's "`as` is only for a
> leaf clash" are gone. `lang-design.md` changed in §3.4, §3.5, §16.1, §16.2, §16.6, §18.2,
> §18.3, §21 and the new §22.28 (rows 151 to 155); rows 14 and 78 are superseded by 151.

> **Amended 2026-10-09 — std names need their import.** The staging of the std-imports
> amendment above ends: configs carry their imports. A std name a file
> uses without its import, `core`, a `core:` namespace or kind, or `agent(claude)` without
> `import "vendor:claude"`, is now a load error, once per file and missing import, whose
> hint writes the import; a retired spelling, `afkd.Run`, the bare `Process_Result`,
> `afkd.Webhook_Request` or `core.Claude_Reply`, is an error whose hint writes the new
> name and any import it needs. The name still resolves to what it names, so it is the
> only diagnostic. Plugin manifests keep `afkd.Run` (decision 82). `lang-design.md` changed in
> §3.4, §3.5, §5, §13, §18.2, §18.3, §21.2 and the new §22.30 (row 157), which supersedes
> row 80 and amends rows 89 and 98.

> **Amended 2026-10-31 — the service kinds are a collection of their own.**
> `import "core:manual"` reads like a manual, not a service kind, and the agent kinds
> already have `vendor`. The seven compiled-in service kinds move to a third std
> collection, `service` (amended by lang-design decision 237: `svc`): `import "svc:daily"`
> gives `service(daily)`, and `svc:webhook` gives `webhook.Request`, each taking `as`.
> `core` keeps the runtime's own packages. `import "core:<kind>"` is a load error at
> the import whose hint writes the `service` import; the import still binds the kind,
> so it is the only diagnostic. A plugin's kinds still come from importing the plugin.
> `lang-design.md` changed in §3.4, §5, §13, §14, §21 and the new §22.40 (row 168), which
> amends rows 75 and 156.

> **Amended 2026-11-08 — there is no client file.** `afkd top` reads no file of its own (the
> amendment of [ADR-0060](0060-client-server-split-and-afkd-top.md) with the same date). So
> the client file the first 2026-09-29 amendment above named, `top.afk`, is gone, and with
> it its `top { }` block: the dashboard's keys block and the client's stored endpoint and
> password. The dashboard's keys are built in. Its colours follow the terminal: a
> `COLORTERM` of `truecolor` or `24bit` gives the 24-bit palette, any other terminal the 16
> ANSI colours, and a non-empty `NO_COLOR` none. It asks for a password when the daemon
> challenges, and an `afkd.connect` dials only with the `~password` it writes. The one
> exception in the 2026-10-01 package rule goes too: package `main` is every `.afk` file
> directly in the config root, and a `top.afk` there is an ordinary file of it. A plugin's
> config file is now the only settings-only file. Nothing converts a leftover `top.afk`
> ([ADR-0069](0069-no-backward-compat-before-1.0.md)). `lang-design.md` changed in §2.1,
> §3.2-§3.4, §14.4, §14.6, §17 (whose §17.2, the client file, is gone), §18, §18.2, §18.3,
> §20.2-§20.4, §21.2 and §24, and in rows 12, 37, 81, 198 and 207.

> **Amended 2026-11-15 — a slot leaves its types to its kind.** This amends the 2026-10-01
> amendment above, "a slot writes its whole signature". A slot written in place still names
> every parameter its kind declares, in the kind's order, under free names with `_` skipping
> one, but each may leave out its type, which is then the kind's, checked exactly as if it
> were written: `on_run proc(run) { … }`, `on_done proc(run, card, outcome) { … }`. A type that
> is written must still be the kind's. The kind already fixes every type the head could write,
> and a file imported `afkd` for `afkd.Run` alone; the long form was text the author could not
> choose. A declared proc, a proc type and a schema's slot field still write every type. Every
> hint that writes a slot's head writes the names alone, `write on_run proc(run, changes)`.
> The docs, the examples and the starter config write slot heads without types; the plugins'
> READMEs follow once a release holds the change. `lang-design.md` changed in §5.11, §12.6, §20
> and §24, in the slot heads throughout, and in decision 243, which amends rows 111 and 199.

> **Amended 2026-11-28 — a package is named by its whole path.** This amends the 2026-10-01
> amendment "a package is its directory" and the 2026-10-08 amendment "`as` on every import".
> Four statements there are reversed. A package's "name is the directory's last path
> segment" is now its import path from the config root: `clients/acme` is package
> `clients/acme` and `shared` is package `shared`. "Two loaded packages with one name are an
> error at the later import" now holds only for two names that are the same, which is a conf
> pack against a root directory of its leaf's name, or two conf packs, and no longer for
> `harbor/webapp` and `wharf/webapp`. "`as` does not let two packages with one directory
> name load" is gone, since both load, and `as` keeps the path as the package's identity. A
> file still binds the path's last segment, so two imports of one file with one last segment
> take `as` on one of them, the error that was already there. Four decisions go with it.
> First, the path is the name everywhere it shows: the identity `harbor/webapp.build_service`,
> the CLI, the dashboard group `harbor/webapp`, the run directory
> `runs/harbor/webapp.build_service/` and the worktree branch
> `afkd/run/harbor/webapp.build_service/<token>`, with `afkd runs` listing each nested
> service. Second, every segment of the path must be `lower_snake` and not reserved, not only
> the last, so an identity is a valid git ref and holds no `.` in its package part; the
> error names the first segment that fails. Third, a top-level service of package main named
> like the first segment of a loaded package's path is a load error at that package's first
> import, since both would keep runs under `runs/<name>/`; the hint is to rename the service
> or the directory. Fourth, a name's configuration on a daemon that runs several is data
> the daemon sets with the name, no longer read out of the name by its first `/`, which a
> package path holds too and which configuration names (`develop`) overlap. `lang-design.md`
> changed in §3.1, §3.3, §3.4, §3.6, §16.6 and the new §22.158 (row 295), which amends rows
> 151 and 154.

## 4. Build order

The steps in landing order; each cites `lang-design.md` by section.
Step 1 is this record.

| N | What it lands |
|---|---|
| 1 | the spec, this record, the ADR-0029 and ADR-0082 amendments |
| 2 | the two CLI verbs of §1.4; `run` reserved again |
| 3 | §1.4's vocabulary in code, UI and logs |
| 4 | §12.5's copy names and §3.6's on-disk identities |
| 5 | §2 and §18.1, in the crate §21.3 names |
| 6 | §21.1's grammar |
| 7 | §3, §16.4, §16.6, §17 |
| 8 | §3.5, §4 |
| 9 | §5, §6, §7, §8 |
| 10 | §9 to §13 |
| 11 | v2 onto today's runtime model |
| 12 | §7, §8, §14.1, §19 |
| 13 | §9.3, §14 |
| 14 | §7.7, §15 |
| 15 | §21.3's switch on `package` |
| 16 | §16.3, the main kind |
| 17 | §13.8's hooks and their wire request |
| 18 | `service(trello)` |
| 19 | `service(gitea)`, `gitea.pr`, `gitlab`, `gitlab.mr`, `github`, `github.pr` |
| 20 | §16.1, §16.4 |
| 21 | the two manuals |
| 22 | everything else that spells v1 |
| 23 | v1's parser and model go |
| 24 | §21.2's retired-word gate |

## 5. Consequences

- From step 15 to step 23, and only then, the daemon loads both languages, chosen per
  entry file by its first line (§21.3). Before step 15 v2 is a crate nothing calls; after
  step 23 it is the only language.
- Run history starts fresh. A service's v2 identity names a new run directory and
  worktree branch segment; v1's `<ns>__<name>` directories stay where they are until the
  operator removes them.
- ADR-0029 and ADR-0082 carry dated amendments pointing here.
- The spec disagrees with the live docs until their steps land. `docs/plugins.md` keeps
  the prefixed kind names and the `plugin NAME { … }` switch until steps 18 to 20;
  `llms.txt` and `docs/configuration.md` stay v1 until step 21, and the rest of `docs/`,
  `examples/` and the fixtures until step 22.
- The spec's §23 lists what v2 leaves out on purpose (user-defined withables, `afkd fmt`,
  named enums, catching a proc's failure, among others). None of it blocks a step here.

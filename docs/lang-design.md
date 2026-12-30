# The afk language: design record

> **History.** This page is the design record the afk language was built from, accepted in [ADR-0083](adr/0083-config-language-v2.md): its design, alternatives and migration guide, and in §22 each decision as it was made. It is history, not the rules: a rule stated here may not hold, and a decision may stand beside a later one that replaced it. The rules are in the [language reference](language/reference.md), which states each one once.

## 1. Overview

The afk language 1 is a strictly checked hybrid scripting language with two halves: declarative definitions (what exists) and imperative procs (what happens). Every construct in the language before 1 keeps its runtime meaning unless section 20 says otherwise; what changes is how it is written, named, checked and composed.

### 1.1 Goals

- **Variables and values.** Locals, reassignment, return values from commands, agents and procs.
- **Procs are functions.** A `proc` has typed parameters and a return type, and is called like a function from anywhere.
- **As little ambiguity as possible.** A bare word is always a name, never a string. Commas and semicolons are required where items share a line. Every name is resolved and every type checked at load, before anything runs.
- **One way to do each thing.** One declaration form (`name :: ...`), one lookup operator (`.`), one call syntax, one scope construct (`with`), one module system (package directories + `import`).
- **Readable by people and agents.** Agents write many of these configs. Familiar syntax and load-time errors beat terse syntax and runtime surprises.

### 1.2 The two modes

| Mode | Where | Lines are | Evaluated |
| --- | --- | --- | --- |
| Declarative | constants, `queue`, `sandbox`, `agent`, `service` and struct constant bodies, `daemon`, plugin config files | settings: `key value` | once, at load |
| Imperative | `proc` bodies, the service slots `on_start`, `on_run`, `on_stop`, trigger hooks such as `on_claim`, and a struct constant's proc fields written in place | statements, in order | when called, or when their event happens |

The boundary is fixed by schema: a declarative key whose value is a `{ ... }` of statements is a code slot, and only keys the schema names as code slots may hold code. A reader always knows which braces contain code.

### 1.3 Conventions in this document

- `MUST`, `MUST NOT` and `error` mean a load-time error unless the text says runtime.
- Code blocks are complete and valid code in the afk language 1 unless marked as a fragment or as the syntax of the language before 1.
- "The language before 1" means the language `https://afkd.sh/llms.txt` described before this spec. "The afk language 1" means this spec.
- Section 22 lists the choices this spec had to make to be complete.

### 1.4 Vocabulary

One word per concept, used everywhere: this spec, `llms.txt` and all docs, CLI verbs and help text, dashboard labels, `afkd status` and log lines, error messages, plugin manifests and protocol fields, source identifiers and tests. A retired word must not appear in new user-facing text or new code; existing code and docs are renamed as part of the afk language 1, not left to drift.

| Term | Means | Retires |
| --- | --- | --- |
| service | a supervised unit with one trigger |  |
| trigger | what causes runs; its kind is the argument of `service(...)` | "trigger" as a verb |
| run (noun) | one execution of `on_run`, with its scratch dir, log and run tree | "fire" as a noun |
| run (verb) | a trigger runs a service; `afkd.run`, `afkd run`, the dashboard's "run now" | "fire", "force-fire", `afkd_trigger` |
| run id | a run's identifier: its directory name, the `id` of `afkd.Run`, the `RUN` column of `afkd runs` | "stamp", "run name" |
| start, stop | a service is armed or parked | "arm" in user-facing text |
| `on_start`, `on_run`, `on_stop` | the service's lifecycle slots | `init`, `main`, `cleanup`, the old `run` body |
| hook | a trigger kind's own `on_*` slot, such as `on_claim` |  |
| copy | one of a service's instances: `develop.0`, `develop.1` | `develop+1` |
| proc | a named, typed piece of code | workflow |
| struct constant | a constant of a struct, written as a top-level settings body that fills the struct in (5.11); a service's `instances` setting counts its copies, which are no struct constants |  |
| package | a directory of config files, named by its path from the config root; an import binds the last segment | namespace, include, fragment |
| step | one node of the run tree: a call, an agent call, a scope, a branch |  |
| result, reply | the value of a command-like call, of an agent call |  |
| scope, withable | what `with` enters; a call that returns one | `in_*` step |
| lane, capacity | a queue, and how many runs it admits at once | parallelism, width, "slots" for a lane's size |
| claim | a tracker trigger taking one card, issue or merge request, handed to the kind's slots as a parameter | thread |

Consequences outside the language, part of the change set of the afk language 1 (21.2):

- CLI: `afkd fire SERVICE` becomes `afkd run SERVICE`, and `run` becomes a reserved command word again (amending ADR-0029), so a config file named `run` is spelled `./run`, as `./validate` is. `afkd force SERVICE` force-abandons a service wedged in a stop and has nothing to do with running: it becomes `afkd stop --abandon SERVICE`.
- Dashboard: the `t` key reads "run now"; its keymap action `service_fire` becomes `service_run`; "queued fire" wording becomes "queued run".
- Status and logs: "fired", "fire delivered" and similar become "run started", "run delivered".
- Code: types, functions and fields named `fire`, `stamp`, `thread`, `init_body`, `cleanup_body`, `workflow` and the like are renamed to the terms above.

## 2. Lexical structure

### 2.1 Files

- Config files are UTF-8 text with the extension `.afk`.
- An entry file whose name does not end in `.afk`, an `afkd.conf` among them, is refused before it is read, with one error: `Not a .afk config file: <path>`, and the fix `Name it with the .afk extension`.
- A config file is at most 4 MiB, and brackets, blocks, bodies, operator chains and `#{...}` interpolations nest at most 256 deep (a constant's value too, which also holds at most 100,000 values and 4 MiB of text, and a load's constants read at most 400,000 values and 16 MiB of text in all, 4.1); past any of them it is an error (`file larger than 4 MiB`, `nesting deeper than 256`).
- A config file has no `package` line: the directory it sits in names its package (section 3). A `package` line anywhere in a file is an error, `a file's package is its directory; delete this line`, with a hint quoting what the file goes on with once the line is gone:

  ```text
  daemon.afk:3:1: error: a file's package is its directory; delete this line
  package main // the entry
  ^^^^^^^^^^^^
    hint: without it, the file goes on with `import "shared"` (daemon.afk:5)
  ```
- A `#!` first line is allowed as the very first line of a file only and is ignored, so `#!/usr/bin/env afkd` keeps working.
- Plugin config files are also in this syntax, but hold settings only, with no imports or declarations (section 16).

### 2.2 Comments

`//` starts a comment that runs to end of line. `/* ... */` is a block comment and nests, so commenting out code that already holds a block comment works. The last run of `///` lines directly above a struct, an enum, a type alias (5.12), a struct field or an enum's member, with no blank line in or after it, is that declaration's description (9.3): each line without its `///`, one following space and its trailing blanks, joined with line breaks. Above anything else but a proc, `///` is a plain comment, and `////` always is. The last run of `///` lines directly above a proc, top-level or local (8.1), is read the same way and takes one fixed plain-text form. The summary, one or more lines up to the first blank `///` line, is the proc's description. After a blank `///` line a line `Parameters:` opens the block of items, one `name : text` line for each parameter at two spaces, with no bullet and no backticks, a line that wraps indented deeper and joined to the item's text by single spaces. After a blank `///` line a last paragraph that starts with the word `Returns` says what a proc that returns a value gives back. Any spaces before an item's colon are fine, so `name: text` reads as `name : text` does. A proc with no parameters has no block, and one that returns nothing or `!` has no `Returns` paragraph. On every proc, an item that names no parameter of the proc, one already named, an item with no text and a line of the block that is no item and goes on none, are errors at the line, and a wrapped line put at two spaces that itself starts with a word and a colon, `Default: 30 when nil.`, is an item of its own and names no parameter. The `proc-description` lint (18.3) asks every described proc for an item for each parameter and a `Returns` paragraph when it returns a value, in order. No line is a Javadoc tag: a word after an `@` is plain text. A struct's, enum's, field's or member's `///` text has no block. Neither is recognized inside a string or on the raw part of a `$` line (7.11). `#` does not start a comment; it only appears in `#{...}` interpolation and in a line-1 `#!`.

### 2.3 Statements and separators

- A statement or setting ends at a newline, at `;`, or at a closing `}`.
- Two statements or two settings on one line MUST be separated by `;`. `sandbox { network []; read_only [ "/srv" ] }` is legal; `sandbox { network [] read_only [ "/srv" ] }` is an error.
- Inside `( )`, `[ ]` and map literal `{ }`, newlines are insignificant. An expression that must span lines is wrapped in parentheses.
- A settings line whose list value ends in `,` continues on the next line (4.3): blank and comment lines between are skipped, and the next item ends the value or carries it on with another `,`. A `,` that no item follows is an error at the `,`.
- A line whose first token is `|>` continues the line before (6.8), blank and comment lines between skipped, so a chain of calls broken before each `|>` is one expression.
- The `\` line continuation of the language before 1 is removed, except on $ lines, where it belongs to the shell (7.11).

### 2.4 Identifiers and case

- An identifier matches `[A-Za-z_][A-Za-z0-9_]*`.
- Identifiers are case-sensitive: a reference MUST match the declared spelling exactly.
- Two names in one scope that differ only in case (`REPO` and `repo`) are an error naming both lines.
- `_` alone is the discard name: a `for` binding (7.5), a slot parameter (12.6), a name in a destructuring `:=` or `=` (7.2, 7.3), and the target of `_ = expr`. It is never read and never declared. In a type it stands only for the value of a result in a parameter's type, `res: result[_, fs.Error]` (5.4, 22.155).
- Every declared name MUST be written in its case, and a name that is not is an error whose hint gives the name in its case:
  - **Types and enum members are cased as a type** (22.154): structs (5.8), enums (5.2) and their members, type aliases (5.12), type parameters and plugin handle types (5.9), and a plugin's enums, which install refuses otherwise. A type's name MUST start with a capital and hold a small letter, or be `Ada_Case` without one, as `T` is, so that it tells a type from a constant and asks no more. `Repo`, `My_Struct`, `Http_Request`, `HttpRequest`, `Http_request`, `HTTP_request`, `HTTPRequest`, `In_Review`. A name in capitals only, `HTTP_REQUEST`, and one that starts with a small letter are errors whose hint names the rule and gives the name's `Ada_Case` spelling. `Ada_Case` stays how the docs and std write their types. A plugin's enum members and words stay `Ada_Case`. The eight global built-in types, `int`, `float`, `bool`, `str`, `duration`, `list`, `map` and `result`, are written in small letters (5.1).
  - **A name cased as a type loads as written** (22.154, amending 22.92 and 22.147): `DeployTarget`, `HttpRequest`, `InReview`, `Http_request` and `HTTPRequest` mean the same as any type's name, are written as declared at every use and are no finding at all. The `pascal-case` lint rule is gone.
  - **Constants are `UPPER_SNAKE`**: every `name :: value`, top-level or local (4.4), that is not a definition, proc, struct, enum or type alias. `REPO`, `GIT_WRITES`, `SITES`.
  - **Everything else declared is `lower_snake`**: procs and definitions (local ones included), proc and slot parameters, locals, loop variables, struct fields, package names and plugin `as` names.
  - **Not checked**: map keys, which are data; kinds; and the names a plugin declares for its kinds, actions, withables and fields.
- A case splits a name into words at each `_` and where its case changes: `myRepo` is `my` `Repo`, `HTTPRequest` is `HTTP` `Request`, and `SHA256SUM` and `v2` are one word each. `lower_snake` writes every word in lower case, `UPPER_SNAKE` in upper case, and `Ada_Case` capitalises each, all joined by one `_`, so a leading, trailing or doubled `_` is out of case. The hint is the name converted so: `myRepo` to `my_repo`, `MyStruct` to `My_Struct`, `sites` to `SITES`, a struct `repo_info` to `Repo_Info`.

```
daemon.afk:5:1: error: constant "sites" is not UPPER_SNAKE
sites :: { blog: "/srv/blog" }
^^^^^
  hint: rename it to "SITES"
```

### 2.5 Reserved words

| Group | Words |
| --- | --- |
| Keywords | `package` `import` `proc` `if` `else` `match` `for` `in` `return` `break` `continue` `with` `parallel` `struct` `enum` `true` `false` `nil` `self` `mut` `ask` `test` |
| Definition kinds | `agent` `sandbox` `queue` `service` |
| Prelude | `sh` `exec` `sandbox` `len` `int` `float` `fail` `inspect` |

None of these may be declared as a constant, definition, plugin leaf or `import … as` name, or name a package directory (3.1). A keyword or a definition kind may not name a parameter or a local either, while a prelude word may, which shadows the prelude function in its scope (3.5). `sandbox` and `queue` deliberately serve several roles (22.4). `agent` heads a constant agent's block, `agent(claude) { … }` (9.1), and still names a package's member after a dot, as `claude.agent(…)` does. `match` starts a match only where a statement or a value starts and the value it matches follows (7.12), so it still keys a setting, as fswatch's `match` does (13.5), and names a member after a dot, as `re.match` does (14.14). `mut` stands before the name it marks where that name is declared (7.2): a local, a name an arm of a `match` binds (7.12) or a parameter (8.1). A name is immutable unless it is declared `mut`. `mut` also stands before a call's argument, which passes that variable to a `mut` parameter (6.6). A `mut` anywhere else, before a `::` declaration, a loop variable, a struct field or `_`, or before an assignment or an expression statement, is a load error, `` `mut` marks only a local, an arm's binding or a parameter ``, whose hint says what to write without it. `ask` stands only before a call to an agent or a session, `r := ask critic(p)` (9.3), and it may be declared as none of the names above, so a proc, a local or a parameter named `ask` is a load error whose hint says `` `ask` is a reserved word; pick another name ``; after a dot it is a member, as `x.ask` is. A call to an agent or a session without it is a load error, and `ask` before anything else is one too (9.3). `test` starts a test block (3.8) only at the top level and only before a string literal, `test "rejects a full stop" { … }`, so it still names a member after a dot, as `x.test` does, a key, as `{ test: 1 }` does, and a call's argument, `f(test=1)`, while it may be declared as none of the names above: `test :: proc() { … }` is the error `"test" is a reserved word and cannot be a name`.

Nothing else is reserved. The std packages are imported (3.4): `afkd`, `fs`, `git`, `env`, `time`, `json`, `io`, `os`, `re`, `math`, `csv`, `net`, `path`, `str`, `rnd`, `fn`, `list`, `bool`, `claude`, `codex`, `fswatch`, `webhook` and the schedule kinds are bound only in a file that imports their package, and are free names anywhere else, for a package, a constant or a local. `int` and `float` stay the prelude's reserved words, and also name the std packages `std:int` and `std:float`, which bind them before a `.` (14.9). `daemon { … }` is the settings block (17.1) wherever it stands, read by the word and the brace after it. The type words are not reserved either: `str`, `int` and the rest are read as types where a type is written (5.1), so the type `str` and the package `str` never meet, nor do the type and the package `bool`, or the type `list` and the package `list`, and `string` is a plain name, as `list`, `map` and `result` are.

### 2.6 Literals

**Integers.** Decimal digits, `_` allowed between digits: `3`, `1_000`. Negative values use unary `-`. No hex.

**Floats.** Digits, a `.`, digits: `0.5`, `3.0`, `1_250.50`. `_` goes between two digits on either side of the point, as for integers: `1_000.0`, but not `1_.0`, `1._5` or `1.0_`. A digit is required on both sides: `.5` and `1.` are errors (write `0.5`, `1.0`). There is no exponent form and no hex. A float is a 64-bit IEEE double that is never NaN or infinite (6.2). A duration's numbers are whole: `1.5s` is an error (write `1500ms` or `1s500ms`).

**Durations.** One or more parts, each an integer and a unit, with nothing between them. The units are `d` (24 hours), `h`, `m`, `s` and `ms`, written largest first and each at most once: `500ms`, `4h`, `7d`, `1h30m`, `2d12h`, `1s500ms`. A part may exceed the next unit up (`90m`, `1h90m`), and `afkd fmt` leaves a literal as written. A duration is its parts added up, so `1h30m == 90m` and `7d == 168h`. A duration is a whole number of milliseconds in 64 bits, so the longest literal is `106751991167d7h12m55s807ms`; a longer one is an error whose hint is `the duration is too large`. Out of order (`30m1h`), repeated (`1h2h`) or with a blank inside (`1h 30m`) is an error whose hint writes the canonical spelling, each unit once with its numbers summed: `1h30m`, `3h`, `1h30m`. Everything that takes a duration takes these: settings, call arguments, jitter ranges (`every 4m30s~7m`), arithmetic and comparisons.

**Jitter ranges.** `lo~hi`, both durations, `lo < hi`: `every 1m~3m`. Spaces around the `~` are allowed, and `afkd fmt` drops them. Valid only where the schema allows a jittered duration: interval's and a tracker's `every`. Each read picks uniformly in the range. `2m~2m` and `3m~2m` are errors. A `~` before a parameter name in a signature is the named-only marker (8.1), and a call passes that argument without it, `timeout=5m` (6.6); the two never meet, since a range is only ever a setting's value. A stray `~` is `` unexpected `~` ``, whose hint names both uses. The language before 1 wrote `2m..3m`, and an earlier draft `lo to hi`; both are errors, `lo to hi` with a hint that writes `lo~hi`.

**Booleans.** `true` and `false` only. The `yes`, `no`, `on`, `off`, `1`, `0` of the language before 1 are errors with a did-you-mean.

**Nil.** `nil` is the value of a `T?` that holds nothing (5.7). It is written only where a `T?` is expected: an argument, a return, a struct field, an `=` to a `T?` place, an item of a list of `T?`, the other side of `==` or `!=`, or a parameter default. Other languages' `null`, `None` and `undefined` are unknown names whose hint names `nil`.

**Strings.** `"..."` on one line. Escapes: `\"` `\\` `\n` `\t`. Any other backslash sequence is an error.

**Multi-line strings.** A run of N backticks opens a multi-line string and MUST be followed by a newline. The string ends at the next line whose only content is a run of exactly N backticks. Any other run of backticks inside is content: text with single backticks uses a double fence, and a ```` ``` ```` code fence is also content inside a double fence. There are no escapes.

- The newline after the opener and the newline before the closer are dropped.
- The closing fence's indentation is stripped from every line; a non-blank line indented less than the closing fence is an error.
- `#{x}` interpolates; `##{` gives a literal `#{`.
- Backtick strings are multi-line only: a backtick string opened and closed on one line is an error, use `"..."`. `"..."` is the only single-line form.

````
TASK_PROMPT :: `
  Implement task/README.md, try #{attempt}.
  Keep changes minimal.
  `

DISCUSS_PROMPT :: ``
  Say "looks good" when done. Start with `## Problem`.
  ```
  refactor(tui): rip out the sparkline
  ```
  ``
````

**Interpolation.** `#{expr}` inside a string or backtick string inserts the value of any expression of type `str`, `int`, `float`, `duration`, `bool` or `time.Time`. A float is written as the shortest decimal that reads back as the same value, never with an exponent and always with a `.`: `2.0`, `0.92`, `1250.5`. A duration is written in at most its two largest units, the second left out when it is zero: days and hours from a day up (`d`, a day being 24 hours), hours and minutes from an hour, minutes and seconds from a minute, whole seconds from a second, and whole milliseconds below that. It is rounded half up to the smaller unit it shows, and a value that rounds up into the next band is written by that band's rule: 59.5 seconds is `1m`, 23 hours 59 minutes 30 seconds is `1d`. A measured time, such as a result's `duration`, is first rounded half up to the millisecond, so 999.6 milliseconds is `1s`. A negative duration is its size's text after a `-`, as in `-1m30s`, and zero is `0ms`. The text reads back as a duration literal of the rounded value (Durations, above). A `time.Time` (14.8) is written as RFC 3339 in the daemon's local time zone with whole seconds, `2026-10-09T15:16:00+02:00`, its offset always numeric: `+00:00` in UTC. Interpolating a list, map, agent, result, struct (5.8) or handle (5.9) is an error. A string made of nothing but one `#{x}` is legal for every type that interpolates: with an `int`, `float`, `duration`, `bool`, `time.Time` or enum (5.2) it is the way to convert to a string, and with a `str` it is that string, redundant beside a bare `x` but not an error (22.32). `##{` produces a literal `#{`. `$NAME` is never touched by afkd; it reaches the shell or the agent verbatim. In ordinary strings, including the argument of `sh(...)`, interpolation inserts the text as is; only on a `$` line is the same text shell-quoted (7.11).

```
"#{HOME}/.cargo/"
"try #{attempt + 1} of #{tries}"
"git log HEAD@{1}"                 // no escape needed: @{ is plain text
"literal ##{x}"                     // produces: literal #{x}
"rm -f $AFKD_SCRATCH_DIR/plan.md"   // the shell expands this
```

| duration | `#{d}` writes |
|---|---|
| 1 day 14 hours 22 minutes | `1d14h` |
| 2 days 0 hours 5 minutes | `2d` |
| 3 hours 5 minutes 40 seconds | `3h6m` |
| 1 hour 59 minutes 31 seconds | `2h` |
| 1 minute 30.9 seconds | `1m31s` |
| 59.6 seconds | `1m` |
| 30.4 seconds | `30s` |
| 999.6 milliseconds | `1s` |
| 150 milliseconds | `150ms` |
| zero | `0ms` |

**Enum values.** A `.` directly followed by a name, where an operand starts, is an enum value: `Staging`. It belongs to the enum its context expects (5.2), so it is written where the type is known; elsewhere the value is written in full, `Target.Staging`. No space may separate the `.` from the name.

**Lists.** `[ a, b, c ]`. Commas are required between items. A list on one line MUST NOT have a trailing comma; a list spanning lines MUST end every item, the last included, with a comma. `[ ]` is the empty list. Items of one list share one type. A settings line writes a list without its brackets, `paths "docs", "README.md"` (4.3); code and constants always write them.

**Maps.** `{ key: value, key: value }`. Commas required, with the same trailing-comma rule as lists. Keys are literal: a bare identifier key is the string of its spelling and is never looked up. A key that is not an identifier is quoted: `{ "web-ui": 1 }`. Quoting an identifier key (`{ "blog": 1 }`) is allowed; `afkd fmt` writes it unquoted. Values share one type. `{ }` is the empty map.

## 3. Program structure

A config is a tree of packages rooted at one entry file. A package is a directory, its name is its path from the config root, and every name resolves at load. Packages are loaded by `import`, which names a package by its path from the config root.

```
~/.config/afkd/
  daemon.afk           // package main: the entry file's directory
  shared/queues.afk    // package shared
  selfdev/selfdev.afk  // package selfdev
  clients/acme/x.afk   // package clients/acme
```

### 3.1 Packages

- A package is one directory. Its files are the `.afk` files directly in it; each subdirectory is a package of its own.
- A package's name is its path from the config root as its import writes it: `clients/acme/` is package `clients/acme`, and `shared/` is package `shared` (22.158). Every segment of the path MUST be a `lower_snake` identifier (2.4) and not a reserved word (2.5), so a name is a valid branch name and holds no `.`; a directory with a segment that is not is an error at the import that names it, naming that segment and saying to rename the directory.
- No file names its package; a `package` line is an error (2.1). The directory does, so a file cannot drift from its folder, and a stray copy in another directory is only ever loaded by an import of that directory.
- All top-level names of a package are visible to every file of that package and to every importer. There is no private visibility, except a `main` proc of package main, which is local to its file (3.7).

### 3.2 The entry file and `package main`

- `afkd [PATH]` loads the entry file at `PATH`, default `~/.config/afkd/daemon.afk` (or under `$AFKD_HOME` / `$XDG_CONFIG_HOME`, as today). An entry file run by hand that declares a `main` proc is a script instead, loaded alone and run once (3.7).
- The entry file is `daemon.afk`, named for the daemon it configures. No other file name is special: a `main.afk` beside it is one more file of package main.
- The entry file's directory is the **config root**, and it is package `main`, whatever the directory is called. Every other `.afk` file directly in it is package main too.
- `main` cannot be imported, and no other directory is package main.
- The first run seeds a commented `daemon.afk` when there is none, and never overwrites one.

### 3.3 What loads

Only the config root's own files and the directories imports reach are read. afkd never walks the tree, so a directory nothing imports, broken files and all, never affects a load. Within a directory that is read:

- only files ending in `.afk` are package files, but for those ending in `_test.afk`, which are test files (3.8)
- anything whose name starts with `.` is skipped
- symlinks are followed, to a file or to a directory

Every load but `afkd test`'s skips the test files and drops the test blocks of the files it reads: the daemon's, `afkd validate`'s, `afkd reload`'s and the site's checker. A test adds nothing to the program, its call graph or its bounds, and a test file that does not load never breaks a configuration. `afkd test` runs the tests, and `afkd lint` reads them as it reads any file, and runs none (3.8).

Identities are `pkg.name` (3.6) and a package is named by its whole path, so `a/util` and `b/util` are two packages, `a/util.x` and `b/util.x`, and both load. Two packages clash only when their names are the same: a conf pack's package (16.6), named by its leaf, and a directory directly under the config root of that name, or two conf packs that share a leaf. The package loaded first keeps its name; imports are followed depth first, in file and source order, so the blame is the same on every load. A service of package main named like the first segment of a loaded package's path (`harbor` beside `harbor/webapp`) is an error at that package's first import, since both would keep their runs under `runs/harbor/`.

### 3.4 `import`

```
import "afkd"           // the std package afkd: the runtime's types and the daemon's calls
import "std:fs"         // the std package fs, of the std collection
import "svc:daily"      // the service kind daily, of the svc collection
import "ai:claude"      // the agent kind claude, of the ai collection
import "shared"         // the package in shared/
import "clients/acme"   // the package in clients/acme/, named clients/acme, bound as acme
import "@afkd/trello"   // an installed plugin
```

- `import "<path>"` names a package directory by its `/`-separated path from the config root, whichever file imports it: moving a file never changes its imports. The package is named by the whole path, and the import binds the path's last segment in its file, so `import "clients/acme"` binds `acme`; two imports of one file whose last segments are the same, `harbor/webapp` and `wharf/webapp`, take `as` on one of them (22.158).
- An import path is relative to the root and plain: an absolute path, a `..` or `.` segment, an empty segment, a trailing `/`, an empty path, or a first segment `plugins` is an error. A path to a directory that does not exist, or holds no `.afk` file directly, is an error listing the importable directories directly under the root, with a did-you-mean.
- `import "@scope/name"` imports an installed plugin (16.1), conf packs included (16.6). The leading `@` always means plugin; packages never start with `@`.
- `import "afkd"` imports afkd's own **std package**, the runtime's, in no collection, `import "std:<package>"` one of its `std` collection, the library, `import "svc:<kind>"` one of its `svc` collection, the compiled-in service kinds, and `import "ai:<kind>"` one of its `ai` collection, the compiled-in agent kinds (below). A path that is `afkd` or holds a `:` is always a std import, never a directory: a config directory directly under the root named `afkd` is never read as a package, and one that holds a `.afk` file is a load error at its first file, `afkd/ is not read, since "afkd" is the runtime's package`, whose hint says to rename it, so its services do not vanish without a word; a nested `lib/afkd` (binding `afkd`) still can be imported. `core`, which names no package but whose import the loader reads as `afkd`'s, is a std import too.
- Imports come before any other declaration. Each file lists its own imports; an import in one file does not make a package or plugin visible in its siblings.
- Importing a package loads it, services included, even when no name from it is referenced.
- `as` renames any import, package, plugin or std, whether or not anything clashes: `import "clients/acme" as acme_client` gives `acme_client.deploy`, and `import "@afkd/trello" as board` gives `service(board)`, `board.Card` and `board.move_to(…)`. In that file the import binds only the `as` name, not its default (the path's last segment, the plugin's leaf, the std package's name). The rename is per file: a sibling importing the same package without `as` reaches it under its default. A package's identity stays its whole path (3.6), whatever a file imports it as: `import "wharf/webapp" as wharf_webapp` is still `wharf/webapp.build_service`. `as` does not lift the one-name rule of 3.3. The `as` name is `lower_snake` (2.4) and not a reserved word (2.5). An `as` equal to the default name (`import "shared" as shared`) renames nothing, and is a warning, `afkd lint`'s `redundant-as` (18.3).
- Import cycles are an error naming the chain. Importing `main` is an error.
- A package loads at most 64 imports away from `daemon.afk`'s package; an import past that is an error naming the chain. The depth is that of the first path the loader follows to a package, depth first and in source order.

**Std imports.** Everything the language provides outside its keywords and the prelude (14.1) comes from the runtime's own package, `afkd`, and the `std`, `svc` and `ai` collections, imported per file like any package. No namespace is reserved:

| Import | Binds | Gives |
| --- | --- | --- |
| `import "afkd"` | `afkd` | `afkd.Run`, `afkd.Outcome`, `afkd.Scope`, `afkd.Service`, `afkd.Sandbox`, `afkd.Queue`, `afkd.Daemon`, `afkd.Process_Result`, `afkd.Process_Error`, `afkd.Error`, `afkd.Daemon_Error` (5.4, 5.10), and `afkd.start`, `stop`, `restart`, `run`, `reload`, `quit`, `is_stopping`, `get_capacity`, `set_capacity`, `reset_capacity`, `connect` (14.3, 14.4) |
| `import "std:fs"` | `fs` | `fs.read_file`, `fs.write_file`, `fs.is_file`, `fs.is_dir`, `fs.exists`, `fs.make_dir`, `fs.remove_file`, `fs.remove_dir`, `fs.list_dir`, `fs.glob`, `fs.copy`, `fs.move`, `fs.append_file`, `fs.stat`, `fs.sha256`, `fs.symlink`, `fs.temp_dir`, `fs.lock`, `fs.Stat`, `fs.Error` (14.2, 14.13) |
| `import "std:git"` | `git` | `git.fetch`, `git.is_merged`, `git.worktree`, `git.rev_parse`, `git.current_branch`, `git.is_clean`, `git.changed_files`, `git.checkout`, `git.reset`, `git.rebase`, `git.add`, `git.commit`, `git.push`, `git.clone`, `git.Error` (14.5) |
| `import "std:env"` | `env` | `env.get`, `env.vars` (14.6) |
| `import "std:time"` | `time` | `time.sleep`, `time.now`, `time.since`, `time.to_unix`, `time.from_unix`, `time.today`, `time.add`, `time.weekday`, `time.format`, `time.parse`, `time.Time`, `time.Weekday`, `time.Error` (14.8) |
| `import "std:int"` | `int` | `int.from_str`, `int.to_str`, `int.Error` (14.9) |
| `import "std:float"` | `float` | `float.from_str`, `float.to_str`, `float.Error` (14.9) |
| `import "std:bool"` | `bool` | `bool.from_str`, `bool.to_str`, `bool.parse_str`, `bool.Error` (14.9) |
| `import "std:json"` | `json` | `json.decode`, `json.encode`, `json.Error` (14.10) |
| `import "std:io"` | `io` | `io.read_line`, `io.print`, `io.println`, `io.eprintln` (14.11) |
| `import "std:os"` | `os` | `os.platform`, `os.hostname`, `os.which` (14.12) |
| `import "std:re"` | `re` | `re.match`, `re.find_all`, `re.replace`, `re.Error` (14.14) |
| `import "std:math"` | `math` | `math.round`, `math.floor`, `math.ceil`, `math.abs`, `math.pow`, `math.min`, `math.max`, `math.sum` (14.15) |
| `import "std:csv"` | `csv` | `csv.decode`, `csv.decode_rows`, `csv.encode`, `csv.Error` (14.16) |
| `import "std:net"` | `net` | `net.http_get`, `net.http_post`, `net.http_request`, `net.Http_Response`, `net.Http_Error` (14.17) |
| `import "std:path"` | `path` | `path.join`, `path.base`, `path.dir`, `path.ext`, `path.abs`, `path.home` (14.18) |
| `import "std:str"` | `str` | `str.split`, `str.join`, `str.lines`, `str.trim`, `str.replace`, `str.contains`, `str.starts_with`, `str.ends_with`, `str.lower`, `str.upper`, `str.slice`, `str.sha256` (14.19, 14.13) |
| `import "std:rnd"` | `rnd` | `rnd.int`, `rnd.float`, `rnd.uuid_v4` (14.20) |
| `import "std:fn"` | `fn` | `fn.compose`, `fn.partial` (14.21) |
| `import "std:list"` | `list` | `list.push`, `list.concat`, `list.contains`, `list.sort`, `list.reverse`, `list.unique`, `list.slice`, `list.map`, `list.filter`, `list.any`, `list.all`, `list.find`, `list.sort_by` (14.22) |
| `import "std:map"` | `map` | `map.keys`, `map.values`, `map.has_key`, `map.delete` (14.22) |
| `import "std:result"` | `result` | `result.is_ok`, `result.is_err` (14.23) |
| `import "svc:interval"` | `interval` | the service kind `interval` (13.1) |
| `import "svc:daily"` | `daily` | the service kind `daily` (13.2) |
| `import "svc:hourly"` | `hourly` | the service kind `hourly` (13.3) |
| `import "svc:monthly"` | `monthly` | the service kind `monthly` (13.4) |
| `import "svc:manual"` | `manual` | the service kind `manual` (13.7) |
| `import "svc:fswatch"` | `fswatch` | the service kind `fswatch` (13.5) |
| `import "svc:webhook"` | `webhook` | the service kind `webhook`, and `webhook.Request` (13.6) |
| `import "ai:claude"` | `claude` | the agent kind `claude`, `claude.Agent`, `claude.Session`, `claude.Error` and `claude.session` (9.2, 9.3, 9.5) |
| `import "ai:codex"` | `codex` | the agent kind `codex`, `codex.Agent`, `codex.Session`, `codex.Error` and `codex.session` (9.2, 9.3, 9.5) |

- A std import binds its name in that file only. `as` renames it on any std import, whether or not anything clashes: `import "std:fs" as std_fs` gives `std_fs.read_file` and `std_fs.Error`, `import "svc:interval" as every` gives `service(every)`, `import "svc:webhook" as hook` gives `service(hook)` and `hook.Request`, and `import "ai:claude" as claude_agent` gives `claude_agent.agent(…)`, `claude_agent.Agent`, `claude_agent.Error`, `claude_agent.Effort` and `claude_agent.session`. The `as` name is `lower_snake`.
- One name, one import per file: the name an import binds (its `as` name, else its default) MUST NOT be another import's in that file. A std import's name equal to a package or a plugin the file imports, or to another std import's, is an error at the std import, and renaming either import with `as` fixes it; the hint offers both, `std_fs` for a `std` package, `std_daily` for a `svc` one, `claude_agent` for an `ai` one and `<name>_pkg` for a package. So a config package named `claude` is fine, and a file importing both it and `ai:claude` writes `import "ai:claude" as claude_agent` or `import "claude" as claude_pkg`. Two package imports binding one name, which only `as` can make, are an error at the later one. A top-level name of the package equal to it is the clash of 3.5, and a local reusing it is shadowing (7.2).
- An unknown collection (`import "acme:x"`, and `import "core:x"` and `import "vendor:x"` with the collection hint for an `x` none of the paths below names) or package (`import "std:filesystem"`, `import "svc:dialy"`, `import "ai:gemini"`, with a did-you-mean and a note listing the collection's packages) is an error at the import, and so is a std package imported twice in one file. An unknown package whose name and a `_` begin the calls of exactly one package of its collection is hinted at that package instead of a near path, with its import and those calls: `import "std:remove"` hints `write import "std:fs" for fs.remove_file and fs.remove_dir`. Where they begin calls of more than one package, the did-you-mean and the note stand alone.
- `vendor` names no collection: `import "vendor:claude"` and `import "vendor:codex"` are a load error at the import, `unknown collection "vendor"`, whose hint writes the `ai` import in its place, `as` and all. The import still binds the kind's package, so nothing more in the file is reported about it.
- `core` names no collection (22.64): `import "core"` and `import "core:daemon"`, with or without `as`, are each a load error at the whole import, `unknown collection "core"`, whose hint writes `import "afkd"` in its place, `as` and all (`write import "afkd" as rt`). The import binds the `afkd` package under the name its hint writes, so the file's other recognised misspellings report their own fixes in the same pass, and a file with both imports also gets `"afkd" is imported twice in this file`. `daemon` names nothing: `daemon.reload()`, and so for every daemon call, is an unknown name whose hint writes `afkd.reload()`, under the file's name for `afkd`.
- The library is the `std` collection (22.63): `import "core:fs"`, and so for each of its twenty-one packages, with or without `as`, is a load error at the whole import, `unknown collection "core"`, whose hint writes the `std` import in its place, `as` and all (`write import "std:fs" as files`). The import still binds the package, so nothing more in the file is reported about it.
- `import "core:schedule"`, with or without `as`, is an error at the whole import, `unknown collection "core"`: each schedule kind is a package of its own (22.29). Its hint is the text to write in its place, the imports of the schedule kinds the file's services write bare and the file does not import, in the table's order and joined with `; ` (`write import "svc:daily"; import "svc:manual"`), or `delete this import` when there are none. That file's bare schedule kinds resolve as if imported, with no further diagnostic.
- `import "core:<kind>"` for any of the seven service kinds, with or without `as`, is an error at the whole import, `unknown collection "core"`: the service kinds are the `svc` collection (22.40). Its hint is the import to write in its place, `as` and all (`write import "svc:daily"`, `write import "svc:daily" as clock`). The import still binds the kind's package, so that file's `service(<kind>)` resolves with no further diagnostic.
- Built in, with no import: the keywords and the prelude, `sh`, `exec`, `len`, `int`, `float`, `sandbox(…)` and `queue(…)`. A value of an `afkd` type obtained without the import (a slot's `run`, `sh`'s result) is usable; only naming the type needs `import "afkd"`.
- The settings-only files (16.4) take no imports, and read `env.get(…)` without one (14.6).
- **Missing imports.** A std name a file uses without its import is a load error, once per file and missing import, at the first use, whose hint writes the import to add; `claude.agent(…)` and `codex.agent(…)` without their `ai` import are such names. The recognised misspellings are errors the same way, each the unknown type it is, once per file, whose hint writes the name to use and any import it needs: `core.Run` and its siblings write `afkd.Run`, and the bare `Process_Result` writes `afkd.Process_Result`. Every such error notes "a name from a std collection needs its import in each file that uses it". The name still resolves to what it names, so nothing else is reported for it. Any other `core.<Type>`, `core.Agent` and `core.Reply` among them, is an unknown type, and so is an `afkd.<Type>` the package does not declare, such as `afkd.Webhook_Request`. A file that imports the package under another name has no fallback: beside `import "std:fs" as std_fs`, `fs` is unknown, and beside `import "ai:claude" as claude_agent`, `claude.agent(…)` is an unknown kind (22.11, 22.12, 22.30, 22.64).

### 3.5 Name resolution

An unqualified name resolves, first hit wins:

1. locals and parameters of the enclosing proc or code slot
2. local definitions (4.4) of the enclosing blocks, innermost first
3. top-level names of the current package
4. the prelude: `sh`, `sandbox`, `queue`, `len`, `int`, `float`

A local or a parameter MUST NOT reuse a name from levels 1–2 in an enclosing block of its proc or slot (7.2). It may take a top-level name of the package (level 3), a name the file imports, or a prelude name (level 4), and shadows it in its scope: there the name means the local, as a value, a callee and the root of a dotted name, while a type still reads the package or the import. `afkd lint` warns at each read of the shadowed name in the same top-level proc or slot, its local procs included (`shadowed-name`, 18.3). A local definition reuses no name of levels 1–3 and no import, nor a prelude name (4.4).

A dotted name `a.b` resolves by its first segment: a local or parameter (field access), a local definition in scope, a top-level name of the current package, a package imported in this file under its path's last segment or `as` name, a plugin imported in this file under its leaf or `as` name, or a std package imported in this file under its name. A first segment matching none of these is an error. Within one file these names never clash: an imported package, an imported plugin and a std import sharing a name is an error (3.4). A name none of these binds that is a std package's default name (`afkd`, `fs`, `git`, `env`, `time`, `int`, `float`, `bool`, `json`, `io`, `os`, `re`, `math`, `csv`, `net`, `path`, `str`, `rnd`, `fn`, `list`, `map`, `interval`, `daily`, `hourly`, `monthly`, `manual`, `fswatch`, `webhook`, `claude`, `codex`) still resolves to that package, as an error whose hint writes its import (3.4), as long as the file does not import it under another name; the prelude comes after. `int` and `float` are the prelude's but as a dotted name's first segment, where they are the package, imported or not, unless a local of that name is in scope (14.9): a bare `int(x)` converts in any file.

### 3.6 Qualified identity

Every definition has a qualified identity: `<package>.<name>`, with `<package>` its whole path from the config root (a conf pack's leaf, 16.6), or plain `<name>` in package main. No segment of a path holds a `.` (3.1), so an identity splits at its last `.` into its package and its name. A file's `main` of package main is `main~<stem>`, with every char of the file's stem other than a letter, a digit, `_` or `-` written as `~` and two hex digits per byte, so it holds no `.` and the rule holds for it too.

| Use | Form | Example |
| --- | --- | --- |
| Reference from another package | `pkg.name`, under the importing file's name for the package | `shared.develop`, `webapp.build_service` |
| CLI and `afkd top` | `pkg.name` | `afkd start selfdev.develop`, `afkd start harbor/webapp.build_service` |
| Dashboard group | the package's name, its whole path; `main` renders top-level | group `selfdev`, group `harbor/webapp` |
| Run directory and worktree branch | `pkg.name`, verbatim | `runs/selfdev.develop/`, `afkd/run/selfdev.develop/<token>`, `runs/harbor/webapp.build_service/`, `afkd/run/harbor/webapp.build_service/<token>` |

One spelling everywhere: the identity is also the run directory name and the worktree branch segment, exactly as written, so a package path nests both, and `afkd runs` lists each nested service by its identity. On a daemon that runs several configurations a name is declared under its configuration, `develop/harbor/webapp.build_service`, which the daemon keeps beside the name and never reads back out of it: the `/` of a package path is no configuration's. Case-only duplicates are already an error (2.4), so identities stay distinct on case-insensitive filesystems. The language before 1 stored `Afkd::Develop` as `afkd__develop`; afkd renames none of those run directories and branches, so a service's history starts empty unless they are renamed by hand (20.4).

### 3.7 Scripts

A script is a `.afk` file run once in the terminal, with no daemon and no config tree: the same language, agents and std library, kept anywhere and run with arguments.

```
#!/usr/bin/env afkd
import "std:git"
import "ai:claude"
import "@afkd/trello"

reviewer :: agent(claude) {
  model "opus"
}

main :: proc(args: list[str]) {
  if len(args) == 0 { fail("usage: do_something.afk <branch>") }
  // Run the review on the host, with no jail.
  jailed unconfined {
    with git.worktree(args[0] ?? "HEAD") {
      match ask reviewer("Review this branch and summarise the risks.") {
        .ok(review) => $ echo #{review} > "$AFKD_SCRATCH_DIR/review.md"
        .err(e) => fail("reviewer: #{e.message}")
      }
    }
  }
}
```

```
$ afkd ~/Desktop/do_something.afk feature/x      # or ./do_something.afk feature/x
```

- **What a script is.** An entry file run by hand whose own top-level declarations hold a `main` proc. `afkd FILE [ARGS...]` runs it once in the foreground, and so does executing the file through its `#!/usr/bin/env afkd` line (2.1). A file with services and no `main` is a daemon config. A file with both is a script by hand, each service skipped with nothing printed, which `afkd lint` reports as its `skipped-service` finding `<name> is a service and is skipped when the file runs as a script` at the service's name, and a daemon config loaded by the daemon, `afkd validate` or `afkd reload`, the entry `daemon.afk` included, where `main` is a proc nobody calls and nothing is reported. By hand, code outside the services that names one is the error `a script cannot name the service <name>, which it skips`, since the script skips it. A service's own errors are reported either way. `afkd --install FILE` copies such a file into the config folder, validates the config with it there, reloads a running daemon and starts its services; it copies nothing when the config does not validate with it or a file of that name is there. In package main each file's `main` proc is local to its file, so any number of such files may be installed side by side, and naming another file's `main` is an error.
- **Loaded alone.** The script is the only file of its package main: nothing else in its directory is read, so another `.afk` file or a `plugins/` directory beside it never affects it. It imports std packages and installed plugins as usual. Importing a package (3.4) or a conf pack (16.6) is an error: a script is a single file.
- **What it declares.** Constants, structs, enums, type aliases, procs, agents and sandboxes. A queue or a `daemon` block is an error; a service is skipped, as above.
- **`main`.** `main :: proc(args: list[str])`, or `main :: proc()` when it reads no arguments. The parameter name is free. `main` takes no run: an `afkd.Run` parameter is the error `a script's main takes no run`, with the note `the run's scratch directory is $AFKD_SCRATCH_DIR in a $ line` and a hint writing the form without it. Any other signature, a default, a `~` or a return type included, is the error `a script's main takes () or (args: list[str])`, whose hint writes the nearer of the two. `args` is every word after the file's path, verbatim, flags included. A script whose `main` takes nothing refuses words after its path: it exits 1 before its first statement with `afkd: <file> takes no arguments, given <n>`.
- **The run.** Each invocation is one run with a fresh run id, minted as an `interval` run's, and a scratch dir `<temp>/afkd/scripts/<file stem>/<run id>`. `$AFKD_SCRATCH_DIR` names it for commands and agents as in a service run (19.4). The current directory is the one afkd was started in: relative paths, `git.worktree`'s repository and the `.afkd/skills` root all start there (19.3). The scratch dir is removed when `main` returns; when the run fails it is kept, and its path printed on stderr.
- **Output.** `$` lines and `sh` write to the terminal untagged, stdout to stdout and stderr to stderr, as from a shell. `io.print` and `io.println` write to stdout and `io.eprintln` to stderr (14.11); once stdout is closed, as when the script is piped into `head`, the next print ends the script with exit code 0. So stdout holds only what the script prints, and afkd writes on stderr only what went wrong: each failed step with the lines above it, the run's `main`, the procs it ran in and the step, then its `✗ <step> failed: <why>` line, or an agent's end line, `<agent>  failed after <time>: <why>`, an agent's own stderr when it did not finish, and the error a failed run ends with, which the run's own failure leaves out of the tree, so it is told once. `-v` or `--verbose` before the path adds the narration, every step as a line indented under the proc it ran in, an agent's words and tool calls beneath its line and its end line, with no time and no label on a terminal; `--log-format json` before it writes each of afkd's lines as a JSON record, `service` the script's name and the line, indentation and all, its `message`, the closing `afkd:` lines aside. Any other word before the path is the daemon route's, which refuses a script with exit 2.
- **Exit codes.** `main` returning is 0. `fail(…)`, or any fault of the run, prints the reason on stderr and is 1. A load error prints `afkd validate`'s card, all of it on stderr, its verdict line too, and is 1, and so are words given to a `main` that takes nothing.
- **Interrupting.** SIGINT or SIGTERM (Ctrl-C) stops the script: the running step's process groups are signalled (SIGTERM, then SIGKILL after 10s, or at once on a second interrupt), the run stops where it is (the signalled step fails, or the next statement faults `stopped`), and every open `with` scope tears down innermost first. The exit code is 130 and the scratch dir is kept. SIGHUP keeps its default, so closing the terminal ends the script.
- **Confinement.** None, unless the script opens `with sandbox(…)` (10.2); the scratch dir is bound there as everywhere.
- **Daemon calls.** Every `afkd` call that takes a `daemon` and is given none asks the local daemon over the control socket the CLI verbs use, and sends what they send. A script names a service or a lane by a string, `afkd.stop("lunchbox.develop")`, which no load checks: the daemon judges it when the call runs. By hand, code outside a script's services cannot name one as a value. `afkd.reload()` returns `.ok()` once the daemon applied the reload, and `afkd.quit()` once the daemon began its quit, which drains it as a SIGTERM does (12.3). Each returns what the same call returns in a daemon config (14.3, 14.4), and `.err` of an `afkd.Daemon_Error` for what only a script meets, its `message` starting `afkd.<call>: ` and naming the socket, and its `service` the name a service call was given: no daemon running, no service or lane by that name, a wait its `timeout` ended, a daemon that did not answer or closed the connection, and a quitting daemon's refusal. As everywhere, no call fails the run by itself; the script decides. `afkd.is_stopping()` asks no daemon: it reads the script's own run, which nothing drains, so it is `false` until Ctrl-C ends the run at its next statement (14.4).
- **Input.** `io.read_line` (14.11) reads a line the user types, or one piped in, after showing its prompt on stderr. In a service run, which has no user, it is `nil`.

### 3.8 Tests

A configuration's procs, a commit-message check or a pacer's arithmetic, are tested where they are written, and `afkd test` runs the tests.

```afk
import "std:str"

check_conventional_commit :: proc(message: str) -> bool {
  message |> str.contains(": ") && !(message |> str.ends_with("."))
}

test "rejects a full stop" {
  if check_conventional_commit("fix: tidy up.") {
    fail("a full stop ends the subject")
  }
}
```

- **The block.** `test "<name>" { … }` at the top level of a `.afk` file declares a test. The name is a plain string, with no interpolation, and two tests of one package with the same name are a load error at the second, `two tests of package <pkg> are named "<name>"`, whose note names the first. `test` is reserved (2.5), read by its spelling only at the top level before a string, so a member, a key or an argument named `test` still reads, and `test` before a `.` is the package `std:test` (14.28).
- **Test files.** A file whose name ends in `_test.afk`, `commits_test.afk` beside `commits.afk`, is a test file of its directory's package, whether it is the entry's directory, a package's or a conf pack's. It is no package file: only `afkd test`'s and `afkd lint`'s loads read one, and a directory holding only test files is no package. It sees every name of the package (3.1) and the imports it writes, and it holds tests, procs other than `main`, constants and its own imports. Any other declaration is the error `a test file declares only tests, procs and constants` at its name, hinted `move <name> into a file of the package`, or for `main`, `a test file's procs help its tests; rename main`; a `daemon` block is refused the same way. Its top-level names share the package's names, so a name declared in both a package file and a test file is the declared-twice error in any load that reads tests. What a test file declares only tests see: the package's own test files and its test blocks, never a package file or another package, which get the usual unknown name. The imports of a test file load their packages as any import does.
- **What a test does.** Its body runs as a proc a constant calls runs at load (4.1, 5.2): it calls what a constant may call, constants and top-level procs and the std functions that run at load, and nothing else, and a faked test (the next bullet) the `sh`, `exec` and `$` lines, the `net.http_get`, `net.http_post` and `net.http_request` calls and the `fs` calls but `fs.temp_dir` and `fs.lock`, and `path.abs` and `path.home`, which its fakes and its file system answer. `sh`, `exec`, a `$` line, an agent, a `with` or any other call that does not run at load is a load error naming the test, with the words a proc called at load gets: `test "<name>" cannot run at load: it reaches <what> at <file:line>`, `, through a -> b` when a proc it calls reaches it, at the call. It is checked as a proc's body with no parameters and no return type, so a `return` of a value is an error. Every test is checked wherever the tests are loaded, and run only by `afkd test`.
- **Fakes.** A test whose own body calls a function of `std:test`, `test.fake_sh(command, answer)` (reference 14.28), is a faked test: the `sh`, `exec` and `$` lines it reaches, in its body and in the procs it calls, are not load errors but are answered by its fakes, and nothing runs. `command` is text in which `*` matches any text, `/` and spaces included, and every other character is itself; the whole command must match, and when several fakes match the one set last answers. `sh` matches its text after interpolation, `exec` its argv joined by single spaces, and a `$` line its text with each `#{…}` quoted as a run quotes it. The answer is an `Ok("text")`, an `afkd.Process_Result` of that `stdout`, or an `Err({ code, message, stdout, stderr })`, whose brace literal is an `afkd.Process_Error` there alone: `code` is `1`, `message` `exit status <code>` and the output `""` unless it says. A fake answers from the moment its call runs, to the end of its test; a command no fake matches fails the test, `no test.fake_sh answers <command>`, and a `$` statement that gets an `Err` fails it as a run fails, `command failed: <line> (<message>)`. `test.fake_http(url, answer)` fakes the network the same way: in a faked test, the `net.http_get`, `net.http_post` and `net.http_request` calls it reaches, in its body and in the procs it calls, are answered by its HTTP fakes and send nothing. `url` is matched as `command` is, against the whole URL and whatever the call's method, and the one set last that matches answers; a call's `headers`, `timeout` and `body` are evaluated and ignored. The answer is a `result[net.Http_Response, net.Http_Error]`: `Ok({ status, body, headers })` is a response whose `status` is an int, `body` a str and `headers` a `map[str, str]`, `{ }` by default, and `Err({ message })` a `net.Http_Error`, each brace literal typed as that there alone, a missing `status`, `body` or `message` and any other key being errors; a URL no fake matches fails the test, `no test.fake_http answers <url>`. A test that sets only one kind of fake and reaches the other's call is a faked test and fails the same way, and a test with no fake keeps `cannot run at load` for a net call. `test.fake_fs(files)` fakes the file system: a faked test has an in-memory tree of its own, fresh for each test, rooted at `/`, its current directory, with `/home/test` made, and `files`, a `map[str, str]` of paths to text, is written into it in byte-wise key order, each file with its missing parent directories. Every `fs` call but the withables `fs.temp_dir` and `fs.lock`, and `path.abs` and `path.home`, which gives `/home/test`, reads and writes the tree, in the body and in the procs it calls, with the engine's `Ok` values and `fs.Error` wording, so the disk is never reached; a logical clock stamps each write, from 2000-01-01T00:00:00Z, one second a write. A test not faked keeps `cannot run at load` for an `fs` call. An agent, a `with` and the rest stay the errors they were. `std:test` binds the reserved word `test`, the one package that does, and a `test.*` call anywhere but a test block's body is the load error `test.<name> is only for tests`, hinted `call it in a test block`, as `inspect`'s is. `afkd test -h` shows the fakes.
- **Pass and fail.** A test passes when its body ends, and fails at its first `fail(…)` or fault, a division by zero or a value past a bound, with the reason and the file and line of the innermost statement then running, which may be in a proc the test called. A test that runs past the load's steps fails alone: each test runs on a full step budget of its own, with the reads the constants left, and charges neither the load nor another test.
- **`afkd test [PATH] [NAME…]`.** It loads the configuration at `PATH`, `daemon.afk` by default, with every loaded package's test files, and runs every test, or those whose name holds one of the `NAME`s. The first word is the `PATH` only when it ends in `.afk`; every other word is a `NAME`. It prints a line a test in load order, `ok   shared  rejects a full stop` or `FAIL shared  rejects a full stop: <reason> (commits_test.afk:12)`, the package, `main` for the entry's, padded to the widest shown and the file relative to the test's package directory when it is in it, then `12 passed, 1 failed`. It exits 0 when every selected test passes, none selected included, and 1 when a test fails or the load does, which prints `afkd validate`'s card and runs nothing. It takes no target and no `--log-format`.
- **`inspect`.** `inspect(x, want="…")` compares a value with what it should be, by writing `x` as afk source on one line, `[ "a", "b" ]` or `Commit_Message{ subject: "fix: x", body: "" }`, the form 5.8 shows, and failing the test unless that text is `want`: `inspect got [ "a" ], want [ "a", "b" ]`, at the `inspect`'s own line. Two changes are made to the form: a member that carries no values is written `.name`, and a struct the configuration declares lists its fields in declaration order, not byte-wise, under the name the test's package writes it, bare in its own package and `pkg.Name` in any other. A call with no `want` fails its test, `inspect has no want yet, run afkd test --update`. `inspect` is a statement, as `map.delete` is, and only a test may call it, directly in its own body, a loop or an `if` of it included: in a proc, even one only a test calls, which could hand one call a different value each time, in a constant, a setting, a parameter's default or an inline proc it is the one load error `inspect is only for tests`, hinted `call inspect in a test block`. `inspect` is a reserved prelude word (2.5), which a local or a parameter may shadow.
- **`afkd test --update`.** Each `inspect` of a test that passes, whose `want` is missing or is not what it wrote, has its `want` written into its file, and its test passes: the `want` argument's text is replaced by a string literal, or `want="…"` is added after the call's last argument, which `x |> inspect` takes as `x |> inspect(want="…")`. A call reached twice in a test, in a loop, must write the same text each time, or its test fails; a test that fails or stops before its end writes nothing. When the statement that holds the call stands alone on its lines, with no comment on them, those lines are laid out as `afkd fmt` prints them, so a file that was formatted stays so; otherwise only the `want` changes, and nothing else in the file does. After the totals it prints `updated <file>: <n> want(s)` for each file it wrote.
- **Examples in `///` comments.** A fenced block written ```` ```afk test ```` in the `///` description (2.2) of a top-level declaration is a test of its package, with the lines of the block as its body, named for the declaration and the line of its opening fence, `check_conventional_commit (commits.afk:62)`, the file as its package's directory names it. It sees what a test written in that file sees, and a syntax error or a failure in it is reported at its own line of the comment. A block left open ends with its comment. `--update` fills in its `inspect`s in the comment, and a line in a comment changes only the text of its `want`: it is never laid out again. Every load that skips tests (3.3) reads no example either, and a block of any other kind in a description, ```` ```afk ````, is shown and not run.
- **Everything else skips them.** The daemon, `afkd validate`, the app and the site's checker read no test file and drop every test block (3.3), so a test file that does not load never breaks a configuration, and a configuration lowers to the same program with tests or without. `afkd fmt` formats a test file and a test block as any `.afk`, `afkd lint` reads them as it reads any file, its text rules and its warnings, and runs no test, and the highlighter paints `test` as a keyword where a string follows it.

## 4. Declarations

Every declaration has the shape `name :: value`. Top-level names are immutable, order-independent within a package, and unique across all files of the package. A declaration may also sit inside a proc's or slot's block (4.4).

The top level of a file holds imports, declarations and the `daemon` block. A `for` there is an error whose hint writes each definition out, with the part they repeat in a proc they call.

### 4.1 Constants

```
REPO       :: "/home/user/Projects/webshop"
TRIES      :: 3
GH_TOKEN   :: env.get("GH_TOKEN")
HOOK       :: env.get("HOOK_API") ?? "dev-hook"
USER       :: str.lower(env.get("USER") ?? "afkd")
CACHE      :: path.join([ env.get("HOME") ?? "/root", ".cache", USER ])
GIT_WRITES :: [ "Bash(git push *)", "Bash(git reset *)" ]
SITES      :: {
  blog: { dir: "/srv/blog", host: "blog.example.com" },
  shop: { dir: "/srv/shop", host: "shop.example.com" },
}
```

- The right side is a load-time expression: literals, other constants (any package), `env.get(…)`, operators, interpolation, list, map and struct literals (5.8). It may call `env.get(…)`, which reads the variable as the constant is evaluated (14.6), a top-level proc, and the std functions that compute from their arguments, such as `str.lower` and `path.join` above; each runs as the constant is evaluated, at each load. Any other call is an error at the call. `GH_TOKEN` above is a `str?`, and `HOOK` a `str`.
- A `fail(…)` stands in a constant only as the right side of `??`, the fallback that fails the load: `TOKEN :: env.get("TOKEN") ?? fail("TOKEN is unset")` is a `str` the load requires. When the left side is `nil` or a result's `.err`, the load fails at the `fail` with its reason, `failed at load: TOKEN is unset`, as a `fail` a proc reaches at load fails it at the call; otherwise the constant is the left side's value. Its reason is evaluated with the rest of the value, so a name in it resolves whether or not it runs. A setting takes the same fallback (4.3), and so does a plugin's config file (16.4), so a config reads a secret it cannot do without where it uses it. Any other `fail(…)` in a constant is an error, since the value is evaluated whole and it would always fail the load. A field default and an agent's argument call nothing, and a parameter's default stands in only for an argument a call leaves out, so none of them takes it.
- Run data is never available in constants or settings; it reaches code as the `run` parameter of run slots (12.6).
- Constants referencing each other in a cycle are an error naming the cycle.
- A constant's value nests lists, maps and structs at most 256 deep, counted as source is (2.1), with the innermost value a level: `[ [ 1 ] ]` is 3 deep. So does the type it is inferred, which may nest deeper than its value, as `{ a: [ C ] }[KEY]`'s `list[…]?` does while its value is `nil`. A constant past either is an error at its name, `nesting deeper than 256`, and has no value, so a chain of constants that wrap one another (`C0 :: [ C1 ]`, `C1 :: [ C2 ]`, …) is one error where it crosses.
- A constant's value holds at most 100,000 values and 4 MiB of text. Each value counts one: a scalar, `nil`, a proc, and a list, map or struct besides what it holds, so `[ 1, 2 ]` is 3. Its text is every string it owns, in UTF-8 bytes: a string's, a map's keys, a struct's name and field names, and a proc's own name. Each constant it reads counts whole, before it is copied, however little of it the value keeps, so `[ BIG[0], BIG[0] ]` counts `BIG` twice. A constant past either is an error at its name, `value larger than 100000 values` or `value larger than 4 MiB of text`, and has no value, so a chain of constants that each read the next twice (`C0 :: [ C1, C1 ]`, `C1 :: [ C2, C2 ]`, …), whose value doubles per link, is one error where it crosses.
- A load's constants read at most 400,000 values and 16 MiB of text in all, four values at the bound above. Each read of a constant by another constant's value counts the value it reads whole, before it is copied, however little of it the reader keeps: `A :: BIG`, `A :: [ BIG ]`, `A :: BIG[0]` and `A :: BIG == BIG` all count `BIG`, the last twice. The constant whose read takes the load past the bound is an error at its name, `constants read more than 400000 values in all` or `constants read more than 16 MiB of text in all`, and has no value. Every read after it fails without a message, so 1,000 constants that each read one large constant are one error where the reads cross, not one per reader.
- Each read of a constant or struct constant in code (a proc body, a slot, a parameter's default) or in a setting counts the same way, after the constants' own reads, since it is copied into the program once per read: a proc that reads `BIG` 1,000 times counts it 1,000 times. The read that takes the load past the bound is the error, at the read, with the message above, and every read after it fails without a message. What a constant's value or a struct constant's field reads counts once, as that constant's own read.
- Constants are fully immutable, including list items and map entries: `REPO = ...`, `SITES["blog"] = ...` and `GIT_WRITES = [...]` are errors.
- There is no `const` keyword and no `@NAME` splice. A list constant is one value; see 20.3 for splicing.

### 4.2 Definitions

| Form | Defines | Section |
| --- | --- | --- |
| `name :: queue` or `name :: queue { ... }` | a queue lane | 11 |
| `name :: sandbox { ... }` | a sandbox policy | 10 |
| `name :: agent(kind) { ... }` | an agent of a worker kind (`claude`, `codex`, plugin), at the top level and in a proc's block alike; it takes no reply type, a call names its own (`ask name[T](...)`); a local made by a call is `name := kind.agent(...)` | 9 |
| `name :: proc(params) -> T { ... }` | a proc | 8 |
| `name :: service(kind) { ... }` | a service with its trigger kind | 12, 13 |
| `NAME :: Struct { ... }` | a struct constant, written as a settings body | 5.11 |
| `Name :: type` | a type alias: a second name for the type | 5.12 |

The kind, in parentheses or before a local agent's call, is fixed at declaration and cannot be computed. Struct types are declared with `Name :: struct { ... }` (5.8). `daemon { ... }` is not a definition: it is a singleton block, valid only in `package main` (17.1).

### 4.3 Settings blocks

The bodies of `queue`, `sandbox`, `service`, an agent and a struct constant's body (5.11) are declarative settings. A local agent made by a call, `name := kind.agent(...)`, takes its settings as the call's named arguments (9.1).

```
jail :: sandbox {
  network   "localhost:*"
  read_only "/usr", "/etc/ssl"
}
```

- A setting is `key value`, one per line or separated by `;`.
- Every key has a schema type. The value is an expression of that type: a literal, a constant, `env.get(…)` with a `??` fallback where the key takes a `str`, the fallback a value or a `fail(…)` that fails the load (4.1), a list or map literal, or a call of a top-level proc or of a std function that runs at load (4.1).
- A key typed as a schema enum takes a bare enum value (`keep_runs On_Fail`, `priority High`) or another value of its enum, `priority desk.Priority.High`, each loading to the same value; the member with a leading dot was an error (decision 278, gone with the dot in 285). An unknown value is an error listing the valid ones.
- Unknown keys are an error with a did-you-mean. A key written twice is an error naming both lines.
- Keys the schema marks as code slots (`on_start`, `on_run`, `on_stop`, trigger hooks) take a proc, `proc` with a parameter list and a block: `on_start proc() { ... }`, `on_claim proc(card) { ... }`, or the name of a proc of the slot's type: `on_run build` (12.6).
- Keys whose value is a map (`env`) take a map literal: `env { GH_TOKEN: GH_TOKEN }` (the braces are the map's, entries need commas). An entry's value is any value the map's item type takes, a bare enum word included: `by { web: canary }` for a `map[str, Stage]`.
- A setting's value reads a map key with brackets, as code does, a `V?` there too (5.7): `dir SITES["blog"] ?? "/srv"`, in an interpolation too; `dir SITES.blog` is 6.5's error. A dot reads a field or a member, as in code.
- A key typed as a `list` takes its items with commas between them and no brackets: `read_only "/etc", "/usr", "/opt"`, `events Create, Modify`. Items are any value the item type takes: strings, interpolated strings, bare enum words, durations, constants.
  - One item needs nothing more: `match "**/*.md"` is a list of one.
  - A value that already is a list is that list, not a list of lists: `paths DOC_PATHS`, with `DOC_PATHS :: [ "docs", "README.md" ]`.
  - A line ending in `,` carries the list onto the next line, so a long list is written one item per line, every line but the last ending in `,`:

    ```
    ignore "**/node_modules/**",
           "*.tmp"
    ```

  - The empty list keeps its brackets: `ignore [ ]`.
  - Brackets stay legal: `paths [ "docs", "README.md" ]` loads with no warning, and `afkd fmt` writes it without them, one item per line under the first when the list does not fit on one line.
  - Only a settings line drops them. In code, and on the right of a constant's `::`, a list literal keeps its brackets (`xs := [ "a", "b" ]`), since a bare comma list there would read as several values or arguments.

### 4.4 Local definitions

A constant, struct, enum, type alias, agent, sandbox or proc may be declared inside any block of a proc or code slot, scoped to that block, an agent by its block (9.1). An agent made with `:=` is a local, made by the call alone.

```
review :: proc(run: afkd.Run, diff: str) -> bool {
  critic :: agent(claude) { model "opus"; effort High }
  MAX_TRIES :: 3

  for _ in 0..<MAX_TRIES {
    r := ask critic("is this diff safe to ship? #{diff}") ?? ""
    if r == "yes" { return true }
  }
  false
}
```

- **What stays top level.** A service, a queue or a `daemon` block inside a block is an error whose hint moves it to the top level of the file: the daemon finds services, queues and the daemon block only there. A struct constant's settings body (5.11) is a top-level form too.
- **The same rules as top level.** A local definition is checked at load as a top-level one is. Its settings, an agent's settings, constant value, struct field types and parameter defaults read load-time values only: literals, constants, `env.get(…)` and the definitions in scope, never a local, parameter or loop variable of the code around it, which is an error naming what was read. Its constant value, settings and parameter defaults may also call a top-level proc or a std function that runs at load (4.1); an agent's settings call nothing but `env.get(…)` (9.1). Its name is written in its case (2.4).
- **Scope.** A local definition is visible from its block's start to its end, order-independent within the block as top-level names are, and in nested blocks and local procs too. It is visible nowhere else: not to callers, other procs or slots, other files, other packages, the CLI or the dashboard.
- **No shadowing.** A local definition whose name is already in scope, a local, parameter, loop variable, enclosing local definition, top-level name of the package or name imported in the file, is an error: a local definition never shadows a top-level or imported name, unlike a local (7.2). So is a local declared later with the name of a local definition of its block. Two of one name in a block are an error.
- **Local procs capture nothing.** A local proc sees the constants and definitions in scope, never the enclosing code's locals or parameters; reading one is an error whose hint adds a parameter (8).
- **Made by `:=`.** An agent declared with `:=` instead is a local, not a local definition: its arguments are read when its code runs (9).
- **Identity.** A local agent, sandbox or proc is loaded under the hidden identity `<owner>::<name>`, named by the owner whose code holds it and by no number. The owner is the top-level proc (`review::critic`, `selfdev.review::critic`), a local proc (`review::helper::critic`), the service's slot (`ship::on_run::critic`, `selfdev.develop::on_run::scout`) or a file's `main`, named by its file (`main~a::critic`, and `deploy.v2.afk` gives `main~deploy~2Ev2`). A proc written inline (6.4) is no owner: a local in it is named by the owner around it, so `ship::on_run::critic`, not by the inline proc's line. It is shown only where an agent or proc name already is: a run's tree and a worker's task. A local agent's conversations are keyed by the running service and this identity, as any agent's are (9.4). An agent a local's call makes takes the identity a local definition of its name would. Two locals of one name in one slot or one proc are an error that cites the first's line, so reordering blocks, adding one above another or loading files in another order renames nothing and keeps their `session <key>` and `shared` conversations (decision 303).

## 5. Types and values

The language is statically typed. Every expression's type is known at load; constants infer theirs, locals infer theirs or are annotated (`name: T = value`, 7.2), and parameters and return types are written.

### 5.1 Types

| Type | Values | Written |
| --- | --- | --- |
| `int` | whole numbers | `3`, `-1`, `1_000` |
| `float` | 64-bit IEEE doubles, never NaN or infinite | `0.92`, `-1.5`, `1_250.50` |
| `bool` | truth values | `true`, `false` |
| `str` | text | `"..."`, `` `...` (multi-line) `` |
| `duration` | lengths of time | `500ms`, `30s`, `4h`, `1h30m`, `7d` |
| `list[T]` | ordered items of one type | `[ "a", "b" ]` |
| `map[K, V]` | keys of type `K`, a `str` or an enum, to values of type `V` | `{ blog: "/srv/blog" }` |
| `result[T, E]` | a `T` that worked or an `E` that did not (5.4) | `.ok(3)`, `.err("no lane")` |
| enum types | a member of a declared set (5.2) | `Target.Staging`, `Staging` |
| struct types | user-declared records (5.8) | `Repo{ path: "/srv" }` |
| handle types | plugin-declared items (5.9) | `trello.Card` |
| `afkd` types | the runtime's values (5.10), and what a program run returned (5.4) | `afkd.Run`, `afkd.Process_Result` |
| agent types | an agent of one kind, and a conversation with it (5.10, 9.5) | `claude.Agent`, `claude.Session` |
| error types | why a call failed (5.4) | `fs.Error`, `trello.Error` |
| proc types | a named proc of the signature (8.1) | `proc(dir: str) -> bool`: `run_tests` |
| `T?` | a `T` or `nil` (5.7) | `str?`, `list[Repo]?`, `nil` |

Only the primitives and `list`, `map` and `result` are global, and all eight are written in small letters. Every declared type lives in a namespace: `afkd` for the runtime's own types (`import "afkd"`), an `ai` package for its agent kind's types (`import "ai:claude"`), a std package for its error type, a plugin's name for its types, its worker kinds' types and its error type, a package for user structs, enums and type aliases. A std type is written under the name the file imports its package as (3.4).

Any type may be written as a parameter or return type except `afkd.Scope`, which is valid only directly after `with` (15.1), and `!`, which is written only alone after the `->` of a proc or a proc type (8.1). A proc type, `proc(name: T, ...)` or `proc(name: T, ...) -> R` (`-> (A, B)` for several values, `-> !` for one that never returns, which is never optional), goes wherever a type goes: a parameter, a return, an annotated local, a struct field, a list or map item, a `T?`, and inside another type (`list[proc() -> bool]`). Its parameters are written as a declaration's are (8.1), with `= _` where a declaration has a default: `proc(cmd: str, tries: int = _, ~pause: duration = _) -> bool`. `= _` says a call may leave the parameter out, not what it gets. The `~` parameters come after the positional ones and each required positional one before the defaulted ones, or it is the declaration's error, `positional parameter cmd follows a named-only one` or `required parameter cmd follows a defaulted one`, whose hint ends `or mark it = _`. A value in place of `_`, `tries: int = 3`, is `a proc type marks a default with _, not a value`, whose hint writes `tries: int = _`. A positional parameter's name does not count and a `~` one's does: `proc(dir: str) -> bool` and `proc(d: str) -> bool` are one type, and `proc(~pause: duration)` and `proc(~pace: duration)` are two. Two proc types are the same when their positional parameter types in order, their `~` parameters by name and type in any order, their `= _` marks and their returns are.

A proc type's parameters follow 8.1's rule for a declaration's: `afkd fmt` breaks a proc type that does not fit on its line into one parameter per line, each ending in `,`, while an alias keeps its type on its line (5.12).

A return arrow after a proc type belongs to it, so `make :: proc() -> proc(x: int) -> bool { ... }` returns a proc. `?` binds to the nearest type: `proc() -> bool?` returns a `bool?`, `proc()?` is an optional proc that returns nothing, and an optional proc that returns something is written `(proc() -> bool)?`. A type in parentheses is the type itself, so `-> (T)?` returns a `T?`, and `afkd fmt` drops parentheses that change nothing. `?` after several return types, `-> (A, B)?`, is an error: several values are not one optional type.

A claude or codex agent or session type takes no reply type (301): `claude.Agent`, `codex.Session`, and a call names its reply's type at the call (9.3). It goes wherever a type goes, and a `?` after it makes it optional, `claude.Agent?`. Brackets after one, `claude.Agent[list[Bad_File]]` or `codex.Session[int]`, are a load error, `claude.Agent takes no reply type`, whose hint writes the type plain, `write claude.Agent`; so is a reply type after an arrow, `claude.Agent -> list[Bad_File]`, as `a reply type is named at the call`, with the same hint. Both read as the plain type, so nothing follows from them.

Any type `T` has an optional form `T?` (5.7): a parameter, a return value (one of several included), a struct field, a local and a list or map item may each be one. `T??` is an error. A plain `T` never holds `nil`.

`string` where a type is written is an error, `unknown type "string"`, whose hint is `write str`, inside `list[…]`, `map[…, …]`, a `?` and a proc type as well (22.68).

The types that take other types in brackets are written in small letters, `list`, `map` and `result`, as the primitives are (2.4, 22.98). `List`, `Map` and `Result` where a type is written are errors, `unknown type "List"`, `unknown type "Map"` and `unknown type "Result"`, whose hints are `write list`, `write map` and `write result`: each word is reported once, nested ones, a type alias's and the type in `json.decode`'s brackets included, and the file is checked on as if it said `list`, `map` or `result`. As names `list`, `map` and `result` stay free, so a local may be named `list`, `map` or `result` and is indexed as any other. A struct, an enum or a type alias cannot take a global type's name, top-level or in a block: `list :: struct { … }` is an error, `"list" is a global type and cannot be declared`, and so is `List :: struct { … }`, `"List" is read as the global type list and cannot be declared`, each with the hint `pick another name`.

A map's type names its key and its value, `map[K, V]`, as a result's names its two, and the key type is always written: `str`, or an enum whose members carry no values, `map[Target, int]`, since a key is a name at run time and only such an enum's value is one (22.118). A map written with one type, `map[int]`, is a load error, `a map's type names its key and its value`, whose hint writes `map[str, int]`, and the file is checked on as if it said so, a type alias's and `json.decode`'s type included. Any other key type is `int cannot key a map` at the key, for `map[int, str]`, a `str?`, a list, a struct, a type parameter `T` (8.7) and an enum whose members carry values alike. A literal where no map type is expected, by a typed place or by the other side of `==` or `!=`, is keyed by `str`, so a local keyed by an enum is annotated, `counts: map[Target, int] = { staging: 1 }`, and a constant map, which takes no annotation, is always keyed by `str`.

A proc may return several values (7.6), but no value holds them together: there is no tuple type, so they cannot go in a list, a map or a field. A multi-value call stands only on the right of a destructuring (7.2, 7.3) or of `_ =`.

### 5.2 Enums

An enum is a closed set of names, declared at the top level of a package or in a proc's or slot's block (4.4):

```
Target :: enum { Staging, Production }

ship :: proc(target: Target) {
  if target == Production {
    $ ./deploy --prod
  }
}

develop :: service(trello) {
  on_run proc(run, card) {
    ship(Staging)                        // the expected type is known
    t := Target.Production                // written in full where it is not
    io.println("shipped to #{t}")
    _ = trello.move_to(card, "Review", at=Bottom)
  }
}
```

The `io.println` call prints `shipped to Production`: a value interpolates as its member's name.

- The name and the members are cased as a type (2.4, 22.154), `Ada_Case` or not, `In_Review` or `InReview`. An enum has at least one member, and no two members are the same name or differ only in case. A member is any identifier but a keyword.
- **A value is `.member`** wherever the expected type is known: an argument, a return, a parameter's default, the assignment to a local or field that already holds the enum, either side of `==` or `!=` whose other side is the enum, the second argument of `list.contains` over a list of it, a key of a map keyed by the enum (`counts[.staging]`, `map.has_key(counts, .staging)`), and an item of a list whose item type is known (`[ .staging, .production ]` as a `list[Target]`, or after a first item written in full). Elsewhere the value is `Name.member`, or `pkg.Name.member` for another package's enum. A `.member` with no expected enum, or one the enum lacks, is a load error: the first hint names the enums that have the member (`write it in full: Target.staging`), the second the nearest member or all of them.
- Enum values compare with `==` and `!=`, only against values of the same enum, and are not ordered. They interpolate as the member's name, are list items and key a map of their enum, `map[Target, int]` (`counts[t]`, `map.has_key(counts, .staging)`, `map.delete(mut counts, t)`), whose literal writes each key as a member's name, `{ staging: 1 }`, and a key that is no member is `Target has no member "stagng"`. A map keyed by `str` takes no enum value, and one keyed by an enum no string: `names["#{t}"]` keys a `str` map by the member's name.
- There is no conversion between an enum and a `str`: a string literal where an enum is expected is an error whose hint writes the member (`write .staging`), and an enum where a string is expected is an error whose hint is `"#{t}"`, the one way to get the member's name as a string.
- `Target` alone is a type, not a value, and `Target{ … }` builds nothing.

**A member may carry values**, each member its own, as Rust's and Swift's do: it declares their types in order, `failed(str, int)`, is built with its values in that order, `.failed("clippy is red", 101)`, and is read by position in a `match` (7.12), `.failed(why, code)`. A member that carries nothing stays a name, and one enum may mix the two:

```
Build :: enum {
  queued,
  /// It builds, on the lane it was given.
  running(int),
  /// The gate said no: why, and the exit code.
  failed(str, int),
  done(Ran),
}
```

- A member is `name`, or `name(type, …)` with at least one type, under the trailing-comma rule of lists (2.6). Each is any type a struct field may have (5.8). The places have no names: `failed(why: str)` is a load error whose hint writes `failed(str)`, and `failed()` one whose hint writes the member alone or with a type.
- A member is built with `.failed(…)` wherever `.member` stands, and `Build.failed(…)` or `shared.Build.failed(…)` elsewhere, a constant and a parameter's default included. Each value is checked against its place's type. Too few or too many values is a load error naming the member and how many it takes, `Build.failed takes 2 values, found 1`, whose hint writes `failed(str, int)`; `.failed` alone for a member that carries values is `Build.failed takes 2 values`, and `.queued(1)` for one that carries none `Build.queued takes no values`, each hint writing the other form. A named value is the no-names error, whose hint drops the names.
- Only `match` reads the values; there is no field or index on such a value. Two of them compare by member and values, when every place's type compares, as a struct does (6.3), and a member that carries nothing never equals one that carries values.
- An enum with a member that carries values does not interpolate and is no map's key type: `cannot interpolate a Build`, whose hint matches it first, and `Build cannot key a map` at `map[Build, int]`. It is still a list item. An enum of plain members keeps every rule above, and only it is a bare word in a struct constant's settings (5.11); every enum is set there in full too, `Build.running(2)` for one that carries values (decision 278).
- `///` lines above a member are its description (2.2), carried into a typed reply's schema (9.3).
- A member named `Ok` or `Err` carries no values, since `Ok(…)` and `Err(…)` build a result wherever they stand (5.4, 22.143): `Ok(int)` is a load error, `a member named Ok cannot carry values`, hint `Ok(…) builds a result; pick another name for the member`. A plain `Ok`, as in `Verdict :: enum { Ok, No }`, is an ordinary member.

**afkd's and plugins' enums** are the closed sets afkd or a plugin defines for a setting or a call argument. In code they are written the same way, `trello.move_to(card, "Review", at=Bottom)`, and a bare `at=Bottom` is an error whose hint is `Bottom`. The call that makes an agent writes them so too, `effort=High`, `permission_mode=Manual` even beside `import "svc:manual"` (9.1). A settings line takes the bare word, `keep_runs On_Fail`, `priority High`, or the member in full, `priority desk.Priority.High`, or a constant of it, each loading to the same value; the member with a leading dot was an error, `is no setting value`, whose hint wrote the bare word (decision 278, gone with the dot in 285).

A plugin may also declare an enum of its own in its manifest (16.3), a type a config names `<leaf>.<Enum>`, `tracker.Priority`, that a handle's field, an action's parameter and its return can all be. It is an enum as a config's own is, held to every rule above: `.urgent` where the type is known, `tracker.Priority.urgent` elsewhere, a constant included, compared only with its own members, and a bare word in a setting of it, `min_priority high`, which takes the member in full or a constant of it too, and refuses `.high` (decision 278). An alias of it names its members as it does (5.12): beside `Prio :: tracker.Priority`, `Prio.urgent` is `tracker.Priority.urgent`. `tracker.Priority` alone is `tracker.Priority is an enum of plugin tracker, not a value`, whose hint names the type and a member.

A set of strings is not a type: `target: "staging" | "production"` is a load error whose hint is the enum to declare in its place, named after the parameter, field or proc (`Target :: enum { Staging, Production }`).

### 5.3 Inference and annotation

- Constants infer their type from the right side and are never annotated. A local infers its type the same way, or carries an annotation, `reply: result[str, claude.Error] = ask a(task)` (7.2); the value must then fit the annotation.
- Parameters MUST have a type, a default, or both: `tries: int`, `tries := 3`, `tries: int = 3`. An enum-typed parameter needs the annotation, and so does a `T?` one, which may default to `nil`: `hint: str? = nil`.
- `afkd fmt` keeps a local's annotation as written; the rewrite of `name: T = default` to `name := default` (8.1) applies to parameters only.
- A proc that returns a value MUST declare `-> T`, or `-> (A, B)` for several values. A proc without either MUST NOT return a value.
- An empty list or map literal takes its element type from context. Where there is none (`x := [ ]`) it is an error.

### 5.4 Results and errors

**The result type.** `result[T, E]` holds either a `T`, built by `Ok(value)`, or an `E`, built by `Err(error)`. `E` may be any type: a `str`, a package's error type, a struct. It is a type as `list[T]` is: a parameter, a return value, a struct field, a local, a list or map item and a `T?` may each be one.

```
lane_of :: proc(name: str) -> result[int, str] {
  if name == "ops" { return Ok(1) }
  if name == "web" { return Ok(2) }
  Err("no lane named #{name}")
}

match lane_of(name) {
  Ok(lane) => io.println("lane #{lane}")
  Err(e) => fail(e)
}
fallback := lane_of(name) ?? 0                 // fallback: int
```

- `Ok(…)` and `Err(…)` take their other type from where they stand: a typed local, a `return`, a parameter, a field. `x := Ok(3)`, with nothing to say `E`, is a load error, `unknown name "Ok"`, whose hint types the local: `type the local: x: result[int, …] = Ok(3)`. `Ok(3)` where another type is expected is `expected int, found Ok(…)`. Each carries one value, positional and nameless, as a member's values are (5.2), but the `Ok` of a `result[nil, E]`, which carries none: `Ok takes 1 value, found 2` otherwise, and `Ok` alone where a result is expected is `result[int, str].Ok takes 1 value`.
- A result that gives nothing, a `result[nil, E]`, carries no value, so `Ok()` is the one way to write its success, as a value and as a pattern (7.12). `Ok()` builds it wherever its type is known: a return, a typed local, an argument, a field and the right of `??`. `Ok(nil)` or `Ok("x")` there is the load error `result[nil, str].Ok takes no values`, hint `write Ok()`, and `Ok` alone is `result[nil, str].Ok is written Ok()`, hint `a result that gives nothing carries no value: write Ok()`. `Ok()` on a `result[T, E]` whose `T` is not `nil` stays the error it was, `Ok takes 1 value, found 0`, hint `write Ok(value)`. `Err` is as it was. A `result[T?, E]` keeps `Ok(nil)`, which carries the `nil` of a `T?`, as `git.current_branch` gives on a detached head.
- A proc that only looks at a result's error writes `_` for its value, so one proc takes a `result[nil, fs.Error]` and a `result[str, fs.Error]` alike and `nil` never has to stand as a type argument (22.155). In the body such a result is read only by its error: `Ok(_)` and `Err(e)` match it and it may be passed on to another `result[_, fs.Error]` parameter. `Ok(x)` or `Ok("x")` that names the value, `res ?? …` and `ok(res)` are load errors, `the value of result[_, fs.Error] is never read`, with the hint `write Ok(_)` for the pattern and `write Ok(_): match res { Ok(_) => …; Err(e) => … }` for the last two. Every hint that reads a result back writes its `Ok` arm `Ok(_)` and offers no `ok(res) ??`, as a `result[nil, E]`'s writes `Ok()`: the hints of reading its error or value field, of `if res` and of a destructuring `:=`. `_` is a type only as a result's value at the top of a proc parameter's own type: in a return, a local, a field, `list[_]`, `result[T, _]` or a proc type's parameter it is a load error, `` `_` stands only for a result's value in a parameter's type ``.

```
check_file_result :: proc(path: str, res: result[_, fs.Error]) {
  match res {
    Ok(_) => io.println("✓ #{path}")
    Err(e) => io.println("✗ #{path}: #{e.message}")
  }
}

check_file_result(path, fs.write_file(path, "こんにちは"))   // result[nil, fs.Error]
check_file_result(path, fs.read_file(path))                  // result[str, fs.Error]
```

- A result is read with `match` (7.12), or with `??`, which gives the `Ok` value or the right side on `Err` (6.4); `result.is_ok` and `result.is_err` (14.23) say which member it holds, as a `bool`. It has no fields: `r.value` and `r.error` are load errors whose hint writes the `match` or `??`. It never compares, not even with `nil`, does not interpolate, and is not a condition.
- `result` is a type word, as `list` is (5.1), and not reserved, so a local may be named `result`. In a file that imports `std:result`, `result[T, E]` stays the type where a type is written, as `list[T]` does beside `std:list` (14.22). A result is the built-in enum of two members that carry values, `Ok(T)` and `Err(E)`, written bare where a result is expected as every member is (5.2), so neither is a prelude word or a reserved one (2.5, 14.1). A member named `Ok` or `Err` of a user enum carries no values (5.2).

**Process results and errors.** A call that runs a program returns a `result[afkd.Process_Result, afkd.Process_Error]`, both types of `import "afkd"`: `Ok` when the program exited 0, `Err` when it did not or could not run.

| Type | Fields | Returned by |
| --- | --- | --- |
| `afkd.Process_Result` | `stdout`, `stderr`, `duration` | the `Ok` of `sh`, `exec`, `git.fetch` and a `$` command used as a value (7.11): calls that run a program whose output you may want |
| `afkd.Process_Error` | `message`, `code`, `stdout`, `stderr`, `duration` | their `Err` |

`stdout` and `stderr` are the process's own standard output and standard error, empty with `capture=false`, and `duration` is the call's wall time: both sides carry them, since a failed program's output is often what the caller reads. On the `Err`, `message` says why the call failed, such as `exit status 1` or `timed out after 10m`, and `code` is the exit status: `127` for a program that does not exist and `126` for a file that is not executable (the shell's own statuses), `-1` when there is none (a timeout, a signal, `/bin/sh` itself failing to start). A program whose exit status is data, such as a `grep` that finds nothing, is matched on its `Err`'s `code`. Neither side has an `ok` or an `error`: `r.error`, `r.code` and `r.stdout` read off the call's result are load errors whose hint writes the `match`, and so are `p.error` and `p.code` read off an `afkd.Process_Result`, which is what worked.

Every other failure is an error value in a result too. A call that can fail returns a `result[T, E]`, `Ok` of the value or `Err` of its package's error, and one that gives nothing a `result[nil, E]`, `Ok()` when it worked: `nil` is a type only there, the type of a result that has no value to give (`result[nil, fs.Error]`). Each package that can fail owns its error type:

| Type | Fields | Returned by |
| --- | --- | --- |
| `fs.Error` | `message`, `path` | `fs.read_file`, `fs.list_dir`, `fs.glob`, `fs.stat`, `fs.sha256`, `fs.make_dir`, `fs.write_file`, `fs.remove_file`, `fs.remove_dir`, `fs.copy`, `fs.move`, `fs.append_file` and `fs.symlink`, in their `Err` (14.2, 14.13) |
| `git.Error` | `message` | the `git` reads, `git.is_merged`, `git.rev_parse`, `git.current_branch`, `git.is_clean` and `git.changed_files`, and the `git` writes, in their `Err` (14.5); `git.fetch` runs a program, so its `Err` is an `afkd.Process_Error` |
| `afkd.Daemon_Error` | `message`, `service` | every `afkd.*` call (14.3, 14.4), in its `Err` |
| `time.Error` | `message` | `time.parse`, in its `Err` (14.8) |
| `int.Error` | `message` | `int.from_str`, in its `Err` (14.9) |
| `float.Error` | `message` | `float.from_str`, in its `Err` (14.9) |
| `bool.Error` | `message` | `bool.from_str`, in its `Err` (14.9) |
| `json.Error` | `message`, `path` | `json.decode`, in its `Err` (14.10) |
| `re.Error` | `message` | `re.match`, `re.find_all`, `re.replace`, in their `Err` (14.14) |
| `csv.Error` | `message`, `line`, `column` | `csv.decode`, `csv.decode_rows`, in their `Err` (14.16); `line` and `column` are ints from 1 |
| `net.Http_Error` | `message` | `net.http_get`, `net.http_post`, `net.http_request`, in their `Err` (14.17) |
| `<leaf>.Error` | `message` | every action of a provider plugin (16.3), such as `trello.Error`, in its `Err`, and the `Err` of a call to an agent of its worker kinds (9.3) |
| `afkd.Process_Error` | `message`, `code`, `stdout`, `stderr`, `duration` | the `Err` of a call that runs a program, above |
| `afkd.Error` | `message` | the `error` of an `afkd.Outcome` (12.6) |
| `claude.Error`, `codex.Error` | `message` | the `Err` of a call to a claude or a codex agent or session (9.3) |

```
match fs.make_dir("cache", parents=true) {     // result[nil, fs.Error]
  Ok() => { }
  Err(err) => fail("cannot make cache: #{err.message}")
}

notes := fs.read_file(NOTES)                   // notes: result[str, fs.Error]
n := int.from_str(notes ?? "0") ?? 0           // n: int
match git.is_merged("HEAD", into="origin/master") {
  Ok(merged) => io.println("merged: #{merged}")
  Err(git_err) => fail(git_err.message)         // git_err: git.Error
}

stopped := afkd.stop("develop", timeout=2h)    // result[nil, afkd.Daemon_Error]
moved := trello.move_to(card, "Review")        // result[nil, trello.Error]
```

- `message` is why the call failed, in words: `could not create logs/today: parent missing`, `timed out after 30s`, the plugin's own error. For `fs.read_file` and `fs.write_file` it is the bare reason, such as `no such file` or `no such directory`, for `int.from_str` and `float.from_str` `not a number` or `out of range`, for `bool.from_str` `not a bool`, for `json.decode` where the text is not JSON or falls short of its type, such as `invalid JSON: expected value at line 3 column 8` or `[1].reason is missing, not a string`, and for the `git` calls the exit status and git's stderr, or its stdout when stderr is empty, such as `exit status 128: fatal: Not a valid object name nope` or, for a commit with nothing staged, `exit status 1: On branch main` and the rest of git's status, which ends `nothing to commit, working tree clean`.
- `path` is the path as the call was given it, `"cache"` above, not the one the current directory resolves it to: an `Err(e)` of `fs.read_file(NOTES)` holds `e.path == NOTES`. A `json.Error`'s `path` is where the text falls short of `json.decode`'s type (14.10).
- `service` is the identity of the service that `afkd.start`, `stop`, `restart` or `run` named, and `""` for `afkd.reload`, `quit`, `get_capacity`, `set_capacity` and `reset_capacity`, which name none.
- afkd provides `<leaf>.Error` for every provider plugin a file imports, whatever its manifest declares, and a manifest may not declare a handle type named `Error` (16.3).
- An outcome alone carries its failure as its `error`, an `afkd.Error?`, and has no `ok`: `outcome.error != nil` reads it (12.6).
- An error has no `ok`, and none but an `afkd.Process_Error` has a `duration`. Read an `Err`'s with `match` (7.12), and test an `E?`, such as an outcome's `error`, against `nil`, which narrows it (5.7); the run trace still records every call's time. Two errors never compare with each other, an `E?` only with `nil`; an error does not interpolate (write `#{err.message}`), and no literal builds one.

Neither a result nor an error is a condition: `match` a result, and write `if outcome.error == nil` for an outcome. See 7.9 for when a failed call fails the run.

The earlier `afkd.Result` is an unknown type, reported with a hint that writes `result[T, E]`. The earlier `Process_Result` and `afkd.Process_Result` are errors whose hint writes `afkd.Process_Result` (3.4).

### 5.5 Conditions

`if`, `&&`, `||` and `!` take `bool` only. There is no truthiness for strings, ints, lists, maps, results or errors. Write `if name != ""`, `if len(items) > 0`, `if outcome.error == nil`.

### 5.6 Value semantics

Every value is copied on assignment and on every call. Nothing is shared between names.

```
a := [ 1, 2 ]
mut b := a
list.push(mut b, 3)   // a is still [ 1, 2 ]
```

A proc changes its caller's variable only through a parameter declared `mut`, and the caller writes `mut` before the argument, `push(mut problems, "x")` (6.6, 8.1). The call is copy-in, copy-out: the place is resolved once, at the call, its value goes in as the parameter, and when the callee returns the parameter's final value is written back to the place, so nothing is shared between two names. A parameter that is not `mut` is a copy, and a proc that changes what it is given copies it into a local, `mut t := tries`, and changes that. Collections are mutated through the name that holds them, and the name must be declared `mut` (7.2), which covers the whole value: through a `mut` name its fields and items change too, at any depth (`order.lines[0].qty = 2`):

```
m["key"] = value       // set or replace a key
m[name] = value        // computed key
map.delete(mut m, "key")   // remove; missing key is a no-op (14.22)
map.has_key(m, "key")      // true when the key exists
list.push(mut xs, item)   // append (14.22)
xs[0] = value          // replace; an index the list lacks fails the run (7.9), and a read of it is nil (6.5)
```

### 5.7 Nil

`nil` is the only absence, and only a `T?` holds it: "allow nil, but only where the type says so". A plain `T` is never `nil`, so a value of it needs no check.

```
Problem :: struct { reason: str }

check :: proc(path: str) -> int, Problem? {
  if !fs.is_file(path) {
    return 0, Problem{ reason: "missing" }
  }
  return 1, nil
}

report :: proc(p: str, name: str?) {
  n, problem := check(p)
  if problem != nil {
    fail(problem.reason)       // problem is a Problem here
  }
  label := name ?? "unnamed"       // a string
  io.println("#{n} #{label}")
}
```

- **Fitting.** A `T` fits where a `T?` is expected; a `T?` does not fit where a `T` is. `nil` is a value only where a `T?` is expected (2.6): passing, returning or assigning it anywhere else is a load error, and `x := nil` is one too, since `nil` gives a local no type.
- **Using a `T?`.** Reading a field of one, indexing or iterating it, passing it for a `T`, interpolating it, or using it as an operand or a condition is a load error whose hint shows the check and `??`. Narrow it first, or give a fallback with `??` (6.4).
- **Narrowing.** Inside `if x != nil { … }`, `x` is a `T`; so is the `else` of `if x == nil`, and the rest of the block after an `if x == nil { return }` or `{ fail(…) }` with no `else`, and in a `for` after `{ break }` or `{ continue }`, which leave the rest of the iteration too. The condition may combine checks with `&&`, `||`, `!` and parentheses: `x` is narrowed on the right of `x != nil && …` and after `if a == nil || b == nil { return }`. Only a local or parameter narrows, never a field path (`a.b`): copy it into a local first. The exception is the `error` of a local or parameter that is an `afkd.Outcome`: its fields are read-only, so only an assignment to the local can change them, and `outcome.error` narrows exactly as `x` does, as in `if outcome.error != nil { fail(outcome.error.message) }`. A struct field's `a.outcome.error` does not, and `outcomes[0]` is itself a `T?` (6.5), so `outcomes[0].error` is the error of reading a field off one: read the item into a local first, `outcome := outcomes[0] ?? fail("no outcome")`, and `outcome.error` narrows. An `=` to the local, or a destructuring that assigns it, ends the narrowing from there on, and a `for` whose body assigns it anywhere has it un-narrowed in the whole loop. A field written through a narrowed local (`x.f = v`) is fine.
- **Reads that may be nil.** A map key read is a `V?` for a map of `V`, whether read as `m["k"]` or `m[k]` and whatever the map is, a local's, a parameter's, a literal's or a constant's: a missing key is `nil`. Copying a constant into a local changes the type of no read. A list read `xs[i]` is a `T?` for a list of `T`, `nil` for a negative index or one at or past `len(xs)` (6.5). `env.get(name)`, read when evaluated (14.6), is a `str?`: an unset variable is `nil`, and an empty one is `""`.
- **Keys checked at load.** A literal key path off a constant (`SITES["blog"]`, `shared.SITES["web-ui"]`, `REPO.labels["bug"]`) is still a `V?`, but its keys are checked at load, in code and in a setting as in a constant: a key the constant does not have is a load error, `constant map SITES has no key "shop"`, whose hint names the nearest key or lists them. That holds on the left of `??` too, so the fallback after a key the constant has is never taken. Parentheses do not matter: `(SITES)["blog"]` and `SITES[("web-ui")]` are checked too. A computed key (`SITES[name]`) and a key taken from a name (`SITES[KEY]`) are read at run time, `nil` when missing. A literal index off a constant list is checked at load too (6.5).
- **Comparing.** `x == nil` and `x != nil` take a `T?`; with a plain `T` they are an error, since it is never `nil` (6.3).
- **`T?` is absence only.** A `T?` is a map read, a list read, `env.get(name)`, or an optional parameter, field or local: `nil` says the value is not there, never that something failed. A failure is an error value (5.4). Every std and plugin call follows this rule; a user proc follows it by convention, since the checker cannot tell why one returns `nil`.
- **Optional procs.** `nil` is a value of a `proc(...)?` as of any `T?`. Calling one before a check is the error above, whose hint shows the check: `if on_fail != nil { on_fail(name) }`.

The decisions behind these rules are 22.6 and 22.123.

### 5.8 Structs

```
Repo :: struct {
  path:   str,
  branch: str,
  checks: list[str],
}

MASTER    :: "master"
AFKD_REPO :: Repo{ path: "/home/user/Projects/webshop", branch: MASTER, checks: [ "cargo test" ] }

nightly :: proc(repo: Repo) {
  match git.fetch("origin", repo.branch) {
    .ok(_) => { }
    .err(fetched) => fail("git fetch: #{fetched.message}")
  }
  for check in repo.checks {
    match sh(check, timeout=30m) {
      .ok(_) => { }
      .err(r) => fail("#{check}: #{r.message}")
    }
  }
}
```

- Declared with `Name :: struct { field: type, ... }`. Fields follow the list rules for commas (2.6). Struct names are cased as a type (2.4, 22.154).
- A literal is `Name{ field: value, ... }`. Every field is required; there are no field defaults. A missing or unknown field is an error. A `T?` field is written too, as `nil` when it has nothing: `Problem{ reason: "missing", hint: nil }`.
- A field written alone takes the name in scope: `path` is `path: path`, the local or parameter `path`, typed as any field value. Bare and written fields mix in any order: `Repo{ path, branch: MASTER, checks }`. Only a plain name: `Repo{ cfg.path }` and `Repo{ pick() }` are errors whose hints write `path: cfg.path` and `name: pick()`, and a bare `path` with nothing of that name in scope is `"path" is not declared`, as it always is in a constant's value, where only constants are in scope and a constant's `UPPER_SNAKE` name is never a field's (1.5). A `{` opens a literal whose first field is written alone only after a type-like name, a capital first and a lower-case letter in it (`Repo`, `shared.Http_Request`): a type's name is never a value, so `if ok { name }` stays a block. `afkd fmt` writes `path: path` as `path`, except as the first field after a name that is not type-like, and keeps every other `field: value`. A map's keys and a struct constant's body keep their forms.
- Struct types can be used anywhere a type can: parameters, returns, `list[Repo]`, `map[str, Repo]`, fields of other structs.
- Fields are read with `.`: `repo.path`. On a local, `repo.branch = "main"` changes that copy only (5.6). Constants of struct type are fully immutable.
- `==` compares all fields. Interpolating a struct is an error.
- A struct takes type parameters in brackets on its name, as a proc does (8.7), so one struct holds any type: `Box[T] :: struct { value: T, seen: list[T] }`. The brackets go on the name, since the type parameters hold for the whole of what `::` binds; each is named as a type is, goes wherever a field's type is written (`A`, `list[A]`, `map[str, A]`, `A?`, `result[A, E]`, `Pair[A, B]`), and such a struct is declared at the top level, one in a block being `a struct with type parameters is declared at the top level`.
- Where a type is written, such a struct is written with its types, `Box[int]`, `list[Box[str]]`, `Box[Box[int]]`, and goes wherever a struct does: a struct field, a call's reply type `ask coder[Box[Verdict]](…)`, `json.decode[Box[int]]`, whose JSON shape is the struct's with its types written in, under a `$defs` key of plain word characters, `Box_int`. A bare `Box` there, or another count of types, is `Box takes 1 type: write Box[…]` (`Pair takes 2 types: write Pair[…, …]`). A struct's types are matched exactly, each fitting the other, as a proc type's parameter types are, so a `Box[int]` does not stand where a `Box[int?]` is wanted: a field of a proc type would take what it must not.
- A literal reads its types from the brackets after its name, `Bag[int]{ items: [ ] }`, then from the type expected where it stands, `nums: Box[int] = Box{ value: 3, seen: [ ] }` and alike an argument, a field or a return of a written type, an optional one included, then from its fields' values, those that give a type read first whatever order they are written in and an empty `[ ]`, `{ }` or a `nil` checked against them last, so `Box{ seen: [ ], value: 1 }` is a `Box[int]`. A type read from none is `cannot tell which type T of Box is`, whose hint writes the brackets; brackets of another count are `Box takes 1 type in its brackets, found 2`, and brackets on a struct that takes none `Row takes no type in brackets`.
- A generic proc takes and returns such structs, `unbox[T] :: proc(b: Box[T]) -> T`, its types read off them (8.7). A struct holds itself through its parameters, `Tree[T] :: struct { value: T, kids: list[Tree[T]] }`, with them as they are or swapped, and reaches others with types that do not grow; one that reaches itself with a type that holds a type parameter of its own, `Weird[T] :: struct { next: Weird[list[T]]? }`, directly or through other structs, would have no end to its types, and is `Weird holds itself as Weird[list[T]]`, at the field. So is one whose fields reach another struct with a type past the bounds an instance's types keep (8.7), deeper than 32 levels or made of more than 256 types, as a chain of structs each holding the next as `Next[Three[T, T, T]]` does: `Grows reaches Grows5 with a type made of more than 256 types`; and so is one whose fields reach more than 1024 structs, each with its types, as many as a load builds instances, since a look cut short could miss types that grow: `Loop reaches more than 1024 structs, each with its types`. A struct refused so has fields of no type, so nothing walks its types further. A literal with its types in brackets, `Bag[int]{ … }`, needs a struct name that reads as a type, with a small letter in it (2.4), as a literal whose first field is written alone does.
- No methods or embedding.

Shared values across many literals belong in constants, not in the type: `branch: MASTER`. A named, top-level configuration object with defaults, optional fields or code of its own is a struct constant written as a settings body instead (5.11).

**A plugin's struct** is one its manifest declares (16.3), named `<leaf>.<Struct>`, `helpdesk.Account`, and built, read, assigned and compared as a config's own is, with one difference: its manifest may give a field a `default`, and a literal may leave that field out, `helpdesk.Account{ token: KEY }`, the value then holding the default. A field with none is still required, `helpdesk.Account is missing field "token"`. An alias of it builds it as its own name does (5.12), its defaults and its secret included: beside `Acct :: helpdesk.Account`, `Acct{ token: KEY }` is `helpdesk.Account{ token: KEY }`, in a constant and in code. A config's own struct keeps no field defaults; a plugin's has them because a config cannot see the manifest's types to repeat their every field, and a field the plugin adds later with a default leaves the configs that build its struct loading. A field the manifest marks `secret` holds a credential afkd never prints (22.109).

### 5.9 Handle types

Handle types are declared by plugins (in the manifest) and by afkd for built-in payloads, never in config: `trello.Card`, `gitea.Pull_Request`, `webhook.Request`. They are cased as a type, like structs (2.4, 22.154), and install refuses a plugin whose manifest declares one that is not.

- A handle has read-only fields declared by its owner: `card.id`, `card.title`, `card.url`. A plugin's handle carries the values the plugin sent when it handed the item over, fixed for the run; reading a declared field the plugin did not send fails the run, naming the plugin and the field.
- A field may be typed with one of the plugin's own enums (16.3), a list of it or a map of it, `ticket.priority`, read and compared as any value of that enum, `ticket.priority == .urgent`; a member the plugin sends that its enum lacks is a malformed reply. A field may be one of the plugin's structs, which holds others and itself behind a `?` or a list (22.165), `update.message.chat.id`; a field is never read through a `T?`, so a reply is read as a local that is checked first (2.6), `reply := update.message.reply_to_message`, then `if reply != nil { … reply.text ?? "" … }`. Optional chaining is out of scope here and may follow.
- Handles can be passed, returned, stored in locals and compared: `==` is true when two name the same item, handed out by the same plugin under the same handle type and `key`. `id` and the other fields are not compared, so a handle read again after a change equals the one claimed (6.3). They cannot be constructed from a literal; they come from slot parameters (12.6) and from actions that return them.
- Actions that act on an item take its handle explicitly: `trello.move_to(card, "Review", at=Top)`. Passing a handle of the wrong type is a load error.
- Interpolating a handle is an error; interpolate a field: `#{card.title}`.

### 5.10 Built-in types

The runtime's own types live in `import "afkd"`, a webhook's request in `import "svc:webhook"`, a moment in time and a day of the week in `import "std:time"`, and each compiled-in agent kind's types in its `ai` package, `import "ai:claude"` and `import "ai:codex"` (3.4). `afkd.Process_Result` and the package error types are the ones of 5.4. No subtyping exists between any types.

| Type | Fields | Where it comes from |
| --- | --- | --- |
| `afkd.Run` | `id`, `scratch_dir`, `machine`, `service`, `instance` | run slots (12.6) |
| `afkd.Outcome` | `duration`, `error` | `on_done`, `on_park`, `on_fail` of tracker kinds |
| `<leaf>.Reply`, `<leaf>.<Kind>_Reply` | `value`, and the fields its manifest declares | the `.ok` of a call to an agent of a plugin's worker kind that declares reply fields (9.3) |
| `afkd.Scope` | none | withables (15) |
| `webhook.Request` | `method`, `path`, `body`, `headers` | webhook `on_run` |
| `afkd.Service` | `name` | `self`, service references; a daemon call takes its `name` (14.3) |
| `claude.Agent`, `claude.Session` | `cost`, `turns`, `duration` | references to a claude agent, and `claude.session` (9.3, 9.5) |
| `codex.Agent`, `codex.Session` | `turns`, `duration` | references to a codex agent, and `codex.session` |
| `<leaf>.Agent`, `<leaf>.<Kind>_Agent` | `duration` | references to an agent of a plugin's worker kind (9.3) |
| `afkd.Sandbox` | none | sandbox references |
| `afkd.Queue` | none | queue references |
| `afkd.Daemon` | none | `afkd.connect`, the daemon a daemon call reaches (14.4); a handle, as a session is |
| `time.Time` | none | `time.now`, `time.from_unix`, `time.today`, `time.add`, `time.parse` (14.8) |
| `time.Weekday` | none | `time.weekday` (14.8); the enum `daily`'s and `hourly`'s `day` takes (13.2) |
| `net.Http_Response` | `status`, `headers`, `body` | `net.http_get`, `net.http_post`, `net.http_request` (14.17); `status` is an int and `headers` a `map[str, str]` |
| `fs.Stat` | `size`, `modified`, `changed`, `is_file`, `is_dir`, `is_link` | `fs.stat` (14.2); `size` is an int, `modified` and `changed` are `time.Time`s and the rest bools |

Every built-in type but `afkd.Scope`, `afkd.Process_Result` and the error types of 5.4 among them, is an ordinary type: a parameter, a return value (one of several included), a struct field, a list or map item, a `T?` and a local may each be one, and it is copied like every value (5.6). Passing, returning or storing a result or an error is a use of it, so it raises no unused-value warning and no unread-result error (7.9). `afkd.Scope` is valid only directly after `with` (15.1), so it is never a parameter, return or field type. There is no subtyping: a `codex.Agent` does not fit a `claude.Agent` parameter, a `result[str, codex.Error]` a `result[str, claude.Error]` one, nor an `fs.Error` an `afkd.Daemon_Error` one. There is no kind-neutral agent type: different agents answer in different shapes, so a parameter that takes an agent names its kind, and a proc cannot take any agent. There is no `afkd.Agent`: `core.Agent` is gone, an unknown type. An agent's and a session's fields are what their calls have spent in the run (9.3).
 A session is a handle in the sense of 5.9: copies refer to one conversation, it does not interpolate, and `==` is true when two name the same conversation (9.5).

```
check :: proc(r: result[afkd.Process_Result, afkd.Process_Error]) -> bool {
  match r {
    .ok(_) => true
    .err(e) => {
      $ notify "tests failed: #{e.message}"
      false
    }
  }
}

passed := check(sh("cargo test", timeout=30m))
```

`afkd` is a std name like the others (3.4): a file that does not import it may name a local, a parameter or a top-level name `afkd`, a nested package such as `lib/afkd` binds it, and `core.Run` is an unknown type whose hint writes `afkd.Run`.

### 5.11 Struct constants

afkd and plugins declare the settings types that `service(kind)` bodies and the calls that make agents fill in. A config fills in one of its own structs (5.8) the same way: a constant of a struct is written at the top level as a settings body, as an agent or a service is, and is checked at load against the struct's fields.

```
Target :: struct {
  host:    str,
  retries: int = 3,
  notify:  str?,
  on_done: proc() = quiet,
}

quiet :: proc() { }

STAGING :: Target {
  host "staging.example.com"
  on_done proc() {
    $ ./notify.sh staging
  }
}

PRODUCTION :: Target {
  host    "example.com"
  retries 5
}

deploy :: proc(t: Target) {
  $ ./deploy.sh #{t.host}
  t.on_done()
}
```

**Declaring.**

- `Name :: struct { field: type, ... }` (5.8): a struct's name is cased as a type (2.4), its fields `lower_snake` (2.4), and its fields follow the list rules for commas (2.6). A struct declares at least one field.
- A field may carry a default, `retries: int = 3`: a load-time value of the field's type, as a constant's is (4.1): a literal, a constant, `env.get(…)`. A field typed `T?` may be left out, and is then `nil` (5.7).
- A field whose whole type is `proc(params)` or `proc(params) -> T` is a proc field, an ordinary value field. A value field may hold proc values inside a list or map, `checks: list[proc() -> bool]`, which a body fills by name: `checks lint, run_tests` (8.1).

**Filling in.**

- `NAME :: Struct { ... }` declares a struct constant, at the top level only. Its name is `UPPER_SNAKE` (2.4). The header is a struct `Target` of the file's package, or `deploy.Target` of a package it imports, itself or through a type alias that takes no type parameters. A header that names no struct is an error, `"Stage" is an enum, not a struct` or `"afkd.Run" is not a struct`, whose hint is `a settings body fills in a struct, declared with Name :: struct { field: type, … }`; the name is not judged then.
- The body is a settings body under every rule of 4.3: `key value`, one per line or separated by `;`; values are literals, constants, `env.get(…)`, lists and maps; a field of a user enum of plain members takes its member as the bare word (`stage stable`), in full (`Stage.stable`) or as a constant of it, and `.stable` is an error, `.stable is no setting value`, hint `write stable` (decision 278); so does an item of a list of it or an entry value of a map of it (`order [ canary, stable ]`, `by { web: canary }`), and a map keyed by it takes its members as keys (`counts { staging: 1 }`, for `counts: map[Target, int]`), another key being `Target has no member "stagng"`; a list field takes a lone item as a list of one; a field of a struct's type takes a struct constant by name. An unknown key is an error with a did-you-mean, and a key written twice an error naming both lines.
- A field with no default that is not a `T?` must be written. A defaulted field left out takes its default, and a `T?` left out is `nil`; `nil` may also be written.
- A proc field is written as a service's slot is (12.6), naming the field type's parameters: `on_done proc() { ... }`, `pick proc(xs) { return xs[0] ?? "" }`. Every parameter is named, in order, the names free and `_` skipping one; its type may be left out, and is then the field type's, and one that is written must be the field type's. The return type is the field type's, and is not written again.
- A proc field may instead name a proc of the field's whole type, its return type included, as a service's slot does (12.6): `pick first_host`, with `first_host :: proc(hosts: list[str]) -> str`. It runs as that proc, under the proc's own name, the call node a run's tree shows; the field keeps its node in the call graph, with an edge to the proc, so a service that calls the field reaches the agents the proc calls (8.2).
- A settings body inside a proc or slot is an error, `a settings body is written at the top level only`, whose hint writes the struct literal of the same fields.

**Using.**

- A struct constant is a value of its struct's type: a parameter `t: Target` takes one, `STAGING.host` reads a field, and `STAGING.on_done()` calls a proc field, in the caller's context as any proc call is (8.3).
- A constant list may hold struct constants by name: `TARGETS :: [ STAGING, PRODUCTION ]` is a `list[Target]`.
- Struct constants are fixed at load, like constants: assigning a field, through the constant's name or a parameter or local holding it, is an error.
- A struct's value is compared and interpolated as a struct's is (5.8): a struct holding a proc field does not compare.
- Struct constants are exported across packages like other definitions: `deploy.Target`, `deploy.STAGING`, `deploy.STAGING.on_done()`.
- A proc field written in place runs as a proc named `<CONSTANT>::<field>`, `STAGING::on_done` or `deploy.STAGING::on_done`, the call node a run's tree shows. A call of it is a proc call, which counts toward 8.2's depth limit, so it may call back into the proc that called it. It is a node of the call graph (8.2), and a call through a value of the field's proc type, `t.on_done()`, reaches it in every constant of the struct.
- A struct constant runs nothing by itself: it has no lifecycle and no trigger, and only code calls its proc fields.

The decisions behind these rules are 22.19.

### 5.12 Type aliases

```
/// One step of a check: a command, tried until it passes.
Step   :: proc(cmd: str, tries: int = _, ~pause: duration = _) -> bool
Paths  :: list[str]
Owners :: map[str, str]?
```

`Name :: type` declares a type alias: a second name for exactly the type written, with no new word. `Name[A, B] :: type` declares one that takes type parameters: written with its types, it names the type written with them in place.

- **Which `::` declares one.** A name cased as a type (2.4) with a type after `::` declares an alias, at the top level or in a block as a local definition (4.4). The type is any a parameter takes: a primitive, a `list`, `map` or `result`, a `T?`, a proc type, a struct, an enum, an afkd or agent type such as `afkd.Run` or `claude.Agent`, a plugin's handle type, another package's type (`shared.Step`) or another alias. What follows `::` is told by its spelling: a type that ends the line and whose name, if it is one, reads as a type's, a capital first and a lower-case letter in it. So `Step :: shared.Step` names a type, and `Step :: retry`, `Step :: MAX` and `Step :: Verdict.approved` are values. A name a constant may have too, a lone capital such as `A`, names a type only where no value is written so: `A :: list[A]` and `A :: B?` are aliases, and `A :: B` is a constant.
- **A proc type with no block.** A `::` with `proc(…)` declares a proc when a block opens on the header's line, and a type when the line ends first, whatever the name's case.
- **Misnamed.** An `Ada_Case` name with a value after `::` is `constant "Step" is not UPPER_SNAKE`, with the note `an Ada_Case name declares a type alias, and retry is not a type` and the hint `write STEP :: retry`, and a `PascalCase` one's (`DeployStep`) note reads `a PascalCase name declares a type alias, and retry is not a type`; a value over 40 bytes or over more than one line is written `…`. A `lower_snake` or `UPPER_SNAKE` name with a proc type and no block is `proc "step" has no block`, whose hint is `a proc needs a block, and a type alias is Ada_Case: Step :: proc(…)`. An alias out of case is `type alias "HTTP_REQUEST" is not cased as a type`, hinted as 2.4 says, and one with a global type's name is 5.1's error.
- **The same type.** An alias is the type it names, not a new one: a value of the one is a value of the other everywhere, in both directions, so `retry` fits `Step` as it fits the type written out, and a `list[str]` fits `Paths`. It goes wherever a type is written: a parameter, a return, an annotated local, a struct field, a list or map item, a `T?`, a proc type, `json.decode`'s type, `json.decode[Paths](text)`, and a call's reply type, `ask coder[Verdict](…)`. What it may name is judged as the type written out: `S :: afkd.Scope` is `afkd.Scope cannot be named by a type alias`, with 5.1's hint, and a handle type its plugin does not declare is the error a parameter's would be. An alias of a struct or an enum builds and names it as the type does, `Job{ … }` and `Mood.yes`. A struct field typed by an alias of a proc type holds a proc value, as a field written `name: proc(…)` does (5.11).
- **Type parameters.** `Slot[T] :: Box[T]` declares an alias with type parameters in brackets on its name, each named as a type is (2.4) and used anywhere in the type after `::`; it need not use them all, `Odd[T] :: Job`. Where a type is written it is written with its types, and `Slot[int]` is its type with `int` in place of `T`, everywhere and in both directions, as above: `Swap[A, B] :: Pair[B, A]` reorders a struct's types and `Parsed[T] :: result[T, json.Error]` fills in one of `result`'s. A bare `Slot` there, or another count, is `Slot takes 1 type: write Slot[…]`, as a bare generic struct is (5.8). An alias with no brackets on its name names one whole type, so a generic struct in it is written with all its types, `Ints :: Box[int]`; a bare one, `Slot :: Box`, is `Box takes 1 type: write Box[…]`, whose hint is `write Slot[T] :: Box[T]`, and brackets after such an alias, `Ints[str]`, are `Ints takes no types: it is Box[int]`, and so after an alias of an agent or session type, which takes no reply type (9.3): `Bot[Verdict]` with `Bot :: claude.Agent` is `Bot takes no reply type`. An alias that takes type parameters is a type of its own, so even one whose type is a bare name, `Odd[T] :: Job`, is never read as the declaration it names. A literal through an alias of a generic struct builds the struct: through one with no brackets with the types it names, `Ints{ value: 1, seen: [ ] }`, and through one with type parameters reading the alias's own as 5.8 reads a struct's, from brackets after its name, `Slot[int]{ … }`, then the type expected, then the struct's fields, so with `Dup[T] :: Pair[T, T]`, `Dup{ first: 1, second: 2 }` is a `Pair[int, int]` and one whose fields give `T` two types is a mismatch. A name among its type parameters reads as a type after `::`, so `Id[T] :: T` is an alias, and in its type it is the type parameter before any type of its name, as a proc's is (8.7). Such an alias is declared at the top level; one in a block is `a type alias with type parameters is declared at the top level`.
- **Not a value.** Read as a value an alias is `type alias "Paths" is a type, not a value`, whose hint is `write a value of the type it names`; called it is `type alias "Step" is not callable`, whose hint is `declare a parameter of type Step and call that`; and assigned to it is `cannot assign to type alias "Paths"`.
- **Messages.** A mismatch names the type its place wants as the code wrote it, the alias where the alias was written: a parameter's, a return's, a struct field's, an annotated local's or a parameter default's, so `expected Step`, `expected list[Step]` or `expected proc(dir: Paths) -> bool`. Under the note that says where the place is declared comes one note for each alias the type names, in the order written, writing out the type it stands for and where it is declared: `expected Step, found proc(cmd: str) -> bool`, then `Step is proc(cmd: str, tries: int = _, ~pause: duration = _) -> bool (daemon.afk:2)`. The found type is the value's, which names no alias, and a place written with no alias reads as before. A struct literal and an enum member written through an alias name it the same way, with the same note: `Pal is missing field "x"`, `Pal has no field "y"`, `Mood has no member "maybe"`, `Mood.failed takes 1 value`. An alias with type parameters is named as written, `expected Slot[int]`, and its note writes them: `Slot[T] is Box[T] (daemon.afk:4)`.
- **Descriptions.** `///` lines above an alias are its description (2.2), and a call's schema carries them at each position written as the alias, as a struct's are (9.3): the call's `[T]` itself, a struct field's type, a list's or map's item and under `?`, and so does a position written as an alias with its types, `Labels[str]`. Where texts meet, a field's comes first, then the alias's, then an enum's, a blank line between each.
- **No cycles.** An alias that reaches itself through the aliases its type names, `A :: list[A]`, or `Left :: Right` with `Right :: Left`, is an error at the chain's first alias in source order, naming the chain, `alias cycle: Left -> Right -> Left`, whose hint is `an alias names a type that already exists; declare a struct for a type that holds itself`. An alias with type parameters is held to it alike, `Loop[T] :: list[Loop[T]]` is `alias cycle: Loop -> Loop`. A struct or an enum ends a chain, so `Tree :: struct { kids: Kids }` with `Kids :: list[Tree]` loads, and so does `Forest :: list[Tree[int]]` for a generic `Tree`.
- **Bounded.** An alias's type, and the type an alias with type parameters makes with the types it is given, is made of at most 256 types, an instance's bound on its parts (8.7). Only a chain of aliases makes a type grow faster than its text, and only in its parts, so a deep type written through an alias, `Deep` or `Slot[Deep]`, loads as it does written out. Past it is an error at the type so written, `Pair[Half57, Half57] is a type made of more than 256 types` or `Twice57[Pair[T, T]] is a type made of more than 256 types`, whose hint is `write a smaller type, or alias types that do not grow at each step`, and the alias is unknown from there on: a chain of aliases whose type doubles at each step is reported once, where it first passes it, and every alias that names it is unknown with nothing more said.
- **Packages.** An alias is a top-level name of its package, reached from another as `shared.Step`, as a struct is (3.5).
- **Formatting.** `afkd fmt` keeps an alias on one line, however long, and lines up the `::` of consecutive aliases and constants, an alias's brackets counted: `Slot[T]   :: Box[T]`.

## 6. Expressions

### 6.1 Precedence

From tightest to loosest. Operators on one level associate left to right.

| Level | Operators | Operands |
| --- | --- | --- |
| 1 | literals, names, `( )`, call `f(...)`, `ask f(...)`, field `a.b`, index `a[i]`, `if … else`, `match`, `with` (7.1) | `ask` takes a call to an agent or a session (9.3) |
| 2 | unary `-`, unary `!` | `-` on `int`, `float`, `duration`; `!` on a condition |
| 3 | `*` `/` | `int`; `float` |
| 4 | `+` `-` | `int`; `float`; `duration` with `duration`; `str` with `str` |
| 5 | `\|>` | any left side; a name or a call on the right (6.8) |
| 6 | `??` | a `T?` left side (6.4) |
| 7 | `==` `!=` `<` `<=` `>` `>=` | see 6.3; never chained |
| 8 | `&&` | conditions, short-circuit |
| 9 | `\|\|` | conditions, short-circuit |

`!` binds tighter than comparison, as in C: `!a == b` is `(!a) == b`. Write `!(a == b)`, or better `a != b`. `!` binds a call, so `!list.contains(xs, x)` and `!map.has_key(m, k)` need no parentheses. `|>` sits between `+ -` and `??`: `a |> f |> g` is `g(f(a))`, `n + 1 |> int.to_str` pipes the sum, `s |> int.from_str ?? 0` falls back on the parse, and `xs |> len == 0` compares the length. `!` binds tighter than `|>` too, so a negated pipe is written `!(xs |> list.contains(x))`. `a < b < c` is an error. `<-` is no operator: `critic <- p` is a load error, `` unexpected `<-` ``, whose hint writes the call, `ask critic(p)` (9.3). `&&` and `||` inside a `sh("...")` string belong to the shell and are never parsed by afkd.

### 6.2 Arithmetic

- `int` supports `+ - * /`. `/` truncates toward zero. Division by zero fails the run. Overflow of the 64-bit range fails the run.
- `float` supports `+ - * /` and unary `-`. `/` is true division. A result that would be NaN or infinite fails the run: division by zero (`0.0 / 0.0` too) and overflow past the largest double. In a constant it is a load error.
- `int` and `float` never mix: `1 + 0.5` is an error whose hint writes `float(1) + 0.5`. Convert with the prelude's `float(x)` and `int(x)` (14.1).
- `duration` supports `+` and `-` with another duration, and unary `-`. There is no `*` or `/` on durations and no mixing with `int`.
- `+` takes no lists: `a + b` on two lists is a load error at the `+`, `+ takes no lists`, whose hint writes the call, `list.concat(a, b)` (14.22). It replaces the flattening `@LIST` splice of the language before 1: `list.concat(TRUST, [ "/etc/resolv.conf" ])`.
- `str + str` joins two strings: `BASE + "/api"`. Nothing converts implicitly: `"n=" + 3` and `count + "x"` are errors whose hint writes one interpolated string (`"n=3"`, `"#{count}x"`); interpolation, `"n=#{n}"`, is how a string is built from another type. `-`, `*` and `/` take no strings, and `list + str` is an error like any other operand `+` does not take.

### 6.3 Comparison

- `==` and `!=` compare two values of the same type: ints, floats (`-0.0 == 0.0`), bools, strings, values of one enum (5.2, member and values both for a member that carries values, when every place's type compares), durations, lists and maps (deep), structs (every field, 5.8), handles (same item: plugin, handle type and `key`, 5.9), readings of the clock (the same reading, 14.8) and definitions (same definition). Comparing across types is an error.
- `<` `<=` `>` `>=` order ints, floats, durations, strings (byte-wise) and `time.Time` values (by when they are, 14.8). An int and a float are never compared: convert one (6.2).
- There is no membership operator: `list.contains(xs, x)` tests a list's items and `map.has_key(m, key)` a map's keys (14.22). `in` belongs to the `for` header (7.5) alone, and `x in xs` where a comparison stands is a load error whose hint writes the call, `!(x in xs)` one whose hint writes `!list.contains(xs, x)`.
- Proc values (8.1) never compare with `==` or `!=`, nor are they found by `list.contains`: a proc is code, not data. A struct with a proc field does not compare either, since a struct compares only when every field does. A `proc(...)?` compares with `nil` and nothing else.
- A `T?` compares with `nil`, with a `T` and with another `T?` (5.7). `nil` equals only `nil`, so a struct whose `T?` field is `nil` equals one whose field is `nil` too. `x == nil` with a plain `T` is an error, since it is never `nil`, and so is `nil == nil`.

### 6.4 `??`

`left ?? right` evaluates to `left`, or to `right` when `left` is `nil` (5.7). On a `result[T, E]` (5.4) it evaluates to the `.ok` value, or to `right` on `.err`, so `lane_of(name) ?? 0` is an `int`. Otherwise the left side is a `T?`: a `T?` local, parameter or call, a map read `m["k"]` or `m[key]`, a list read `xs[i]`, or `env.get(name)`. An empty variable is `""`, not `nil`, so `??` keeps it. It is not a falsy check: a left side that is never `nil`, such as `false ?? true` or `REPO ?? ""` for a `str` constant `REPO`, is an error. A std call that can fail returns a result (7.9), so `int.from_str(s) ?? 0` and `fs.read_file(p) ?? ""` read its `.ok` value, or the fallback on `.err`.

The right side is the `T` the result takes when the left is `nil`, so `x ?? fallback` is a `T`. A right side that is a `T?` itself makes the result a `T?`, which is how `a ?? b ?? c` chains: `(a ?? b) ?? c`. `x ?? nil` is an error, since it says nothing, except on a result whose `T` is a `T?` itself, such as `git.current_branch()`'s `result[str?, git.Error]`, where `?? nil` gives that `str?`.

The right side may be `fail(…)`, which never gives a value (7.10): `branch := state["branch"] ?? fail("no branch")` is a plain `str`, and the `fail` runs only when the left is `nil`. At load, in a constant, a setting or a plugin's config file, it fails the load (4.1).

A `result[T, E]?` is a `T?` like any other, so `??` gives the right side on `nil` alone and keeps an `.ok` or an `.err` whole: with `lane_of` returning a `result[int, str]?`, `lane_of(name) ?? .err("no lane")` is a `result[int, str]`, which a `match` or a second `??` reads.

```
hook := env.get("HOOK_API") ?? "dev-hook"
port := ports["web"] ?? 8788         // ports is a local map[str, int]
first := args[0] ?? ""               // args is a list[str]
label := name ?? alias ?? "unnamed"  // name and alias are str?
branch := state["branch"] ?? fail("no branch")  // state is a local map[str, str]
```

### 6.5 Field access and indexing

- `m[key]` reads a map's key, any key of its key type: `m["b"]`, `m[name]`, `m["x-#{n}"]`, `m["web-ui"]`, and `counts[.staging]` for a `map[Target, int]`, where a `.member` takes the map's enum. In code and on a settings line alike, `m.b` on a map is a load error, one per path, whose hint writes the whole path in brackets, each key as the map's key type takes it: `SITES.blog.dir` is `write SITES["blog"]["dir"]`, `counts.staging` is `write counts[.staging]`, and `m.b = v` is `write m["b"] = v`. So a dot always reads a field, a member or a copy, never a key.
- A key read is a `V?` (5.7), off a constant as off a local, a parameter or a literal: a missing key is `nil`. A literal key path off a constant (`SITES["blog"]`, `SITES["web-ui"]`) is checked at load besides, in code and in a setting as in a constant, and a key the constant lacks is a load error, on the left of `??` too. Parentheses around the base, a part of the path or a key change nothing. A read past a key, `SITES["blog"]["dir"]`, indexes a `V?`, which is 5.7's error: give the key a fallback or read it into a local first.
- `a.b` on a struct, a struct constant, a handle or a built-in value reads a field (5.8-5.11). On a package, std package or plugin it selects a member (3.5). On a service's instance copies it selects a member (12.5).
- `xs[i]` indexes a list from `0`. A list read is a `T?` for a list of `T`, as a key read is (5.7): the item, or `nil` for a negative index or one at or past `len(xs)`. It is read as any `T?` is, with `??`, a check against `nil` or a local that narrows once, and it fails nothing: `xs[5] ?? "none"` is `"none"` for a list of two.
- A read past an index, `xs[0][1]` or `xs[0].name`, indexes or reads a `T?`, which is 5.7's error: read the item into a local or give it a fallback first.
- A literal index off a constant list, an int literal or `-` before one, with parentheses seen through, such as `PORTS[5]`, is checked at load besides, in code, in a setting and in a constant, on the left of `??` too. One the list lacks is the load error `index 5 is out of range for a list of 3 items`. A list literal's read, a computed index, an index held in a name and a read off a local copy of the constant are read at run time, `nil` when missing.

### 6.6 Calls

```
r := sh("cargo test", timeout=10m)
made := fs.make_dir("cache/tmp", parents=true)
_ = afkd.stop("develop", wait=true, timeout=5m)
```

- Arguments bind positionally, in order. A parameter declared with `~` (8.1) is named-only, and a call passes it as `name=value`, without the `~`: the `~` is the signature's, and the `=` already says the argument is named. `sh("x", timeout=5m)` is the one spelling: `sh("x", 5m)` is an error because `sh` declares `~timeout`, and `sh("x", ~timeout=5m)` is `a named argument takes no ~`, whose hint writes `timeout=5m`. The rule is the same for procs, std functions, plugin actions, withables, and agents, sessions and calls to either. A positional parameter passed by name, `retry(cmd="make")`, is `cmd is positional`, whose hint is `pass it in its place`.
- **No short form.** `~timeout` alone is `a named argument takes no ~` too, whose hint writes `timeout=timeout`; `~cfg.timeout` and `~pick()` are the same error, whose hints write `timeout=cfg.timeout` and `name=pick()`. `afkd fmt` keeps `timeout=timeout` as written. A positional argument past the positional parameters is the error of the first named-only parameter that takes its type, or for `.member` the first whose enum has it, `model is named-only`, whose hint writes it by name. When none takes it, the error counts the positional parameters and the hint lists the named-only ones.
- A positional argument after a named one, an unknown name, a missing required parameter and a type mismatch are errors.
- **A `mut` argument.** A parameter declared `mut` (8.1) is the caller's variable, so the call writes `mut` before its argument, `push(mut problems, "x")`, and after a name given to it, `xs=mut problems`, which binds as any positional parameter passed by name does, `xs is positional`. The argument is a place an assignment may change (7.3): a name declared `mut` (7.2), or a field or an item reached through one, `mut card.labels`, `mut runs[i]`. The call is copy-in, copy-out (5.6): the place is resolved once, at the call, its value goes in as the parameter, and when the callee returns the parameter's final value is written back to the place. On a fault in the callee nothing is written back, and the run fails anyway. A call that passes a variable `mut` ends every narrowing of it, as an assignment does (5.7), and a loop's narrowing, an agent's `tools` that follows a local (9.8) and the `sh` interpolation lint (18.3) read it as one.
- **Its errors.** A `mut` parameter given an argument written without `mut` is `` xs of push is mut, so the call changes it ``, at the argument, whose hint writes the call with it: `write push(mut problems, …)`, the callee, `…, ` for the arguments before it and `, …` for those after. A `mut` before an argument whose parameter is not `mut` is `` xs of push is not mut ``, at the `mut`, whose hint is `drop the mut`; so is a `mut` before an argument of a prelude or std function but `list.push`'s `xs`, which is the one std `mut` parameter (14.22), a plugin action or an agent, none of which has a `mut` parameter, and a piped value is never `mut`, so `xs |> push("x")` is the first error. An argument written `mut` that is no place a call may change, a loop variable, a constant, a call or a literal, is `` `len(xs)` is not mut ``, with the hint `copy it into a local with mut copy := len(xs), and pass that`; a name not declared `mut`, or a field or an item of one, is the error 7.2 gives it, `` `problems` is not mut ``, hinted `declare it mut problems := …` for a local and, for a parameter, the parameter as written with `mut` in front, since passing it on changes the caller's variable; a local an inline proc copied when it was made (22.134), passed `mut` inside that proc, is 271's copy error, `` prefix is a copy the proc took when it was made, and cannot be assigned ``, with its hint. The place's declared type is exactly the parameter's, `same` as 8.1 says a proc type is, so a `str` variable is no `str?` one for a callee that may set `nil`: `` mut s of clear is a str?, and name is a str ``, whose hint is `a mut argument has its parameter's type: pass a str? variable`. One call passes a variable `mut` once: two places where one holds the other, `mut a` with `mut a.items`, and two items of one list, `mut xs[0]` with `mut xs[1]`, since an index is not known until the call runs, are `a is passed mut twice`, at the second with a note at the first, whose hint is `pass it once`. A `mut` before an argument of a call that has no parameter to take it, such as `fn.partial` (8.6), is `` `mut` passes a variable only to a mut parameter ``, whose hint is `drop the mut`.
- A multi-line argument list follows the trailing-comma rule of 2.6.
- Procs, values of a proc type (8.1), agents, sessions (9.5), prelude functions, std functions and plugin actions are callable. An agent or a session is called with its prompt, with `ask` in front of the call, `ask critic(prompt)` (9.3); the same call without it is a load error.
- A value of a proc type is called as the proc it holds is, `f(x)`, `c.run(dir)`, `step(dir)`: its arguments bind as a direct call's do, positional ones in order and `~` ones by name, against the parameters its type writes (5.1), and a parameter the type marks `= _` may be left out, the proc the value holds filling it with its own default when the call runs. A call that fails through a value fails with a direct call's message, the callee named as written: `missing argument via of f`, `tries is positional`. One whose type returns nothing is called only as a statement, and one that returns several values only on the right of a destructuring.
- A call is an expression, and never fails the run by itself: its failure is a value the caller checks (7.9). A call whose one value is a result that is never used is a load error, and a call whose value is any other is a warning (7.9, 22.160).
- A call to a proc that returns several values (7.6) stands only on the right of a destructuring `a, b := f()` or `a, b = f()`, or of `_ = f()`. Anywhere one value is expected (an argument, an operand, an interpolation, a condition, an agent's prompt, a list item, a field) it is an error naming the count. Its values are never spread: `g(f())` and `return f()` pass one value.
- A std call that can fail and gives a value (`fs.read_file`, `afkd.get_capacity`, `git.is_merged`, `git.rev_parse`, `git.current_branch`, `git.is_clean`, `git.changed_files`, `time.parse`, `int.from_str`, `float.from_str`, `bool.from_str`, `json.decode`, `fs.sha256`, the `re` calls, the `csv` decoders and the `net` calls) returns one `result[T, E]` (5.4, 7.9): it is one value wherever it stands, and a destructuring of it, `text, err := fs.read_file(p)`, is the load error `fs.read_file(p) gives one result[str, fs.Error], not 2 values`, whose hint writes the `match` with the destructuring's own names: `match it: match fs.read_file(p) { .ok(text) => …; .err(err) => … }`. An assignment's targets are declared already, so for `text, err = fs.read_file(p)` the arms bind `v` and `e` and assign them: `.ok(v) => text = v; .err(e) => err = e`.

### 6.7 Prelude helpers

- `len(x) -> int`: items in a list, entries in a map, or characters in a string.
- `float(x: int) -> float` and `int(x: float) -> int`: the only conversions between the two number types (6.2).
- Text becomes a number with `int.from_str(s)` and `float.from_str(s)` (14.9), which return a result of the number and an `int.Error` or a `float.Error`, and a number becomes text with `int.to_str(n)` and `float.to_str(x)`, as `#{n}` writes it. Text becomes a `bool` with `bool.from_str(s)`, which reads only `true` and `false` and returns a result with a `bool.Error`, and a flag with `bool.parse_str(s)`, which reads `yes`, `On` or `1` too and gives `nil` for anything else; `bool.to_str(b)` is the text `#{b}` writes.
- The functions of one kind of collection are the packages' own, `std:list` and `std:map` (14.22), as `str.split` is `std:str`'s: `map.delete(mut m, key)` removes a key from the caller's map through a `mut` parameter, as `list.push` adds to a list, a missing key being a no-op, and is a statement only; `map.has_key(m, key) -> bool` is true when map `m` holds `key`, of the map's key type, so a member key takes the map's enum, `map.has_key(counts, Staging)`; `list.contains(xs, x) -> bool` is true when an item of list `xs` equals `x` by `==` (6.3), `x` typed as the list's item, so a member takes the list's enum and an item of another type is an error naming both, and an empty `[ ]` takes its item type from `x`. Both run at load (4.1), as `len` does, so a constant, top-level or local (4.4), may test membership; a field's default (5.8) and a constant agent's argument (9.1) call nothing but `env.get(…)`.
- `list.sort(xs) -> list[T]` is a `list[str]` in byte-wise order (4.6), or a `list[int]` or `list[float]` from least to greatest, stable, so `-0.0` and `0.0` keep their order, any other item type being an error; `list.reverse(xs) -> list[T]` gives the items last first; `list.unique(xs) -> list[T]` is `xs` without an item `==` an earlier one (6.3), the first of each kept in order, its items comparable.
- `list.slice(xs, from: int, ~to: int? = nil) -> list[T]` gives the items from `from` up to but not including `to`, `nil` being the end, and `str.slice(s, from: int, ~to: int? = nil) -> str` the characters of a string as `len` counts them. Each index is clamped into `0..len`, so a negative one is `0`, one past the end is the end, and a `to` at or below `from` gives `[ ]` or `""`. Nothing counts from the end, and neither fails.
- `map.keys(m) -> list[K]` is map `m`'s keys, of the map's key type, in byte-wise order, so an enum key comes back as its enum's member; `map.values(m) -> list[V]` its values in that same order.
- None of these can fail, so each returns one value; each gives a new value and leaves its argument as it was, and each runs at load (4.1) but `map.delete`. A result has its argument's type: `list.sort` of a `list[int]` is a `list[int]`, `map.values` of a `map[str, float]` a `list[float]`, `map.keys` of a `map[Target, float]` a `list[Target]`. An empty `[ ]` gets no item type from them, so `list.sort([ ])` and `list.reverse([ ])` are the error of an empty list with no context (5.3).
- `fail(reason: str = "failed") -> !`: ends the run with a fault (7.10). It never returns, so it stands wherever a value of any type is expected.
- `inspect(x: T, ~want: str? = nil)`: in a test, writes `x` as source on one line and fails the test unless that text is `want` (3.8). A statement only, which returns nothing, and only a test may call it: anywhere else it is the load error `inspect is only for tests`. It does not run at load (4.1).

### 6.8 `|>`

```
match (lines[1] ?? "") |> str.trim |> int.from_str {
  .ok(kib) => kib
  .err(_) => fail("df printed no figure: #{out}")
}
```

- `x |> f` is the call `f(x)`, and `x |> f(a, b=c)` is the call `f(x, a, b=c)`: the left side goes in as the first positional argument, in front of any the call writes. std takes the value a call works on as its first argument (`str.trim(s)`, `int.from_str(s)`, `str.split(s, "-")`, `fs.stat(p)`), so a chain of calls reads in the order it runs: the example trims, then parses, where `int.from_str(str.trim(lines[1] ?? ""))` writes the two the other way round.
- The right side is a name of anything callable, as a call's callee is (6.6, 9.3): a proc, a package's or std's proc (`str.trim`), a prelude conversion (`int`), or a proc-typed local or parameter. An agent or a session is no right side: it is asked with `ask`, so `p |> critic` is the load error `critic is an agent, call it with ask`, whose hint writes `ask critic(p)`, and `p |> ask critic` is no syntax. Or it is a call of one, whose arguments follow the piped one. Empty parentheses add nothing, so `x |> f()` is `x |> f`; a name with types in brackets is called with them, `text |> json.decode[Row]()`.
- Everything after that is the call written out: argument binding, defaults, named-only arguments, types, the result it returns and every diagnostic, which names the callee as 6.6 does (`expected str, found int`, `missing argument …`). A diagnostic about an argument sits on that argument; one about the call as a whole spans the pipe from its left side.
- A right side that is no name and no call, such as a literal, `a + b`, `xs[0]` or `(f)`, is a load error at it, `right side of |> is not a call`, whose hint is ``write a name or a call after `|>`: `x |> f` or `x |> f(a)` ``.
- **Formatting.** `afkd fmt` writes one space on each side of `|>`. A chain that does not fit the line limit is broken before each `|>`, one step a line, each indented one level under the line the chain starts on; a line that starts with `|>` continues the one before (2.3).

## 7. Statements

Statements appear in proc bodies and code slots, and run in order.

### 7.1 Blocks

`{ ... }` groups statements and opens a scope. A bare block is itself a statement and gives nothing; its main use is grouping several steps into one `parallel` branch (7.7). A block may also hold `::` definitions, visible in the whole block (4.4).

A block whose value is used gives the value of its last statement when that statement is an expression, and no value otherwise, as a Rust block does. Such a block is the body of a proc with one return type, `-> T`, which returns that value (7.6), and a branch of an `if … else` (7.4), an arm of a `match` (7.12) or the block of a `with` (7.8) whose value is used: where an expression stands, or as the last statement of a block whose value is used.

- An `if … else`, a `match` or a `with` as that last statement gives the value its blocks give. When none of its blocks gives a value, it is a statement and the block gives nothing.
- A branch that ends its path, by `return`, `break`, `continue` or a call typed `!` such as `fail(…)` (7.10), gives no value and fits beside a branch of any type. Its `return`, `break` or `continue` leaves the statement the value stands in, as on a line of its own.
- A value that is not a call, such as `x + 1` or a string, stands alone only as the last statement of a block whose value is used; anywhere else it is 7.9's error.
- A bare `{ … }` where an expression stands is a map literal (2.6), never a block.
- In a proc without `-> T`, a proc with `-> (A, B)`, a slot, a `parallel` branch and a `for` body, the last statement is a statement, and 7.9's unused-result error and unused-value warning hold for it. A `$` line is never a value.
- An `if`, `match` or `with` value is code, so a constant, a parameter's default and a setting, all evaluated at load, cannot be one (4.1, 8.1, 19.1).

### 7.2 Declaring locals: `:=`

```
verdict := gate(run, "plan", build="20-plan-build.md", critique="21-plan-critique.md")
mut last_failure := ""
mut hint: str? = nil
reply: result[str, claude.Error] = ask coder(task)
```

- `name := expr` declares a new local, typed by `expr`, visible to the end of its block.
- **A name is immutable unless it is declared `mut`.** `mut n := 0` declares a local that may change, `mut hint: str? = nil` a typed one, and a name that is not `mut` holds what it was given to the end of its block. Whatever changes a name, an assignment (7.3) or a change to one of its fields or items, needs the `mut` (5.6). `mut` stands before the name it marks, and the same holds for a name an arm binds (7.12) and for a parameter (8.1).
- A change to a name that is not declared `mut` is a load error at the target, `` `x` is not mut ``, whose hint is `declare it mut x := …` for a local and, for a parameter, `copy it into a local with mut copy := tries, and change that`, a proc changing what it is given in a local of its own; for a name an arm binds it is `write mut before it where the arm binds it: mut x`. A place passed with `mut` (6.6) is a change too: a parameter passed on that way gets the hint that makes it the caller's variable, the parameter as written with `mut` in front, `declare it mut tries: int`. Code written as a slot without its `proc` and parentheses is reported once as that mistake, so it reports no `mut` error.
- A name declared `mut` that nothing changes is a warning beside 18.3's, `` `x` is mut but never changed ``, with the hint `drop the mut` (`unused-mut`). A `mut` parameter the proc only reads is that warning, and one it passes on with `mut` is changed.
- A local, a loop variable or a name an arm binds that nothing reads is a load error, `` local `x` is never read `` or `` loop variable `x` is never read ``, and a parameter that nothing reads a warning beside it, `` parameter `x` is never read `` (`unused-parameter`), each at the name, with the hint `rename it _x if it is unread on purpose` (22.160). A name that starts with one `_` is never reported, and a `~` parameter is exempt, its name being part of its proc's type. The `args` of a script's `main` that is never read is hinted `drop it: write main :: proc()`.
- `name: T = expr` declares a new local of type `T`, visible as a `:=` local is (Odin's `x: T = v`). Its value is checked against `T` as a parameter's default is (5.3), so `ratio: float = 1` is an error; `T` may be a `T?`, which types a `nil` value, so `hint: str? = nil` is legal where `hint := nil` is not. A `$` command may be the value, as after `:=` (7.11). A `json.decode` without brackets that is the left side of a `??` in the value reads `T` (14.10): `rows: list[Row] = json.decode(raw) ?? [ ]` decodes a `list[Row]`.
- `name: T` with no value is an error: a local needs a value. Only one plain name takes a type: there is no typed destructuring, and `m["k"]: T = v` is not this form.
- Inside braces, an `IDENT :` whose line reaches an `=` outside any brackets, before a `,`, `;` or `}`, is a typed local, so the braces are a block: `if ok { said: str = ask a(t) ?? "" }`. No map entry or struct field holds a bare `=`, so `Repo{ path: p }` and a setting's `{ GH_TOKEN: TOKEN }` keep their meaning.
- `afkd fmt` keeps the annotation as written; unlike a parameter's (8.1), it is never rewritten to `:=`.
- The name MUST NOT already exist in the same block, in any enclosing block of the same proc or slot, as a parameter, or as a local definition in scope (4.4). The error for the same-block case hints "use `=` to reassign" when the first is `mut` and otherwise "declare the first mut, mut x := …, and assign it with `=`". It may be a top-level name of the package, a name the file imports or a prelude function's name, which it shadows to the end of its block (3.5).

A call to a proc that returns several values (7.6) is taken apart by a destructuring:

```
split :: proc(s: str) -> str, str {
  return "a", "b"
}

head, tail := split(line)   // head is "a", tail is "b"
first, _ := split(line)     // `_` drops the second value
a, mut b := split(line)     // only `b` may change
```

- `a, b := f()` declares one new local per value, in order, each typed by its value. The rules for one name hold for each, so `mut` stands before each name it marks: `a, mut b := f()`.
- There MUST be exactly as many names as values. A count mismatch is an error naming both counts.
- `_` drops its value and declares nothing. A destructuring of only `_`s is an error: drop every value with `_ = f()`. `_ := expr` alone is an error too.

### 7.3 Assignment: `=`

- `name = expr` assigns an existing local or parameter declared `mut` (7.2). The type MUST match.
- `m["k"] = expr`, `m[key] = expr` and `xs[i] = expr` assign into a local collection (5.6), and `s.field = expr` into a field of a local struct; each needs the `mut` of the name it is rooted at.
- Every change needs that `mut`: `=`, a destructuring `=`, a field or item target at any depth, and a place passed to a call with `mut` (6.6) (5.6), `map.delete(mut m, k)` among them. A change to a name that is not `mut` is `` `x` is not mut `` (7.2).
- `=` is the one way to give a place a value: `n = n + 1`, `label = label + " ✓"`, `pause = pause - 10s`. A list grows by `list.push(mut xs, item)` and joins another by `list.concat(a, b)` (14.22), and a map's number changes by `m[k] = (m[k] ?? 0) + v`.
- There is no `+=` and no `-=`, and no other `<op>=` (`*=`, `/=`, `&&=`, `||=`, `??=`): each is a load error at the operator, `there is no +=`, whatever the place holds. Its hint writes the assignment out: `n = n + 1`, `left = left - 5s`, `label = label + " ✓"`, `m[k] = m[k] + v`, the value in parentheses when it is itself a binary expression, `n = n - (1 + 2)`. On a list, `xs += [ item ]` with one item written in place gets `list.push(mut xs, item)`, and any other `xs += ys` gets `xs = list.concat(xs, ys)`. The decision is 22.138.
- `x = nil` takes `nil` when `x` is a `T?`, and ends any narrowing of `x` (5.7).
- Assigning to a constant, definition, loop variable or anything in another package is an error. The loop variable's hint is `copy it into a local with mut copy := <name>, and change that`, a constant's `constants are immutable; copy it into a local with mut copy := <name>, and change that`, and a package's, plugin's, std's or prelude's `declare a local with mut name := … and assign to that`.
- `a, b = f()` assigns a multi-value call's values in order. Each target is one `=` takes, a local or parameter, a field or item of one, or `_`, which drops its value. The count rules of 7.2 hold.
- `_ = expr` evaluates `expr` and drops its value, all of a multi-value call's values included, on purpose: it is how a result is left unread without 7.9's load error, and it silences 18.3's unused-value warning (7.9, 22.160).

### 7.4 `if`

```
if verdict == .blocked {
  fail("card unimplementable as written - see card comment")
} else if verdict == .rejected {
  fail("plan not approved within retries")
}
```

Conditions follow 5.5. Braces are required, parentheses are not. `else` and `else if` follow the closing `}` on the same line.

An `if` with an `else` is a value where an expression stands, the value of the branch that runs (7.1):

```
word := if n < 0 { "minus" } else if n == 0 { "zero" } else { "plus" }
```

- Every branch gives one type. Without a context, a later branch of another type is `expected str, found int` at its value, with the note `the first branch gives str (<path>:<line>)`. A typed local, a parameter or a return type gives each branch its type, so one branch's `nil` fits a `T?`.
- An `if` without `else` gives no value: where a value stands it is `an if used as a value needs an else`, whose hint adds the `else`.
- A branch whose last line gives nothing is `the if is used as a value, but this branch's last line gives nothing`.

A check against `nil` narrows a `T?` local or parameter to its `T` where the check holds (5.7):

```
if hint == nil {
  return
}
io.println(hint)          // hint is a string from here on

if problem != nil && problem.reason != "" {
  fail(problem.reason)
}
```

### 7.5 `for`

| Form | Binds |
| --- | --- |
| `for v in list` | each item |
| `for i, v in list` | index from 0, item |
| `for v in map` | each value |
| `for k, v in map` | key, value |
| `for k, _ in map` | key only |
| `for i in a..<b` | ints from `a` up to `b - 1` |
| `for _ in 0..<3` | nothing; repeats 3 times |

- One name always binds the value; a second name puts the key or index in front.
- `..<` is the only range operator. There is no inclusive form.
- Maps iterate in byte-wise key order.
- The collection and range bounds are evaluated once, before the first iteration. A range with `b <= a` runs zero times.
- Loop variables are fresh per iteration and cannot be assigned.
- `break` leaves the innermost `for`.
- `continue` ends the innermost `for`'s iteration and goes on with its next: `if line == "" { continue }` skips the rest of the body for that item. It and `break` are statements of a `for` only: outside one, or out of a `parallel` branch (7.7), each is an error, and code after either in the same block never runs (18.3).
- Every loop is bounded: there is no `while` and no condition-only `for`. Poll with `for _ in 0..<n { if afkd.is_stopping() { break } ... time.sleep(...) }`: a stop wakes the sleep at once, and the check ends the loop rather than run its remaining iterations back to back (12.3, 14.4).
- A `for` loops only in a proc's or slot's block; at the top level of a file it is an error (4).

### 7.6 `return`

- In a proc with `-> T`, the body's last expression is the value the proc returns (7.1), and `return expr` ends the proc early with a value of type `T`. Every path MUST end on its value, a `return` or a statement that is a call typed `!` (7.10). A last line that gives nothing, a call that returns nothing or a `$` line, is `proc "<name>" returns <type>, but its last line gives nothing`; a `$` value is returned with `return $ …`. A last expression of another type is the mismatch a `return` of it would be. `afkd fmt` drops the `return` of a `return expr` that ends the body, or ends a block of a last `if … else`, `match` or `with`, and drops the bare `return` that ends a declared proc that returns nothing, in the same places, its comments kept, and keeps an early `return`, `return a, b`, `return $ …`, a slot's `return` and `return { … }`. Only a statement that is a call typed `!`, a `fail(…)` or a call of a proc that returns `!` (8.1), ends a path: `y := x ?? fail()` does not, and narrows `y`, not `x`. An `if`/`else` each of whose branches ends, and a `match` each of whose arms ends (7.12), end the path too.
- In a proc with `-> (A, B)`, `return a, b` ends the proc with exactly that many values, comma-separated, in order, each of its type, its last line too. A multi-value call's values are not spread into a `return`: `return f()` gives one value.
- In a proc without `-> T`, bare `return` ends the proc early.
- A proc with `-> !` has no `return`, bare or with a value (8.1).
- In a slot (`on_start`, `on_run`, `on_stop`, trigger hooks), bare `return` ends the body early with success.

### 7.7 `parallel`

```
parallel {
  $ cargo clippy -- -D warnings
  {
    $ pnpm install
    $ pnpm build
  }
}

parallel(max=2) for check in CHECKS {
  match sh(check, timeout=5m) {
    .ok(_) => { }
    .err(r) => fail("#{check}: #{r.message}")
  }
}
```

- `parallel { ... }`: each direct statement is a branch; a bare block is one branch.
- `parallel for ...`: each iteration is a branch.
- `parallel(max=N)`: at most `N` branches run at once, `N >= 1`; branches start in written or iteration order. Without `max`, all start at once.
- The statement completes when every branch has. A branch fails only when something in it faults (7.9): a `$` line, `fail(…)`, a failed proc or a run-time fault, not a call whose failed value it drops. The first failing branch cancels the rest (running commands receive SIGTERM, then SIGKILL after 10s; agents are stopped) and the statement fails, which fails the run.
- Branches read outer locals as they were when the branch started. Assigning to an outer local inside a branch is an error, and so is passing one with `mut` (6.6), which changes it: both are `a parallel branch cannot assign x, declared outside it`. `:=` inside a branch is local to it.
- `return`, `break` and `continue` inside a branch are errors: a `parallel for`'s `for` is the branch, so its body cannot `break` or `continue` it.
- `parallel` is only a statement and yields no value.

### 7.8 `with`

`with scope_expr { ... }` runs its block inside a scope. See section 15. A `with` is a value where an expression stands, its block's value (7.1), given once the scope's teardown has run: `version := with git.worktree("origin/main") { fs.read_file("VERSION") ?? "" }`.

### 7.9 Failure semantics

**No call fails the run by itself.** A call that can fail returns its failure as a value, wherever the call stands: a `result[T, E]` (5.4: the std calls that give a value, a call that runs a program, `sh`, `exec`, `git.fetch` and a `$` command used as a value, 7.11, an agent call, 9.3, and a plugin action that names a `returns`, 16.3), a `result[nil, E]` for one that gives nothing (5.4: `fs.make_dir`, `fs.write_file`, `fs.remove_file`, `fs.remove_dir`, `fs.copy`, `fs.move`, `fs.append_file`, `fs.symlink`, `afkd.*`, the `git` writes, plugin actions that name no `returns`). A proc returning one of those types is a call like any other. The run continues, and the caller decides what a failure means:

```
match sh("make lint", timeout=20m) {
  .ok(_) => { }
  .err(r) => fail("lint: #{r.message}")
}

match trello.move_to(card, "Review", at=Top) {
  .ok() => { }
  .err(err) => fail(err.message)
}

match ask builder(task) {
  .ok(_) => { }
  .err(e) => fail("builder: #{e.message}")
}

_ = afkd.stop("develop", timeout=2h)   // ignore a failure on purpose
```

| Use | On failure |
| --- | --- |
| Read: `match sh("cargo test") { ... }`, `match fs.make_dir(p) { ... }`, `fs.read_file(p) ?? ""` | the `.err` arm runs, or the fallback is the value; the run continues |
| Assigned: `r := sh("cargo test")`, `r := $ cargo test`, `made := fs.make_dir(p)` | read the result later with `match` or `??` |
| Discarded: `_ = sh("make lint")`, `_ = $ make lint` | the value and its failure are dropped |
| Passed, returned or stored: `report(sh("cargo test"))`, `return sh(..)`, `return $ cargo test`, `[ sh(..) ]` | the receiver decides |
| On its own: `sh("make lint")`, `ask builder(task)`, `afkd.stop("x")` | a load error: a result nobody reads is refused, so write `_ = sh(…)` to drop its value and its failure on purpose (below) |

**An unread result is an error, any other unused value a warning.** A call standing alone as a statement never uses its value. When that one value is a `result[T, E]` it is a load error, `the result[afkd.Process_Result, afkd.Process_Error] that sh returns is never used`, with the hint that writes the `match` (5.4), `match git.fetch(…) { .ok(v) => …; .err(e) => fail(e.message) }`, or drops it on purpose with `_ = f()` (22.160). Any other value, an error, a multi-value call or a single value that is no result, is a warning, an `afkd lint` finding (`unused-value`, 18.3), its hint suited to the type: an error says to check it against `nil`, a multi-value call writes a destructuring, and anything else says to use it, each offering `_ = f()` too, which drops the value on purpose and silences the warning. A call that returns nothing (`fail`, `map.delete`, a proc with no `-> T`) is reported by neither, nor is a call whose type an error already stands for. A withable (`git.worktree(…)`) alone is 15.1's error instead. A `$` line standing alone is neither: it yields nothing, and its failure fails the run (below). No load prints the warning, and it never changes the exit code of `afkd validate` or a run. An expression statement that is not a call, such as `x + 1`, is an error, except as the last statement of a block whose value is used (7.1).

**What fails the run.** A `$` line on its own (7.11), with options or without: a non-zero exit, a kill by a signal, or its timeout reaching it. `fail(…)`. A proc whose body failed: proc failures propagate to the caller and cannot be caught. And the run-time faults: a write to an index out of range, `xs[i] = v` or a `mut xs[i]` argument, pushing onto a missing map key (`list.push(mut m[k], x)`), division by zero, an integer, float or duration overflow, `int(x)` of a float outside the int range, an `exec` command list empty when it runs, a `parallel` `max` below 1, a proc call past the depth limit (8.2), and the faults a function lists with it, such as `math`'s (14.15), a `csv` separator made at run time (14.16) and a `net` call's negative timeout (14.17). A timed-out call is a failed result like any other, which only a `$` line on its own turns into a failed run. A missing key read and an index read past the end of a list are `nil`, not a failure (5.7, 6.5).

A std call that can fail and gives a value returns a `result[T, E]` (5.4): `.ok` of the value, or `.err` of its package's error. `fs.read_file` (14.2) gives `result[str, fs.Error]`, `afkd.get_capacity` (14.4) `result[int, afkd.Daemon_Error]`, `git.is_merged`, `git.rev_parse`, `git.current_branch`, `git.is_clean` and `git.changed_files` (14.5) a result of their value and a `git.Error`, `time.parse` (14.8) `result[time.Time, time.Error]`, `int.from_str` and `float.from_str` (14.9) a result of the number and an `int.Error` or a `float.Error`, `bool.from_str` (14.9) `result[bool, bool.Error]`, `json.decode` (14.10) `result[T, json.Error]`, `fs.sha256` (14.13) `result[str, fs.Error]`, the `re` calls (14.14) a result of their answer and a `re.Error`, the `csv` decoders (14.16) a result of their rows and a `csv.Error`, and the `net` calls (14.17) `result[net.Http_Response, net.Http_Error]`. Read it with `match` (7.12), `match fs.read_file(p) { .ok(text) => …; .err(err) => … }`, or give a fallback with `??` (6.4), `int.from_str(s) ?? 0` or `fs.read_file(p) ?? fail("no notes")`; `_ = int.from_str(s)` drops it. A result is one value: where its `T` is expected, `ask builder(fs.read_file(p))` or `if !git.is_merged(c, into=b)`, it is the ordinary type error, and `text, err := fs.read_file(p)` is 6.6's destructured-result error. A plugin action whose manifest names a handle type as its `returns` gives `result[<leaf>.<Handle>, <leaf>.Error]` the same way (16.3), `.ok` of the handle the plugin made: `telegram.send(chat, "klart")` gives `result[telegram.Message, telegram.Error]`, and one whose `returns` names a list of a handle type gives `result[list[<leaf>.<Handle>], <leaf>.Error]`, `tracker.issues(team, "Todo")` a `result[list[tracker.Issue], tracker.Error]`, and one whose `returns` names any other type gives a result of that type, `tracker.files(issue)` a `result[list[str], tracker.Error]` for `returns = "list[str]"`. A call that gives nothing, such as `fs.make_dir`, `git.push` or an action that names no `returns`, gives `result[nil, E]`, read the same way: `.ok()` when it worked.

### 7.10 `fail`

`fail(reason)` ends the run with a fault carrying `reason`, which is any `str` expression. `fail()` uses the reason `failed`.

```
match fs.make_dir("cache") {
  .ok() => { }
  .err(err) => fail("cannot make cache: #{err.message}")
}
if problem != nil { fail(problem.reason) }
if !approved { fail() }
branch := state["branch"] ?? fail("no branch")
```

It is a prelude call (14.1), not a keyword, typed `-> !`: it never returns, and the checker knows it. Like `return`, a `fail(…)` statement ends a path for 7.6, and the rest of a block after `if x == nil { fail(…) }` sees `x` narrowed (5.7).

Its type is `!`, the type of an expression that never gives a value, and `!` fits every type. So `fail(…)` stands wherever a value is expected: an argument, a list or map item, a side of `&&`, `||` or a comparison, a condition, a `return` value, an interpolation, the value of a typed local `x: T = fail()` or of an `=`, and the fallback of `??`. Where it meets another type the result is that type, so `m[k] ?? fail("missing")` is a plain `T`, never a `T?`. It runs only when it is reached: `??` evaluates its right side only on `nil`, and `&&` and `||` short-circuit (6.1). The fault is the statement's. As the right side of `??` in a constant, a setting or a plugin's config file, it runs at load and fails the load instead of a run (4.1). Nothing gives it a type to bind, so `x := fail()`, `a, b := fail()` and `_ = fail()` are errors whose hint writes it on its own line. A proc may declare `-> !` (8.1), and a call of it is typed `!` as `fail(…)` is: it stands wherever `fail(…)` stands, a statement that is one ends a path as a `fail(…)` statement does, and binding one is the same error, naming its callee.

Everything else about a fault is as for any failure: `with` scopes tear down (15), a `parallel` cancels its other branches (7.7), and the run ends faulted.

`fail "reason"` and a bare `fail`, the keyword it was, are errors whose hint writes the call, `fail("reason")` and `fail()`.

### 7.11 `$` commands

A line starting with `$` runs the rest of the line as a shell command. It is the everyday way to run a command.

```
on_start proc() {
  $ git fetch origin master
  $ git reset --hard
  $ rm -f #{path} $AFKD_SCRATCH_DIR/*.ok
  $ cd web && \
    pnpm install --frozen-lockfile && \
    pnpm build
}
```

A `$` command can also be the whole right side of `:=`, `=` or `return`. Its value is the command's `result[afkd.Process_Result, afkd.Process_Error]`:

```
ship :: proc(name: str) -> result[afkd.Process_Result, afkd.Process_Error] {
  status := $ git status --porcelain
  match status {
    .ok(s) => {
      if s.stdout != "" {
        fail("dirty tree:\n#{s.stdout}")
      }
    }
    .err(e) => fail("git status: #{e.message}")
  }
  // Stop the old container if one runs, and ignore a failure.
  _ = $ docker stop #{name}
  return $ cargo test --workspace
}
```

- **As a statement.** A `$` line on its own yields nothing. A non-zero exit fails the run: `$` is syntax, and the one statement that fails the run on its command's failure (7.9). It is bounded by `sh`'s default timeout, 10m (14.1), or the `timeout` its options write, and a timeout fails the run too: `command failed: cargo build (timed out after 10m)`.
- **As a value.** After `:=`, `=` (`_ =` included) and `return`, a `$` command is the whole right side, and its value is the `result[afkd.Process_Result, afkd.Process_Error]` that `sh` returns (5.4). It runs as `sh` does, with its defaults or the options it writes: stdout and stderr are captured, the output still reaches the run log, and it is stopped after 10m unless its options say otherwise. Assigned, discarded or returned, its failure does not fail the run, as no call's does (7.9).
- **As a match arm's statement.** After a match arm's `=>`, in an arm that starts its line (7.12), a `$` line is the arm's statement, as it would be on a line of its own.
- **Nowhere else.** A `$` anywhere else is a load error at the `$`: in a condition (`if $ test -f x {`), an argument (`f($ ls)`), an operand (`x = x + $ ls`), or in a statement that does not start its line (`if ok { r := $ make }`, `a := 1; b := $ ls`). The hint says to write `r := $ …` on its own line, or to call `sh(…)`, because the command runs to the end of the line.
- **Raw rest of line.** Everything after ` $  `, or after a line's options and their blanks, up to the end of the line goes to `/bin/sh -c` as written. No quotes, no escapes. `//`, `/*`, `;` and `}` there belong to the shell, so a `$` command always ends its line and no afkd code can follow it: `on_run proc(run, request) { $ make }` on one line is an error; put the command on its own line.
- **Quoted interpolation.** `#{x}` on a `$` line inserts the value quoted for the place it stands in, so the shell reads back exactly the text it holds and nothing in it runs. Outside quotes it is shell-quoted as exactly one argument: `rm -f #{path}` is safe for any `path`, including spaces and `;`. Inside the line's own `"…"` it is text of that quoted word, written with a `\` before each `$`, backtick, `"` and `\`, so `$ notify "tests failed: #{e.message}"` passes one argument whatever the message holds. Inside `'…'` it is text of that word too, with each `'` written `'\''`. A `#{…}` where a quoted value could still run is a load error at the `#{…}`: inside `$(…)` (`$((…))` too), `${…}`, bash's `$[…]`, backticks, `$'…'` or `$"…"`; right after a `\` that escapes it, right after a `$`, or right after a `$name` inside `"…"`, which the value would run on into; after a `#` that starts a shell comment; and in or after a here-document. A `#{…}` after shell text that sh, bash and dash read differently, or that the reading does not follow, such as a `case` inside `$(…)` or a comment inside a frame, is refused too, as the place that text stands in. `$ echo "$(basename #{x})"` is `` a `$` line cannot tell how to quote #{x} inside `$(…)` ``, and its hint moves the value out: `` set a shell variable to it first and read that inside, as in `$ v=#{x}; echo "$(basename "$v")"` ``. Shell syntax you want (globs, pipes, `$VAR`) goes in the literal text of the line.
- **Continuation.** A `$` line ending in `\` continues on the next line; the `\` and newline reach the shell unchanged. It is still one command in one shell: a `cd` holds for the continued lines, not for the next `$` line. `\` has no meaning anywhere else in the language (2.3).
- **Options.** `$(name=value, …)`, its `(` right after the `$` with nothing between, gives the line `sh`'s named options (14.1), `timeout`, `detached`, `capture`, `cwd` and `env`: `$(timeout=1h, cwd="web") cargo test`. They are bound and checked as the named arguments of an `sh` call are (6.6), each written `name=value` and each value any expression of its parameter's type, evaluated when the line runs, left to right, before the command's `#{…}`; `detached=true` takes no `timeout`. A positional one is `timeout is named-only`, an unknown one `$ has no parameter "timout"`, and `$()`, which sets none, is `` `$()` sets no option ``. The options close at the `)` that balances their `(`, on the `$`'s line, as a `#{…}` closes on its line; one that does not is `` unterminated `$(` ``. The command after them keeps every rule above, its quoted `#{…}` included. A statement with options still fails the run on a failure, `command failed: cargo test (timed out after 1h)`; with `detached=true` it returns once the command is spawned; and `capture` changes nothing on a statement, which keeps no result. A value with options runs as `sh` runs a call with them. `$ (cd web && make)`, with a blank after the `$`, is a command that starts with a subshell, not options.

```
build :: proc(dir: str) -> result[afkd.Process_Result, afkd.Process_Error] {
  $(timeout=1h) cargo build --release
  $(cwd=dir, env={ NODE_ENV: "production" }) pnpm build
  _ = $(detached=true) ./serve-preview --root #{dir}
  return $(timeout=30m) cargo test --workspace
}
```

- **`sh` for the rest.** A command held in a string, whether a constant, a backtick script over several lines or one built in code, and a command where a value stands, in a condition or an argument, use `sh(...)` (14.1), which takes the same options. A `$` command that needs longer than 10m writes its bound, `$(timeout=1h) cargo test`, and keeps its quoted `#{x}`. `sh` is a plain function and does not quote a string: `sh("rm #{path}")` inserts `path` as is, as shell syntax, and `afkd lint` warns at each such `#{…}` (`sh-interpolation`, 18.3), its hint the `$` line that passes the value as one argument. A command built from data takes its arguments as a list, `exec([ "rm", path ])`, where each item is exactly one argument and nothing in one is shell syntax.
- **`afkd fmt`.** The formatter writes an `sh("…")` call as a `$` value wherever the two run the same command: `r := sh("cargo test --workspace")` becomes `r := $ cargo test --workspace`, and `_ = sh("make lint")` becomes `_ = $ make lint`. The call must be the whole right side of `:=`, `=` (`_ =` included) or a one-value `return`. A bare `sh("…")` statement stays as written: a `$` line would fail the run where the call does not (7.9), so fmt would change what a failure does. Its one argument must be a plain `"…"` string, not empty, with no `#{…}`, no newline, tab or other control character, no blank at either end and no trailing `\`; `\"` and `\\` are written as `"` and `\`. A comment after the call moves to the line above it, and a one-line block holding it is laid out over lines. Every other `sh` call stays as written: one with options, a constant or a backtick string, one inside an expression (`match sh("x") { … }`), one with a comment inside its parentheses, and every one in a proc or slot that has a local or a parameter named `sh` anywhere (3.5), whose call may be the local's. An `exec` call always stays as written, and so does a `$` line, its options included.

### 7.12 `match`

`match value { arms }` runs the first arm whose pattern takes the value: a `result[T, E]` (5.4) or an enum value (5.2). Each arm is `pattern => statement`, or `pattern => { … }` for several statements, one arm per line or separated by `;`. A `match` is a value where an expression stands, the value of the arm that runs, `=> v` or the last expression of its block (7.1), all of one type: `lane := match r { Ok(v) => v; Err(_) => 0 }`.

```
Level :: enum { Low, Medium, High }

route :: proc(name: str, level: Level) -> int {
  match level {
    Low => $ echo "calm — 平穏"
    Medium => io.println("watch #{name}")
    _ => {
      io.println("page the owner: #{name}")
      notify(name)
    }
  }
  match lane_of(name) {
    Ok(lane) => lane
    Err(e) => fail("no lane: #{e}")
  }
}

latest :: proc(body: str) -> result[str, Upgrade_Error] {
  match release_tag(body) {
    Ok(tag) => Ok("#{BASE_URL}/#{tag}")
    e => e
  }
}
```

The patterns are:

- on a `result[T, E]`: `Ok(v)`, binding `v` to the `T`, and `Err(e)`, binding `e` to the `E`; `_` in place of the name binds nothing;
- on a `result[nil, E]`: `Ok()`, which takes a result that worked and binds nothing, as it has no value, and `Err(e)`;
- on an enum: its members, written `Low`, and a member that carries values with one place for each, in order, `Failed(why, code)`, each a name it binds to that value or `_`, which binds nothing;
- a name a pattern binds is immutable as any local is (7.2); `mut` before it, `Ok(mut v) => v = v + 1`, lets the arm change it. `mut` before `_` is a load error, `` `mut` marks only a local, an arm's binding or a parameter ``, whose hint is `drop the mut: _ binds nothing`;
- `_` alone, which takes every case no arm above it names, and is last;
- a name alone, as `e` in `e => e`, which is the matched type's member of that name when it has one, and otherwise, as the last arm, takes every case no arm above it names, as `_` does, and binds the matched value whole, typed as the value after `match`: a `result[T, E]` on a result, the enum on an enum. `mut e` lets the arm change it, and binds the value wherever it stands, so an arm after it is an error.

The rules:

- **Each name an arm binds** is a local of that arm, under 7.2's rule that a local reuses no name of an enclosing block of its proc: `Ok(x)` in a proc with a parameter `x` is `"x" is already declared`, and so is `x => x`. It may take a top-level, imported or prelude name, which it shadows in the arm (3.5).
- **Every case is covered.** A case no arm takes is a load error at `match` naming it, `match does not cover Err` or `match does not cover Medium and High`, whose hint adds the arm or `_`. So is an arm after `_` or after a `mut` name that binds the value whole, `this arm never runs: _ above takes every case`, and a second arm for one case, `Ok has two arms`, with a note at the first. A `_`, or a name, that takes nothing left is allowed.
- **A path's end.** A `match` each of whose arms ends its path, by `return`, a call typed `!` such as `fail(…)`, `break` or `continue`, ends it as they do (7.6), and a statement after one is code that never runs (18.3). An arm that ends its path gives no value, so `Err(e) => fail(…)` stands beside `Ok(lane) => lane` in `route`'s last `match`, which is the value `route` returns.
- **Places.** A member pattern with fewer or more places than its member carries, `Failed carries 2 values, found 1`, and `Failed` alone, `Failed carries 2 values`, are load errors whose hint writes as many places as it has, `Failed(_, _)`; `Queued(x)` for a member that carries none is `Queued carries no values`, hint `write Queued`. Two places of one pattern bind no name twice, and a missing case that carries values is added with its places, `Failed(_, _) => …`. A `result[nil, E]`'s `Ok` carries no value, so its pattern has no place: `Ok(_)`, `Ok(v)` and `Ok(nil)` are `Ok carries no values`, hint `write Ok()`, `Ok` alone is `Ok is written Ok() on a result that gives nothing`, hint `write Ok()`, and a missing `Ok` is added as `Ok() => …`.
- **What is matched.** A member pattern a result does not have, `Low`, is a load error whose hint names its patterns, `its patterns are Ok(…), Err(…) and _`, unless it is a name that is no enum's member and the last arm, which binds the value whole; `Ok(…)` on an enum without an `Ok` member is that enum's missing member (5.2), and so is a name with no places above the last arm that names none. On a result, `Ok` and `Err` each carry one value: `Ok carries 1 value, found 2`, and `Ok` alone `Ok carries 1 value`, hint `write Ok(_)`, and `Ok()` on a `result[T, E]` whose `T` is not `nil` is `Ok carries 1 value, found 0`, the same hint. `mut` before a member's name, `mut Low`, is `"Low" is a member, so it cannot be bound`. A `T?` is matched once it is checked or given a fallback: `cannot match a Level?, which may be nil` otherwise. Any other type is `cannot match a str`.
- **No `|`.** An arm is not written after a `|`, as some languages write one: `| Ok(v) => …` is a load error whose hint writes the arm without it.
- **A keyword where a statement or a value starts.** `match` is reserved (2.5), so `match := 1` is an error. It starts a match where a statement starts and no `::`, `:=`, `=`, `:`, `,`, `.` or an `<op>=` follows it, and where a value starts and a value follows it, but not a `(` that touches it: fswatch's `match` setting (13.5) and `re.match` (14.14) keep the word.
- **`afkd fmt`** puts each arm on a line of its own, `;` or not, and keeps the comments between arms.

## 8. Procs

A proc is a named, typed, reusable sequence of statements.

```
Verdict :: enum { blocked, approved, rejected }

// A prompt file's text; a missing or unreadable one fails the run.
prompt :: proc(name: str) -> str {
  match fs.read_file("#{PROMPTS}/#{name}") {
    .ok(text) => text
    .err(err) => fail("cannot read #{err.path}: #{err.message}")
  }
}

gate :: proc(run: afkd.Run, phase: str, ~build: str, ~critique: str) -> Verdict {
  for _ in 0..<3 {
    match ask builder(prompt(build)) {
      .ok(_) => { }
      .err(e) => fail("builder: #{e.message}")
    }
    if fs.is_file("#{run.scratch_dir}/#{phase}.blocked") { return .blocked }
    match ask critic(prompt(critique)) {
      .ok(_) => { }
      .err(e) => fail("critic: #{e.message}")
    }
    if fs.is_file("#{run.scratch_dir}/#{phase}.ok") { return .approved }
  }
  .rejected
}

retry :: proc(cmd: str, tries := 3, ~pause := 5s) -> bool {
  for _ in 0..<tries {
    match sh(cmd) {
      .ok(_) => return true
      .err(_) => { }
    }
    time.sleep(pause)
  }
  false
}

retry("cargo test")                // 3 tries, 5s pause
retry("cargo test", 5)             // 5 tries
retry("cargo test", 5, pause=1s)   // pause is named-only
```

- A proc may be declared inside another proc's or a slot's block (4.4). It sees only constants and definitions in scope, never the enclosing code's locals or parameters, so it stays a plain proc.

### 8.1 Signature

- `name :: proc(params) -> T { body }`, or `-> (A, B)` for a proc that returns several values (7.6). Omit `-> T` for a proc that returns nothing. `-> (T)` is `-> T`, and `afkd fmt` writes it so.
- `name :: proc(params) -> ! { body }` declares a proc that never returns, as Odin and Rust write one: every path through its body ends in a statement that is a call typed `!`, a `fail(…)` or a call of another `-> !` proc, by its name or through a proc value (7.10), or in an `if`/`else`, a `match` or a `with` each of whose blocks ends so. A path that can reach the end of the body is `proc "<name>" returns !, but can reach its end`, at the body's end, and a `return` in it, bare or with a value, is `proc "<name>" returns !, so it never returns`. `!` is written only alone after the `->` of a proc or a proc type, and anywhere else a type is written, a slot type's `->` and a parenthesized return list included, is `` `!` is written only after the `->` of a proc or a proc type ``; `-> !?` is `` `!` is never optional ``.
- A parameter is `name: T`, `name := default` (type inferred) or `name: T = default`. Both default spellings are legal. `afkd fmt` writes `name := default` when the default's own type is exactly `T`, and keeps `name: T = default` when the annotation says more than the value: an enum value, an empty list or map, an int under `float`, or a type only the loaded program knows (another file's constant, `env.get(…)`). A local's `name: T = value` is never rewritten (7.2).
- Parameters are positional by default. A `~` before the name, `~pause := 5s`, makes it named-only: callers write `pause=1s`, without the `~` (6.6).
- Named-only parameters come after all positional ones. They may be required, with no default: `~into: str`.
- Among positional parameters, those with defaults come after those without. Defaults are load-time constant expressions (literals, constants, `env.get(…)`, named procs (8.1), an `fn.partial` of these (8.6), struct constants (5.11), and a call of a top-level proc or of a std function that runs at load (4.1)).
- Parameters are ordinary locals holding a copy of their argument, immutable unless declared `mut` (5.6, 7.2). A change to a parameter not declared `mut` is `` `tries` is not mut ``, whose hint is `copy it into a local with mut copy := tries, and change that`: a proc changes what it is given in a local of its own, `mut t := tries`.
- **A `mut` parameter is the caller's variable.** `mut xs: list[str]` makes the parameter the variable its caller passes with `mut`, `push(mut problems, "x")` (6.6): an assignment to it, or a change to one of its fields or items at any depth, is made to that variable, and the caller sees it once the call returns (5.6). It is positional and has no default, so `mut` stands first and takes no `~` and no `=`: `mut ~xs: list[str]` is `a mut parameter is positional`, hinted `drop the ~`, and `mut xs: list[str] = [ ]` is `a mut parameter takes no default`, hinted `drop the default: mut xs: list[str]`, or for `mut xs := [ ]`, `write its type in place of the default: mut xs: T`. A slot's parameter takes no `mut`, since the daemon passes a slot copies (10.3): `a slot's parameter takes no mut`, hinted `copy it into a local with mut copy := run, and change that`. A script's `main` takes none (18.2). A `mut` parameter the proc never changes is the `unused-mut` warning (7.2, 18.3), though passing it on with `mut` is a change, and it is `declare it mut xs: list[str]` that a parameter passed on with `mut` is hinted.
- There are no variadic parameters.

**Procs as values.** A named proc is a value of its whole type (5.1), its `~` parameters and defaults included, wherever a value of that type is expected: an argument, a return, an assignment, a list or map item, a struct field, a constant, a parameter default, and a struct constant's proc field, which takes it by name. It is known at load, as a definition in scope is (4.4), and that covers a top-level proc, an imported one (`deploy.ship`) and a local proc in scope. `x := run_tests` gives `x` the proc's type.

```
Check :: struct {
  name: str,
  run: proc(dir: str) -> bool,
}

CHECKS :: [ Check{ name: "lint", run: lint }, Check{ name: "test", run: run_tests } ]

retry_with :: proc(step: proc(dir: str) -> bool, dir: str, tries := 3) -> bool {
  for _ in 0..<tries {
    if step(dir) { return true }
  }
  false
}

run_all :: proc(dir: str, on_fail: proc(name: str)? = nil) {
  for c in CHECKS {
    if !retry_with(c.run, dir) {
      if on_fail != nil { on_fail(c.name) }
      fail("#{c.name} failed")
    }
  }
}
```

- A proc's type writes each `mut` parameter as a declaration does, `proc(mut xs: list[str], x: str)`, and the mark is part of the type: a call through the type passes the argument with `mut` (6.6), so a proc fits only a type that marks the same parameters, `expected proc(xs: list[str]), found proc(mut xs: list[str])` and the reverse, with the usual note where the parameter is declared. A `mut` in a proc type is positional and takes no `= _`, the errors of a declaration's.
- A proc's type writes each default as `= _`: `retry` above is a `proc(cmd: str, tries: int = _, ~pause: duration = _) -> bool`. So `f := retry` makes `f` called exactly as `retry` is (6.6): every call that loads on `retry` loads on `f` and binds the same way, and every call that fails on one fails on the other with the same message.
- A proc fits a proc type when their positional parameter types match in order, their `~` parameters match by name and type in any order, their returns match, and the proc has a default for every parameter the type marks `= _`. A default the type does not mark is no misfit, since every call through the type passes that argument, so a value of a type that marks more fits a type that marks less. A proc without a default the type marks is `expected proc(cmd: str, tries: int = _) -> bool, found proc(cmd: str, tries: int) -> bool`, with the note `strict has no default for tries` at the proc's parameter and the hint `give tries a default, or write tries: int in the type`, the parameter as the type writes it. A parameter the type lacks never fits, defaulted or not. A list of procs that mark different defaults is of the type that marks only what all of them do.
- `fn.partial(p, name=value, …)` is a value of `p`'s type less the parameters it sets (8.6): `fn.partial(comment, card=card)` is a `proc(text: str) -> str`.
- Prelude and std functions (`sh`, `len`, `fs.read_file`), plugin actions and withables are not values: naming one where a value is expected stays an error whose hint calls it. `int.to_str`, `float.to_str` and `bool.to_str` are the exception (14.9): each is also a value of its signature's type, known at run time only, so a constant or a default cannot hold one. An agent is a value of its kind's agent type (5.10), not of a proc type, so one where a proc value is expected is a type mismatch.
- A local proc captures nothing (4.4), so a proc value is never a closure, and returning or storing a local proc carries no state of the code around it. A bound proc carries the values bound and nothing else (8.6).
- A proc value neither compares nor interpolates (6.3); a `proc(...)?` compares with `nil` only.

A value is called as the proc it holds is: `f` and `step` leave out what `retry` may leave out, and pass `pause` by name.

```
import "std:time"

retry :: proc(cmd: str, tries := 3, ~pause := 5s) -> bool {
  for _ in 0..<tries {
    match sh(cmd, timeout=20m) {
      .ok(_) => return true
      .err(_) => { }
    }
    time.sleep(pause)
  }
  false
}

run_tests :: proc(step: proc(cmd: str, tries: int = _, ~pause: duration = _) -> bool) {
  if !step("cargo test --workspace", pause=1m) {
    fail("the tests never passed")
  }
}

nightly :: proc() {
  f := retry
  _ = f("cargo build")
  _ = f("cargo test", 5, pause=1m)
  run_tests(retry)
}
```

### 8.2 Calling

- `name(args)` in the same package, `pkg.name(args)` from another. Arguments follow 6.6.
- Calls may appear anywhere an expression may: `if !retry("cargo test") { ... }`.
- A proc returning nothing can only be called as a statement.
- A failure inside a proc fails the run; the caller cannot intercept it (7.9).
- A proc may call itself, directly or through other procs, through a proc value (6.6), through a struct constant's proc field (5.11) and across packages: no cycle of calls is an error. At run time at most 256 proc calls are open at once on a run's path, the call being made included, so a call a slot or `main` makes is 1 deep. Every proc call counts, whether it recurses or not: a call by name, through a value, of a proc field written in place, and of the proc a `list` function calls (14.22). A `parallel` branch (7.7) and a proc an agent calls as a tool (9.8) count on from the calls open where they start.
- The call that would be the 257th open one is a fault at the call, before the proc's body runs: `countdown() nests 257 calls deep, past the limit of 256`, naming the proc by its identity, as the run's tree does (8.5), `shared.countdown()` for package shared's, and the depth the call would have had. The run's failure reads `daemon.afk:<line>: countdown() nests …`, at the line of the call. It fails the run as any fault does (7.9), and neither `match` nor `??` catches it.
- The limit is 256 because that is the depth afkd lets every other nesting reach, brackets and blocks (2.1) and a constant's value (4.1), so a proc that calls itself once for each level walks any value afkd holds; a `json.decode` document nests at most 128 deep (14.10). A list is walked with `for` (7.5).
- At load (4.1), a proc that a constant, a setting or a default calls may call itself too, under the load's own bound, which nests calls, statements and expressions at most 256 deep: `FACTORIAL :: fact(5)` is `120`, and a recursion that never ends is the load error `spin() nests deeper than 256 at load`, at the constant.
- The call graph decides which services use an agent (9.4). A struct constant's proc field written in place is a node of it (5.11): a call through the constant, `STAGING.on_done()`, reaches that field, and a call through any other value of the field's proc type, `t.on_done()`, reaches that field of every constant that writes one.
- A slot that names a proc, a service's `on_run build` or a struct constant's `pick first_host`, is an edge from the slot to that proc (12.6). Naming a proc there is not a use of it as a value: a call through a value of a proc type does not reach it for that.
- A call through a value of a proc type (6.6), `step(dir)`, reaches every proc the loaded program uses as a value anywhere, in any package, whose type fits that type (8.1).
- At run time a call through a value runs the proc it holds, in the caller's context (8.3).

### 8.3 Context a proc runs in

A proc has no context of its own. It runs in whatever its caller set up: the service's `work_dir`, `env` and `sandbox`, plus any enclosing `with` scopes (15). A service's sandbox therefore confines every proc and agent it calls, as today. A proc an agent calls as a tool (9.8) runs in the context of the call that sent to the agent.

### 8.4 `self`

`self` is the service whose slot is running, of type `afkd.Service`. It is lexical: valid only inside a service's own slots, where it always means that service. Procs never see it; a proc that needs the service takes it as a parameter. `self` in a proc, a constant or a setting is an error.

```
develop :: service(trello) {
  on_fail proc(run, card, outcome) {
    report(self, outcome)
    _ = afkd.stop(self)          // deferred until this slot returns
  }
}

report :: proc(service: afkd.Service, outcome: afkd.Outcome) {
  if outcome.error != nil {
    $ notify "#{service.name} failed: #{outcome.error.message}"
  }
}
```

`name` on any `afkd.Service` is the service's qualified identity as a string.

### 8.5 Tracing

Every proc call is a node in the run tree, named `pkg.proc`, with its duration and outcome. A call through a proc value is named after the proc it holds, never as an anonymous call. A call of a proc with type parameters (8.7) is named after its instance: the proc's name with the types the call gives it in brackets, `first[str]`, `shared.first[list[int]]`, and `#2` after one whose types are written alike as an earlier instance's, such as two local structs both named `Row`.

### 8.6 `fn.partial`

`fn.partial(p, name=value, …)`, of `import "std:fn"` (14.21), sets some of proc `p`'s parameters and gives a proc value of the rest: with `comment :: proc(card: Card, text: str) -> str`, `f := fn.partial(comment, card=card)` is a `proc(text: str) -> str`, and `f("hello")` calls `comment(card, "hello")`.

```
Card :: struct { id: str, title: str }

comment :: proc(card: Card, text: str) -> str {
  "#{card.id}: #{text}"
}

notify :: proc(text: str, ~via: str, ~loud := false) -> str {
  if loud { return "#{via}! #{text}" }
  "#{via}: #{text}"
}

PAGER :: fn.partial(notify, via="pager", loud=true)

announce :: proc(card: Card, say: proc(text: str) -> str) {
  mut current := card
  f := fn.partial(comment, card=current)
  current = Card{ id: "other", title: "日本 ✓" }
  $ echo "#{f("claimed")} #{say("on it")} #{PAGER("up")}"
}

push_tagged :: proc(mut xs: list[str], tag: str, x: str) {
  list.push(mut xs, "#{tag} #{x}")
}

tag_all :: proc(mut names: list[str]) {
  g := fn.partial(push_tagged, tag="🦀")
  g(mut names, "日本")
}
```

`f("claimed")` gives `c-1: claimed` for a `card` whose `id` was `c-1`: the assignment after the `fn.partial` does not reach `f`.

- `p` names a proc directly: one in scope by its name, a local one included, or another package's, `deploy.ship`. The parameters go by the names its declaration writes, and a proc type keeps no positional parameter's name (5.1), so a value of a proc type, such as a parameter or a field, is an error, `fn.partial's first argument is a proc, and check is a proc(dir: str) -> bool value`, and so is anything else.
- Every other argument sets one of `p`'s parameters by name, `card=card`, a positional one or a named-only one, to a value of its type (6.6). A name that is no parameter of `p` is `comment has no parameter "crad"`, one set twice is `fn.partial sets card twice`, and one written without its name, `fn.partial(comment, card)`, is `fn.partial sets each parameter by name`, whose hint writes `card=card`.
- The value is a `proc(…)` of the parameters left, in order, each as `p`'s type writes it (8.1), and of `p`'s returns: `fn.partial(notify, text="hi")` is a `proc(~via: str, ~loud: bool = _) -> str`. A call through it runs `p` with the values bound and the call's arguments, bound as for any proc value (6.6), in the caller's context (8.3), and its node is named after `p` (8.5). `fn.partial(p)` sets nothing and is `p`'s value.
- The values are evaluated when `fn.partial` runs, left to right, and copied (5.6), never the variables: a later change to `card` does not reach `f`. A bound proc carries the values bound and nothing else, so it is no closure (8.1).
- A `mut` parameter (8.1) is the caller's variable and no value to bind, so `fn.partial` cannot set one: `fn.partial(push_tagged, xs=names)` is `fn.partial cannot set mut xs`, at the name, whose hint is `a mut parameter is the caller's variable: pass it mut where the value is called`. The value keeps the parameter, marked in its type: `fn.partial(push_tagged, tag="🦀")` is a `proc(mut xs: list[str], x: str)`, and a call through it passes the variable with `mut`, `g(mut names, "日本")` (6.6). A `mut` before an argument of `fn.partial` itself is 6.6's `` `mut` passes a variable only to a mut parameter ``.
- It goes wherever a proc value goes: an argument, a return, a local, a list item, a struct field. An `fn.partial` of values known at load is itself known at load, so a constant or a parameter's default may hold one, as `PAGER` above.
- `fn.partial(p, …)` uses `p` as a value of the type it gives, so in the call graph a call through a value of that type reaches `p` (8.2).

### 8.7 Type parameters

A proc takes type parameters in brackets after its name, so one proc works over any type, as `list[T]` (5.1) and `json.decode[T]` (14.10) do. The brackets go on the name, not after `proc`: the type parameters hold for the whole of what `::` binds, and the proc is not complete without them.

```
first[T] :: proc(xs: list[T]) -> T? {
  for x in xs {
    return x
  }
  nil
}

pair[A, B] :: proc(a: A, b: B) -> B, A {
  return b, a
}

none[T] :: proc() -> T? {
  nil
}

show :: proc(names: list[str], nums: list[int]) {
  name := first(names) ?? "-"
  n := first[int](nums) ?? 0
  b, a := pair[int, str](n, name)
  fallback: str = none() ?? "nobody"
  $ echo "#{name} #{n} #{b} #{a} #{fallback}"
}
```

- Each type parameter is named as a type is (2.4, 22.154): `T`, `Item`, `Key`. `first[]` is `the brackets after first name no type parameter`, a name written twice is `type parameter "T" of twice is declared twice`, and brackets after the name of anything but a proc with a block, a struct or a type alias are `type parameters are written only on a proc, a struct or a type alias` (5.8, 5.12). Such a proc is declared at the top level of a file; one in a block is `a proc with type parameters is declared at the top level`. A local definition inside it reads none of its type parameters, as it captures nothing (4.4): a `T` there is `type parameter "T" of keep cannot be read in a local definition`.
- Inside the proc a type parameter goes wherever a type is written: a parameter, a return, a local's annotation, `list[T]`, `map[str, T]`, `T?`, `result[T, E]`, a proc type. There its name is the type parameter, before any type of that name. It is no map's key, `map[T, int]` being `T cannot key a map` (5.1).
- The body may do with a `T` only what every type allows: pass it, store it, return it, put it in a list or a map. A `T` fits only a `T`, so `1` returned under `-> T` is `expected T, found int`. Anything else is a load error at the proc, whether or not anything calls it: `x + 1` is `cannot apply + to T and int`, `x.name` is `T has no field "name"`, `x == y` is `T values cannot be compared` and `"#{x}"` is `cannot interpolate a T`, each with the hint `T is a type parameter of first, so a T is only passed, stored, returned or put in a list or a map`. `json.encode(x)` and a call's reply type need a type that is JSON data, which not every type is, so a `T` is refused there too. `json.decode[T](text)` reads the text as the type the call gives `T`, as the last item says.
- A call writes the types in brackets, `first[int](nums)`, `pair[int, str](1, "Zoë")`: each type parameter, in the order the proc declares them. Brackets of another count are `first takes 1 type in its brackets, found 2`, and brackets after a proc that takes none are `helper takes no type in brackets`.
- A call may leave the brackets out where its types can be read. A type parameter in a parameter's type is read off the argument passed for it, and an argument after that one is checked against the type read: with `both[T] :: proc(a: T, b: T)`, `both(1, "x")` is `expected int, found str` at `"x"`. One that only the return types name is read from the type the call's value is expected to have, wherever that is known: an annotated local, `blank: list[str] = empty()`, an assignment to a local or a field of a known type, a `return` or the last value under a proc's declared return, an argument for a parameter of a known type, a struct literal's field, and an item of a list or a value of a map of a known type; and through `??` into an annotated local, as `json.decode`'s is (14.10): `fallback: str = none() ?? "nobody"`. The arguments are read first, so one that disagrees with the expected type is the usual mismatch at the call, `expected list[str], found list[int]`. A type parameter read from none of these is `cannot tell which type T of none is`, whose hint writes the call with its brackets. An argument already reported, such as an unknown name or a `[ ]` with no item type, reads no type and is reported only as itself.
- A proc with type parameters passed as a value takes its types from the proc type it fits: an argument for a parameter of a proc type, once the call's own types are read, whatever argument they are read from (`apply(same, 1)` with `apply[T] :: proc(f: proc(x: T) -> T, x: T)`), an annotated local, a return, a list item of a known type, and the proc a `list` function takes (14.22), whose parameter's type is the list's item type, as in `list.map(names, wrap)`. Named where no proc type is expected, as in `f := first`, it is `cannot tell which type T of first is`.
- A value read at load takes its types the same way: a struct field or a list item of a known type in a constant (4.1) or a setting, `CHECKS :: [ Check{ name: "first", pick: first } ]` with `pick: proc(xs: list[str]) -> str?`, a parameter's default under its parameter's type (8.1), and a slot that names the proc (12.6) under the slot's signature, `pick first` with the schema's `pick: proc(xs: list[str]) -> str?`. Where no proc type is written, `PICK :: first` is `cannot tell which type T of first is`, whose hint is `put first where a proc type is written, such as a struct field of one`, and an untyped `by := first` the same, whose hint is `give the parameter a proc type with every type parameter in it`. A slot's signature gives only the types the proc's parameters and returns name, so `on_run handle` with `handle[T] :: proc(run: afkd.Run)` is `cannot tell which type T of handle is`, whose hint is `T is in none of handle's parameters or returns, so on_run cannot give it: drop it from the brackets`. `fn.partial` (8.6) and an agent's `~tools` (9.8) take a proc whose every type is known, so one with type parameters is refused there, and a script's `main` takes none (3.7).
- A proc with type parameters is built once for each list of types its uses give it, an instance, named as 8.5 says: `first(names)` and `first[int](nums)` run `first[str]` and `first[int]`. A use inside another such proc takes the types that proc's instance gives it, so `again[T]` calling `parse[T](text)` runs `parse[list[int]]` inside `again[list[int]]`, and a default or a value read at load whose proc type names the proc's own `T` names one instance for each instance of the proc. Inside an instance, `json.decode[T]` reads the text as the instance's `T`: with `parse[T] :: proc(text: str) -> result[T, json.Error] { json.decode[T](text) }`, `nums: list[int] = parse("[1, 2]") ?? [ ]` decodes a `list[int]`. A `T` that is not JSON data is an error at the use outside every such proc that gives it, `json.decode in parse reads JSON data, not an afkd.Run`, with the note `here T of parse is afkd.Run`, `, through again` naming each such proc it passed through, and the hint `give parse a type that is JSON data: …`. A type that nests deeper than 32 levels, each list, map, optional, result, proc type and reply one level more than the deepest type it holds, is an error at the use that would build it, `deep is given a type that nests deeper than 32 levels`, and so is one made of more than 256 types, itself and each type it holds counted once, `grow is given a type that is made of more than 256 types`; so `deep[T] :: proc(x: T) { deep([ x ]) }`, whose type grows with each call, ends, and so does a proc that passes itself a `proc(y: T) -> T`, which doubles with each call; and a load builds at most 1024 instances, the use that would build one more being `building … would make more than 1024 procs from type parameters`. A proc no use gives types is built for none. A local definition inside the proc is built once, under the proc's own identity, `parse::writer`, however many instances it has.

## 9. Agents

An agent is a named, pre-tuned worker with a deadline. Declared with `::` it is a block, `name :: agent(claude) { … }`, at the top level and in a proc's block alike; a local, `name := claude.agent(…)`, is made by a call. The block or the call names its kind, which comes from an import like every other name (3.4), and its lines or its named arguments are the agent's settings. An agent takes no reply type: the type of a reply is written at each call, in brackets after the agent, `ask critic[T](prompt)` (9.3, 301). Declared with `::`, an agent is a constant (4.1), at the top level or in a block (4.4): its settings are load-time values, and it keeps the identity, such as `review::critic`, that the run tree and its conversations are keyed by. Declared with `:=`, it is a local (7.2), whose arguments may be any values of their types, such as a model the code picked.

```
import "ai:claude"
import "ai:codex"

builder :: agent(claude) {
  timeout         4h
  model           "opus"
  effort          High
  permission_mode Bypass_Permissions
  skills          "@afkd/trello/trello"
  allow           "Bash", "Edit", "Read", "Write"
}

reviewer :: agent(codex) {
  timeout 20m
  model   "gpt-5.1-codex"
  effort  High
}

pick :: proc(model: str) -> str {
  writer := claude.agent(model=model)

  ask writer("write one line about #{model}") ?? fail("no line")
}
```

- **A local.** `name := claude.agent(…)` makes the agent each time the call runs, with the values its arguments have then; one §9.1 refuses fails the run then with 9.1's message, as `timeout must be longer than 0s` for a `timeout` of `0s`. It takes the identity a local definition of its name would (4.4), `pick::writer`, which the run tree names its calls by. A local keeps no conversation: a `session` other than `Fresh` is a load error, `a local agent cannot keep a conversation`, whose hint writes the block that declares it with `::`, as is a session key on one (9.5).
- **Where the call stands.** The call that makes an agent stands only as the whole value of a `:=` local, since an agent is known by its name. Passed, returned, assigned or listed it is a load error, `claude.agent(…) makes an agent only as the value of a := local`, and so is the call as the value of `::`, which is a block's (9.1, 279).
- **What makes an agent.** `claude.agent(…)` and `codex.agent(…)` make one. So does `<leaf>.agent(…)` or `<leaf>.<kind>_agent(…)` whose leaf is an agent package or a plugin the file imports, or a name nothing binds, whose unknown kind is reported. Where the leaf is a top-level declaration of the file's package (3.5), a package, a conf pack, a std package that provides no agent kind, a parameter or a local, the call is a call like any other: declared with `::`, it is a constant (4.1), so `K :: team.new_agent()` is the load error `a constant must be known at load: a call is not`, as is `K :: TEAM.agent()` against a constant `TEAM` the package declares.

### 9.1 Settings

The settings are the lines of the agent's block, or the named-only arguments of the call that makes a local:

| Setting | Kinds | Type | Default | Notes |
| --- | --- | --- | --- | --- |
| `timeout` | all | `duration` | `1h` | invalid values are now an error (the language before 1 silently fell back to 1h) |
| `skills` | all | `list[str]` | `[ ]` | resolved through the three skill tiers (9.6) |
| `session` | all | enum `Fresh` `Per_Item` `Shared` | `Fresh` | 9.4; a session value overrides it (9.5) |
| `model` | claude, codex | `str` | vendor default | forwarded verbatim; `afkd lint` reports a name claude's worker does not know (`unknown-model`) |
| `effort` | claude | `claude.Effort`: `Low` `Medium` `High` `Xhigh` `Max` | vendor default | the CLI gets its own spelling, `high` (`[agent.words]`, 282) |
| `effort` | codex | `codex.Effort`: `Minimal` `Low` `Medium` `High` `Xhigh` | vendor default | the CLI gets its own spelling, `high` (`[agent.words]`, 282) |
| `permission_mode` | claude | enum `Accept_Edits` `Auto` `Bypass_Permissions` `Dont_Ask` `Manual` `Plan` | none emitted | Ada\_Case; afkd passes claude's own spelling, `bypassPermissions` (`[agent.words]`, 282). The old alias `default` is removed, use `Manual` |
| `allow` | claude | `list[str]` | every tool | tool names and permission rules: the built-in and MCP tools the agent has, and what it may use (210) |
| `deny` | claude | `list[str]` | none emitted | tool names and rules it may never use; wins over `allow` in every mode, `Bypass_Permissions` included |
| `tools` | claude, codex | any expression of a list of procs | none | the procs the agent may call as tools (9.8, 213, 268) |

- **By name.** Every argument is named-only; a positional one is 8.1's argument error naming the setting that takes its type, `model is named-only` for `claude.agent("sonnet")`. An argument the kind does not take is an error with a did-you-mean, `claude.agent has no parameter "modle"`; one the other compiled-in kind takes notes it, `allow is a parameter of claude.agent`. Plugin worker kinds bring their own settings from their manifest, a `required` one a required argument; `timeout`, `skills` and `session` are always afkd's.
- **Enums** are written as an expression writes a member, `effort=High`, `session=Shared`, `permission_mode=Bypass_Permissions`, and a member the enum lacks is `enum { Fresh, Per_Item, Shared } has no member "none"`. `effort` takes the kind's enum, `claude.Effort` or `codex.Effort` (5.2, 5.10), so a constant or a parameter of that type passes one too; a `codex.Effort` given to a claude agent is a type error, and a plugin kind has no `Effort`.
- **Lists** are written as lists, `allow=[ "Bash", "Read" ]`, or a constant holding one; a lone string is a type error.
- **Own tools.** An item of `allow` or `deny` is a tool's name, `"Edit"`, or a rule in Claude's grammar, `"Bash(make *)"`, whose tool is the text before its `(`; afkd does not read a rule's inside. afkd splits `allow` itself: each built-in item's tool goes to `--tools` once, however many rules name it, and every item as written to `--allowed-tools`, so `[ "Read", "Bash(make *)" ]` gives `--tools Read Bash` and `--allowed-tools Read "Bash(make *)"`, a Bash that runs make and nothing else. With no `allow` the agent has every tool of its kind and no `--tools` is emitted; `allow=[ ]` gives it no built-in tool, `--tools ""`, and no MCP server. `deny` goes to `--disallowed-tools` as written, and a call it matches is refused whatever `allow` says, so `allow=[ "Bash" ], deny=[ "Bash(glab *)" ]` runs every command but `glab`.
- **`allow` bounds MCP tools too.** An item names an MCP tool by its full name, `"mcp__github__create_pull_request"`, or all of a server's tools by `"mcp__<server>__*"`. A full name bounds that one tool only under a mode that refuses; under `Bypass_Permissions`, which ignores `allow`, it would give its server's every tool, so it is an error there, and `"mcp__<server>__*"` is written instead. An agent with an `allow` is started with `--strict-mcp-config` and one `--mcp-config` holding only the servers its items name, taken from the configurations claude would otherwise read: the local and user entries of `.claude.json` and the work dir's `.mcp.json`, the nearest winning, each entry whole and handed over as written. A server no item names is never started, in every mode, `Bypass_Permissions` included; an agent with no `allow` keeps every server claude finds. The procs of `tools=` are never bounded by `allow`: their server is always in the config and in `--allowed-tools`. `deny=[ "mcp__*" ]`, `--disallowed-tools "mcp__*"`, still wins over `allow`, in every mode. A server a claude plugin, a claude.ai connector or a managed configuration sets up is no configuration afkd reads. An `mcp__` item whose server no configuration sets up fails the agent's start with `allow names MCP server "<server>", which no MCP configuration sets up`, and so does a configuration file that is not valid JSON, naming the file; the files are read only when `allow` holds an `mcp__` item.
- **A rule needs a mode that refuses.** An agent runs with `-p`, where nobody answers a prompt, so a call no `allow` item gives is refused in every permission mode but `Bypass_Permissions`, which runs anything. Under it a rule in `allow` bounds nothing: each one is `under Bypass_Permissions the rule "Bash(make *)" refuses nothing`, whose hint is `drop permission_mode=Bypass_Permissions, write "Bash" alone, or put what is refused in deny`. An MCP tool's full name is the same under it, `under Bypass_Permissions the MCP tool "mcp__github__create_pull_request" gives every tool of its server`, whose hint is `write "mcp__github__*", or drop permission_mode=Bypass_Permissions`. A built-in tool's name in `allow`, `"mcp__<server>__*"`, a bare `"mcp__<server>"` and anything in `deny` are fine under every mode; an MCP tool's full name is not, as the error above says.
- **A bare name in `deny` takes the tool away**, so one whose tool `allow` also gives, by name or by a rule, is `deny takes away Bash, which allow gives`, at the name in `deny`, whose hint names each item that gives it, `drop "Bash(make *)" and "Bash(git diff *)" from allow`. A rule in `deny` takes a part of a tool and never clashes.
- **Rules are claude's.** A plugin kind whose manifest declares `allow` or `deny` takes tool names in them, and a rule is `acme.fast_agent takes no rules in allow` (or `deny`), whose hint is `write the tool's name alone: "Bash"`.
- **The retired names.** `allowed_tools` and `disallowed_tools` are no parameters of an agent, and `tools` takes procs (9.8). Given a list of strings, `tools` is `an agent's own tools go in allow`, on a claude agent and on a plugin kind whose manifest declares `allow`, whose hint writes `allow=[ "Read", "Grep" ]`, and `allowed_tools` is `claude.agent has no parameter "allowed_tools"`, whose hint writes the same list into `allow=[…]`, `disallowed_tools` into `deny=[…]`; given any other value, `allowed_tools` and `disallowed_tools` are the plain unknown parameter. A local agent's `allow`, `deny` or `permission_mode` known only when the call runs fails the run with the same messages, without their hints.
- **A call overrides four.** A call to the agent may pass `timeout`, on every kind, and `model`, `effort` and `tools`, on claude and codex, for that one call (9.3); every other setting is the agent's alone.
- **Load time.** A constant agent's settings are load-time values (4.1): `model fs.read_file("m") ?? "opus"` is `a constant must be known at load: a call is not`, and one in a block reads no local of its code (4.4). A local agent's arguments are checked at load where they are known there, and when the call runs where they are not.
- **The block.** A constant agent is declared as a block with its kind in parentheses, as a service is: `name :: agent(kind) { … }`, at the top level or in a block (4.4), `agent(claude)` for `claude.agent(…)` and `agent(acme.fast)` for `acme.fast_agent(…)`. It takes no `->` and no reply type (9.3, 301); with no body every setting is its default. Its lines are the settings a call's arguments are, of the same types and held to the same rules, each written as a body's setting is (4.3): `effort High` (with a leading dot it was no setting value, decision 278, gone in 285), `allow "Read", "Grep"`, `tools run_check`. A key the kind does not take is `unknown setting "modle" for agent(claude)`, with a did-you-mean, and one the other compiled-in kind takes notes it, `allow is a setting of agent(claude)`; `allowed_tools "Read"` hints `write allow "Read"`. A kind is named as a service's is, `unknown agent kind "acme.fsat"` with `did you mean "acme.fast"?`, and every hint writes a setting as a block does. `agent` is a definition kind and a reserved word (2.5).
- **Where `::` declares one.** An agent declared with `::` is its block, at the top level and in a proc's block alike: one made by the call is a load error, `an agent declared with :: is a block: agent(claude) { … }`, on the callee and its brackets, whose hint writes the block with the same settings on one line: each named argument as a setting, a member as its word, a list as its items, a value over more than one line as `…`, `write critic :: agent(claude) { model "opus"; effort High; timeout 30m }`. The call is still bound and checked, so the agent is what it was. A kind the file does not import or that is not found is that error alone (279).
- **A local's form.** A block is no local's form: `x := agent(kind) { … }` is a load error, `a local agent is made by a call: claude.agent(…)`, whose hint writes the call with the same settings: each as a named argument, a word as its member, a list in brackets, and a `tools` of strings in `allow`, `write x := claude.agent(model="opus", effort=High)`. The local is still the agent, its values read as the code around it reads them, so nothing that uses it is reported more.

### 9.2 Kinds

`claude` and `codex` are compiled in, as the packages `ai:claude` and `ai:codex` (3.4): a file that calls `claude.agent(…)` imports `"ai:claude"`, and one that imports it `as claude_agent` calls `claude_agent.agent(…)`. Neither name is reserved. A plugin providing worker kinds makes them in files that import it (16.3): `acme.agent(…)` for the plugin's main worker kind if it marks one, `acme.fast_agent(…)` for any other, returning `acme.Agent` and `acme.Fast_Agent`. A kind the file does not import, a plugin that marks no main kind and an unknown `<leaf>.<kind>_agent` are load errors at the callee, with a did-you-mean spelled as callees: `unknown agent kind "acme.fsat_agent"`, `did you mean "acme.fast_agent"?`.

### 9.3 Calling an agent

```
match ask coder("implement task/README.md, try #{attempt}") {
  .ok(_) => { }
  .err(e) => fail("coder: #{e.message}")
}
_ = ask builder(prompt("40-commit.md"))   // a failed call ignored on purpose
verdict := ask critic(`
  Is this diff safe to ship? Answer yes or no, then one line why.
  `
) ?? ""
if verdict == "yes" { ... }
io.println("the critic has cost $#{critic.cost} in #{critic.turns} turns this run")
```

- **`ask`.** An agent or a session is called with `ask` in front of the call, `ask critic(prompt)`: a call that runs an agent for minutes at a cost is marked where it is written. `ask` is a reserved word (2.5) that stands only before a call to an agent or a session, and binds to that call alone (6.1): `ask critic(p) ?? ""` falls back on the reply, `match ask critic(p) { … }` matches it, and `ask c.critic(p).cost` reads the field off the result. A callee that is itself a call is written in parentheses, `ask (pick())(prompt)`.
- **A call without `ask`** is a load error, `critic is an agent, call it with ask` (`chat is a session, call it with ask` for a session), at the callee, whose hint writes the call with `ask`: `ask critic("Review it", model="opus")`. **`ask` before anything else**, a proc's call, a std function's, an action's, a proc value's, or a value that is no call, is `ask takes a call to an agent or a session`, whose hint is `drop the ask: format_plan(p)`. Either way the call is still bound and typed, so it raises that one error.
- `ask critic(prompt)` runs the agent once with `prompt`, a `str`, its first argument, passed by position. `fs.read_file(path)` reads a prompt file, handing back its text and an error (14.2); §8's `prompt` proc fails the run when it cannot be read.
- The callee is an agent, by its definition or as a parameter, local, loop variable or field of its agent type (`ask c.critic(prompt)`), or a session (9.5), which is the same call continuing the session's conversation.
- **Settings for one call.** After the prompt a call takes the named-only `timeout`, on every kind, and `model`, `effort` and `tools`, on claude and codex, each typed as its setting is (9.1): `ask critic(prompt, model="opus", effort=High, timeout=2h)`. Each wins over the agent's setting for that call alone, and the next call uses the setting again, so `tools=[ ]` takes the agent's tools away for one call (9.8); every other setting and the agent's identity stay the agent's, and the call names its reply type itself (next bullet). A call on a session (9.5) keeps its conversation with them. A value may be any expression of its type: one 9.1 refuses is a load error where load knows it, `timeout must be longer than 0s` for `timeout=0s`, and fails the run with the same message when the call runs otherwise, as a local agent's does (9).
- **The reply type of one call.** A `[T]` right after the callee, `ask critic[Report](prompt)` or `ask c.critic[T](prompt)`, names the type this call's reply has, the one place a reply type is written, since an agent and a session take none (301): the CLI is handed `T`'s schema, the reply decodes into it and fails when it does not fit, and the call returns `result[T, claude.Error]` (`codex.Error` for codex). `T` is any type a reply may be, `str` included: `ask critic[str](p)` hands no schema and replies in text. It holds for that one call, and a call without brackets replies with text, `str`, or a plugin kind's Reply. Only an `ask` takes the brackets, and brackets whose type's head names a value, a local or a constant or a proc, stay an index: `ask crew[i](p)`. On a plugin worker kind they are `only a claude or codex agent declares its reply type`, at the brackets, for any `T`, with the hint `drop the brackets: ask writer(…)`. A type parameter of the proc around the call is not supported there.
- The call binds against `prompt: str` and those settings, so no prompt, a named or mistyped one, a second positional argument or a name the kind does not take is 6.6's argument error naming the callee: `missing argument prompt of critic`, `prompt is positional`, `expected str, found int`, `model is named-only` for `ask critic("p", "opus")`, `critic has no parameter "modle"` with the hint `did you mean "model"?`. A plugin kind takes `timeout` alone, so `ask writer("p", effort=High)` is `writer has no parameter "effort"` with the note `effort is a setting of claude and codex`, `ask writer("p", tools=[ run_check ])` is 9.8's `writer takes no tools`, and an effort word the kind lacks is 9.1's `codex.Effort has no member "Max"`.
- A prompt over several lines is a backtick string inside the parentheses (2.6). Its closing fence stands alone on its line, so the `)` follows on the next, and `afkd fmt` prints it so.
- `critic <- prompt` is a load error, `` unexpected `<-` ``, whose hint writes the call, `ask critic(prompt)`, and shows a part over several lines as `…`. A value that is no agent or session is 6.6's not-callable error.
- `p |> critic` is no pipe (6.8): an agent is asked with `ask`, so it is the load error `critic is an agent, call it with ask`, whose hint writes `ask critic(p)`, and `p |> ask critic` is no syntax.
- The call returns a result wherever it stands and never fails the run by itself (7.9): a failed or timed-out agent is an `.err`. Read it with `match ask critic(p) { .ok(v) => …; .err(e) => fail(e.message) }`, take the reply with a fallback, `ask critic(p) ?? ""`, or drop it with `_ =`; alone as a statement it is a warning.
- The old `prompt_file` becomes `fs.read_file(...)`, read with `match` or `??`.

**The result.** A call returns a `result[T, E]` (5.4) of its agent's kind, known at load from the call that made the agent:

| Kind | Returns |
| --- | --- |
| claude | `result[T, claude.Error]`, `T` the call's `[T]`, else `str` |
| codex | `result[T, codex.Error]` |
| a plugin worker kind whose manifest declares reply fields | `result[acme.Reply, acme.Error]` for the main kind, `result[acme.Fast_Reply, acme.Error]` for `acme.fast_agent(…)` |
| a plugin worker kind that declares none | `result[str, acme.Error]` |

- **`.ok`** holds the reply: the call's `[T]`, or the final message as the agent wrote it. A plugin kind's reply type holds `value: str`, the plugin's answer, and the fields its manifest's `[[kind.reply]]` declares (16.3), each at its zero when the plugin did not report it; reading any other field is an error naming the ones it has.
- **`.err`** holds the kind's error (5.4), whose `message` says why: `timed out after 20m`, `stopped at its turn limit`, a reply that does not fit (below), `could not launch claude: ` and the system's reason for a CLI the system would not start, or `no reply: ` and the reason the agent's CLI gave, `no reply` alone when a run ended with neither a value nor an error.
- **No reply fields.** A result has no fields (5.4), so `ask critic(p).value`, `r.error`, `r.session` and `r.ok` are load errors: `result[str, claude.Error] has no field "value"`, whose hint writes the `??` or the `match`, `read the value with ?? or match: ask critic(p) ?? …, or match ask critic(p) { .ok(v) => …; .err(e) => … }`, and `read the error with match: …` for any other field. There is no `claude.Reply` or `codex.Reply`: written as a type, each is an unknown type of its package. A reply's conversation id is afkd's, never the language's.

**Spend.** An agent and a session read what their calls have spent this run, as fields:

| Field | Kinds | Type | Meaning |
| --- | --- | --- | --- |
| `cost` | claude | `float` | US dollars claude reported for the calls, `0.0` when unreported |
| `turns` | claude, codex | `int` | agent turns over the calls |
| `duration` | all | `duration` | wall time of the calls |

- An agent's fields sum every call under its identity (3.6) in the run: calls to it, with or without settings of their own, and calls on any session made on it. A session's sum the calls on its conversation, the same agent and key, through whichever copy of the handle. A failed call adds its time and whatever usage was reported before it failed.
- The run is the evaluation of one slot or a script's `main`, with the procs and `parallel` branches it calls. Each reads `0.0`, `0` and `0s` before the first call, and a tracker hook outside the run starts from `0`.
- A field the kind lacks is a load error naming the ones it has: `codex.Agent has no field "cost"`, hint `its fields are turns and duration`; on a plugin agent `its only field is duration`. On a call's result, `cost`, `turns` and `duration` take the hint `read cost off the agent, which sums its sends this run: <agent>.cost`.
- Reading a field is a use of the agent, as passing it to a proc is, so `Per_Item`'s reach counts it (9.4).

A parameter that receives an agent names its kind, `claude.Agent`, `acme.Agent`, `acme.Fast_Agent`; a proc cannot take any agent, so a call through a parameter, a local or a loop variable has its kind's result too. Passing an agent of another kind is an error naming both kinds:

```
import "ai:claude"

coder :: agent(claude) { model "opus"; effort High }

implement :: proc(a: claude.Agent, task: str) -> bool {
  match ask a(task) {
    .ok(_) => true
    .err(_) => false
  }
}
```

An agent takes no reply type. A call names the type of its reply in brackets after the agent, as a list does its item's, and its `.ok` is that type:

```
import "svc:manual"
import "ai:claude"

Bad_File :: struct { path: str, reason: str }

finder :: agent(claude) {
  model "sonnet"
}

audit :: service(manual) {
  // Run every slot on the host, with no jail.
  jail unconfined

  on_run proc(run) {
    match ask finder[list[Bad_File]]("find all invalid files in the dir") {
      .ok(files) => {
        for bad in files {
          $ echo "#{bad.path}: #{bad.reason}"
        }
      }
      .err(e) => fail("finder: #{e.message}")
    }
  }
}
```

- **The brackets.** `ask finder[T](p)`, at the call, hold the type of its reply: the one place a reply type is written. A call without them replies with text: its `.ok` is the final message as the agent wrote it, a `str`, and afkd hands its CLI no schema, as `ask finder[str](p)` does. The brackets hold one type, as a list's do. An agent takes none: `name :: agent(claude) -> T { … }` and `name := claude.agent[T](…)` are the load error `an agent takes no reply type`, the block's at its arrow and type, the call's at its brackets, and so is the call as the value of `::` (9.1). Each hint is built from the source: for a claude or codex agent it names the agent and the type as written, `drop the -> and its type, and name it at each call: ask counter[int](…)` and `drop the brackets, and name the type at each call: ask finder[int](…)`; for a plugin's kind, whose calls take no type, it only drops the type, `drop the -> and its type` and `drop the brackets`. Brackets on that call that hold no type are `the brackets after claude.agent hold its reply type`, hinted `drop the brackets: claude.agent(…)`.
- **JSON data.** `T` is `str`, `int`, `float`, `bool`, an enum, a struct, or a `list`, `map` or `T?` of them, nested to any depth, a recursive struct included. Any other type is a load error at the brackets that names where it sits: `a reply is JSON data, not a duration`, `a reply is JSON data, and Bad_File.when is a duration`.
- **Kinds.** Only a claude or codex call declares a type other than `str`. A plugin worker kind's agent replies with text, which its reply's `value` holds: `only a claude or codex agent declares its reply type`, whose hint writes the call without the brackets, `drop the brackets: ask writer(…)`.
- **The schema.** afkd makes a JSON schema of `T` and hands it to the agent's CLI in the form it takes: claude's `--json-schema`, codex's `--output-schema` file. Its root is an object holding `T` under `value`, a struct is an object that lists every field as required and allows no other, an enum is a string of its members, and a `T?` is its type or `null`. An enum with a member that carries values is an `anyOf` on its `$defs` entry: its members that carry nothing as one `{"type": "string", "enum": [...]}` case, and each member that carries values as an object of that one key, required and nothing else allowed, holding the value's own schema, `{"running": 2}`, or for several an object keyed by position, `"0"`, `"1"` and on, every key required, `{"failed": {"0": "clippy is red", "1": 101}}`, since claude's structured output takes no tuple arrays. Its member's description is on each case, and the plain members' as `name: text` lines on the string case. A reply decodes into the member it names; one that fits no case is a misfit, as `value is "merge", not "approve", or an object keyed by "change" or "reject"`. codex takes only a strict schema, in which every object lists its properties, so a `map` reaches it as a list of `{key, value}` pairs, which afkd folds back into a map before it reads the reply. In both forms, a described struct, enum or field (2.2) has its text as `"description"` on the struct's `$defs` entry, the enum's schema and the field's property, beside a struct-typed field's `$ref`; a field of a described enum's type has the field's text, a blank line, then the enum's. A position written as a described type alias (5.12), the `[T]` itself, a field's type, a list's or map's item or under `?`, carries the alias's text there too, after a field's and before an enum's.
- **The value.** The `.ok` holds a `T`, so `match ask finder[list[Bad_File]](p) { .ok(files) => … }` binds a `list[Bad_File]` and `ask finder[list[Bad_File]](p) ?? [ ]` gives a fallback.
- **A reply that does not fit.** The reply is decoded whole or not at all, so nothing half filled passes through. An answer in text instead of the type, text that is not JSON, or JSON that does not fit `T`, is a failed call: it is an `.err`, its node is failed, and the error's `message` says where it falls short, with the path a `json.Error` gives (14.10): `the reply is invalid JSON: EOF while parsing a list at line 1 column 11`, `the reply does not fit list[Bad_File]: value[1].reason is missing, not a string`, `the reply does not fit list[Bad_File]: value[0].size is not a field of Bad_File`. A map's key is written in brackets, `value[0].lines["日本"]`. A missing or `null` field of a `T?` type is `nil`; any other missing or `null` field, an extra key, an `int` with a fraction or past 64 bits, and a string that names no member of the enum are misfits. A run that ends with text instead of a reply in `T` reads `the agent answered in text instead of list[Bad_File]: "…"`, with that text quoted and cut to 200 characters. A claude run that runs out of its own retries to fit the schema reads `the agent gave up fitting its reply to list[Bad_File]`. Either way the call's cost, turns and time count to its agent's and its session's spend.
- **The written types.** A type position writes an agent as `claude.Agent`, a session as `claude.Session` and a call's result as `result[T, claude.Error]`, for codex alike (5.1). An agent and a session take no reply type, so one type stands for every agent of its kind, whatever its calls reply with, and a proc that takes a `claude.Agent` or a `claude.Session` asks it for any type, each call its own: `ask a[Report](p)`, `ask s[list[str]](p)`, and `ask s(p)` for text. Brackets after one are `claude.Agent takes no reply type`, the name as written, with the hint `write claude.Agent`, and are read as the plain type, so nothing cascades; so is a plugin's own, `acme.Agent[T]`, and any number of types. A reply type after an arrow, `claude.Agent -> T`, is `a reply type is named at the call`, with the same hint, read as the plain type. Brackets after any other type that takes none, `afkd.Run[int]`, a struct with no type parameters or `claude.Error[int]`, are `afkd.Run takes no type in brackets`, with the hint `drop the brackets and their type` (301).

### 9.4 Sessions

`session=Fresh` (the default) makes every call a cold start. `session=Per_Item` gives each claimed card, issue or merge request its own conversation, resumed whenever that item comes back; it is valid only under a claim-bearing trigger, and an agent with it used by a service whose trigger claims nothing, or by a script's `main`, is an error, `session=Per_Item needs a trigger that claims work`. `session=Shared` keeps one conversation for this agent in this service, under the key `shared`. Conversations are always scoped by service and agent. codex conversation ids are still remembered in `codex-sessions.json`. The old `session "@{run:thread}"` becomes `Per_Item`; a constant key becomes `Shared`.

The setting governs every call to the agent itself. Code that chooses which calls share a conversation makes a session value (9.5).

### 9.5 Session values

A conversation is a value, made by a call of the agent kind's package. The language has no methods, so the call is named for what it makes, the type's name in lower case: `claude.session` makes a `claude.Session`.

```
import "std:io"
import "ai:claude"
import "@afkd/trello"

coder :: agent(claude) {
  model "opus"
}

develop :: service(trello) {
  // Run every slot on the host, with no jail.
  jail unconfined

  on_claim proc(card) {
    chat := claude.session(coder)                    // a new conversation
    _ = ask chat("read task/README.md and plan the change")
    _ = ask chat("now implement the plan")           // same conversation
    review(chat)

    memory := claude.session(coder, key=card.key)    // resume the card's conversation across runs
    _ = ask memory("the reviewer asked for changes, apply them")

    _ = ask coder("summarise the repo")              // a call to the agent is unchanged
  }
  on_run proc(run, card) {
    io.println(card.key)
  }
}

review :: proc(chat: claude.Session) {
  match ask chat("list the risks in what you just wrote") {
    .ok(_) => { }
    .err(e) => fail(e.message)
  }
}
```

- **Making.** `claude.session(agent: claude.Agent, ~key: str? = nil) -> claude.Session`. A `nil` key, written or left out, makes a new conversation that lives as long as the run: `claude.session(agent)` is `claude.session(agent, key=nil)`. `claude.session(agent, key=key)` with a `str` key resumes the conversation stored under that key for this service and agent, or starts it if there is none, and it carries across runs. `key` is named-only, so `claude.session(coder, "notes")` is the argument error of 8.1, `key is named-only`. A key on a local agent (9) is a load error, `a local agent cannot keep a conversation`, whose hint declares the agent with `::`: a conversation is kept under a declared name. `codex.session` is the same for codex agents.
- **Keys.** A key is the key space of the `session` setting (9.4): it is scoped by service and agent, so `claude.session(coder, key=card.key)` is what `Per_Item` does with an explicit key, and `claude.session(coder, key="shared")` is the conversation `session=Shared` keeps. The key is used as given; an empty key fails the run. A session made without a key is keyed by the run, so nothing else can name it.
- **Type.** It returns the kind's session type: `claude.Session`, `codex.Session`. The first argument is an agent of that package's kind, a definition or a `claude.Agent` parameter or local; anything else is a load error naming both types. A session takes no reply type (301), so `claude.session(coder)` is a plain `claude.Session` whatever the agent it is made on, and each turn names its own.
- **`session_open`.** `claude.session_open(…)`, and so for codex, is a load error at the callee, `std package claude has no value "session_open"`, whose hint writes the call to `session` with its key named, `write claude.session(coder, key="notes")`.
- **Calling.** `ask chat(prompt)` behaves exactly like `ask coder(prompt)`, with the same result type, timeout and failure rules (7.9), except that it continues the session's conversation, whatever the agent's `session` setting. A turn's `[T]` (9.3), `ask chat[Report](prompt)`, holds for that turn only: the next turn names another type or none, and replies with text.
- **Calls to the agent stay.** `ask coder(prompt)` keeps working exactly as before, governed by the agent's `session` setting (9.4).
- **A handle.** A session can be passed to procs, returned, and stored in locals, lists, maps and struct fields. Copies refer to the same conversation, like `trello.Card` (5.9). It cannot be interpolated. Its fields are its kind's spend, `chat.cost`, `chat.turns` and `chat.duration` on claude, summed over the calls on its conversation in the run (9.3), and a copy reads the same sums; `==` is true
 when two name the same conversation, the same agent and key, so two `claude.session(coder)` are never equal. A bare `claude.session(coder)` statement is the discard error of 7.9.
- **Concurrency.** Within a run, calls on one conversation run one at a time: a call while another is in flight on it waits for it, whichever handle each goes through. Two `parallel` branches may share a session; their calls are ordered by which starts first, and a branch cancelled while it waits its turn ends `stopped` without calling the agent. Two runs of a service using one key at once are not ordered, as with `session=Shared`.
- **Plugin kinds.** A plugin worker kind's package provides `session` only if its manifest declares session support, and no manifest can yet: `<leaf>.session(…)` on a plugin with worker kinds is a load error naming them. A manifest may not declare an action or a withable named `session` (16.3), nor `agent` or `<kind>_agent` for a worker kind, the calls that make agents.

### 9.6 Skills

A skill name is a relative path, resolved first hit wins through three tiers: the project root (`<work_dir>/.afkd/skills/`), the config directory's `skills/`, and installed plugins (`<install name>/<skill>`, e.g. `@afkd/trello/trello`). afkd bundles no skill (22.83). `afkd lint` reports names no installed plugin provides (`unknown-skill`); `doctor` fails on names missing from every tier.

### 9.7 Permissions are not the boundary

Unchanged in substance: `allow` and `deny` shape what the agent intends; the sandbox (section 10) bounds what it can reach. `Bypass_Permissions` widens nothing about a sandbox.

### 9.8 Procs as tools

An agent calls the procs it is given. `tools` hands a claude or codex agent a list of procs, and the agent decides when to call one, with the arguments it picks, and reads what it returns: it decides, and the config's own code does the work, typed as every other call is.

```
import "ai:claude"
import "svc:manual"
import "std:io"

Check :: struct { name: str, ok: bool, log: str }

/// Runs one make target and says whether it passed, with its output.
///
/// Parameters:
///   name : The make target, such as lint or test.
///
/// Returns whether it passed, and what it printed.
run_check :: proc(name: str) -> Check {
  match exec([ "make", name ], timeout=10m) {
    .ok(r) => Check{ name, ok: true, log: r.stdout + r.stderr }
    .err(e) => Check{ name, ok: false, log: e.stdout + e.stderr }
  }
}

/// Asks a read-only agent a question about the repo.
///
/// Parameters:
///   question : What to find out, in a sentence.
///
/// Returns the agent's answer, or why it gave none.
ask_explorer :: proc(question: str) -> str {
  explorer := claude.agent(model="sonnet", allow=[ "Read", "Grep" ])
  match ask explorer(question) {
    .ok(v) => v
    .err(e) => "explorer failed: #{e.message}"
  }
}

fix_ci :: service(manual) {
  // Run every slot on the host, with no jail.
  jail unconfined

  on_run proc(run) {
    fixer := claude.agent(
      model="opus",
      allow=[ "Read", "Edit" ],
      tools=[ run_check, ask_explorer ],
    )
    match ask fixer("Make every check in the Makefile pass, and say what you changed.") {
      .ok(changes) => io.println(changes)
      .err(e) => fail("no fix: #{e.message}")
    }
  }
}
```

- **What it takes.** `tools` is any expression of a list of procs, in a call and in an agent's definition: a list written in place, a local, a parameter, a field such as `project.tools`, a constant or a call's result, so a config lets each project name its own tools, as `ask chat(p, tools=project.tools)` does. A tool's name, description and parameters come from its proc's declaration, which a proc value carries wherever it goes, through locals, parameters, fields, lists, maps and returns. The load checks each item of a list written in place as far as it knows the item's proc: one named directly, as `run_check`, `deploy.ship` or a local proc in scope (4.4), an `fn.partial` of one (8.6), or a name that holds one. A name holds one when it is a constant, top-level, a local definition or a package's (4.1, 4.4), or a local declared with `:=` that no later statement of its block assigns again or passes with `mut` (6.6), in a nested block either (7.2, 7.3), and its value is such a proc, `fn.partial` or name: with `add_one := fn.partial(add, x=1)`, `tools=[ add_one ]` is the tool `tools=[ fn.partial(add, x=1) ]` is, and each `tool …` error below is at the name, with the note `add_one holds add, declared here (daemon.afk:7)`. A proc with a named-only parameter is taken as any proc value is (8.1). A claude or codex agent takes it, declared or local, and so does a call to one (9.3), whose list takes the place of the agent's for that call. `tools=[ ]` gives no tools, and at a call takes the agent's away. A value that is no list of procs is `tools is a list of procs, and 5 is an int`, hint `write tools=[ run_check, … ]`, or for a proc by itself `tools is a list of procs, and check is a proc(name: str) -> bool`, hint `write tools=[ check ]`; an item that is no proc is `tools takes procs, and 7 is an int`, or `… and int.to_str is a std function`, and a name that holds one `… and to_text holds int.to_str, a std function`. Every other item of a proc type, a parameter, a loop variable, a name a `match` arm binds, a local assigned again, a field or a list or map item read in code, a constant's field or a call's result, and every list given as a value, is checked by its type alone: a list of procs whose parameters and returns are JSON data, as `a tool of project.tools takes pause, a duration, which has no JSON form` and `a tool of step returns Row, and Row.when is a duration, which has no JSON form` say, and the proc each one holds is looked into as the run goes (below). An `fn.compose(…)`, or a name that holds one, is a proc no declaration gives, and is `tools takes procs by name, and check is a proc(x: int) -> int value`, hint `name the proc in the list, or fn.partial(…) it there`. A list of strings on a claude agent is 9.1's `an agent's own tools go in allow`, once at `tools`, or at each string among procs.
- **Plugin kinds.** Only a claude or codex agent calls procs as tools: `tools` given an agent of a plugin's kind, or a call to one, is `scribe.deep_agent takes no tools` (`writer takes no tools` at a call), with the note `only a claude or codex agent calls procs as tools`, whose hint is `drop tools, or make the agent with claude.agent(…) or codex.agent(…)`. A manifest that declares `allow` keeps 9.1's refusal of a list of strings, and one that declares a setting `tools` keeps it: there `tools` is that setting, of the manifest's type (9.2), and takes no procs.
- **A proc is a tool by its signature.** Its name is the proc's, as declared, `run_check`, and `ship` for `deploy.ship`; two of one name in one list are `tools holds two tools named run_check`. Its description is the proc's summary (2.2), then, for a proc that returns a value, a blank line and its `Returns` paragraph as it is written; the summary and the paragraph keep their line breaks, and no other paragraph is part of it. Its input is a JSON object of the proc's parameters, in order, but those an `fn.partial` sets: each a property named after its parameter, of its type's schema as a typed reply's struct field is written (9.3), described by its item's text, wrapped lines joined by single spaces, joined with a described type's own as a field's is. A positional parameter is required even when it has a default: only a named-only one with a default is optional, and one the agent leaves out takes its default. No other property is allowed. Its result is the proc's value, written as `json.encode` writes it (14.10); a proc that returns nothing answers with nothing.
- **A tool is described.** A proc in `tools` has a summary, an item of its `Parameters:` block for each parameter the agent sets and a `Returns` paragraph when it returns a value, so each of these is a load error naming the proc, at the item: `tool run_check has no /// description`, `tool run_check has no Parameters item for name`, `tool run_check returns Check and has no Returns paragraph`, each with a hint that writes the line. Each of those parameters and its return type is JSON data, as a reply's type is (9.3): `tool consult takes critic, a claude.Agent, which has no JSON form`, `tool file_row takes row, and Row.when is a duration, which has no JSON form`, whose hint ends `fn.partial(consult, critic=critic) sets it for the agent`, and `tool split returns (str, str), which has no JSON form`. A parameter an `fn.partial` sets needs neither an item for the tool nor a JSON form, so `fn.partial(comment, card=card)` hands the agent a tool of `text` alone, whatever type `card` has.
- **A tool takes no `mut` parameter.** The agent calls a tool with values it picks and holds no variable of its own for the tool to change, so a proc with a `mut` parameter (8.1) is no tool: `a tool's proc takes no mut parameter, and push has xs`, at the item, whose hint is `drop the mut, and return what the proc changes`. A proc that returns the changed value is the way, as it is for a std function.
- **Naming a proc there is no call.** The agent decides whether to call it, so naming it in `tools` is neither a call of the proc nor a use of it as a value in the call graph (8.2), and a list given as a value names its procs no more than a written one does. A tool may make an agent with itself among its tools, and a tool's call counts toward 8.2's depth limit on from the calls open where the agent was called.
- **When it is known.** A declared agent's tools are known at load: each proc, and each `fn.partial`'s values, which are load-time values (8.6), a list given as a value, `tools KIT`, and an item the load leaves to the run among them, once every proc is built; one that falls short is a load error with the words the run's fault has. A local agent's and a call's are evaluated as the call runs, each `fn.partial`'s values copied then, and each proc value is found by its proc and the parameters it has bound among the cards of its own declaration: the tool it is, or the load's messages for why it is none. A proc that is no tool fails the call, at the call, with the load's words for it: `tool undescribed has no /// description`, `a tool's proc takes no type parameters, and id has T`, `a tool's proc takes no mut parameter, and push has xs`, `tools takes procs, and int.to_str is a std function`, `tools takes procs by name, and fn.compose(title, size) is a proc(x: int) -> int value`, or `tools holds two tools named scale`. A list written in place keeps every load error it has, so nothing the load checks of a written list is checked later. An `fn.partial` a name holds bound its values when its constant or local was set. A tracker service's agent declared with `::` keeps its session across calls, so the claimed item's tools go at the call: `ask creator(prompt, tools=[ fn.partial(comment, card=card) ])`.
- **Served by the process that runs the agent.** The daemon serves a service's tools, and a script run with `afkd FILE` its own, with no daemon. Each call to an agent with tools opens a tool server of its own that lives as long as the call, so two scripts, two services or two agents at once never reach each other's procs. The agent's CLI reaches it as a stdio MCP server named `afkd`, which is `afkd tool-proxy <socket>`, so a tool `run_check` is `mcp__afkd__run_check` to it. The server is a socket in a private directory, which a confined agent is given read-write with the afkd binary read-only, so an agent under `network []` (10.1) reaches it. The agent may call every tool without a prompt, whatever its `allow` and `permission_mode` say; `deny` still wins (9.1).
- **A tool call runs as the caller's code.** The proc runs in the context of the call that sent to the agent, its work dir, env, sandbox and `with` scopes (8.3), its node under the agent's, and it may call an agent of its own. A proc that fails, by `fail`, a fault or a timeout of its own, answers the agent with the failure's message, `<file>:<line>: <message>`, as a tool error; the agent's call goes on and the run does not fail by it. While a tool call runs, afkd tells the agent's CLI every 10 s what it waits on or runs, `waits on queue build` or `runs make test`, the command's first line, as MCP progress under the token the call asked for, else its id, so a CLI that gives up on a call it hears nothing from waits out a long one. A call the CLI cancels is stopped, its processes terminated as below, a queue it waits on left and a place it holds given back, and it is not answered. When the agent's call ends, for any reason, its tool calls still running are stopped and their processes terminated before the send returns. A tool that sends to the conversation calling it (9.5) waits until that call's timeout ends it.

## 10. Sandboxes

A sandbox is a named OS confinement policy, enforced by the platform backend (Bubblewrap, Landlock and seccomp on Linux). Its `network` is a list of the `name:port` entries it reaches (ledger 225).

```
repo_jail :: sandbox {
  network    "api.anthropic.com:443", "github.com:22", "*.crates.io:443", "localhost:*"
  read_write REPO
  read_only  "/usr/", "/etc/ssl/", "/etc/resolv.conf"
}
```

### 10.1 Settings

| Key | Type | Default |
| --- | --- | --- |
| `network` | `list[str]` of `name:port` entries | nothing |
| `read_only` | `list[str]` of absolute paths | nothing |
| `read_write` | `list[str]` of absolute paths | nothing |
| `env` | `list[str]` of environment variable names | nothing |
| `memory` | `str`, a size such as `"8G"` | 80 % of afkd's own memory limit, or of the machine's RAM |
| `swap` | `str`, a size such as `"1G"` | 80 % of afkd's own swap limit, or of the machine's swap |

- A sandbox setting none of `network`, `read_only` and `read_write` is an error; `env`, `memory` and `swap` alone do not count.
- A `network` entry is `name:port`. The name is a host name, `*` for every name, `*.name` for every name with one or more labels in front of `name`, an IP address (IPv6 in brackets) or `localhost`; the port is 1 to 65535, and `*` only in `localhost:*`. The checker refuses an entry with no port, a port that is not a number, `*` as any other entry's port, the loopback written as an address (`"127.0.0.1:5432"`, hint `write "localhost:5432"`) and the old words `off`, `loopback`, `host` and `none`, each with a hint.
- A sandbox reaches only what its list names, connecting or listening; `network []`, or no `network`, reaches nothing, the machine's localhost included. It has no network of its own, so `localhost` is the machine's: a `localhost:<port>` entry connects to the machine's service on that port and listens there on the loopback only. Only a `localhost` entry, or one that writes the `.localhost` name asked for, reaches the loopback; `*` never does.
- A name is reached only at that name and port, through a proxy afkd runs outside the sandbox that checks the name each connection asks for and resolves it itself; the sandbox gets its address in the `*_PROXY` variables, with `NO_PROXY` naming the loopback, and `GIT_SSH_COMMAND` points `git` over ssh through it. An IP-address entry is reached at that address directly. No UDP leaves a sandbox, and it has no DNS of its own.
- A connection the lists do not name is refused at once and named on the step's stderr. The mechanism is ADR-0084: Landlock's TCP port rules and abstract-socket scope, and a seccomp filter whose `connect`, `bind` and `listen` afkd checks and performs itself.
- `env` lists the names of the daemon's environment variables a confined command or agent gets, each with the daemon's value, and it gets no others: with no `env`, or `env []`, none, not even `HOME` or `PATH`. A listed name the daemon lacks stays unset. What the config sets for the run is added whatever the list names: the service's `env` map, `env.vars(...)` overlays, an `sh` call's `env`, afkd's `AFKD_*` variables, the proxy variables of a network list and an agent kind's own, such as codex's `CODEX_HOME`; where one sets a listed name, its value wins (19.4). An entry is a name, `[A-Za-z_][A-Za-z0-9_]*` as a service's `env` key is, written as a string; the checker refuses any other with a hint that writes the name meant, `"$HOME"` hinting `write "HOME"`. A service's map form, `env { HOME: "/x" }`, is a type error in a sandbox, whose `env` names variables rather than setting them. The mechanism is ADR-0085: the spawn chokepoint clears the whole launch's environment and sets the passed names, so no value is put in an argv.
- Paths MUST be absolute.
- A size is `^[0-9]+[KMGT]?$`, counted in 1024s; bare digits are bytes. `memory "0"` is an error; `swap "0"` allows no swap.
- Each command and agent runs in a systemd scope of its own under its ceiling, and at it the kernel kills the scope's largest process, never the daemon or another run. A host where afkd cannot make scopes refuses a step whose sandbox sets a ceiling and runs the rest uncapped.
- The run's scratch directory is always bound read-write in every sandbox; it is never listed.
- A plugin's state directory is bound read-write for that plugin's confined children whatever the sandbox lists: a child for one action call, a scope's child and a plugin worker (16.3). Nothing else of afkd's state is added.
- A `read_write` path at or under `/dev` is bound as a device; under `read_only` as a plain file. Unchanged.
- A service with a `sandbox` whose `work_dir` is not at or under a bound path gets an `afkd lint` finding (`work-dir-unbound`). This was a silent "runs nowhere" trap before 1.

### 10.2 Applying a sandbox

- `sandbox repo_jail` as a service setting wraps every slot the service has: `on_start`, `on_stop`, its run slots and a tracker's hooks (`on_claim`, `on_done`, `on_park`, `on_fail`) (12). A plugin action a hook calls still runs in the plugin's own process: the sandbox confines the slot's commands and agents, not the plugin.
- `with sandbox(repo_jail) { ... }` confines one block (15).
- Nested sandboxes compose by meet: an inner scope can only tighten. A connection must be named by every network list, and a scope that sets none takes the outer one's; paths intersect; a variable passes only where every scope that sets `env` lists it, and a scope that sets none takes the outer one's names; memory and swap take the lower ceiling.
- An afkd that runs inside a sandbox with a list, or with an empty network, cannot start a sandbox with a list, since the kernel allows one seccomp supervisor per process; that step fails closed. An empty network starts anywhere.
- Confinement carries into every proc and agent called inside, including calls on a session.
- Each confined step runs in its own pid namespace; its process tree dies with the step, and pids are namespace-local. It has a hostname of its own, `afkd-jail`, which `hostname` and `uname -n` print in place of the host's; `os.hostname()` still reads the daemon's host, since afkd evaluates it.
- A `net` call (14.17) is sent by afkd itself, not by a confined process, so it checks the URL's host and port against every list on its own, and each redirect before it follows it: where every list names them it sends, through the daemon's proxy if it has one, and anywhere else it sends nothing and gives an `.err` of a `net.Http_Error` naming the sandbox whose list does not.

## 11. Queues

A queue is a named lane that services take turns on. Lane semantics are unchanged from the language before 1.

```
heavy :: queue { capacity 2 }
light :: queue                      // capacity 1

builder :: service(fswatch) {
  paths    "src"
  queue    heavy
  priority High

  on_run proc(run, changes) {
    $ ./build.sh
  }
}
```

### 11.1 Declaration

- `name :: queue` declares a lane of capacity 1. `name :: queue { capacity N }` sets its starting capacity, `0` to `32`.
- `capacity 0` pauses the lane; `afkd lint` reports it (`paused-queue`).
- A lane is referenced by name, across packages as `pkg.name`. An undeclared name is an error with a did-you-mean.

### 11.2 Membership and priority

- A service joins with the setting `queue <lane>`, at most one lane.
- `priority` is a separate service setting: enum `Low`, `Normal`, `High`, default `Normal`. `priority` without `queue` is an error. It replaces the `queue heavy { priority high }` bag of the language before 1.
- Every run counts against the lane's capacity while it runs; `on_start` and `on_stop` never do.
- `with queue(heavy) { … }` takes one place for one block of a run (15.2): it waits in the same line as the runs, at its service's `priority`, holds the place until the block ends for any reason, and on a lane the run already holds, its service's or an enclosing block's, goes straight through. A stop during the wait ends the run stopped, not failed, at the `with`, its block not run (12.3).
- When a run leaves the lane, the waiting run with the highest priority goes next, ties by arrival. Nothing is preempted; a `Low` service can wait indefinitely.
- A service has at most one pending run; a paused lane banks one run per member, not one per missed beat.
- `instances` copies inherit the base's lane and priority.

### 11.3 Runtime capacity

- From code: `afkd.get_capacity("heavy")` reads the lane's capacity as it is now, `afkd.set_capacity("heavy", 1)` sets it, `afkd.reset_capacity("heavy")` restores the declared capacity. In memory only; a restart or reload also restores the declared capacity.
- From the CLI and dashboard: unchanged (`afkd queue heavy 3`, `+`/`-`, `h`/`l`).
- Raising the capacity admits a waiter at once; lowering it never interrupts a run in progress.

## 12. Services

A service is a supervised unit: one trigger, named in its header, and its code slots: every service may write `on_start`, `on_stop` and `on_fail`, and its trigger kind gives it the run slots. Trigger settings and service settings share one flat block.

```
nightly :: service(daily) {
  at       "02:30"
  day      Mon, Tue, Wed, Thu, Fri
  timezone "Europe/Oslo"

  work_dir  REPO
  sandbox   repo_jail
  queue     heavy
  autostart false
  env {
    LOG_LEVEL:      "info",
    RUST_BACKTRACE: "1",
  }

  on_start proc() { fs.make_dir("cache/tmp", parents=true) }
  on_run proc(run)   { ship("production") }
  on_stop proc()  { fs.remove_dir("cache/tmp", recursive=true, force=true) }
}
```

Convention, not enforced: trigger settings first, a blank line, then service settings, then code slots. `afkd fmt` sets each code slot apart with one blank line.

### 12.1 Service settings (reserved)

These keys belong to every service. No trigger kind, compiled in or plugin, may declare them; `afkd install` refuses a plugin whose manifest does; a kind declares only `on_run`'s parameters (12.6). Every code slot is named `on_*`: `on_start` and `on_stop` are the base service's own, `on_run` is every kind's run slot, and every trigger hook (`on_claim`, `on_done`, ...) MUST also start with `on_`.

| Key | Type | Default | Notes |
| --- | --- | --- | --- |
| `on_run` | slot | required | once per run, parameters from the kind (12.6); the old `run` |
| `on_start` | slot | empty | once when the service starts, no parameters (12.6); the old `init` |
| `on_stop` | slot | empty | once when it stops, always, no parameters (12.6); the old `cleanup` |
| `work_dir` | `str`, absolute | afkd's working directory | relative is an error, even `"."` |
| `sandbox` | sandbox name | unconfined | wraps every slot, hooks included (10.2) |
| `queue` | queue name | no lane |  |
| `priority` | enum `Low` `Normal` `High` | `Normal` | requires `queue` |
| `env` | `map[str, str]` | empty | keys are env var names `[A-Za-z_][A-Za-z0-9_]*`; reaches the commands and agents of every slot, hooks included |
| `autostart` | `bool` | `true` | `false` keeps the service stopped at boot |
| `keep_runs` | enum `Always` `On_Fail` | `On_Fail` | the old `persist_runs` (12.4) |
| `stop_on_fail` | `bool` | `false` | stop the service after its first faulted run; the old `stop_on_error` |
| `instances` | `int` 1 to 10, or `auto` | `1` | unchanged semantics |
| `description` | `str` | none | 1 to 200 characters, no control characters |

### 12.2 Trigger settings

Every other key in the block belongs to the trigger kind named in the header (section 13). Unknown keys are an error with a did-you-mean over both the service keys and the kind's keys. A service MUST name a kind and MUST have `on_run`.

### 12.3 Lifecycle

Unchanged from the language before 1:

- `on_start` runs once when the service starts (boot, `s`, restart). If it faults, no run happens and `on_stop` still runs.
- `on_run` runs once per run. Runs never overlap; a trigger event during a run coalesces into one pending run.
- `on_stop` runs once when the service stops, whatever stops it: a stop, a restart, a quit, `stop_on_fail` after a faulted run, or a faulted `on_start`. It does not run after each run. Write it to tolerate an `on_start` that never finished.
- A bare `return` ends a slot early with success. `fail(…)` ends it with a fault.
- A foreground command that never returns holds the graceful drain until its timeout stops it: 10m unless its `$` line or `sh` call writes another (7.11, 14.1). Long-running processes start in `on_start` with `$(detached=true) …`, or `sh(cmd, detached=true)` for a command held in a string, and are killed in `on_stop`.
- When the daemon quits (a first interrupt, or `afkd.quit()`) or a service is stopped or restarted, each service it reaches takes no new work: no poll, no claim, no further attempt or round. A run in flight runs to its end: its `time.sleep`s and `afkd.*` waits return early, and `afkd.is_stopping()` turns `true` (14.4). A run the stop finds waiting for a place on a lane, in a `with queue(…)` block, or for an `fs.lock`, ends there as stopped: it is not a fault, so no `on_fail` runs and no attempt is spent, and a tracker gives the claim back and leaves the item as the run left it, for the next poll of a running copy to claim again. A run already inside its block, or one taking back a place an `unqueue` gave up, drains as before. A tracker's hooks (`on_claim`, `on_done`, `on_park`, `on_fail`) always run to completion. `on_stop` runs to its end on a quit or a stop too. A quit stops the services in bands by their typical run time (the median of their recent recorded runs, else their last run since the daemon started; unknown counts as slowest), slowest first: over 2h, 30m to 2h, 5m to 30m, under 5m. Each band is stopped as a service stop stops one service, and the next band begins once every service in it has stopped; until its band is reached a service works as if no quit were pending. A service that keeps a detached process alive stops after every band. During a quit, `afkd.start`, `run` or `restart` of a service the quit has stopped or is stopping, and `afkd.reload()`, return `.err` of an `afkd.Daemon_Error` (the daemon is shutting down); a second `afkd.quit()` changes nothing. A service stop does not wait for other services. Only a second interrupt (force quit) cuts any of them short, or, for the run itself, an `afkd stop --abandon` (19.7).

### 12.4 `keep_runs`

|  | `Always` | `On_Fail` (default) |
| --- | --- | --- |
| live scratch | `runs/<identity>/<run id>/` | `$TMPDIR/afkd/runs/<identity>/<run id>/` |
| after success | kept | deleted |
| after a fault | kept | moved to `runs/<identity>/<run id>/` |

### 12.5 Instances

`instances N`, with N from 2 to 10, creates copies named `develop.0` to `develop.<N-1>`, on disk `selfdev.develop.0` and so on. Plain `develop` addresses every copy (`afkd.stop("develop")` stops them all), `develop.1` one copy, `develop[i]` a computed one, written `"develop.1"` and `"develop.#{i}"` in a daemon call (14.3). Each copy gets `AFKD_INSTANCE` (its index) and `AFKD_INSTANCE_COUNT` in its env.

`instances auto` runs an elastic pool of up to 10 copies. `develop.0` always exists and is never retired; further copies take the lowest free index, and a retired copy's index is reused by the next one, so its history spans several lifetimes. Names are `.N` from the start, even while only `develop.0` runs. It injects `AFKD_INSTANCE` only.

The names `develop.0` to `develop.9` are reserved whenever `instances` is `auto` or above 1. With `instances 1`, the default, the service is simply `develop`. All other rules and warnings of the language before 1 carry over. The language before 1 named copies `develop`, `develop+1`, ...; afkd renames none of their run directories either, so rename them by hand to keep that history (20.4).

### 12.6 Slots and payloads

A service's slots have two owners. The base service owns its lifecycle: `on_start proc()` and `on_stop proc()`, identical in every service and without parameters, since they are not part of any run. The trigger kind owns everything about runs: which run slots and hooks exist (`on_run`, and for trackers `on_claim`, `on_done`, `on_park`, `on_fail`) and their signatures. A hook the kind runs before the run, such as `on_claim`, is not part of any run either: no run exists yet. `on_run` in a daily service and in a trello service are different slots that share a name by convention. A slot is passed copies, and no caller holds a variable for it to change, so a slot's parameter takes no `mut` (8.1, 22.135), in a slot written in place: to change what it is passed, copy it into a local, `mut copy := card`, and change that.

```
develop :: service(trello) {
  on_start proc() {
    $ ./warm-cache.sh
  }
  on_claim proc(card) {
    match trello.move_to(card, "In Progress", at=Top) {
      .ok() => { }
      .err(err) => fail(err.message)
    }
  }
  on_run proc(run, card) { task(run, card) }
  on_done proc(run, card, outcome) {
    match trello.comment(card, "done in #{outcome.duration}") {
      .ok() => { }
      .err(err) => fail(err.message)
    }
  }
  on_stop proc() {
    $ ./cleanup.sh
  }
}

task :: proc(run: afkd.Run, card: trello.Card) { ... }
```

- Every slot is a setting whose value is a proc: `on_start proc() { ... }`, `on_run proc(run, card) { ... }`. A slot written without `proc`, `on_run(run) { ... }`, is an error whose hint writes it in, and so is one without its parentheses; `afkd fmt` rewrites neither.
- A slot names every parameter its kind passes, in the kind's order. Names are free (2.4), and `_` skips one; a parameter the slot does not read is written `_name`, and a plain name it never reads is the `unused-parameter` warning.
- A parameter's type may be left out, and is then the one its kind passes there: `on_run proc(run, changes)` is checked exactly as if it said `run: afkd.Run, changes: list[str]`, and its body gets the same errors. A type that is written must be the kind's, so `on_run proc(run, changes: list[str])` loads too, and a head may mix the two. Only a slot written in place takes its types from its place: a declared proc and a proc type write every parameter's type (8.1, 5.1), and a declared proc's missing one is `parameter `x` needs a type or a default`, whose note says only a slot takes its types from its kind.
- A missing or extra parameter, or a written type other than the kind's, is a load error whose hint writes the head, each parameter's name without its type: `write on_run proc(run, changes)`.
- A slot may name a proc instead, its package's own or an imported one: `on_run build`, `on_claim deploy.claim`. The proc's type (5.1) must fit the slot's signature: the same parameter types in order and the same return, the names free. Another is a load error at the name, `on_run under service(manual) is proc(run: afkd.Run), found proc(run: afkd.Run, dry: bool)`, with a note at the proc's declaration and a hint that writes the head. A `~` parameter is part of a proc's type, so a proc with one, even with a default, is the same error, `found proc(run: afkd.Run, ~via: str = _)`. Anything that is not a proc's name, such as a string, is `on_run is a code slot`.
- The named proc is the slot's code: it runs as the slot written in place with its body would, in the service's sandbox, env and `work_dir`, and its `return` ends the slot. Its parameters are the slot's, so one a run does not pass faults only where it is read, as in a slot written in place. The call graph has an edge from the slot to the proc (8.2), and since the slot's code is the proc's, an edit to the proc's body changes every service that names it on a reload.
- `on_run` and every hook run after the run receive the run first, as `afkd.Run` (`id`, `scratch_dir`, `machine`, `service`, `instance`). There is no ambient run: code that needs run data gets it from this parameter, and procs take it as an argument.
- A hook run before the run, such as `on_claim`, receives the claimed item and no run: `on_claim proc(card)`. A run written into its head is a load error whose hint writes the head without it.
- `on_start proc()`, `on_stop proc()` and a hook run before the run have no run: nothing there can supply an `afkd.Run`, so calling a proc that takes one from them, or naming one as their code, is an error. Named, it is that error alone, not also a signature mismatch.
- `on_done`, `on_park` and `on_fail` receive the finished run's `afkd.Outcome` last (`duration`, `error`). `error` is an `afkd.Error?`: `nil` in `on_done` and `on_park`, where the run did not end in error, and in `on_fail` an error whose `message` is the run's fault.
- A plugin's trigger kind may pass every slot of it values of the plugin's own enums and structs (16.3), after the run and before the item, the same ones in each slot: `on_run proc(run, workspace, issue)`, `on_claim proc(workspace, issue)`, `on_done proc(run, workspace, issue, outcome)`. The plugin hands them over with each unit, so each run and each of its hooks reads the ones its item came with.
- Slots return no value; `return` ends them early (7.6). They are never called directly.

Slots of the compiled-in kinds:

| Kind | Slot | Parameters |
| --- | --- | --- |
| every kind (base) | `on_start`, `on_stop` | none |
| `interval`, `daily`, `hourly`, `monthly`, `manual` | `on_run` | `run: afkd.Run` |
| `fswatch` | `on_run` | `run: afkd.Run, changes: list[str]` (paths relative to `work_dir`) |
| `webhook` | `on_run` | `run: afkd.Run, request: webhook.Request` |

Tracker plugins declare their own run slots and hooks, typically `on_claim`, passed `(item: <handle>)`, `on_run`, passed `(run: afkd.Run, item: <handle>)`, and `on_done`, `on_park` and `on_fail`, passed `(run: afkd.Run, item: <handle>, outcome: afkd.Outcome)`, where `<handle>` is the plugin's handle type (`trello.Card`, `gitea.Issue`, `gitea.Pull_Request`). A config writes them as any slot, `on_done proc(run, item, outcome) { … }`.

Commands still receive `$AFKD_SCRATCH_DIR` in their environment, so shell code reaches the scratch dir without the parameter, and every sandbox binds it (10.1).

## 13. Triggers

The trigger kind is the argument of `service(...)`; its settings sit flat in the service block. Seven kinds are compiled in, each provided by its own std package a file imports (3.4): `interval` by `import "svc:interval"`, `daily` by `import "svc:daily"`, `hourly` by `import "svc:hourly"`, `monthly` by `import "svc:monthly"`, `manual` by `import "svc:manual"`, `fswatch` by `import "svc:fswatch"` and `webhook` by `import "svc:webhook"`, each under its `as` name when renamed. Plugins add more (16.3). Run semantics, `run_missed` behavior and queue interplay are unchanged from the language before 1.

```
import "std:env"
import "std:io"
import "svc:daily"
import "svc:webhook" as hook

nightly :: service(daily) {
  at "02:00"

  on_run proc(run) {
    $ make nightly
  }
}

deploy :: service(hook) {
  secret env.get("DEPLOY_HOOK_SECRET") ?? fail("DEPLOY_HOOK_SECRET is unset")

  on_run proc(run, request) {
    io.println(request.path)
  }
}
```

A compiled-in kind whose package the file does not import under any name is an error whose hint writes its import (3.4); a plugin the file imports under that name wins over it.

Keys that accepted "one or more" values in the language before 1 are `list` typed in the afk language 1, written as their items with commas between them (4.3): `at "09:00", "17:30"`, and `at "09:00"` for one.

### 13.1 `interval`

| Key | Type | Default |
| --- | --- | --- |
| `every` | `duration` or jitter range | required |
| `run_missed` | `bool` | `false` |

`every` is the gap between runs; the first run starts one period after the service starts.

```
heartbeat :: service(interval) {
  every 30m

  on_run proc(run) {
    io.println("still alive")
  }
}
```

### 13.2 `daily`

| Key | Type | Default |
| --- | --- | --- |
| `at` | `list[str]` of `"HH:MM"` | required |
| `day` | `list[time.Weekday]`, `Mon` `Tue` `Wed` `Thu` `Fri` `Sat` `Sun` | every day |
| `timezone` | `str`, IANA zone | system local |
| `run_missed` | `bool` | `false` |

`day`'s items are `time.Weekday` members (14.8), the enum `time.weekday` returns, set as a declared enum is (4.3, 254), so a weekday read in code compares with `==` against a setting's day: `day PAYDAY` beside `time.weekday(time.now()) == PAYDAY`, with `PAYDAY :: time.Weekday.Fri`.

### 13.3 `hourly`

| Key | Type | Default |
| --- | --- | --- |
| `at` | `list[str]` of `":MM"` | required |
| `between` | `list[str]` of exactly two `"HH:MM"`, half-open | all day |
| `day` | `list[time.Weekday]` | every day |
| `timezone` | `str` | system local |
| `run_missed` | `bool` | `false` |

### 13.4 `monthly`

| Key | Type | Default |
| --- | --- | --- |
| `day` | `list` of day tokens | required |
| `at` | `list[str]` of `"HH:MM"` | required |
| `timezone` | `str` | system local |
| `run_missed` | `bool` | `false` |

A day token is an int `1` to `31`, `Last`, or `<Ordinal>_<Weekday>` where ordinal is `First` `Second` `Third` `Fourth` `Fifth` `Last` and weekday is `Mon` ... `Sun` or `Weekday`. The hyphen of the language before 1 (`first-mon`) becomes an underscore and Ada\_Case (`First_Mon`) so tokens are identifiers (282). Everything else about day tokens is unchanged, including the warnings for days above 28 and `Fifth_<Weekday>`, which are `afkd lint`'s `monthly-day` findings.

```
reconcile :: service(monthly) {
  day      1, 15, Last, Last_Weekday
  at       "18:00"
  timezone "UTC"

  on_run proc(run) {
    $ ./reconcile.sh
  }
}
```

### 13.5 `fswatch`

| Key | Type | Default |
| --- | --- | --- |
| `paths` | `list[str]` | required |
| `events` | `list` of enum `Create` `Modify` `Delete` | all three |
| `match` | `list[str]` of globs | everything; the old `glob` |
| `ignore` | `list[str]` of globs | nothing |
| `debounce` | `duration` (no jitter) | `500ms` |

Relative `paths` resolve against `work_dir`; a leading `~` is an error (use `"#{HOME}/..."`, with `HOME :: env.get("HOME") ?? "/root"`). There is no `recursive` key; depth is the glob's job.

`on_run proc(run, changes)` receives the path of every event that passed `events`, `match` and `ignore` in the debounce window that started the run: relative to `work_dir` when under it, else absolute, each once, sorted. A run started by hand (the dashboard's "run now", `afkd run`, `afkd.run(...)`) receives an empty list, and a window it interrupted keeps its paths for its own run.

### 13.6 `webhook`

| Key | Type | Default |
| --- | --- | --- |
| `secret` | `str`, embedded in the URL | required; the old `id` |
| `listen` | `str`, `host:port` | `"127.0.0.1:8787"` |

An empty `secret` is an error, and `afkd lint` reports a short one (`short-webhook-secret`). Services sharing a `listen` share one server, routed by `secret`.

`on_run proc(run, request)` receives the request that rang the doorbell, as `webhook.Request` (`import "svc:webhook"`):

- `method` as sent, `GET` or `POST`.
- `path` with the secret replaced: `/hook/***`, then `?` and the query string when one was sent. The secret never reaches a run.
- `headers` by lower-cased name, each value trimmed; a header sent twice has its values joined with `", "`.
- `body` the request's `Content-Length` bytes, as text. A body over 64 KiB is refused with `413` before anything runs, and a chunked body, which declares no length, arrives empty.

The body is whatever the sender wrote: treat it as untrusted text. A request that arrives while a run is in flight replaces any still waiting, so the run that follows gets the latest (12.3); a run started by hand gets an empty request.

### 13.7 `manual`

No keys. The service starts and runs only on demand: the dashboard's "run now" key, `afkd run`, or `afkd.run(...)`. Replaces the old `trigger none`.

```
deploy :: service(manual) {
  on_run proc(run) {
    $ ./deploy.sh
  }
}
```

### 13.8 Tracker plugins

Trello, Gitea, GitLab and GitHub triggers are plugins (16). afkd itself reads two keys from any claim-bearing kind; the plugin's manifest defines the rest, including its code-slot hooks and each slot's parameters (12.6). Each tracker marks its issue kind main (16.3), so it is the bare leaf and its other kinds are `<leaf>.<kind>`: `service(trello)` for cards; `service(gitea)` for issues and `service(gitea.pr)` for pull requests; `service(gitlab)` and `service(gitlab.mr)` for merge requests; `service(github)` and `service(github.pr)`.

| Key | Type | Default |
| --- | --- | --- |
| `every` | `duration` or jitter range | `30s` |
| `max_attempts` | `int` | `1` |

A claimed item's comments are always followed when its plugin can read them: afkd re-reads them every 25-35 s while the run lasts, a fresh draw in that range for each read, and once more after the last agent stops. There is no setting for it.

Hooks such as trello's `on_claim`, `on_done`, `on_park` and `on_fail` are code slots: they hold statements and call the plugin's actions under the name the file imported it as (16.1), and each receives the parameters the manifest declares for it (12.6). `on_park` runs when the run ends parked, waiting on a human reply; like `on_done` and `on_fail` it is post-run.

```
develop :: service(trello) {
  board     TRELLO_BOARD
  api_key   TRELLO_API_KEY
  token     TRELLO_TOKEN
  pick_from "Ready"
  every     1m~3m

  on_claim proc(card) {
    match trello.add_member(card) {
      .ok() => { }
      .err(added) => fail("trello.add_member: #{added.message}")
    }
    match trello.move_to(card, "In Progress", at=Top) {
      .ok() => { }
      .err(moved) => fail("trello.move_to: #{moved.message}")
    }
  }
  on_run proc(run, card) { task(run, card) }
  on_done proc(run, card, outcome) {
    match trello.comment(card, "landed in #{outcome.duration}") {
      .ok() => { }
      .err(err) => fail("trello.comment: #{err.message}")
    }
  }
}

task :: proc(run: afkd.Run, card: trello.Card) {
  io.println("working on #{card.title}")
}
```

Post-run facts reach `on_done`, `on_park` and `on_fail` as the `outcome` parameter (12.6). Cost and turns are read off the agent and its sessions, summed over the run's calls (9.3), not off the outcome.

The item a claiming kind passes is its handle: it reads `item.id`, the plugin's id for it, `item.key`, the key afkd's claim is held under, and the fields its handle type declares, as the plugin sent them when it handed the item over. afkd does not fetch them again for the post-run hooks. Reading a declared field the plugin did not send fails the run: `@afkd/trello sent no title for this card`. `on_done`, `on_park` and `on_fail` run in the finished run's directory, so their `run` is that run. `on_claim` runs before the run exists, so it is passed the item and no run (12.6).

Hook rules:

- **afkd runs the hook, the plugin does each action.** afkd runs a hook's statements in order, like any code slot. Each plugin action call in it (`trello.move_to(...)`) goes to the plugin as its own request over the plugin wire, and runs with the plugin's API and credentials. afkd never retries a hook action: retries belong to the plugin's implementation of that action. The claim stays plugin-owned and is not configurable: taking the lock, releasing it, `max_attempts`, and the held/release retry of the run's final report (ADR-0059). The plugin completes its own claim transition before any hook runs.
- **A failing `on_claim`** releases the claim and fails the run; `on_run` does not start.
- **A failing `on_done`, `on_park` or `on_fail`** is logged and never changes the run's outcome.

## 14. Standard library

The prelude is unqualified and needs no import. Everything else lives in the runtime's own package, `afkd`, or a std package of the `std` collection, the library, imported in each file that uses it (3.4): `afkd` (14.3, 14.4) is `import "afkd"`, `fs` (14.2) `import "std:fs"`, `git` (14.5) `import "std:git"`, `env` (14.6) `import "std:env"`, `time` (14.8) `import "std:time"`, `int`, `float` and `bool` (14.9) `import "std:int"`, `import "std:float"` and `import "std:bool"`, `duration` (reference 14.27) `import "std:duration"`, `json` (14.10) `import "std:json"`, `io` (14.11) `import "std:io"`, `os` (14.12) `import "std:os"`, `re` (14.14) `import "std:re"`, `math` (14.15) `import "std:math"`, `csv` (14.16) `import "std:csv"`, `net` (14.17) `import "std:net"`, `path` (14.18) `import "std:path"`, `str` (14.19) `import "std:str"`, `rnd` (14.20) `import "std:rnd"`, `fn` (14.21) `import "std:fn"`, `list` and `map` (14.22) `import "std:list"` and `import "std:map"`, `result` (14.23) `import "std:result"`, and `test` (reference 14.28), whose `fake_sh`, `fake_http` and `fake_fs` fake a test's commands, network and file system, `import "std:test"`, each under its `as` name when renamed. The reference's §14 marks each function that also runs at load (4.1): the ones that compute from their arguments alone, and `env.get`, `os.platform` and `os.hostname`. The types the signatures name, `afkd.Process_Result`, `afkd.Sandbox`, `afkd.Scope` and the rest, are `import "afkd"`'s. Paths are relative to the current directory: the service's `work_dir`, the worktree inside `with git.worktree(...)`, or the new directory inside `with fs.temp_dir()`.

### 14.1 Prelude

| Signature | Notes |
| --- | --- |
| `sh(cmd: str, ~timeout: duration = 10m, ~detached: bool = false, ~capture: bool = true, ~cwd: str = ".", ~env: map[str, str] = { }) -> result[afkd.Process_Result, afkd.Process_Error]` | a plain function: runs `cmd` with `/bin/sh` in its own process group. `cmd` is a `str`, and goes to `/bin/sh -c` as written: shell syntax (pipes, `&&`, redirects, globs, `$VARS`) works, and `#{}` in it is ordinary interpolation, not quoted; quoted interpolation is what `$` lines are for (7.11), and they take these same options, `$(timeout=1h) cargo test`. `afkd lint` warns at each `#{…}` in `cmd` (`sh-interpolation`, 18.3). A program and its arguments that no shell may read are `exec`'s. `sh([ … ])`, or any `list`, is an error, `sh takes a string`, whose hint writes the same call as `exec([ … ])`. A program that does not exist gives an `.err` whose `code` is `127`, whose `message` is `exit status 127` and whose `stderr` holds the shell's `not found` line. `timeout` bounds the call: on expiry SIGTERM to the group, SIGKILL after 10s, and an `.err` whose `code` is `-1` and whose `message` is `timed out after 10m`. There is no spelling for no limit: a long command writes its bound (`timeout=4h`). `detached=true` returns once spawned and has no timeout, the default included; writing a `timeout` beside it is an error. `capture=false` streams output to the run log only and leaves `stdout`/`stderr` empty; otherwise all output is captured, with no cap. `cwd` resolves against the current directory. `env` overlays the variables already in effect. |
| `exec(argv: list[str], ~timeout: duration = 10m, ~detached: bool = false, ~capture: bool = true, ~cwd: str = ".", ~env: map[str, str] = { }) -> result[afkd.Process_Result, afkd.Process_Error]` | a plain function: runs `argv[0]` with each further item as one argument, and no shell reads any item. afkd hands the items to `/bin/sh -c '"$@"' /bin/sh <item0> <item1> …` only as positional arguments, never joined into the command string, so the shell looks the program up (PATH, builtins and functions) and enters `cwd`: each item arrives as exactly one argument, byte for byte, and a `$`, `*`, `;`, space or `FOO=bar` in one is literal. Items are strings, so a number is written `"#{n}"`. A literal `exec([ ])` is an error, and a list that is empty at run time fails the run. The run tree and the run log show the call as its items, shell-quoted where needed, joined by spaces: `docker stop 'my box'`. `exec("…")` is an error, `exec takes a list[str]`, whose hint writes the same call as `sh("…")`. The named parameters, the result, a missing program's `code=127` and the timeout's ladder are `sh`'s. |
| `sandbox(s: afkd.Sandbox) -> afkd.Scope` | withable; confines the block (10.2). |
| `len(x) -> int` | length of a list, map or string. |
| `float(x: int) -> float` | the nearest double to `x`, which is `x` exactly up to 2^53. |
| `int(x: float) -> int` | drops the fraction, rounding toward zero; fails the run when the result is outside the 64-bit integer range. |
| `fail(reason: str = "failed") -> !` | ends the run with a fault carrying `reason` (7.10). It never returns, so it fits wherever a value is expected. |
| `inspect(x: T, ~want: str? = nil)` | in a test, fails it unless `x` written as source, on one line, is `want`; with no `want` it fails, and `afkd test --update` writes the missing or changed `want` into the file (3.8). Statement only, and only a test may call it. |

In signatures throughout this section, `~` marks a named-only parameter (8.1).

`afkd lint` reports an `sh` or `exec` command that duplicates a std function (`sh-duplicates-std`): a string with no shell features (`$`, `*`, `?`, `|`, `&&`, `||`, `;`, `<`, `>`, backticks), or a list whose leading items are literal strings, that starts with a command `git.fetch`, `git.is_merged`, `fs.remove_file`, `fs.make_dir` or `fs.remove_dir` covers. `sh("git fetch origin master")` and `exec([ "git", "fetch", "origin", "master" ])` warn; `sh("rm -f $AFKD_SCRATCH_DIR/*.ok")` does not. The warning names the call, `this exec command duplicates git.fetch`, and an `exec` one's hint is `call git.fetch(…) instead`, since `exec` runs no shell either.

### 14.2 `fs`

| Signature | Notes |
| --- | --- |
| `fs.read_file(path: str) -> result[str, fs.Error]` | reads a text file at run time: `.ok` of its text, or `.err` of an `fs.Error` whose `message` is the reason it could not be read (`no such file`, `permission denied`, `is a directory`, `not UTF-8 text`) and whose `path` is `path`. Read it with `match` or `??` (7.9). The old `prompt_file` |
| `fs.write_file(path: str, text: str) -> result[nil, fs.Error]` | writes `text` to `path` as UTF-8 at run time, creating the file or replacing its whole content. afkd writes a temporary file beside it and renames it over, so a reader never sees half a file and a failed write leaves the old content. It never creates a missing parent: write `fs.make_dir(dir, parents=true)` first. The error's `message` is the reason (`no such directory`, `permission denied`, `is a directory`, else the host's text) and its `path` is `path`. A failure does not fail the run by itself (7.9) |
| `fs.is_file(path: str) -> bool` | a regular file exists |
| `fs.is_dir(path: str) -> bool` | a directory exists |
| `fs.exists(path: str) -> bool` | anything exists at the path |
| `fs.make_dir(path: str, ~parents: bool = false) -> result[nil, fs.Error]` | `parents=true` is `mkdir -p`; the old `create_dir` |
| `fs.remove_file(path: str, ~force: bool = false) -> result[nil, fs.Error]` | deletes a file; a missing file fails unless `force`; the old `delete_file` |
| `fs.remove_dir(path: str, ~recursive: bool = false, ~force: bool = false) -> result[nil, fs.Error]` | `recursive=true` removes a tree; the old `delete_dir` |
| `fs.list_dir(path: str) -> result[list[str], fs.Error]` | the names in the directory, sorted; or why it could not be read |
| `fs.glob(pattern: str) -> result[list[str], fs.Error]` | the paths `pattern`'s `*`, `?` and `**` match, sorted; or why the pattern is wrong |
| `fs.copy(from: str, to: str) -> result[nil, fs.Error]` | copies a file, or a directory whole, to `to` |
| `fs.move(from: str, to: str) -> result[nil, fs.Error]` | moves a file or a directory to `to` |
| `fs.append_file(path: str, text: str) -> result[nil, fs.Error]` | adds `text` at the file's end, creating a missing file |
| `fs.stat(path: str) -> result[fs.Stat, fs.Error]` | the entry's size, modified and changed times and kind; or why it could not be read |
| `fs.sha256(path: str) -> result[str, fs.Error]` | the SHA-256 of the file's bytes, read in pieces; or why it could not be read (14.13) |
| `fs.symlink(target: str, link: str) -> result[nil, fs.Error]` | makes `link` a symbolic link to `target`, replacing a link already there |
| `fs.temp_dir() -> afkd.Scope` | a withable: runs its block in a new directory, removed after it (15.2) |
| `fs.lock(path: str) -> afkd.Scope` | a withable: holds an exclusive lock on the file `path` for its block (15.2) |

`fs.read` is an error, `std namespace fs has no member "read"`, whose hint writes `fs.read_file`.

The predicates return `bool`, not an error: they cannot fail, only answer. Alone as a statement, their answer is never used, which is a warning (7.9). `fs.write_file`, `fs.make_dir`, `fs.remove_file`, `fs.remove_dir`, `fs.copy`, `fs.move`, `fs.append_file` and `fs.symlink` return a `result[nil, fs.Error]`: `.ok()` when they worked, and otherwise `.err` of an `fs.Error` (5.4).

- **`list_dir`** gives every name in the directory but `.` and `..`, a hidden one too, sorted byte-wise. Its error's `message` is `no such directory`, `not a directory`, `permission denied`, `a name in it is not UTF-8`, or the host's text.
- **`glob`** splits its pattern on `/`, empty names dropped. `*` matches any run of characters within one name and `?` one character; `**`, a whole name, matches zero or more directories, and every entry beneath when it is the last name. None of the three matches a name that starts with `.` unless the pattern's name does too, so `**` never walks into `.git`. `**` never enters a symlinked directory, so it cannot loop; a `*` or a literal name follows one. There is no escape and no `[…]`. A path is the pattern's literal names as written and the matched names, joined by `/`, relative for a relative pattern and absolute for an absolute one, sorted byte-wise without repeats. A pattern that matches nothing gives `.ok([ ])`; a directory it cannot read, and a name that is not UTF-8, are skipped, as a shell skips them. The error, whose `path` is the pattern, is only `the pattern is empty` or `** must be a whole name between separators, as in "docs/**/*.md"`.
- **`copy`** copies a file, a link given as `from` followed, with its permission bits, replacing a file at `to`. A directory is copied whole to a `to` that must not exist: links inside stay links, and fifos, sockets and devices are skipped. `to` is always the destination itself, never a directory to copy into. A failed directory copy leaves what it copied.
- **`move`** renames, a link as the link; across devices it copies, then removes the source once the copy landed. A file at `to` is replaced, a directory never; a move onto a hard link of the source changes nothing, as `rename` does.
- **Their errors.** A copy's or move's `path` is the side that failed: `no such file` on `from`; `no such directory` for `to`'s missing parent, `already exists` for a directory onto anything, `is a directory` for a file onto a directory, `cannot copy a directory into itself` or `cannot move a directory into itself`, and `from and to are the same file` for a copy onto itself, through a link or a hard link, which never truncates it, on `to`; else `permission denied` or the host's text.
- **`append_file`** creates a missing file, as `>>` does, and never its parent; its errors are `write_file`'s.
- **`stat`** reads the entry itself, a link not followed: `size` in bytes, `modified` a `time.Time` in whole seconds, `changed`, a `time.Time` in whole seconds of when the entry itself last changed, its ctime, the link's own for a link, so a file copied with its times kept or unpacked from an archive shows when it arrived, and at most one of `is_file`, `is_dir` and `is_link` true, none for a fifo, socket or device. An `fs.Stat` neither compares nor interpolates. A failed `stat` is an `.err`: there is no entry to describe, and an empty `fs.Stat` would read as a zero-byte entry of no kind. The error is `read_file`'s, `no such file` among them.
- **`symlink`** writes `target` as given, so a relative one is relative to the link's directory, as with `ln -s`. A link already at `link` is replaced in one rename, `ln -sfn`; any other entry there is `already exists`, the error's `path` being `link`.
- **A step of its own.** `copy`, `move`, `append_file` and `symlink` are steps of the run's tree (19.8), each labelled with its verb and its paths as given, `copy <from> <to>`, `append_file <path>`, closed failed when the call gives an `.err`. `list_dir`, `glob`, `stat` and `sha256` open none.
- `read_file`, `list_dir`, `glob`, `stat` and `sha256` return a result (5.4), read with `match` or `??` (7.9).

```
notes := ""
match fs.read_file("#{run.scratch_dir}/notes.md") {
  Ok(text) => notes = text
  Err(err) => notes = "no notes: #{err.message}"
}

match fs.read_file("#{PROMPTS}/40-commit.md") {
  Ok(prompt) => {
    match ask builder(prompt) {
      Ok(_) => { }
      Err(e) => fail("builder: #{e.message}")
    }
  }
  Err(read_err) => fail("cannot read #{read_err.path}: #{read_err.message}")
}

text := fs.read_file(optional_path) ?? ""   // ignore a failure on purpose: text is ""
_ = fs.read_file(optional_path)             // read and drop the result
```

```
import "std:fs"

save :: proc(dir: str, notes: str) {
  match fs.write_file("#{dir}/notes.md", notes) {
    Ok() => { }
    Err(err) => fail("could not save notes: #{err.message}")
  }

  _ = fs.write_file("#{dir}/plan.md", notes)   // best effort: a failure is dropped
}
```

### 14.3 `afkd`: services

`afkd` holds everything that acts on the running daemon: its services here, the daemon itself and its queue lanes in 14.4.

| Signature | Completes when |
| --- | --- |
| `afkd.start(s: str, ~wait: bool? = nil, ~timeout: duration = 10m, ~daemon: afkd.Daemon? = nil) -> result[nil, afkd.Daemon_Error]` | started |
| `afkd.stop(s: str, ~wait: bool? = nil, ~timeout: duration = 10m, ~daemon: afkd.Daemon? = nil) -> result[nil, afkd.Daemon_Error]` | stopped: drained and `on_stop` done |
| `afkd.restart(s: str, ~wait: bool? = nil, ~timeout: duration = 10m, ~daemon: afkd.Daemon? = nil) -> result[nil, afkd.Daemon_Error]` | started again |
| `afkd.run(s: str, ~wait: bool? = nil, ~timeout: duration = 10m, ~daemon: afkd.Daemon? = nil) -> result[nil, afkd.Daemon_Error]` | the run is delivered (not finished) |

- `s` is the service's name as a string, its identity (`develop`, `lunchbox.develop`, `develop.1`, `"develop.#{i}"` for a computed copy), or `self`. A named service addresses it and every live copy; `self` never fans out. A literal in a daemon config's code is checked at load against the config's services, with the unknown name's did-you-mean (18.1); a computed one is judged when the call runs, and one the daemon has no service by is a no-op returning `.ok()`, as a copy index past the last is. The declared service written by its name, `afkd.stop(develop)`, is an error whose hint writes `afkd.stop("develop")`, and `develop[i]` one whose hint writes `"develop.#{i}"`.
- `wait` is `nil` unless written, and `nil`, written or left out, is the automatic choice: wait on another service, and not on `self`, the running service named explicitly, or its family base. `wait=true` and `wait=false` say so outright; `wait=true` on the running service is an error.
- `timeout` bounds a wait and nothing else, 10m unless written: the action is sent first, and only the waiting is bounded. When the bound runs out the call returns `.err` of an `afkd.Daemon_Error` whose `message` is `timed out after 10m` (or the written bound) and whose `service` is `s`; the action still goes ahead. A call that does not wait never uses it, and a written `timeout` on one (`self`, `wait=false`, or `wait=nil` on the running service) is an error. There is no wait without a limit: a long drain writes its bound, `afkd.stop("develop", timeout=2h)`.
- Actions on `self` are deferred until the current body returns. `afkd.start(self)` is an error.
- `daemon` is the daemon the call reaches, from `afkd.connect` (14.4); `nil`, written or left out, is the local one. With a daemon the call sends what `afkd @host <verb>` sends, over TCP with the same waits, `timeout` and results, its name is judged by that daemon and never the running service, and `self`, a service of this daemon, is an error.
- Each returns `.ok()` when it completed, or was deferred, and `.err` of an `afkd.Daemon_Error` naming `s` in its `service` when a wait timed out (5.4), or when a quitting daemon refused to start work in a service it has stopped or is stopping (12.3). A call that reaches a daemon over its endpoint also returns one, its `message` starting `afkd.<call>: ` and naming the endpoint, when the daemon is unreachable, refuses the password or asks for one the call has none for, has no service by the name, or does not answer.

### 14.4 `afkd`: reload, quit and queue capacity

| Signature | Notes |
| --- | --- |
| `afkd.reload(~daemon: afkd.Daemon? = nil) -> result[nil, afkd.Daemon_Error]` | re-read and reconcile config in place, applied between runs; during a quit nothing is queued and it returns `.err` of an `afkd.Daemon_Error` (12.3); the old `afkd_reload` |
| `afkd.quit(~daemon: afkd.Daemon? = nil) -> result[nil, afkd.Daemon_Error]` | quit afkd, slowest services first (12.3), and exit 0 for the process manager to relaunch; during a quit it changes nothing; the old `afkd_quit` |
| `afkd.is_stopping() -> bool` | whether a stop, a restart or a quit is draining the run (12.3, 19.7); not at load |
| `afkd.get_capacity(q: str, ~daemon: afkd.Daemon? = nil) -> result[int, afkd.Daemon_Error]` | the lane's capacity as it is now; or an `afkd.Daemon_Error` when it cannot be read |
| `afkd.set_capacity(q: str, capacity: int, ~daemon: afkd.Daemon? = nil) -> result[nil, afkd.Daemon_Error]` | set a lane's capacity, 0 to 32, in memory; the old `afkd_queue` |
| `afkd.reset_capacity(q: str, ~daemon: afkd.Daemon? = nil) -> result[nil, afkd.Daemon_Error]` | restore the lane's declared capacity |
| `afkd.connect(endpoint: str, ~password: str? = nil) -> afkd.Daemon` | names the daemon at `endpoint`, which each call made with it dials |

`q` is the lane's name as a string, checked at load as a service's is (14.3) and matched case aside, as `afkd queue` matches one. In a script (3.7), every call that takes a `daemon` and is given none asks the local daemon. `daemon` is as for a service (14.3).

- `afkd.is_stopping()` reads the drain of the run it is called in, the one that wakes its `time.sleep`s (14.8): `false` until a stop, a restart or a quit drains the run, `true` from then on (12.3, 19.7). A quit drains band by band, so a run reads `true` once the quit's band reaches its own service. It is `true` wherever a drain wakes a sleep: in the run's code and the procs it calls, in a `parallel` branch and an agent's tool, in `on_start` when a stop lands during it, and in `on_stop` after a stop, a restart or a quit. A tracker's hooks run to completion under a stop of their own (12.3), so a hook reads `false`, and so does an `on_stop` no stop caused. A cancel (`afkd stop --abandon`, a failing `parallel` sibling) reads `true` too, for the rest of the statement it lands in, since the run ends at its next one. It reads the run, not a daemon, so it takes no `daemon`. In a script (3.7) nothing drains the run and Ctrl-C cancels it, so it is `false` until the run ends at its next statement. It is not at load (5.2): no run exists there, so a constant, a setting or a default that calls it, directly or through a proc, is a load error.
- `afkd.connect` names a daemon as the CLI's `@host[:port]` target does: `host[:port]`, the port 8788 unless written, an IPv6 literal in brackets when it carries a port, or a DNS name. It dials nothing and never fails; each call made with it dials, so a host that is down, a refused password or an endpoint that is not a `host[:port]` is that call's error, and a literal endpoint that is not one is a load error.
- `password` is the only one the call dials with: a `nil` `password` dials with none, in a script and in a service's code alike. A gated daemon's call with no password gives an `.err` that says to write one, never a prompt.
- An `afkd.Daemon` is a handle, as a session is (5.9, 9.5): copies name one daemon, `==` is true when two were named alike, it does not interpolate, and its password shows in no message, trace or log.

### 14.5 `git`

| Signature | Notes |
| --- | --- |
| `git.fetch(remote: str, ref: str, ~repo: str? = nil) -> result[afkd.Process_Result, afkd.Process_Error]` | `git fetch <remote> <ref>` |
| `git.is_merged(commit: str, ~into: str, ~repo: str? = nil) -> result[bool, git.Error]` | whether `commit` is reachable from `into` (`git merge-base --is-ancestor`): `.ok(true)` when it is, `.ok(false)` when not. When git cannot answer (not a repo, an unknown ref, git missing or killed), an `.err` of a `git.Error` whose `message` is the exit status and git's stderr. Read it with `match` or `??` (7.9) |
| `git.worktree(rev: str, ~repo: str? = nil) -> afkd.Scope` | withable; throwaway worktree cut from `rev`, current directory inside it, torn down after (15). The old `in_worktree`. Branch name `afkd/run/<identity>/<token>`, unchanged. |
| `git.rev_parse(rev: str, ~repo: str? = nil) -> result[str, git.Error]` | the full hash of the object `rev` names (`git rev-parse --verify`), no peeling: `v1.0^{commit}` for an annotated tag's commit |
| `git.current_branch(~repo: str? = nil) -> result[str?, git.Error]` | the branch `HEAD` is on, without `refs/heads/` (`git symbolic-ref HEAD`); `.ok(nil)` on a detached head |
| `git.is_clean(~repo: str? = nil) -> result[bool, git.Error]` | `true` when `git status --porcelain` lists nothing: nothing staged, unstaged or untracked; ignored files do not count |
| `git.changed_files(from: str, ~to := "HEAD", ~repo: str? = nil) -> result[list[str], git.Error]` | the paths that differ between the commits `from` and `to` (`git diff --name-only`), relative to the repository's top |
| `git.checkout(rev: str, ~repo: str? = nil) -> result[nil, git.Error]` | a branch, or a detached head at any other revision |
| `git.reset(rev: str, ~hard := false, ~repo: str? = nil) -> result[nil, git.Error]` | git's mixed reset; `hard=true` adds `--hard` |
| `git.rebase(onto: str, ~repo: str? = nil) -> result[nil, git.Error]` | a rebase that stops is aborted before the call returns |
| `git.add(paths: list[str], ~repo: str? = nil) -> result[nil, git.Error]` | `git add -- <paths>`; an empty list stages nothing |
| `git.commit(message: str, ~repo: str? = nil) -> result[nil, git.Error]` | `git commit -m <message>`; nothing staged is an error |
| `git.push(remote: str, ref: str, ~force := false, ~repo: str? = nil) -> result[nil, git.Error]` | `ref` is one word, a refspec such as `"HEAD:refs/heads/main"` included; `force=true` adds `--force` |
| `git.clone(url: str, dir: str) -> result[nil, git.Error]` | `dir` relative to the current directory |

Every call but `git.worktree` runs one git command through `/bin/sh` in the current directory, or in the checkout `repo` names, as `sh` does with its defaults: captured, under the 10m timeout (14.1), as one node of the run tree (19.8). Everything else is a `$ git …` line, and one that needs longer than 10m writes its bound, `$(timeout=1h) git clone …` (7.11).

- **`repo`.** Every call but `git.clone` takes the checkout it acts on: `nil`, the default, is the current directory's, and a relative path is resolved against the current directory. A call given one runs `git -C <repo>`, so a `repo` that is no checkout is git's own failure: `.err` of a `git.Error` (`exit status 128: fatal: not a git repository …`, or `cannot change to '<repo>'` for a missing directory), `git.fetch`'s as an `afkd.Process_Error`, and for `with git.worktree` a run failure at the `with`. `with git.worktree(rev, repo=dir)` cuts its worktree under `dir`'s `.afkd/worktrees/` and tears it and its branch down there, leaving the current directory's repository as it is, so one of another repository may stand inside a `with git.worktree` of the run's own, each cut and removed in its own repository.
- **Arguments.** Each argument is one word. Every call but `git.fetch` and `git.is_merged` puts a revision, ref, remote or url after `--end-of-options`, and a path after `--`, so a value that starts with `-` never reaches git as a flag.
- **Reads.** `git.is_merged`, `git.rev_parse`, `git.current_branch`, `git.is_clean` and `git.changed_files` return a result of their value and a `git.Error`, as `fs.read_file` does (7.9). `.ok(nil)` from `git.current_branch` is absence, a detached head, not a failure (5.7).
- **`changed_files` is two-dot.** It compares the two commits, as `git diff A B` does, not `to` against where it forked from `from`. With `--no-renames` a rename lists its old path and its new one. git writes one path a line, with `core.quotePath` off so unicode stays as it is, and C-quotes a name that holds a `"`, a `\` or a control character; the call undoes that quoting, so every name comes back as git stores it.
- **Writes.** `git.checkout`, `git.reset`, `git.rebase`, `git.add`, `git.commit`, `git.push` and `git.clone` return `.ok()` when git exits 0 and `.err` of a `git.Error` when it does not.
- **A `git.Error`'s `message`** is the exit status, the signal or the timeout, then git's stderr, or its stdout when stderr is empty, trimmed, and the bare end when git wrote nothing: `exit status 128: fatal: Not a valid object name nope`, `exit status 1: On branch main` and the rest of git's status, which ends `nothing to commit, working tree clean`.
- **A stopped rebase is aborted**, so the branch and the working tree are as the call found them and no rebase is left in progress for the next call to trip on. Only a rebase the call started is aborted: one already in progress, from a `$ git rebase` that stopped or a run killed mid-rebase, is left as it is, conflicts resolved in it included, and git's refusal to start another is the call's `git.Error`. A job that resolves conflicts runs `$ git rebase` itself.

```
import "std:fs"
import "std:git"
import "std:int"
import "std:io"

main :: proc() {
  mut on := ""
  match git.current_branch() {
    Ok(branch) => on = branch ?? fail("HEAD is detached: check out a branch first")
    Err(err) => fail(err.message)
  }
  match git.rebase("origin/main") {
    Ok() => { }
    Err(stopped) => fail("the rebase onto origin/main stopped, and was aborted: #{stopped.message}")
  }
  match fs.write_file("ノート/changelog — 日本.md", "# #{on}\n") {
    Ok() => { }
    Err(wrote) => fail(wrote.message)
  }
  if ok(git.is_clean()) ?? false { return }
  match git.add([ "ノート" ]) {
    Ok() => { }
    Err(staged) => fail(staged.message)
  }
  match git.commit("docs: the changelog of #{on} ✓") {
    Ok() => { }
    Err(done) => fail(done.message)
  }
  files := ok(git.changed_files("HEAD~1")) ?? [ ]
  match git.push("origin", "HEAD:refs/heads/#{on}") {
    Ok() => { }
    Err(pushed) => fail("the push was refused: #{pushed.message}")
  }
  sha := ok(git.rev_parse("HEAD")) ?? "HEAD"
  io.println("pushed #{sha}, #{int.to_str(len(files))} files changed")
}
```

### 14.6 `env`

| Function | Type | Resolved |
| --- | --- | --- |
| `env.get(name: str) -> str?` | `str?` | when evaluated, like any expression; unset is `nil` (5.7), empty is `""` |
| `env.vars(vars: map[str, str]) -> afkd.Scope` | withable | overlays variables for commands and agents in the block; the old `in_env` |

```
import "std:env"

HOME :: env.get("HOME") ?? "/root"        // a constant, evaluated once
TOKEN :: env.get("GH_TOKEN")              // a str? constant

notify :: proc(repo: str) {
  hook := env.get("HOOK_#{repo}")
  if hook == nil { return }
  $ curl -fsS #{hook}
}
```

`env.get` is the one read. In a constant, a setting or a parameter default it is evaluated at load, as they are (19.1); in code, when the line runs. A config that needs a variable gives it a default with `??`, checks it for `nil`, or requires it, as a secret is: `env.get("NAME") ?? fail("NAME is unset")` fails the load when it is unset (4.1). A `str?` where a `str` is needed is the error whose hint offers `?? …`.

`env.get` reads the daemon's process environment only. It never sees a service's `env` map or an `env.vars` overlay: those exist for child processes, which read them as `$NAME`.

A package file reads `env` through `import "std:env"`. A plugin's config file (16.4), the settings-only file, takes no imports, and reads `env.get(…)` without one.

`env["NAME"]` and `env.NAME` are errors whose hint writes `env.get("NAME")`.

### 14.7 Run data

There is no `run` namespace and no ambient run. Run data arrives as the `run: afkd.Run` parameter of run slots (`run.id`, the run's directory name under `runs/<identity>/` that `afkd runs` lists, `run.scratch_dir`, `run.machine`, the machine's name in its organization or its hostname, `run.service`, the `<identity>`, and `run.instance`, the copy's index), and post-run facts as `outcome: afkd.Outcome` (12.6); procs receive them as ordinary arguments. The child environment still carries `$AFKD_SCRATCH_DIR`, `$AFKD_INSTANCE` and `$AFKD_INSTANCE_COUNT`, unchanged.

### 14.8 `time`

| Signature | Notes |
| --- | --- |
| `time.sleep(d: duration)` | waits. Statement only. Stopping the service or draining the daemon wakes it at once, and that is not a fault (12.3); `afkd.is_stopping()` then reads `true` (14.4). The old `sleep` |
| `time.now() -> time.Time` | reads the clock |
| `time.since(t: time.Time) -> duration` | how long ago `t` was read, rounded half up to the millisecond; never negative |
| `time.to_unix(t: time.Time) -> int` | the whole seconds from 1970-01-01T00:00:00 UTC to `t` |
| `time.from_unix(seconds: int) -> time.Time` | the time `seconds` whole seconds from 1970-01-01T00:00:00 UTC |
| `time.today() -> time.Time` | the first second of today's date in the daemon's zone, its midnight |
| `time.add(t: time.Time, d: duration) -> time.Time` | `t` moved by `d`, back when `d` is negative |
| `time.weekday(t: time.Time) -> time.Weekday` | `t`'s day of the week in the daemon's zone, `Mon` to `Sun`, the enum a `daily` or `hourly` service's `day` takes (13.2) |
| `time.format(t: time.Time, layout: str) -> str` | `t` written by the strftime `layout` in the daemon's zone; cannot fail |
| `time.parse(text: str, layout: str) -> result[time.Time, time.Error]` | the time `text`, trimmed, names when read by the strftime `layout`; or the reason it names none |

```
import "afkd"
import "std:fs"
import "std:time"

wait_for :: proc(path: str, tries := 10) -> bool {
  for _ in 0..<tries {
    if afkd.is_stopping() { break }
    if fs.is_file(path) { return true }
    time.sleep(30s)
  }
  false
}
```

`sleep` is not a prelude function: a bare `sleep(…)` is an error whose hint writes the call as `time.sleep(…)`, and adds the import when the file lacks it (22.14).

- A `time.Time` is a moment, an opaque std type as `int.Error` is one: it has no literal and no fields, and it is a parameter, return value, struct field, list or map item, `T?` or local like any value (5.10). It does not add or subtract: `time.add` moves it, and `time.since` is how far apart two moments are.
- A time holds a wall-clock reading in whole seconds and, as Go's `time.Time` does, a monotonic one when `time.now` read it or `time.add` moved such a time; `time.from_unix`, `time.today` and `time.parse` make a time without one. Two times that both hold one compare by it under `==`, `!=`, `<`, `<=`, `>` and `>=` (6.3), so a change to the system clock during a run moves neither, and two readings are `==` only when they are the same reading. Any other two compare by their wall seconds. `time.since` of a time without a monotonic reading is the whole seconds from it to the wall clock's now. `time.to_unix`, `time.format`, `time.weekday` and interpolation use the wall one.
- `time.Weekday` is an enum of plain members (5.2), `Mon` to `Sun`, Monday first as ISO 8601 counts: `Sat` where its type is known and `time.Weekday.Sat` elsewhere, compared with `==` and `!=`, not ordered, and interpolated as its name, so the weekend is `day == Sat || day == Sun` and `time.format(t, "%u")` gives the number, Monday 1.
- `#{t}` writes it as RFC 3339 in the daemon's local time zone with whole seconds, `2026-10-09T15:16:00+02:00`, and `+00:00` in UTC (2.6).
- The zone of `time.format`, `time.today`, `time.weekday`, and of `time.parse` when the text gives none, is the daemon's local zone, which `TZ` sets.
- `time.add` moves the wall reading by `d`'s whole seconds rounded down, and a monotonic one by `d` exactly. A day is `24h` elapsed, so across a change of offset it is not the next midnight.
- `time.today` is the first second of today's date: its midnight, or the first second after a change of offset that skips midnight.
- A layout is strftime's, `%Y-%m-%d %H:%M`, the full set that of the Rust crate `jiff`; `%c`, `%x`, `%X` and `%r` are the POSIX locale's. A `%` that names no conversion is written as it is, so `time.format` cannot fail.
- `time.parse` reads the whole of `text`, the whitespace around it trimmed, against `layout`, which must give a date. A time of day left out is midnight, and fractions of a second are dropped. The text's place in time is its `%s` or offset, else its `%Q` zone, else the daemon's zone, where a skipped local time moves on by the gap and a repeated one is the earlier. Its error is a `time.Error` (5.4), whose `message` is `cannot read "<text>" as "<layout>": <reason>`, the reason `jiff`'s own, held in the call's `.err`.
- A time's seconds lie in -377705023201 to 253402207200, about the years -9999 to 9999. `time.from_unix` outside them fails the run, and so does `time.add` moving a time out of them, as an int overflow does (7.9).
- Only `time.parse` can return an error. The calls work the same in services, procs and scripts, and open no step in the run's tree.
- The durations `time.since` gives take the arithmetic and comparisons of every duration: `time.since(start) > 30m`, `30m - time.since(start)`.
- `time.now` and `time.since` are Odin's names. `time.to_unix` is Odin's `time_to_unix` without the repeated `time`, and `time.from_unix` builds a `Time` from seconds, as Odin's `time.unix(sec, nsec)` does; there is no `time.unix` (22.33). The layouts are strftime's, not Go's reference date (22.47).

A service that stops its loop when its time is spent, or when a stop drains its run:

```
import "afkd"
import "std:time"
import "svc:manual"
import "ai:claude"

NEXT_ROW_PROMPT :: "Research the next row of the catalogue, or answer done when every row is done."

researcher :: agent(claude)

catalogue :: service(manual) {
  // Run every slot on the host, with no jail.
  jail unconfined

  on_run proc(_run) {
    start := time.now()
    for _ in 0..<50 {
      if afkd.is_stopping() || time.since(start) > 30m { break }
      match ask researcher(NEXT_ROW_PROMPT) {
        Ok(said) => {
          if said == "done" { break }
        }
        Err(e) => fail("researcher: #{e.message}")
      }
    }
  }
}
```

A release script that stamps its build with the date and reads its last commit's:

```
import "std:env"
import "std:int"
import "std:time"

main :: proc() {
  now := time.now()
  day := time.weekday(now)
  if day == Sat || day == Sun {
    $ echo no releases at the weekend — 週末 ✓
    return
  }
  stamp := time.format(now, "%y%m%d_%H%M")
  $ mkdir -p builds/#{stamp}
  last := $ git log -1 --format=%cd --date=format:%Y-%m-%dT%H:%M:%S%z
  date := match last {
    Ok(out) => out.stdout
    Err(e) => fail("git log: #{e.message}")
  }
  match time.parse(date, "%Y-%m-%dT%H:%M:%S%z") {
    Ok(committed) => {
      if time.since(committed) > 168h {
        $ echo the last commit is from #{time.format(committed, "%A %-d %B")}
      }
    }
    Err(err) => fail(err.message)
  }
  epoch := ok(int.from_str(env.get("SOURCE_DATE_EPOCH") ?? "0")) ?? 0
  $ echo sources dated #{time.format(time.from_unix(epoch), "%F")}
  next := time.add(time.today(), 24h)
  $ echo next build on #{time.format(next, "%A %F")}
}
```

### 14.9 `int`, `float` and `bool`

| Signature | Notes |
| --- | --- |
| `int.from_str(s: str) -> result[int, int.Error]` | `s` as an `int`; or the reason it is not one |
| `int.to_str(n: int) -> str` | `n` as text, the text `#{n}` gives |
| `float.from_str(s: str) -> result[float, float.Error]` | `s` as a `float`; or the reason it is not one |
| `float.to_str(x: float) -> str` | `x` as text, the text `#{x}` gives |

- `import "std:int"` binds `int`, and `import "std:float"` binds `float`, beside the type and the prelude's conversion of that name (22.70). Where a type is written, `int` is the type (5.1). In code a bare `int(x)` is the prelude's conversion, imported or not, and `int.<name>` is the package: its functions, and `int.Error`. Imported `as whole`, the package is `whole.from_str`. Without the import, `int.from_str(s)` is 3.4's missing-import error, `int is not imported in this file`, and `int(x)` still converts. `import "std:int" as int` renames nothing, an error, and no other import may bind `int` or `float`, which stay reserved (2.5). The same holds of `float`.
- Leading and trailing whitespace is trimmed first, so the output of a `$` command parses with its trailing newline. After that the whole string must be the number: `"42abc"`, `"4 2"` and `""` are not.
- A number is decimal, in ASCII digits, with an optional leading `+` or `-` glued to it. `_` may stand between two digits, as in a literal (2.6): `1_000` parses, `_1`, `1_` and `1__0` do not.
- `int.from_str` reads digits only. It takes `-9223372036854775808`, which no literal spells.
- `float.from_str` reads only real numbers: digits with an optional `.` and fraction, and an optional exponent `e` or `E` with its own sign: `1.5`, `.5`, `1.`, `42`, `1e3`, `-2.5e-3`. A digit stands on at least one side of the `.`. `nan`, `inf`, `infinity` and hex, in any case and with any sign, are not numbers; a value too small to hold is `.ok(0.0)`.
- The error is an `int.Error` or a `float.Error` (5.4), whose `message` is the bare reason: `not a number` for text that is not one, `out of range` for an int outside the 64-bit range or a float too large for a double (`1e309`). It is the call's `.err`.
- Every `from_str` returns a result (5.4), here and in any std package that gets one, never a `T?` and never a value beside an error. It is read with `match` or `??` (7.9): `int.from_str(s) ?? 0` is the number, or `0` when it is not one. `n: int = int.from_str(s)` is the ordinary type error, `n, err := int.from_str(s)` 6.6's destructured-result error, whose hint writes the `match`, and `int.from_str(s) == nil` an error, since a result never compares.
- `to_str` cannot fail, so it returns no error: `int.to_str(n)` is the text `"#{n}"` gives, and `float.to_str(x)` the text `"#{x}"` gives.
- `int.to_str` and `float.to_str` are also values, of type `proc(n: int) -> str` and `proc(x: float) -> str` (8.1), so `apply(counts, int.to_str)` passes one where such a proc is wanted, and a local or a struct field may hold one. A call through it is a call of `to_str` and opens no node in the run tree. It is not known at load: `F :: int.to_str` is 4.1's error, `a constant must be known at load: int.to_str is not`. Every other std function, `int.from_str` among them, is only called, and read without a call is the error `int.from_str is a function`.
- `std:strconv` is no package (22.70). `import "std:strconv"`, and `import "core:strconv"`, are a load error at the whole import, `unknown std package "std:strconv"` and `unknown collection "core"`, whose hint writes the imports of the parses the calls the file reads off it mean, joined with `; ` (`write import "std:int"; import "std:float"`), or `write import "std:int" or import "std:float"` when it reads none. The import binds its name to nothing, so nothing else read off it is reported. `strconv.parse_int(…)` and `strconv.parse_float(…)`, read off that name or off `strconv` where nothing binds it, are errors, `unknown name "strconv"`, whose hints write `int.from_str(…)` and `float.from_str(…)`.

```
import "ai:claude"
import "std:float"
import "std:int"

budget :: proc(input: str, judge: claude.Agent) -> int, float {
  ratio := ok(float.from_str(ok(ask judge("a ratio from 0 to 1?")) ?? "")) ?? 0.5

  n := ok(int.from_str(input)) ?? 0                // 0 when it does not parse

  match int.from_str(input) {
    Ok(_) => return n, ratio
    Err(bad) => fail("not a number: #{input}: #{bad.message}")
  }
}
```

`bool` has a package of the same shape, and a lenient read of a flag beside it.

| Signature | Notes |
| --- | --- |
| `bool.from_str(s: str) -> result[bool, bool.Error]` | `s` as a `bool`; or the reason it is not one |
| `bool.to_str(b: bool) -> str` | `b` as text, the text `#{b}` gives |
| `bool.parse_str(s: str) -> bool?` | `s` read as a flag, such as `yes` or `OFF`; `nil` when it is not one |

- `import "std:bool"` binds `bool` beside the type (22.72), as `import "std:str"` binds `str`. Where a type is written, `bool` is the type (5.1), imported or not; `bool.<name>` in code is the package: its functions, and `bool.Error`. Imported `as flag`, the package is `flag.from_str`, and `bool` is still the type. Without the import, `bool.from_str(s)` is 3.4's missing-import error, `bool is not imported in this file`. `bool` is not reserved (2.5): in a file that imports `std:bool`, a local or a parameter named `bool` shadows the package in its scope (3.5), where `bool.from_str` reads the local and `bool` where a type is written stays the type, and a local definition of that name is `"bool" is already declared` (4.4), as for `str`; `import "std:bool" as flag` keeps both names.
- `bool.from_str` reads the literals. Whitespace is trimmed first, as for `int.from_str`, and then the whole string is `true` or `false`, spelled as the literals are (2.6). Any other text is the call's `.err`, a `bool.Error` (5.4) whose `message` is `not a bool`: `"True"`, `"TRUE"`, `"1"`, `"0"`, `"yes"` and `""` among them. It returns a result, as every `from_str` does, so `b: bool = bool.from_str(s)` is the ordinary type error and `b, err := bool.from_str(s)` 6.6's destructured-result error.
- `bool.parse_str` reads a flag as people write one. Whitespace is trimmed first, and then the whole string is one of `true`, `t`, `yes`, `y`, `on` and `1`, which are `true`, or `false`, `f`, `no`, `n`, `off` and `0`, which are `false`, in any ASCII case: `"True"`, `"tRue"`, `" ON\n"` and `"No"` all read. Any other text is `nil`: `""`, `"2"`, `"01"`, `"enabled"`, `"yes please"` and full-width `"ｔｒｕｅ"`.
- `bool.parse_str` returns a `bool?`, not a result, since a text that holds no flag has no reason worth giving. It is read with `??` (6.4), `bool.parse_str(s) ?? false`, or compared with `nil` (5.7); `match bool.parse_str(s) { … }` is the error `cannot match a bool?` (7.12).
- `bool.to_str(b)` is the text `"#{b}"` gives, `true` or `false`, and it is a value of type `proc(b: bool) -> str` (8.1), as `int.to_str` is one. `bool.from_str` and `bool.parse_str` are only called.

```
import "std:bool"
import "std:env"

dry_run :: proc() -> bool {
  match bool.from_str(env.get("DRY_RUN") ?? "false") {
    Ok(v) => v
    Err(e) => fail("DRY_RUN: #{e.message}")
  }
}

verbose :: proc() -> bool {
  bool.parse_str(env.get("VERBOSE") ?? "") ?? false
}
```

### 14.10 `json`

| Signature | Notes |
| --- | --- |
| `json.decode[T](text: str) -> result[T, json.Error]` | the whole of `text` as a value of type `T`; or where it falls short of `T` |
| `json.encode(value, ~indent := false) -> str` | the JSON text of `value`, with no whitespace, or with `indent` two spaces per level and one member or item per line |

- **The text** is one JSON value (RFC 8259) with only whitespace around it. Each call parses it again, so nothing is kept between calls. Text that is not JSON is the error `invalid JSON: <why> at line <l> column <c>`, the column counting bytes, such as `invalid JSON: expected value at line 3 column 8`: a byte order mark, a trailing comma and a second value are not JSON. Where an object repeats a key, the last one wins.
- **Limits.** Text longer than 16 MiB (16 777 216 bytes) is the error `the text is <n> bytes, over the 16 MiB limit`, and nesting deeper than 128 arrays and objects open at once is `invalid JSON: nested deeper than 128 levels at line <l> column <c>`, at the 129th `[` or `{`. Neither is ever a crash.
- **`json.decode[T](text)`** reads the whole text as a value of `T`. `T` goes in brackets before the parentheses, as `ask coder[Verdict](…)` writes its reply type (9.3), since a type is not a value and has no place among a call's arguments; the call takes one argument, the text. `T` is written as a parameter's type is: `Row`, `list[Row]`, `map[str, int]`, `list[Row?]`, `shared.Repo`. It is the only call that takes a type, and `afkd fmt` keeps it as written. Inside the brackets a word is a type whatever local, parameter or proc of that name is in scope, so `json.decode[list[str]](raw)` decodes a `list[str]` beside a local named `list`, and a name that is no type is the error a parameter typed with it gives, `unknown type "n"`. Brackets that spell no type, `json.decode[1](text)`, are the load error `the brackets after json.decode hold the type it reads`, whose hint is `write a type, as in json.decode[list[Row]](text)`. Without brackets, `T` is read from the annotated local the value goes to, through `??` (7.2): in `rows: list[Row] = json.decode(raw) ?? [ ]` the call reads the local's type exactly, a `list[Row]`, and so does every operand of a `??` chain but the last, however it is parenthesized, so `row: Row? = json.decode(raw) ?? nil` reads a `Row?`. Nothing else gives `T`: a call without brackets anywhere else, `rows := json.decode(raw) ?? [ ]`, `r: result[Row, json.Error] = json.decode(raw)` with no `??`, an assignment to a local already declared, a return or an argument, is the load error `json.decode has no type to read the text as`, at the callee, whose hint names both ways, `write it in brackets, json.decode[list[Row]](text), or give the local it goes to a type: rows: list[Row] = json.decode(text) ?? [ ]`; a local's type that is no JSON data is the error the brackets give, at the callee. Each message names the callee as the file writes it, `j.decode` under `as`.
- **`T` is JSON data**, exactly the set a typed reply takes (9.3): `str`, `int`, `float`, `bool`, an enum, a struct, or a `list`, `map` or `T?` of them, nested to any depth, recursive structs included. Anything else is a load error worded as the reply's, `json.decode reads JSON data, not a duration` or `json.decode reads JSON data, and Row.when is a duration`, with the reply's hint.- `json.decode` returns a result (5.4), read with `match` or `??` (7.9). A destructuring of it is 6.6's destructured-result error, whose hint writes the `match`, and `json.decode[T](t) == nil` is an error, since a result never compares.
- **Decoding is the typed reply's walk** without its `value` wrapper: all or nothing, an extra key on a struct is an error, a missing or `null` field of a `T?` is `nil`, an unknown enum member is an error, as a map's key too when the map is keyed by an enum (`["nope"] is "nope", not one of "staging", "production"`), a member that carries values is the object a typed reply gives it (9.3), its inner paths written `failed.1`, and the limits above hold. An `int` takes a number written as an integer, with no fraction or exponent, that fits in 64 bits: `1.5`, `1.0`, `1e2` and `1e300` are errors that show the number, `seats is 1e+300, not an int`, and `-0` reads as `0`, and so does `-0.0`, which the parser cannot tell from it. A `float` takes any number, rounded to the nearest `float`. A root `null` gives `.ok(nil)` when `T` is optional, and the `.ok` stays `T?`, never `T??`; for any other `T` it is an `.err`.
- **On failure** the call gives `.err` of a `json.Error`, whose `path` is where the value fell short, and its `message` the reply's misfit text without its lead: `[1].reason is missing, not a string`, `[0].size is not a field of Row`, `invalid JSON: EOF while parsing a value at line 1 column 5`. The `path` joins the keys from the root with `.` and writes an array's item as `[n]`. A map's key, and any key that is empty or holds `.`, `[`, `]`, `"` or `\`, is written in brackets and quotes, `["key"]`, with `\"` and `\\` its only escapes. The root and the text itself are `""`. So a `path` reads `[1].reason`, `items[0].id`, `[0]["日本"]` for a map's key, or `["a.b"]`. A call records no trace node.
- **`json.encode(value)`** writes a value as JSON text. `value` is JSON data, the set `json.decode` reads (9.3); anything else is a load error at the value worded as the reply's, `json.encode writes JSON data, not a duration` or `json.encode writes JSON data, and Row.when is a duration`, with the reply's hint, and a `fail(…)` there is `fail never returns, so it has no value to bind`. It cannot fail, so it returns one `str` and no error (7.9).
- **The text** is the value's shape: a struct is an object of its fields in declaration order, a field holding `nil` written `null` and never left out; a map is an object with its keys in byte-wise order, as `map.keys` gives them; an enum is its member's name as a string, and a member that carries values an object of its one key, `{"running":2}`, or `{"failed":{"0":"red","1":101}}` for several; `nil` is `null`; an `int` is written whole; a `float` is written in the shortest form that reads back as the same double, always with a fraction or an exponent (`690.0`, `-0.0`, `1e+21`). A string is escaped as RFC 8259 requires and no further: `\"`, `\\`, `\b`, `\f`, `\n`, `\r`, `\t`, and `\u00XX` in lower-case hex for any other control character. `/`, DEL and every character past ASCII stay as UTF-8.
- **`indent`** is a named-only `bool`, `false` by default, which writes no whitespace at all. `indent=true` writes two spaces per level, one member or item per line, and `": "` after a key; an empty list or object stays `[]` or `{}`. Neither ends with a newline.
- **The round trip holds:** for every JSON data type `T` and value `v` of it, `json.decode[T](json.encode(v))` is `v`, floats bit for bit. A call records no trace node.

```
import "afkd"
import "std:env"
import "std:json"
import "svc:manual"
import "ai:claude"

BASE :: "https://catalog.example.com/api/rows"

Row :: struct { id: str, key: str? }

Page :: struct { items: list[Row], total: int? }

researcher :: agent(claude)

catalog :: service(manual) {
  // Run every slot on the host, with no jail.
  jail unconfined

  on_run proc(_run) {
    key := env.get("CATALOG_KEY") ?? fail("CATALOG_KEY is unset")
    auth := "Authorization: Bearer #{key}"
    url := "#{BASE}?missing=true&limit=50"
    page_ran := $ curl -fsS -H #{auth} #{url}
    page := match page_ran {
      Ok(p) => p
      Err(e) => fail("catalog: #{e.message}")
    }
    match json.decode[Page](page.stdout) {
      Ok(found) => {
        for row in found.items {
          if afkd.is_stopping() { break }
          match ask researcher("Fill catalog row #{row.id}.") {
            Ok(_) => { }
            Err(e) => fail("researcher: #{e.message}")
          }
        }
      }
      Err(err) => fail("catalog: #{err.message}")
    }
  }
}
```

### 14.11 `io`

| Signature | Notes |
| --- | --- |
| `io.read_line(prompt: str = "") -> str?` | one line the user typed, or `nil` at end of input |
| `io.print(text: str)` | writes `text` to stdout as it is |
| `io.println(text: str = "")` | writes `text` and a newline to stdout |
| `io.eprintln(text: str = "")` | writes `text` and a newline to stderr |

- **The prompt** is written to stderr as it is, with no newline added, so a script's stdout stays clean when it is piped. `""` writes nothing.
- **The line** is read from stdin, whether it is a terminal or a pipe, so `echo main | afkd do_something.afk` answers it. It is returned without its `\n` or `\r\n`; a `\r` anywhere else is kept. A last line with no newline before the end of input is still a line. Bytes that are not UTF-8 read as U+FFFD.
- **End of input** is `nil`: Ctrl-D at the start of a line, or a pipe that is closed or used up. An empty line is `""`, not `nil`. A read error is the end of input too.
- **Nothing past the line is read.** stdin is read a byte at a time, so a command after the call reads the rest: `$ cat` after one `io.read_line()` prints the lines after the first.
- **A service run has no user.** There is no terminal behind a service, so there `io.read_line` is `nil` at once: it writes no prompt and never reads the daemon's stdin, and the code handles it as the end of input. Whether a proc is reached from a service is known only when it runs, so this is no load error, and like every call it never fails the run by itself (7.9).
- **Interrupting.** Ctrl-C while it waits stops the script as any other interrupt does (3.7): the call is `nil`, and the run stops at the next statement with exit code 130.
- It records no trace node and narrates nothing, so its prompt is never split by a step's line.
- A bare `read_line(…)` is an unknown name whose hint is `did you mean "io.read_line()"?`, written with the file's `as` name for `std:io`.

```
import "std:io"

main :: proc() {
  name := io.read_line("branch to review: ") ?? ""
  if name == "" { fail("no branch given") }
  $ git fetch origin #{name}
}
```

`io.print`, `io.println` and `io.eprintln` write a line to the user without starting a shell, so text that looks like shell syntax is written as it is.

- **One `str` argument.** Formatting is string interpolation (2.6): there is no format string and no variadic call. `io.print` needs its text; `io.println()` alone writes an empty line, as `io.eprintln()` does on stderr.
- **Streams.** `io.print` and `io.println` write to stdout, `io.eprintln` to stderr. Each call is written at once, never buffered, so the lines interleave with a `$` line's output in the order they ran.
- **Where it goes.** In a script it is the terminal (3.7), byte for byte: `io.print("name: ")` leaves the line open. In a service run it goes where a `$` line's output goes, the run's `run.log` and `afkd top`, each line tagged `[io]`, or `[io:err]` from `io.eprintln`, as a command's lines are tagged with its name. There a text is split into its lines, and one with no newline at its end is ended, so it never runs into the next line of the log.
- **A closed stdout ends a script quietly.** When stdout is gone, as a script piped into `head` finds, the print that cannot write ends the script there with exit code 0: nothing is printed, the open `with` scopes tear down, and the scratch dir is removed as after `main` returns. A closed stderr is dropped and the run goes on. A service run never ends this way: its output is a log, and like every call a print never fails the run by itself (7.9).
- They return nothing, so each is a statement: `x := io.println("a")` is an error.
- They record no trace node and narrate nothing.
- `print`, `println` and `eprintln` are not top-level: a bare `println(…)` is an unknown name whose hint is `did you mean "io.println()"?`, written with the file's `as` name for `std:io`.

```
import "std:int"
import "std:io"

main :: proc(args: list[str]) {
  io.println("reviewing #{int.to_str(len(args))} branches")
  for branch in args {
    io.println("- #{branch}")
  }
  io.eprintln("done")
}
```

### 14.12 `os`

| Signature | Notes |
| --- | --- |
| `os.platform() -> str` | the system afkd was built for: `"linux"`, `"macos"` or `"windows"` |
| `os.hostname() -> str` | the machine's name |
| `os.which(name: str) -> str?` | the path of program `name` on `PATH`, or `nil` when it is not there |

- **The platform** is fixed when afkd is built, Rust's `std::env::consts::OS`. On a system other than the three it is that system's own lowercase name, `"freebsd"`.
- **The name** is the one `gethostname(2)` and `uname -n` give. It is not looked up in DNS, so it is not a fully qualified name. Bytes that are not UTF-8 read as U+FFFD.
- **The lookup** takes the directories of `PATH` in order and gives the first `<dir>/<name>` that is a regular file with an execute bit, a symlink followed to check it. The path is the directory and the name joined: it is not made canonical, and a symlink is not resolved. An empty or relative `PATH` entry is skipped, since it would resolve against the daemon's working directory, not the run's.
- `os.which` is `nil` when no directory holds the program, when `name` is `""` or holds a `/`, since it looks up program names on `PATH` only, and when the path it finds is not UTF-8.
- **Which `PATH`.** It is the one a `$` line in the same place searches: the run's environment overlay, a service's `env` setting or an `env.vars` block (14.6), when it sets `PATH`, else the daemon's own. This is unlike `env.get`, which reads the daemon's environment only: `which` answers whether a program is there before a command calls it. It reads the host's files, so inside `with sandbox(…)` a program it finds may still be hidden from a command. Inside a sandbox whose `env` passes no `PATH`, where the config sets none, a `$` line searches only the shell's own default path while `which` still searches the daemon's `PATH`, so there it can name a program a command will not find (10.1).
- None of the three can fail, so none returns an error. They read the host the daemon runs on, the same in services, procs and scripts and inside a sandbox, and they open no step in the run's tree.
- A bare `platform()`, `hostname()` or `which(…)` is an unknown name whose hint writes the call, `did you mean "os.hostname()"?`, with the file's `as` name for `std:os`.

A script that needs `rsync`, then opens its report with the platform's opener:

```
import "std:os"

main :: proc() {
  if os.which("rsync") == nil {
    fail("rsync is not installed on #{os.hostname()}")
  }
  $ rsync -a ./site/ backup:/srv/site/
  mut opener := "xdg-open"
  if os.platform() == "macos" { opener = "open" }
  $ #{opener} "rapport — 日本.html"
}
```

### 14.13 Checksums

`str.sha256(text)` (14.19) and `fs.sha256(path)` (14.2) give SHA-256 checksums, so a job that skips unchanged work needs no `sha256sum`.

- **The digest** is what `sha256sum` prints: 64 lowercase hex digits. `str.sha256` hashes the string's bytes exactly, with nothing added, so `str.sha256("abc")` is `printf %s abc | sha256sum`, not `echo abc | sha256sum`, whose line ends in a newline.
- **The file is read in pieces** and each piece goes through the hash, so a file of any size is never held in memory whole. Its bytes are hashed, not its text, so a binary or non-UTF-8 file is fine: unlike `fs.read_file` there is no `not UTF-8 text` error.
- **The path** is relative to the current directory, as `fs`'s are.
- **The error** of `fs.sha256` is the `fs.Error` every `fs` read gives (5.4): its `message` is the reason the file could not be read (`no such file`, `permission denied`, `is a directory`, else the host's text) and its `path` is the path as the call was given it.
- `str.sha256` cannot fail, so it returns no error. `fs.sha256` returns a result, read with `match` or `??` (7.9). Neither opens a step in the run's tree.
- A bare `sha256(…)` is an unknown name whose hint writes the call, `did you mean "str.sha256()"?`, with the file's `as` name for `std:str`. `fs` holds a `sha256` too, but a bare call reads as a text's digest, so the hint names `str.sha256` alone, whatever the file imports.

A review that skips a diff it has already seen, then fingerprints the archive it ships:

```
import "std:fs"
import "std:str"

main :: proc() {
  diff := $ git diff origin/master
  text := match diff {
    Ok(out) => out.stdout
    Err(e) => fail("git diff: #{e.message}")
  }
  key := str.sha256(text)
  seen := ok(fs.read_file(".reviewed")) ?? ""
  if key == seen { return }
  match fs.sha256("dist/site — 日本.tar") {
    Ok(archive) => $ echo reviewing #{key} for #{archive}
    Err(err) => fail("cannot hash #{err.path}: #{err.message}")
  }
  _ = fs.write_file(".reviewed", key)
}
```

### 14.14 `re`

| Signature | Notes |
| --- | --- |
| `re.match(s: str, ~pattern: str) -> result[bool, re.Error]` | whether `pattern` matches anywhere in `s`; or the reason the pattern is invalid |
| `re.find_all(s: str, ~pattern: str) -> result[list[str], re.Error]` | every match in `s`, or its first group's text when the pattern has a group; or the reason the pattern is invalid |
| `re.replace(s: str, ~pattern: str, ~replacement: str) -> result[str, re.Error]` | `s` with every match replaced, `$1` naming a group; or the reason the pattern is invalid |

- **The syntax** is that of Rust's `regex` crate, and it is Unicode-aware: `.`, `\w` and `\d` take any Unicode character, letter or digit, `[0-9]` takes the ASCII digits only, and `(?i)`, `(?m)`, `(?s)` and `(?x)` set flags. A `"…"` string writes a backslash as `\\` (2.6), so the pattern `\d+` is written `"\\d+"`.
- **Linear time.** A match takes time linear in the length of `s`, whatever the pattern, so no pattern can hang a run. The syntax has no backreferences and no look-around, which only a backtracking engine runs, so a pattern with one is invalid.
- **A search.** `re.match` is `true` when the pattern matches anywhere in `s`. `^` and `$` anchor it to the start and the end of `s`, or of each line under `(?m)`.
- **Matches** are found from left to right and never overlap. `re.find_all` gives each whole match, or, when the pattern has a capturing group, each match's group 1, `""` in a match the group took no part in. `(?:…)` groups without capturing. An empty match counts only where no other match covers it: `re.find_all("baaac", pattern="a*")` is `["", "aaa", ""]`.
- **Replacement.** `re.replace` replaces every match. In `replacement`, `$1` and `${1}` write group 1's text, `$name` and `${name}` that of the group `(?P<name>…)` names, and `$$` a `$`. A group that does not exist, or took no part, writes nothing. The name after `$` is read as far as it goes, so `$1a` names a group `1a`: write `${1}a`. Nothing else in `replacement` is special.
- **A pattern written as a literal is checked at load**: a string literal with no interpolation, in parentheses or not. An invalid one is a load error at the literal (18.2), with the message the call would give and a hint that fits the syntax error: `escape a character the pattern reads as syntax to match it as itself: "\\(" matches (` for a character read as syntax, such as an unclosed group, and a fix of its own for an unknown flag (`the flags are i, m, s, x, R, U and u: "(?i)" ignores case`), a group name with a character a name cannot hold (`a group name is a letter or _, then any letters, digits, _, ., [ and ]: "(?P<x1>a)"`), a name two groups share (`give each group a name of its own: "(?P<n>a)(?P<m>b)"`), a count range written high to low (`write the smaller count first: "x{1,2}"`) and an unknown escape (`write a backslash as "\\\\" to match it, or use an escape the syntax knows, such as "\\d" for a digit`). Any other syntax error has no hint, its message naming the fault. A pattern made at run time, from a constant, a local, an interpolation or a `+`, is checked when the call runs, and an invalid one is the call's error.
- **The error** is a `re.Error` (5.4), whose `message` is `invalid pattern "<pattern>" at character <n>: <what>`, `<n>` counting characters from 1 in the pattern as shown, where a line break or a tab is written `\n` or `\t`, or `the pattern compiles past the 10 MiB size limit` for a pattern such as `\w{1000}{1000}`, whose compiled form outgrows 10 MiB. It is the call's `.err`.
- Each call returns a result (5.4), read with `match` or `??` (7.9). A destructuring of it is 6.6's destructured-result error, whose hint writes the `match`, and `re.match(s, pattern=p) == nil` an error, since a result never compares.
- A pattern is compiled on every call, and nothing is kept between calls. A call opens no step in the run's tree.
- A bare `match(…)`, `find_all(…)` or `replace(…)` is an unknown name whose hint writes the call, `did you mean "re.find_all()"?`, with the file's `as` name for `std:re`. `replace` is `str`'s too, so a bare `replace(…)` names the one the file imports, and both, `"re.replace()" or "str.replace()"`, where it imports neither.

A script that lists the issues its commits name, says whether one is a breaking change, and tidies its first subject:

```
import "std:re"

main :: proc() {
  log := $ git log --format=%s origin/main..HEAD
  subjects := match log {
    Ok(out) => out.stdout
    Err(e) => fail("git log: #{e.message}")
  }
  match re.find_all(subjects, pattern="(?i)\\bproj-(\\d+)\\b") {
    Ok(ids) => {
      for id in ids {
        $ echo closes PROJ-#{id}
      }
    }
    Err(err) => fail(err.message)
  }
  if ok(re.match(subjects, pattern="(?m)^\\w+(\\([^)]*\\))?!:")) ?? false {
    $ echo a breaking change — 日本 ✓
  }
  title := ok(re.replace(subjects, pattern="^(\\w+)\\(([^)]*)\\): ", replacement="$2: ")) ?? ""
  $ echo #{title}
}
```

### 14.15 `math`

| Signature | Notes |
| --- | --- |
| `math.round(x: float, ~places := 0) -> float` | `x` rounded half away from zero to `places` decimals |
| `math.floor(x: float) -> float` | the greatest whole number not above `x` |
| `math.ceil(x: float) -> float` | the least whole number not below `x` |
| `math.abs(x) -> int or float` | `x` without its sign: an `int` for an `int`, a `float` for a `float` |
| `math.pow(x: float, y: float) -> float` | `x` to the power `y` |
| `math.min(xs) -> int or float` | the least item of a `list[int]` or a `list[float]` |
| `math.max(xs) -> int or float` | the greatest item of a `list[int]` or a `list[float]` |
| `math.sum(xs) -> int or float` | the items added from left to right; `0` or `0.0` for an empty list |

- **Types.** `round`, `floor`, `ceil` and `pow` take and give floats; an int argument is `expected float, found int`, as nothing converts implicitly (6.2), and `int(math.floor(x))` gives an int. `abs`'s result is of its argument's type, and `min`'s, `max`'s and `sum`'s of their list's item type: `math.abs(-3)` is an `int`, `math.sum(costs)` of a `list[float]` a `float`.
- **Rounding** is half away from zero, on the decimal the float is written as (2.6), not on the double just below it: `math.round(2.675, places=2)` is `2.68`, `math.round(-2.5)` is `-3.0`. A float that shows no more than `places` decimals is returned as it is.
- **No negative zero.** `round`, `floor` and `ceil` give `0.0` where the result is zero: `math.ceil(-0.5)` is `0.0`.
- **Sums** add from left to right with `+` (6.2): `math.sum([ 0.1, 0.2 ])` is `0.30000000000000004`, so money is best kept as whole öre in an `int`, and rounded only to show it. A partial sum past the range fails, even where a later item would bring it back.
- **Ties.** `min` and `max` give the first of equal items.
- **Faults.** No math function returns an error; each of these fails the run (7.9), its message naming the function: `math.min: the list is empty` and the same for `max`; `math.sum: integer overflow` and `math.sum: float overflow`, `+`'s own; `math.abs: integer overflow`, for the least int; `math.pow: float overflow` for an infinite result, `math.pow: division by zero` for a zero `x` with a negative `y`, and `math.pow: <x> to the power <y> is not a real number` for a negative `x` with a fractional `y`; and `math.round: places cannot be negative, found <n>`. A result too small for a float is `0.0`, not a fault.
- A call opens no step in the run's tree.
- A bare `round(…)` or `sum(…)` is an unknown name whose hint writes the call, `did you mean "math.round()"?`, with the file's `as` name for `std:math`.

A script that totals what its runs cost in öre, shows it in kronor, and sizes a page count:

```
import "std:float"
import "std:int"
import "std:math"

main :: proc() {
  oere := [ 1250, 87, 3, 4999 ]
  total := math.sum(oere)
  kronor := math.round(float(total) / 100.0, places=2)
  $ echo spent #{float.to_str(kronor)} kr — 日本 ✓, the dearest run #{int.to_str(math.max(oere))} öre
  ratios := [ 0.25, 1.5, 0.75 ]
  $ echo spread #{float.to_str(math.max(ratios) - math.min(ratios))}, drift #{float.to_str(math.abs(-0.125))}
  $ echo grows to #{float.to_str(math.pow(1.05, 10.0))}, pages #{int.to_str(int(math.ceil(float(total) / 50.0)))}
}
```

### 14.16 `csv`

| Signature | Notes |
| --- | --- |
| `csv.decode(text: str, ~sep := ",") -> result[list[map[str, str]], csv.Error]` | each row after the header as a map from the header's names to its fields; or where the text is not CSV |
| `csv.decode_rows(text: str, ~sep := ",") -> result[list[list[str]], csv.Error]` | every row as its fields, the first row included; or where the text is not CSV |
| `csv.encode(rows: list[list[str]], ~sep := ",") -> str` | the rows as CSV text, each ending in `\n`, a field quoted where it holds the separator, a `"`, a `\r` or a `\n` |

- **RFC 4180.** A field is quoted or not. A quoted field may hold the separator, a line break and `""` for each `"`, and its text is kept as written, a `\r\n` inside it included. A row ends at `\n` or `\r\n`; a lone `\r` is data. A final line break adds no row. Spaces are data, so ` "a"` is an unquoted field with a stray `"`. A leading UTF-8 byte order mark is dropped. Every field is a `str`: `int.from_str` reads a number out of one (14.9).
- **Rows.** `csv.decode` reads the first row as the header and maps each later row's fields to its names; `csv.decode_rows` gives every row, the header too. They are two functions, since a call's result type never depends on an argument's value. `""` decodes to `.ok([])`, and so does a header alone in `csv.decode`. A line with nothing on it is a row of one empty field, so in a file of several columns it is the field-count error, and no row drops out unseen.
- **The error** is a `csv.Error` (5.4) whose `line` and `column` are ints from 1, where the fault starts: `line` counts the text's lines, a break inside quotes included, and `column` counts characters on that line. Its `message` says where and what: `line 3, column 7: a quoted field is not closed`, at the opening quote; `line 2, column 3: a stray " in an unquoted field; quote the whole field and write "" for each "`; `line 2, column 4: a stray " in a quoted field; write "" for a " inside it`, for a quote followed by anything but the separator, a line break or the end; `line 4, column 1: the row has 2 fields, where the first row has 3`; and, in `csv.decode` only, `line 1, column 5: header field 2 is empty` and `line 1, column 9: header field 3 repeats "id" from line 1, column 1`. A text over 16 MiB is refused before it is read, as json's is (14.10), with `the text is <n> bytes, over the 16 MiB limit` at line 1, column 1. The first fault in the text is the one reported, as the call's `.err`.
- **Writing.** `csv.encode` joins the rows with `\n` and ends the text with one. It quotes a field that holds the separator, a `"`, a `\r` or a `\n`, doubling each `"` inside it, and the text's first field when it starts with a byte order mark, which a reader would drop. `csv.encode` cannot fail, so it returns no error. `csv.decode_rows(csv.encode(rows))` gives `rows` back for every `rows` `csv.decode_rows` can return: one or more rows of the same number of fields. A row of no fields is written as an empty line, which reads back as one empty field.
- **The separator** is one character other than `"`, `\r` and `\n`: `","` by default, and `";"`, `"\t"` or `"日"` as well. Written as a literal (a string literal with no interpolation, in parentheses or not), an invalid one is a load error at the literal (18.2), `invalid separator ";;": the separator is one character other than a quote or a line break`. Made at run time, from a constant, a local or an interpolation, an invalid one fails the run (7.9), the message naming the function: `csv.decode: invalid separator ";;": …`, and the same for `decode_rows` and `encode`.
- Each decoder returns a result (5.4), read with `match` or `??` (7.9). A destructuring of it is 6.6's destructured-result error, whose hint writes the `match`, and `csv.decode(text) == nil` an error, since a result never compares.
- A call opens no step in the run's tree.
- A bare `decode(…)`, `decode_rows(…)` or `encode(…)` is an unknown name whose hint writes the call, `did you mean "csv.decode()"?`, with the file's `as` name for `std:csv`.

A script that totals a price list exported with `;`, leaves out the items a header-less list names, and prints a report:

```
import "std:csv"
import "std:fs"
import "std:int"
import "std:io"
import "std:list"

main :: proc() {
  text := ok(fs.read_file("priser — 日本.csv")) ?? fail("cannot read priser — 日本.csv")
  mut prices: list[map[str, str]] = [ ]
  match csv.decode(text, sep=";") {
    Ok(rows) => prices = rows
    Err(bad) => fail("priser — 日本.csv: #{bad.message}")
  }
  gone := ok(csv.decode_rows(ok(fs.read_file("utgått.csv")) ?? "")) ?? [ ]
  skip := list.map(gone, proc(row) { row[0] ?? "" })
  mut report := [ [ "vara", "öre" ] ]
  mut total := 0
  for row in prices {
    name := row["vara"] ?? ""
    match int.from_str(row["öre"] ?? "") {
      Ok(oere) => {
        if !list.contains(skip, name) {
          total = total + oere
          list.push(mut report, [ name, int.to_str(oere) ])
        }
      }
      Err(nan) => fail("#{name}: #{nan.message}")
    }
  }
  list.push(mut report, [ "totalt", int.to_str(total) ])
  io.print(csv.encode(report))
}
```

### 14.17 `net`

| Signature | Notes |
| --- | --- |
| `net.http_get(url: str, ~headers: map[str, str] = { }, ~timeout := 30s) -> result[net.Http_Response, net.Http_Error]` | the response to a `GET` of `url`; or why no answer came |
| `net.http_post(url: str, body: str, ~headers: map[str, str] = { }, ~timeout := 30s) -> result[net.Http_Response, net.Http_Error]` | the response to a `POST` of `body` to `url`, sent as JSON when it parses as JSON; or why no answer came |
| `net.http_request(method: str, url: str, ~body := "", ~headers: map[str, str] = { }, ~timeout := 30s) -> result[net.Http_Response, net.Http_Error]` | the response to a request of any `method` to `url`; or why no answer came |

- **The response.** A `net.Http_Response` has `status: int`, `headers: map[str, str]` and `body: str`; it neither compares nor interpolates. A status of 400 or more is an `.ok` response: the `net.Http_Error` (5.4), whose one field is `message`, is only for a request that got no answer, the call's `.err`, which holds no response.
- **The request.** The method is upper-cased, so `"patch"` sends `PATCH`, and any method is sent. `net.http_post` always sends its body, `net.http_request` sends `body` unless it is `""`, and `net.http_get` sends none. A body that parses as one JSON value goes out as `content-type: application/json`, any other as `text/plain; charset=utf-8`, unless the call gives a `content-type` header in any case. Headers are sent as given, with `User-Agent: afkd/<version>` unless one is given. The URL's spaces and bytes past ASCII are percent-encoded. The daemon's `*_PROXY` and `NO_PROXY` are honoured.
- **The answer.** Header names are lower-case, a repeated header's values joined with `", "` in arrival order. The body is read as UTF-8, a byte that is not one as U+FFFD. Up to 10 redirects are followed, 301, 302 and 303 as a `GET`; an 11th is an error, and so is a 307 or 308 answering a request with a body. A body over 16 MiB after decompression is an error, as json's text is (14.10). `timeout` bounds the whole call, redirects and body included; `0s` gets no answer, and a negative one fails the run (7.9), `net.http_get's timeout cannot be negative`.
- **The sandbox's network holds** (10.2). The request is afkd's own, sent from the daemon, so the call checks the URL's host and port against the network lists of the sandboxes it runs in, and each redirect before it follows it. Where every list names them, or outside any sandbox, it sends; anywhere else it sends nothing, and its error names the sandbox whose list does not: `not sent: sandbox "offline" does not list api.example.com:443`. The loopback, as `localhost`, `127.0.0.1` or `[::1]`, is named only by a `localhost` entry. The URL is checked first, so a refusal wins over every other error.
- **The errors** are those, `no answer within 30s` with the call's timeout, `more than 10 redirects`, `redirect failed`, `the response body is over the 16 MiB limit`, `connection refused`, `host not found`, `invalid url "<url>": <why>`, `invalid header name "<name>"`, `invalid value for header "<name>"`, `invalid method "<method>"`, and the client's own words for any other failure.
- **A step of its own.** Each call is a step of the run's tree (19.8), labelled `<METHOD> <host>`, the URL's authority without its path, query or password, and relabelled with the status when an answer comes: `GET api.acme.example 200`. A call with no answer is a failed step.
- Each call returns a result (5.4), read with `match` or `??` (7.9). A destructuring of it is 6.6's destructured-result error, whose hint writes the `match`, and `net.http_get(url) == nil` an error, since a result never compares.
- A bare `http_get(…)`, `http_post(…)` or `http_request(…)` is an unknown name whose hint writes the call, `did you mean "net.http_post()"?`, with the file's `as` name for `std:net`.

A script that lists a ticket API's open tickets and comments on one with the count:

```
import "std:env"
import "std:int"
import "std:io"
import "std:json"
import "std:net"

API :: "https://api.acme.example"

Ticket :: struct { id: int, title: str }

Ticket_Page :: struct { items: list[Ticket] }

main :: proc() {
  token := env.get("ACME_TOKEN") ?? fail("ACME_TOKEN is unset")
  auth := { authorization: "Bearer #{token}", accept: "application/json" }
  mut tickets: list[Ticket] = [ ]
  match net.http_get("#{API}/v1/tickets?state=open", headers=auth) {
    Ok(found) => {
      if found.status != 200 { fail("acme answered #{int.to_str(found.status)}: #{found.body}") }
      page := ok(json.decode[Ticket_Page](found.body)) ?? fail("acme sent no tickets")
      tickets = page.items
    }
    Err(err) => fail("acme: #{err.message}")
  }
  for ticket in tickets { io.print("· #{ticket.title}") }
  note := "{\"body\": \"#{int.to_str(len(tickets))} öppna ärenden — 日本 ✓\"}"
  match net.http_post("#{API}/v1/tickets/1/comments", note, headers=auth) {
    Ok(posted) => {
      if posted.status >= 400 { fail("acme refused the comment: #{int.to_str(posted.status)}") }
    }
    Err(perr) => fail("acme: #{perr.message}")
  }
  comment := "#{API}/v1/comments/7"
  match net.http_request("delete", comment, headers=auth, timeout=10s) {
    Ok(_) => io.print("deleted #{comment}")
    Err(gone) => io.print("not deleted: #{gone.message}")
  }
}
```

### 14.18 `path`

| Signature | Notes |
| --- | --- |
| `path.join(parts: list[str]) -> str` | `parts` joined by one separator each, empty parts dropped and no separator doubled where two parts meet |
| `path.base(p: str) -> str` | the last name in `p`, trailing separators ignored |
| `path.dir(p: str) -> str` | `p` without its last name; `"."` when it has no directory |
| `path.ext(p: str) -> str` | the last name's extension from its last `.`, or `""` |
| `path.abs(p: str) -> str` | `p` joined onto the current directory, or `p` when it is absolute |
| `path.home() -> str?` | the daemon's home directory; `nil` when it is unset or empty |

- **Text only.** Every call but `home` reads its text alone: none touches the filesystem, resolves a symlink, or resolves `.` or `..`, and a path need not exist. A separator is `/`, and `\` too on Windows, and `join` writes the platform's own, `/` or `\`. Names are UTF-8 and keep every character.
- **`join`** takes its parts as one list, since a call has no variadics (8.1). It drops empty parts, and where two parts meet, the separators that end the first and start the second become one: `path.join([ "/srv/", "/site" ])` is `"/srv/site"`, `path.join([ "a", "/", "b" ])` is `"a/b"`. The first part's leading separators, the last part's trailing ones and a doubled separator inside a part stay as written. `path.join([])` is `""`.
- **`base` and `dir`** split a path at its last name, trailing separators ignored: `path.base("/a/b/")` is `"b"` and `path.dir("/a/b/")` is `"/a"`. A path with no separator has `dir` `"."`, `path.dir("b")`; a root is its own `dir` and `base`, `path.dir("/")` is `"/"`; and `path.base("")` is `""`.
- **`ext`** is the base name's text from its last `.`, unless that `.` starts the name: `path.ext("a.tar.gz")` is `".gz"`, and `path.ext("a")`, `path.ext(".bashrc")` and `path.ext("..")` are `""`.
- **`abs`** joins `p` onto the current directory (19.3), as `join` does: the service's `work_dir`, the worktree inside `with git.worktree(…)`, or afkd's own working directory when the service sets none, made absolute as a `$` line's is. An absolute `p` is returned as written, and `..` is kept.
- **`home`** reads `HOME`, or `USERPROFILE` on Windows, from the daemon's environment, as `env.get` reads it (14.6). It is `nil` when the variable is unset, empty or not UTF-8: absence, as `os.which`'s (14.12).
- None of the six can fail, so none returns an error, and they open no step in the run's tree.
- In a file that imports `std:path`, a local or a parameter named `path` shadows the package in its scope, and `afkd lint` warns where its proc or slot also reads the package (3.5, `shadowed-name`); a definition named `path`, top-level or local, is still an error (3.5, 4.4). `import "std:path" as paths` keeps both names.
- A bare `join(…)`, `base(…)`, `dir(…)`, `ext(…)` or `home()` is an unknown name whose hint writes the call, `did you mean "path.join()"?`, with the file's `as` name for `std:path`. `abs` is `math`'s too, so a bare `abs(…)` names the one the file imports, and both, `"math.abs()" or "path.abs()"`, where it imports neither; `join` is `str`'s too, so a bare `join(…)` does the same, `"path.join()" or "str.join()"`.

A script that files a report under the home directory:

```
import "std:path"

main :: proc() {
  report := path.join([ path.home() ?? "/tmp", "reports", "rapport — 日本.md" ])
  if path.ext(report) != ".md" { fail("#{path.base(report)} is not markdown") }
  $ mkdir -p #{path.dir(report)}
  $ pandoc -o #{report} #{path.abs("notes/今日.md")}
}
```

A deploy script that packs its pages in a scratch directory and keeps the build under a lock, so two runs never write it at once:

```
import "std:fs"
import "std:io"
import "std:path"

main :: proc() {
  site := path.abs("site — 日本")
  with fs.lock("#{site}.lock") {
    mut pages: list[str] = [ ]
    match fs.glob("#{site}/docs/**/*.md") {
      Ok(found) => pages = found
      Err(bad) => fail("#{bad.path}: #{bad.message}")
    }
    with fs.temp_dir() {
      for page in pages {
        match fs.copy(page, path.base(page)) {
          Ok() => { }
          Err(copied) => fail("cannot copy #{copied.path}: #{copied.message}")
        }
      }
      $ tar -czf pages.tgz *.md
      _ = fs.make_dir("#{site}/releases", parents=true)
      match fs.move("pages.tgz", "#{site}/releases/pages.tgz") {
        Ok() => { }
        Err(moved) => fail("cannot keep the build: #{moved.message}")
      }
    }
    match fs.stat("#{site}/releases/pages.tgz") {
      Ok(stat) => io.println("#{stat.size} bytes at #{stat.modified}")
      Err(err) => fail(err.message)
    }
    _ = fs.symlink("releases/pages.tgz", "#{site}/current.tgz")
    names := fs.list_dir("#{site}/releases") ?? [ ]
    _ = fs.append_file("#{site}/deploy.log", "#{len(names)} releases ✓\n")
  }
}
```

### 14.19 `str`

| Signature | Notes |
| --- | --- |
| `str.split(s: str, sep: str) -> list[str]` | `s` cut at every `sep`, which is dropped; its characters when `sep` is `""` |
| `str.join(xs: list[str], sep: str) -> str` | the strings of `xs` with `sep` between each two |
| `str.lines(s: str) -> list[str]` | the lines of `s`, each without its `\n` or `\r\n`; no empty last line after a final line end |
| `str.trim(s: str) -> str` | `s` without the whitespace at either end |
| `str.replace(s: str, old: str, new: str) -> str` | `s` with every `old` replaced by `new`, left to right |
| `str.contains(s: str, sub: str) -> bool` | whether `sub` occurs in `s` |
| `str.starts_with(s: str, prefix: str) -> bool` | whether `s` begins with `prefix` |
| `str.ends_with(s: str, suffix: str) -> bool` | whether `s` ends with `suffix` |
| `str.lower(s: str) -> str` | `s` in lower case, by Unicode's case mapping |
| `str.upper(s: str) -> str` | `s` in upper case, by Unicode's case mapping |
| `str.slice(s: str, from: int, ~to: int? = nil) -> str` | the characters of `s` from `from` up to `to`, clamped to its length |
| `str.sha256(text: str) -> str` | the SHA-256 of `text`'s UTF-8 bytes, as 64 lowercase hex digits (14.13) |

- **Characters.** A string is UTF-8 and every call keeps every character. A character is a Unicode scalar value, the unit `len` counts (6.7). Matching is exact: no case folding and no normalization, so `str.contains("ABC", "b")` is `false` and a precomposed `é` does not match `e` followed by U+0301.
- **`split`** cuts at every `sep`, left to right, without overlap, and gives one more item than `sep` occurs: `str.split("a,b,,c", ",")` is `[ "a", "b", "", "c" ]` and `str.split("", ",")` is `[ "" ]`, so `str.join(str.split(s, sep), sep)` is `s`. An empty `sep` gives the characters, `str.split("日本ü", "")` is `[ "日", "本", "ü" ]`, and `str.split("", "")` is `[ ]`. Runs of spaces are not one separator: `str.split(str.trim(s), " ")` gives an empty item between two spaces.
- **`join`** puts `sep` between each two items and nothing at either end: `str.join([ ], ",")` is `""`, and `str.join([ "a" ], ",")` is `"a"`.
- **`lines`** ends a line at `\n` or `\r\n` and drops it. A lone `\r` is not a line end and stays in its line, and a line end that ends `s` gives no empty last line: `"a\r\nb\n\nc\n"` is `[ "a", "b", "", "c" ]`, `""` is `[ ]` and `"\n"` is `[ "" ]`.
- **`trim`** drops Unicode whitespace from both ends: a space, a tab, `\r`, `\n`, a no-break space and an ideographic space U+3000 go, and a zero-width space U+200B, which is not whitespace, stays.
- **`replace`** replaces every `old`, left to right, without overlap: `str.replace("aaa", "aa", "b")` is `"ba"`. An empty `old` puts `new` before every character and at the end, so `str.replace("abc", "", "-")` is `"-a-b-c-"`.
- **`contains`, `starts_with` and `ends_with`** find an empty `sub`, `prefix` or `suffix` in every string, `""` included.
- **`lower` and `upper`** use Unicode's default case mapping, with no locale's: `str.upper("straße")` is `"STRASSE"`, longer than `s`, `str.lower("ΟΔΟΣ")` is `"οδος"` with a final sigma, and `str.lower("İ")` is `"i̇"`, an `i` and a combining dot.
- **`slice`** takes the characters from index `from` up to but not including `to`, counting characters as `len` does, so `str.slice("日本語テキスト", 1, to=3)` is `"本語"`. A `to` left out, or `nil`, is the end; each index is clamped into `0..len`, and a `to` at or below `from` gives `""`.
- None of the twelve can fail, so none returns an error, and they open no step in the run's tree.
- In a file that imports `std:str`, a local or a parameter named `str` shadows the package in its scope, and `afkd lint` warns where its proc or slot also reads the package (3.5, `shadowed-name`); a definition named `str`, top-level or local, is still an error (3.5, 4.4). `import "std:str" as text` keeps both names.
- A bare `split(…)`, `lines(…)`, `trim(…)`, `starts_with(…)`, `ends_with(…)`, `lower(…)` or `upper(…)` is an unknown name whose hint writes the call, `did you mean "str.split()"?`, with the file's `as` name for `std:str`. `join` is `path`'s too and `replace` is `re`'s, so a bare `join(…)` or `replace(…)` names the one the file imports, and both, `"path.join()" or "str.join()"` and `"re.replace()" or "str.replace()"`, where it imports neither. A bare `contains` or `slice` call names `str` and `list`, both of which hold one (14.22). `list.contains` given a string keeps the list's error, `expected a list, found str`, and its hint writes the `str` call, `did you mean "str.contains()"?`, with the file's `as` name for `std:str`; where the file does not import `std:str`, the hint adds `add import "std:str" at the top of the file`. `sha256` is `fs`'s too, but a bare `sha256(…)` hints `str.sha256()` alone (14.13).

A script that lists its issue branches, without `sed` or `grep`:

```
import "std:str"

main :: proc() {
  branches := ok(sh("git branch --list --no-color")) ?? fail("cannot list the branches")
  for line in str.lines(branches.stdout) {
    branch := str.trim(str.replace(line, "*", ""))
    stale := str.contains(str.lower(branch), "wip") || str.ends_with(branch, "-old")
    if str.starts_with(branch, "afk-") && !stale {
      $ echo #{str.upper(branch)}: #{str.join(str.split(branch, "-"), " ")} — 日本 ✓
    }
  }
}
```

### 14.20 `rnd`

| Signature | Notes |
| --- | --- |
| `rnd.int(from: int, to: int) -> int` | a whole number from `from` up to but not including `to`; a `to` at or below `from` fails the run |
| `rnd.float() -> float` | a number from `0.0` up to but not including `1.0` |
| `rnd.uuid_v4() -> str` | a random version 4 UUID, lowercase and hyphenated |

- **Source.** The three draw from the operating system's secure random source (`getrandom(2)`, `getentropy`, `ProcessPrng`), with no seed, so no two runs draw alike and a UUID is fit for an id nobody may guess.
- **`int`** counts as `list.slice` does, `from` up to but not including `to`, each number as likely, so `rnd.int(1, 7)` is a die's face. A `to` at or below `from` holds no number and fails the run, `rnd.int: to 5 is not above from 5`.
- **`float`** is a multiple of 2^-53 from `0.0` up to but not including `1.0`, each as likely; `1.0` never comes.
- **`uuid_v4`** is RFC 9562's version 4: 122 random bits, version digit `4`, variant digit `8`, `9`, `a` or `b`, as 36 lowercase characters, `9b2c4f1e-3a7d-4c58-8e21-6f0d4b7a1c93`.
- None runs at load (4.1): a random value is only known at run time, so a constant, a setting or a default that calls one is a load error, `rnd.int() cannot run at load: its value is only known at run time`.
- None returns an error and there is no `rnd.Error`; a source that cannot be read fails the run. They open no step in the run's tree.
- In a file that imports `std:rnd`, a local or a parameter named `rnd` shadows the package in its scope, and `afkd lint` warns where its proc or slot also reads the package (3.5, `shadowed-name`); a definition named `rnd`, top-level or local, is still an error (3.5, 4.4). `import "std:rnd" as chance` keeps both names.

```
import "std:int"
import "std:rnd"

main :: proc() {
  id := rnd.uuid_v4()
  wait := rnd.int(5, 30)
  if rnd.float() < 0.1 {
    $ echo sampled #{id} — 日本 ✓
  }
  $ echo #{id}: retry in #{int.to_str(wait)}s
}
```

### 14.21 `fn`

| Signature | Notes |
| --- | --- |
| `fn.compose(f: proc(x: A) -> B, g: proc(y: B) -> C) -> proc(x: A) -> C` | a proc value that runs `f`, then `g` on its result |
| `fn.partial(p, param=value, …) -> proc(…)` | a proc value of proc `p` with each parameter written after it set to a copy of its value (8.6) |

- **Procs as values.** `compose` takes its procs as proc values (8.1), a proc by its name, an `fn.partial` (8.6), a std value such as `int.to_str` (14.9), an `fn.compose` or a value of a proc type. It fits the shape its parameter writes as any proc fits a proc type (8.1): `A` and `B` are the types of `f`'s one parameter and the one value it returns, and `C` the type of the one value `g` returns, which takes what `f` returned. A misfit is a load error naming the function and the parameter, with the type wanted and the one given: `expected proc(y: int) -> int, found proc(s: str) -> int`, whose note says what `g` takes.
- **`partial`** calls nothing: it sets some of a proc's parameters and gives a proc value of the rest, by 8.6, its proc named directly and every other argument setting a parameter by name.
- **`compose`** calls nothing: its value carries its two procs and nothing else, so it is no closure (8.1), and a call through it runs `f`, then `g` on what `f` returned. In the call graph, a call through a value of its type reaches what a call through `f` and through `g` reach (8.2).
- **Failure and steps.** Both run at load (4.1), where neither calls its proc, so a constant may hold `fn.compose(build, ship)` whatever `build` does, and a proc they take there is written in the call, by its name, as an `fn.partial` of one or an `fn.compose` of those. The functions that call a proc on each item, `map`, `filter`, `any`, `all`, `find` and `sort_by`, are `std:list`'s (14.22).
- In a file that imports `std:fn`, a local or a parameter named `fn` shadows the package in its scope, and `afkd lint` warns where its proc or slot also reads the package (3.5, `shadowed-name`); a definition named `fn`, top-level or local, is still an error (3.5, 4.4). `import "std:fn" as each` keeps both names, as `each.compose` and `each.partial`. `fn` before a name at the top level is still the error that says a proc is declared with `::` (18.2). `map`, `filter`, `any`, `all`, `find` and `sort_by` read from `fn` are `std namespace fn has no member "map"`, and so on.

### 14.22 `list`

| Signature | Notes |
| --- | --- |
| `list.push(mut xs: list[T], x: T)` | adds `x` at the end of the caller's `xs`, as a `mut` argument changes it (3.7) |
| `list.concat(a: list[T], b: list[T]) -> list[T]` | a new list of the items of `a`, then those of `b`; both are left as they were |
| `list.contains(xs, x) -> bool` | whether an item of list `xs` equals `x` by `==` (6.3) |
| `list.sort(xs) -> list[T]` | `T` a `str`, `int` or `float`: strings in byte-wise order, numbers from least to greatest, stable |
| `list.reverse(xs) -> list[T]` | the items, last first |
| `list.unique(xs) -> list[T]` | the items without repeats by `==`, the first of each kept in order |
| `list.slice(xs, from: int, ~to: int? = nil) -> list[T]` | the items from `from` up to `to`, each clamped to the length |
| `list.map(xs: list[T], f: proc(x: T) -> U) -> list[U]` | each item of `xs` through `f`, in order |
| `list.filter(xs: list[T], keep: proc(x: T) -> bool) -> list[T]` | the items of `xs` that `keep` returns `true` for, in order |
| `list.any(xs: list[T], test: proc(x: T) -> bool) -> bool` | whether some item of `xs` passes `test`; `false` for an empty list |
| `list.all(xs: list[T], test: proc(x: T) -> bool) -> bool` | whether every item of `xs` passes `test`; `true` for an empty list |
| `list.find(xs: list[T], test: proc(x: T) -> bool) -> T?` | the first item of `xs` that passes `test`, or `nil` |
| `list.sort_by(xs: list[T], key: proc(x: T) -> K) -> list[T]` | the items of `xs` in the order `list.sort` gives their keys, equal keys keeping their order |

`list.contains`, `list.sort`, `list.reverse`, `list.unique`, `list.slice` and the six that call a proc are `std:list`'s, the package named for their type, as `str.split` is `std:str`'s, and run at load (4.1). `str.slice(s: str, from: int, ~to: int? = nil) -> str` is `std:str`'s (14.19). The functions of a map are `std:map`'s:

| Signature | Notes |
| --- | --- |
| `map.keys(m) -> list[K]` | the keys in byte-wise order |
| `map.values(m) -> list[V]` | the values, in the order of their keys |
| `map.has_key(m, key) -> bool` | whether map `m` holds `key`, of its key type |
| `map.delete(mut m: map[K, V], key: K)` | removes a key from the caller's map through a `mut` parameter, as `list.push` changes a list; a missing key is a no-op; a statement only, and it does not run at load |

`map` stays the type's name: in a file that imports `std:map`, `map[str, int]` is the type where a type is written and `map.keys` the package's function. A bare `contains`, `keys`, `has_key` or any other moved name is an unknown name whose hint writes the package's function, with the file's `as` name for it; a bare `delete_key` is an unknown name with no hint, since it is `map.delete(mut m, key)`.

- **`push` changes the caller's variable** as any `mut` argument does (3.7): `xs` is written `mut` and is a local, or a field or an item of one, of any list type, whose item type is the call's `T`. With `map.delete` it is one of the two std parameters that take `mut`, and it is a statement, as `map.delete` is, giving no value. A place that is not there fails the run (7.9): `list.push(mut m[k], x)` on a key `m` lacks, or on an index past the end, and no key is added.
- **`x` and `b` are typed by the list.** `x` is typed as an assignment to the list's item type is (5.6), so a `.member` takes the list's enum, a `str?` does not enter a `list[str]`, and an item of another type is an error naming both types, `expected str, found int`, with the note `parameter x of list.push takes a str`. `b` is typed as `a` is, `expected list[str], found list[int]`. An empty `[ ]` as `xs` takes its item type from `x`, and one on either side of `concat` takes the other side's type.
- **`concat` leaves both lists as they were**, never fails and opens no node. It runs at load (4.1), so a constant may call it, `TRUST :: list.concat(BASE_TRUST, [ "/etc/resolv.conf" ])`. `push` does not, since it changes a variable: a proc called at load that pushes is refused as one that calls `map.delete` is.
- `list` stays the type's name: in a file that imports `std:list`, `list[str]` is the type where a type is written and `list.push` the package's function, as `str` is both (14.19). A bare `push(…)` or `concat(…)` is an unknown name whose hint writes `list.push()` or `list.concat()`, with the file's `as` name for `std:list`.
- `+` joins no lists and `+=` appends to none (6.2, 7.3): `list.push` and `list.concat` are the one way to grow and join a list, and a `+` or a `+=` on one is a load error whose hint writes them (22.138).
- **Procs as values.** `map`, `filter`, `any`, `all`, `find` and `sort_by` take their proc as a proc value (8.1), a proc by its name, an `fn.partial` (8.6), a std value such as `int.to_str` (14.9), an `fn.compose` or a value of a proc type, and call it with positional arguments in the caller's context (8.3), as a call through a value: its node is named after the proc it holds (8.5).
- **What fits.** The proc fits the shape its parameter writes as any proc fits a proc type (8.1): `T` is the item type of `xs`, read off the list, so a `.member` in `[ Stage.Review, Draft ]` takes the list's enum, and `U` and `K` the type of the one value the proc returns. A proc of another parameter type, of a second parameter, defaulted or not, or of a `~` one does not fit, and neither does one that returns nothing, several values or `!` where a letter after the arrow is wanted. A `sort_by` key is a `str`, an `int` or a `float`, which `list.sort` orders. A misfit is a load error naming the function and the parameter, with the type wanted and the one given: `expected proc(x: Card) -> bool, found proc(c: Card) -> str`, or with the open letter, `expected proc(x: Card) -> K, found proc(c: Card) -> bool`, whose note says what `K` may be.
- **Order.** `map`, `filter` and `sort_by` give new lists. `sort_by` calls `key` once per item and orders the items by their keys as `list.sort` orders them, strings byte-wise and numbers least to greatest, keeping the order of items with equal keys. `any`, `all` and `find` stop at the first item that settles them, and never call the proc on the items after it.
- **Failure and steps.** A `fail` in the proc, or a fault, fails the run as at a direct call (7.10). All six run at load (4.1), where each call through the proc pays the load's steps as any call does, and a proc they call there is written in the call, by its name, as an `fn.partial` of one or an `fn.compose` of those, and only computes; a proc value held in a constant, a local or a parameter is a call through a value, which a call at load refuses, and a std value is not known at load.
- A bare `map(…)`, `filter(…)`, `any(…)`, `all(…)`, `find(…)` or `sort_by(…)` is an unknown name whose hint writes `list.map()` and the rest, with the file's `as` name for `std:list`.

```
import "std:int"
import "std:io"
import "std:list"

Card :: struct { title: str, labels: list[str] }

label :: proc(mut card: Card, text: str) {
  list.push(mut card.labels, text)
}

main :: proc() {
  mut problems: list[str] = [ ]
  list.push(mut problems, "subject ends in a full stop")
  list.push(mut problems, "本文 ✓")
  base := [ "docs", "bug" ]
  everything := list.concat(base, problems)
  mut card := Card{ title: "crash on start — 起動", labels: base }
  label(mut card, "urgent")
  for p in everything {
    io.println(p)
  }
  io.println("#{int.to_str(len(card.labels))} labels on #{card.title}")
}
```

```
import "std:io"
import "std:list"

Card :: struct { title: str, labels: list[str], age: int }

is_bug :: proc(c: Card) -> bool { list.contains(c.labels, "bug") }
age :: proc(c: Card) -> int { c.age }
title :: proc(c: Card) -> str { c.title }

bug_titles_by_age :: proc(cards: list[Card]) -> list[str] {
  list.map(list.sort_by(list.filter(cards, is_bug), age), title)
}

main :: proc() {
  cards := [
    Card{ title: "crash on start — 起動", labels: [ "bug" ], age: 9 },
    Card{ title: "dark mode", labels: [ "feature" ], age: 3 },
    Card{ title: "typo in the guide", labels: [ "bug", "docs" ], age: 2 },
  ]
  for t in bug_titles_by_age(cards) {
    io.println(t)
  }
}
```

### 14.23 `result`

| Signature | Notes |
| --- | --- |
| `result.is_ok(r: result[T, E]) -> bool` | whether `r` is an `Ok` |
| `result.is_err(r: result[T, E]) -> bool` | whether `r` is an `Err` |

- **Any `T` and `E`.** `r` is a `result` of any value and error type, a call's or a local's: `result.is_err(int.from_str(s))`, `result.is_ok(fs.write_file(path, text))`. Anything else is an error, `expected a result, found int`, and a `result[T, E]?` is read with `??` or tested against `nil` first.
- **Both never fail, change nothing and open no node.** They run at load (4.1), so a constant may call them, `GOOD :: result.is_ok(int.from_str("443"))`. They are calls and not proc values (8.1).
- `result` stays the type's name: in a file that imports `std:result`, `result[int, str]` is the type where a type is written and `result.is_ok` the package's function, as `list` is both (14.22).
- Without the import a call is the error every std package gives, `result is not imported in this file`, with the hint `add import "std:result"`.
- A local or a parameter named `result` shadows the package in its scope in a file that imports it, and `afkd lint` warns where its proc also reads the package (3.5, `shadowed-name`); `import "std:result" as results` keeps both names. In a file without the import a local named `result` is free.

```
import "std:fs"
import "std:int"
import "std:io"
import "std:result"

main :: proc(args: list[str]) {
  for a in args {
    if result.is_err(int.from_str(a)) {
      io.eprintln("not a number: #{a}")
    }
  }
  written := fs.write_file("notes — 日本.md", "本文 ✓\n")
  if result.is_ok(written) {
    io.println("wrote the notes")
  }
}
```

## 15. `with` and withables

`with` runs a block inside a scope: setup before, teardown after, always. It replaces the old `in_sandbox`, `in_worktree` and `in_env`.

```
with git.worktree("origin/master") {
  match ask discusser(DISCUSS_PROMPT) {
    Ok(_) => { }
    Err(e) => fail("discusser: #{e.message}")
  }
}

with sandbox(repo_jail) {
  with env.vars({ DEPLOY_ENV: target }) {
    $(timeout=15m) ./deploy.sh
  }
}
```

### 15.1 Rules

- `with` takes exactly one expression of type `afkd.Scope`, then a block. Anything else after `with` is an error.
- An `afkd.Scope` value is only valid directly after `with`. `git.worktree("x")` as a statement or assigned to a local is an error.
- Teardown runs when the block ends for any reason: success, `return`, `break`, `continue`, `fail(…)`, a run failure, a timeout or a stop.
- Scopes nest. Inner scopes see the outer context: sandboxes meet (10.2), env overlays stack with the inner value winning, and the current directory moves into a worktree or a temp dir.
- Everything called inside, procs and agent calls included, runs in the scope.
- `return`, `break` and `continue` leave the scope normally, running teardown.
- When every slot a service has is wrapped entirely in the same `with sandbox(...)` or `with env.vars(...)`, it is an error: use the service's `sandbox` or `env` setting. Wrapping only some slots is how a scope covers part of a service, and stays legal.
- When a service's `on_run` is wrapped entirely in one `with queue(...)`, it is an error: use the service's `queue` setting. It stays legal when the service's `queue` names another lane, which holds two lanes for the whole run, and in `on_start` and `on_stop`, which take no lane.

### 15.2 Withables

| Withable | Setup | Teardown |
| --- | --- | --- |
| `sandbox(s)` | confine subsequent steps | none |
| `git.worktree(rev)`, `git.worktree(rev, repo=dir)` | cut a throwaway worktree from `rev`, of the repository at `dir` when `repo` names one, move the current directory in | remove the worktree and its branch, from that repository |
| `env.vars(vars)` | overlay variables for child processes | remove the overlay |
| `queue(q)` | wait for and take one place on lane `q`, at once on a lane the run holds | give the place back |
| `fs.temp_dir()` | make `temp-<n>` under the run's scratch dir, the first `n` free from 1, and move the current directory in | remove the directory and all in it |
| `fs.lock(path)` | open or create the file `path`, never truncated, and take an exclusive lock on it, waiting while another holds it; at once on a file the run holds | release the lock and leave the file |

- **`fs.temp_dir()`**'s directory is under the scratch dir, which a sandbox always binds read-write (10.2). `with` binds no name, so the block reaches the directory as its current one: `path.abs(".")` names it, and a path taken before the `with` is made absolute first. A directory that cannot be made fails the run at the `with`, `fs.temp_dir: could not create <dir>: <reason>`; one that cannot be removed is reported, a `✗ fs.temp_dir failed: fs.temp_dir: could not remove <dir>: <reason>` line under the scope's line, and the block's outcome stands. It is a step labelled `temp_dir <dir>`.
- **`fs.lock(path)`** takes an `flock` on the file, which every process that locks the same file honours, other runs and other daemons included. A lock held elsewhere is tried again every 25ms, and the `fs.lock("…")` step's line prints when the block opens, before the wait, so a run that waits shows what it waits on; waiters are not served in order. A stop during the wait ends the run stopped, not failed, at the `with`, its block not run (12.3), and a file that cannot be opened fails it with `fs.lock: could not open <path>: <reason>`. A block inside another on the same file, its path resolved, goes straight through, as a held lane does, so a proc that locks can call another that locks the same file. The two must name it alike once joined to the current directory: one that reaches it through `..` or a linked directory waits on its own lock until a stop. Parallel branches that each take it still wait for each other. The file is left after the block, since removing it would race a waiter that has it open. It is a step labelled `lock <path>`.
- A withable's type is `afkd.Scope`, so neither returns an `fs.Error`: a failure to set one up fails the run, as `git.worktree`'s does.
| plugin withables | declared in the plugin's manifest | the plugin's |

User-defined withables do not exist yet (23).

## 16. Plugins

A plugin is imported per file by its scoped install name and used there under its leaf name. Companion plugins, which code never calls, run whenever installed; their settings live in their own file.

### 16.1 Importing

- `import "@scope/name"` makes the plugin's kinds, actions and withables available in that file, under its leaf or `as` name (16.2). Like package imports, plugin imports are per file.
- Using a plugin that the file does not import is an error with an import hint. Importing a plugin that is not installed is an error with an install hint.
- Companion plugins (a web UI, a notifier) are not used from code and are never imported. Installing one is its opt-in: every installed companion runs at startup and on reload, with its settings from `plugins/@scope/name.afk` (16.4) or the manifest's defaults when that file is absent. A reload picks up an install, an uninstall or a changed file. Uninstalling a companion is how to stop it.

```
develop :: service(trello) {
                   ^ unknown service kind "trello"
                     no plugin named trello is imported in this file: add import "@afkd/trello"
```

### 16.2 Leaf names

- Every installed plugin has a scoped name: `@afkd/trello`, `@examples/web_ui`. An unscoped install gets the scope `@local`: `inbox` installs as `@local/inbox`.
- A plugin's leaf is the last segment of that name: `trello`, `web_ui`, `inbox`. The leaf MUST be an identifier and not a reserved word (2.5); `afkd install` refuses otherwise. A leaf may be a std package's name, such as `git` or `afkd`.
- Several installed plugins may share a leaf (`@afkd/trello` and `@acme/trello`). A file that imports two of them renames all but one with `as`: `import "@acme/trello" as acme_trello`. `as` renames any plugin import, clash or not (3.4): beside `import "@afkd/trello" as board`, `trello` names nothing in that file.
- Within a file, a plugin's name (leaf or `as` name) MUST NOT equal an imported package's or a std import's name. Renaming either import with `as` fixes it: `import "std:git" as std_git` or `import "@acme/git" as acme_git`.

### 16.3 What a plugin provides

| Provides | Referenced as | Example |
| --- | --- | --- |
| main kind (optional) | `service(<leaf>)` | `service(gitea)` |
| other trigger kinds | `service(<leaf>.<kind>)` | `service(gitea.pr)` |
| worker kinds | `<leaf>.agent(…)` if main, else `<leaf>.<kind>_agent(…)` | `acme.fast_agent(…)` |
| worker agent types, and reply types of a kind that declares reply fields | `<leaf>.Agent`, `<leaf>.Reply` if main, else `<leaf>.<Kind>_Agent`, `<leaf>.<Kind>_Reply` | `acme.Fast_Agent`, `acme.Reply` |
| actions (return `result[nil, <leaf>.Error]`, or with `returns` a `result[T, <leaf>.Error]` of the type it names: a handle type, optional or a list of one, or any type a parameter takes but `enum`) | `<leaf>.<action>(args)` | `trello.move_to(card, "Review", at=Top)` |
| withables | `with <leaf>.<name>(args) { ... }` |  |
| skills | skill names under the install name | `@afkd/trello/trello` |
| handle types | `<leaf>.<Type>` | `trello.Card` |
| enums | `<leaf>.<Enum>`, a member `Member` where its type is known and `<leaf>.<Enum>.<Member>` elsewhere | `desk.Priority`, `desk.Priority.Urgent` |
| structs | `<leaf>.<Struct>`, built `<leaf>.<Struct>{ … }` | `helpdesk.Account{ token: KEY }` |
| hooks (code slots) | settings in a service of its kind | `on_claim proc(card) { ... }` |

A provider manifest may mark one of its kinds, trigger or worker, as main, and `afkd install` refuses a manifest marking more than one. The main kind is written only as the bare leaf; every other kind, and every kind of a plugin with no main, is `<leaf>.<kind>`, and `<kind>` carries no platform prefix, because the leaf already supplies it. Kinds, actions, withables, handle types, enums and structs share the plugin's namespace, and install refuses a plugin where two of them share a name. The four tracker plugins mark their issue kind main and provide `service(trello)`; `service(gitea)` and `service(gitea.pr)`; `service(gitlab)` and `service(gitlab.mr)`; `service(github)` and `service(github.pr)`. Companions and conf packs provide no kinds, so the rule does not apply to them.

An action returns `.ok()` when the plugin did it, and otherwise `.err` of a `<leaf>.Error` whose `message` is the plugin's reason (5.4). An action whose `[[action]]` names one of the manifest's handle types as its `returns`, `returns = "Message"`, gives back what it made: its call is a `result[<leaf>.Message, <leaf>.Error]` (7.9), `.ok` of the handle the plugin's reply carries and `.err` of its refusal, read with `match` or `??`, and compared with `nil` it is the `result` comparison error, whose hint writes `match` and `??`. The handle is of the same type a trigger of the plugin hands a run, so an action that takes a `telegram.Message` takes one the plugin sent and one a service was passed alike:

```
match telegram.send(CHAT, "nightly build started") {
  Ok(msg) => {
    $ make nightly
    match telegram.edit(msg, "#{msg.body}, done") {   // result[nil, telegram.Error]
      Ok() => { }
      Err(edit_err) => fail(edit_err.message)
    }
  }
  Err(e) => fail("telegram.send: #{e.message}")      // e: telegram.Error
}
```

An action whose `returns` names a list of one of its handle types, `returns = "list[Issue]"`, gives back many: its call is a `result[list[<leaf>.Issue], <leaf>.Error]`, `.ok` of the handles the plugin's reply carries as `handles`, in its order, each held to the handle type as a returned handle is, so one element that breaks it makes the whole reply malformed. Each element is a handle like any other, so it passes to an action that takes one:

```
match tracker.issues(TEAM, "Todo") {
  Ok(issues) => {                                  // issues: list[tracker.Issue]
    for issue in issues {
      match tracker.comment(TEAM, issue, "#{issue.title}: queued") {   // result[nil, tracker.Error]
        Ok() => { }
        Err(c) => fail(c.message)
      }
    }
  }
  Err(e) => fail("tracker.issues: #{e.message}")
}
```

An action's `returns` may name any type a parameter takes instead, but `enum`, for which an action has no `values`: a scalar, `int`, `float`, `bool`, `str`, `duration` or `time`, a `list[…]` or a `map[str, …]` of what a parameter's list or map holds, or one of the plugin's enums or structs, each optional by one trailing `?`, `returns = "list[str]"` or `returns = "Workspace"`. Its call is a `result[list[str], tracker.Error]` or a `result[tracker.Workspace, tracker.Error]`, `.ok` of the `value` the plugin's ok reply carries, read as an argument of that type is sent, a `time` as unix milliseconds read to the whole second, and a reply with no `value` where the type is not optional, or one of another type, is malformed, as a handle that breaks the manifest is: the call's `.err`, "it answered `files` with a `value` of [3], and its manifest says it returns a list[str]". A `null` or absent `value` reads `nil` for a `T?`.

A `returns` that names no type, a misspelt handle type included, is refused at install and is a load fault at an installed manifest, with the fault every other type a manifest writes gives, naming what a type may be and every type the plugin declares, its handle types among them: "declares action `send` returning type `Mesage`; a type is int, float, bool, str, duration, time, list[T], map[str, T], T? or a handle type it declares (Message)", or, for a plugin that declares enums or structs, "… or a type it declares (Issue, Priority, State_Type, Workspace)". So is a `list[…]` of one: "declares action `issues` returning type `list[Isue]`; a type is int, float, bool, str, duration, time, list[T], map[str, T], T? or a handle type it declares (Issue)". A `[[withable]]` names none, since it returns an `afkd.Scope`. afkd provides `<leaf>.Error` for every provider, so a config can name it, `last: trello.Error?`, though no manifest declares it; install refuses a manifest that declares a handle type named `Error`. In the same way afkd provides each worker kind's agent type, and its reply type when the kind declares reply fields (9.3), `Agent` and `Reply` for the main kind and `<Kind>_Agent` and `<Kind>_Reply` (the kind in `Ada_Case`) for any other. Install refuses a handle type of either name for any worker kind, whether or not it declares reply fields, so a later reply field never collides with a handle: "declares handle type `Reply`, which afkd reserves for worker kind `acme`'s reply type; name the handle type otherwise". It refuses the reply fields a reply cannot have as well: `value`, which every reply has, `duration`, which afkd reads off the agent, `error` and `ok`, since a failed call is the call's `.err`, and `text`.

The manifest declares all of it with types: which kind is main, if any, every kind's settings (type, enum values, jitter allowed, required, default), which settings are code slots, whether each runs before or after the run and each one's parameter list (12.6), every action's signature with its parameter types, handle types included, and the type it returns, if any, and withables, its handle types with their fields (5.9), its enums with their members (5.2), its structs with their fields' types, defaults and which of them are secret (5.8), the values every slot of a kind is passed between the run and the item (12.6), the reply fields of its worker kinds (`[[kind.reply]]`, read off the `.ok` of the kind's calls, 9.3), and the config schema of a companion or provider (16.4). A manifest declaring a reserved service key (12.1) is refused at install. Its types are written as a config writes them, `str`, `list[str]` and `map[str, str]` among them, a map keyed by `str` alone: one with one type is refused, ``type `map[str]`; a map's type names its key and its value: write `map[str, str]` ``, and one with another key, ``type `map[int, str]`; a plugin's map is keyed by str: write `map[str, str]` ``; a manifest that types a setting, a parameter or a field `string`, `list[string]` or `map[str, string]` is refused by `afkd install` and `afkd update`, and an installed one is a load fault at its manifest, naming the plugin and the field (22.68). So is a manifest that types a setting, a parameter or a field with `List` or `Map`, whose message gives the fix that writes `list` or `map` (22.98). Hooks follow the rules in 13.8. Actions and withables take each item they act on as an argument, a handle in any parameter, positional or named-only, of any handle type the manifest declares; nothing is implicit. A handle parameter follows a parameter's rules (8.1), so a positional one is required, and takes no `default` or `values`, and install refuses one that has either: "declares handle parameter `after` on action `move_to` with a `default`; a handle parameter takes no `default` or `values`: its argument is a handle the config passes". A handle of another type than the parameter's is a load error, wherever it sits: `tracker.move_to(TEAM, issue, "Next", after=lead)` passes `lead` as an `after` of type `tracker.Issue`, and an absent named-only handle is left out of the request. The old `run_plugin <plugin> <verb> { ... }` becomes `<leaf>.<verb>(...)`.

An action's or a withable's parameter may take the run it is called in, typed `afkd.Run` or `afkd.Run?` in the manifest (22.130): `notes.note("deployed", run=run)` passes the run its slot was passed, and a proc's `afkd.Run` parameter passes on the one its caller was. It follows a parameter's rules (8.1), so a positional one is required, and takes no `default` or `values`, and install refuses one that has either: "declares run parameter `run` on action `note` with a `default`; a run parameter takes no `default` or `values`: its argument is the run its slot was passed". Anything else passed for it, a string or `run.id` among them, is a load error, `expected afkd.Run?, found str`. It crosses as the four facts that name the run, `{"machine":…,"service":…,"instance":…,"id":…}`, `instance` an integer, and the run's `scratch_dir`, a path on this machine, stays here; `nil` is sent as `null`, and a named-only one left out is not sent. A setting, a field or a `returns` typed `afkd.Run` gets the fault every type a manifest does not know gets.

A trailing `?` makes any type a manifest writes optional, once, wherever it writes one: a handle's, a struct's or a reply's field, an action's parameter, a setting, a `returns` and a slot's value, `int?`, `list[str]?`, `Priority?`, and a handle type's on a parameter or a `returns`, `Issue?`. It is a `T?` in code (5.7): `nil` or a `T`, compared with `nil`, narrowed by a check once copied into a local (7.4) and read past with `??`. `int??` is refused at install and is a load fault at an installed manifest, "declares field `estimate` on handle `Issue` with type `int??`; a type is optional once: write `int?`", and an optional item, `list[int?]`, is no type. A slot's run, outcome and item are never optional, since afkd always passes them. On the wire `nil` is JSON `null`: a field typed `T?` sent as `null` reads `nil`, and one typed `T` sent as `null` is malformed, as a value of another type is; a struct's `T?` field with no `default` may be left out of a literal and is then `nil`; an argument `nil` is sent as `null`, while a named-only parameter left out with no `default` is not sent at all, so `tracker.update(issue, estimate=nil)` asks the plugin to clear the estimate and `tracker.update(issue)` to keep it; and a `returns` of `T?` reads an ok reply with no `value` or `handle`, or a `null` one, as `nil`. `time` is a manifest type too, a `time.Time` in code (14.8), crossing as an integer of unix milliseconds read to the whole second, with `list[time]` and `time?` of it as of any type. It is no setting's, since a setting is read at load, when no `time.Time` exists: "declares setting `since` on kind `issue` with type `time`; a setting is read at load, when no time.Time exists".

A plugin's own types nest (22.165): a struct's or a handle's field may be one of the manifest's structs, itself included, or a `T?` or `list[T]` of one, in any order of the `[[struct]]` tables, and a `list[…]` may hold a list wherever a type is written, `list[list[Button]]` for a keyboard. A struct crosses the wire as a nested JSON object, typed at every depth, and a value of the wrong type is a malformed reply or unit that names its path, `message.chat.id`; a `secret` field is masked wherever it sits. Install refuses a struct that reaches itself with no `?` or `list` on the way, a `default` on a field that holds a struct, a `[config]` setting typed as a struct, a `map` of a struct and a struct's field typed as a handle. A field is never read through a `T?` (2.6), so a config reads a nested reply as a local that is checked first: `reply := update.message.reply_to_message`, then `if reply != nil { … reply.text ?? "" … }`.

An action may be called from any slot or proc of a file that imports its plugin. In a service of that plugin's trigger kind, the call goes to the plugin child the service is running. Anywhere else, afkd starts the plugin for that one call and ends it after the reply; the child runs under the calling service's sandbox, env and `work_dir`, as a command would, and the request carries the provider's settings (16.4) and the plugin's state directory, which the sandbox lets the child write.

A plugin exposes no values but its enums' members, `desk.Priority.urgent`: `<leaf>.<name>` read as a value is a load error, and so is a type of it, `tracker.Workspace is a struct of plugin tracker, not a value`. "Myself" is an action parameter's `default` (`trello.add_member(card)`, whose `member` defaults to `"me"`) or an action that takes no argument; anything else the config supplies itself, as a constant or `env.get`. Install refuses a `[[value]]` table.

### 16.4 Plugin config files

Companion plugins (a web UI, a notifier) and providers (a tracker's token) that need settings read them from one file per plugin:

```
// ~/.config/afkd/plugins/@examples/web_ui.afk
port  8080
theme dark
token env.get("WEB_UI_TOKEN") ?? fail("WEB_UI_TOKEN is unset")
```

- The file is named by the plugin's full install name and sits beside its directory: `plugins/@examples/web_ui.afk` next to `plugins/@examples/web_ui/`. Two plugins sharing a leaf therefore never share a file. It is never inside the plugin's own directory, which `afkd update` replaces.
- A config held in memory, as a joined machine holds each configuration it runs, reads the file among its own files at the same path from its root, `plugins/@examples/web_ui.afk`, and never the machine's file beside the install.
- It holds declarative settings only: no `package` line, no code. `env.get(…)` works, with a `??` fallback where the key takes a `str`: a literal, or `fail(…)`, which fails the load when the variable is unset, as `token` above does (4.1).
- afkd validates it against the manifest's config schema and hands the plugin the result: a companion at start and on reload, a provider in each request that starts a child for one of its actions or withables (16.3). A reload's changed file reaches the next call.
- No file means the manifest's defaults; a companion still runs (16.1). A missing required key, in the file or with no file at all, is an error.
- A file for a plugin that is not installed, or for a plugin with no config schema, is an `afkd lint` finding (`unread-file`) and is ignored.
- This replaces the old `plugin NAME { ... }` block in the main config, which was also a companion's on switch; the afk language 1 has no switch beyond installing.

### 16.5 CLI

`afkd install`, `update`, `uninstall` and `plugins` are unchanged, except that install applies 16.2 (the `@local` scope and the leaf rules), 16.3's main-kind and namespace rules, and the reserved-key rule.

### 16.6 Conf packs

A conf pack is a plugin with `shape = "conf-pack"`: no executable, only config files (and optionally skills). It is imported like any other plugin (16.1), but what the import makes available is a package: the pack's definitions, not kinds or actions.

```
~/.config/afkd/plugins/@local/notes/
  afkd-plugin.toml    shape = "conf-pack"
  agents.afk          // package notes
  services.afk        // package notes
```

```
import "@local/notes"
```

- A pack's package is the `.afk` files directly in its install directory (`plugins/@local/notes/`, `plugins/@acme/notes/`), and its name is the pack's leaf, `notes`, where a tree package's is its whole path (3.1): the pack clashes only with a directory directly under the config root named `notes`, never with `jobs/notes`. Its files carry no `package` line. A pack's subdirectories are not read, so one directory stays one package.
- Only `import "@scope/name"` reads a pack's directory; a package import never names `plugins/` (3.4). Importing a pack loads it, services included (3.4). In the importing file its definitions are reached under the leaf or `as` name (16.2): `notes.triage`. Their identities are `<leaf>.name` (3.6), whatever name a file imports the pack under. Any pack import may take `as`, clash or not: beside `import "@local/notes" as other`, `other.triage` is `notes.triage`.
- A pack's package joins 3.3's one-name rule across the config tree and every imported pack: a pack whose package shares its name with a loaded tree package or another imported pack is an error at the later import, naming both directories.
- A pack runs nothing and has no config file: a `plugins/@scope/name.afk` for it is an `afkd lint` finding (`unread-file`) and is ignored (16.4).

## 17. Daemon configuration

The daemon's settings are in `package main`, in its `daemon` block.

### 17.1 `daemon` block

```
import "selfdev"

daemon {
  runs_dir "/srv/afkd/runs"
  listen   "0.0.0.0:8788"
  password env.get("AFKD_PASSWORD")
}
```

| Key | Type | Default | Before 1 |
| --- | --- | --- | --- |
| `runs_dir` | `str`, absolute | state dir's `runs/` | top-level `runs_dir` |
| `listen` | `str`, numeric `host[:port]` | no TCP endpoint | `bind { listen }` |
| `password` | `str?`: a non-empty string, or the literal `nil` | required with `listen` | `bind { password }` |

- At most one `daemon` block, only in `package main`. Elsewhere it is an error.
- The port defaults to 8788. IPv6 literals take brackets for an explicit port.
- `password nil`, the literal `nil` written as the value, deliberately binds unauthenticated, which `afkd lint` reports (`password-nil`).
- Nothing computed opens the endpoint. Any other value that is `nil` at load is an error: a `str?` constant, whose error is `password is nil at load`, or an `env.get` of an unset variable, whose error names the variable. So is a `nil` written into the value, as in `env.get("X") ?? nil`, whatever the environment holds. No environment variable can open the endpoint.
- `password "none"` is an ordinary literal password. A bare `none` is an error whose hint writes `nil`.
- An empty password is an error, whether written, held by a constant, or read from a variable that is set but empty.
- `listen` without `password` is an error. The language before 1 silently disabled the endpoint instead.

## 18. Load-time validation

Everything below is checked by `afkd validate`, at daemon start and on every reload, before anything runs, and the errors of 18.2 alone stop a load. 18.3's warnings are `afkd lint`'s: each is reported under its rule's name by `afkd lint`, and by no load. A reload that fails validation leaves the running config in place, as today. `doctor` still adds the host probes (binaries, sandbox backend, skills) on top.

### 18.1 Error shape

```
selfdev/selfdev.afk:112:5: error: unknown name "buidler"
    buidler(prompt(build))
    ^^^^^^^
  hint: did you mean "builder" (selfdev/selfdev.afk:41)?
```

- `file:line:col: error|warning: message`, the source line, a caret span, then optional `hint:` and `note:` lines pointing at related locations.
- All errors are reported in one pass, not only the first. Errors in one package do not hide errors in another.
- One mistake prints one error: a value that already failed is not reported again, a constant or local of the wrong type is reported at its first use only (per expected type), a misspelt field, setting or argument is not also reported missing, and a struct field whose type did not read takes whatever a settings body sets it to and is not missing from one that leaves it out.
- Errors print sorted by file, then position. Past 200 errors in one file, the rest collapse into one `... and N more in <file>` line, in `afkd validate` and `afkd fmt` alike; `--log-format json` still writes every one.
- `--log-format json` emits one object per diagnostic with the same fields.

### 18.2 Errors

| Area | Checks |
| --- | --- |
| Lexical | a file larger than 4 MiB, nesting deeper than 256, unknown escapes, unterminated strings and backtick strings, a backtick string on one line, a line indented less than its closing fence, invalid numbers and durations, missing `;` between same-line statements, a `$(` not closed on its line and a `$()` that sets no option, commas missing in lists, maps and calls, a trailing comma missing on a multi-line list, map or argument list or present on a single-line one |
| Packages | a `package` line; an import path that is absolute, goes up with `..`, has an empty or `.` segment or a trailing `/`, is empty, or starts with `plugins`; an import of a directory that does not exist or holds no `.afk` file; a package directory whose name is not a `lower_snake` identifier or is a reserved word; two loaded packages with one name; import cycle; an import chain deeper than 64; import of `main`; an unknown std collection or package (3.4) |
| Names | undefined names, did-you-mean, duplicates across files of a package, case-only duplicates, a declared name not in its case (2.4), reserved words used as names, reading or declaring `_`, a bare `sleep(…)` (14.8), shadowing, a service, queue or `daemon` block inside a block, a settings body whose header names no struct (5.11), assignment to a struct constant or its fields, a local definition reading a local, parameter or loop variable, or declared twice in a block (4.4), assignment to constants, definitions or loop variables, an import whose name another import of the file binds, an import repeated in one file, an import of `core:schedule` (3.4), a std name used without its import, and a recognised misspelling of a std name (3.4), an `as` name not `lower_snake` or a reserved word (3.4) |
| Types | every expression, argument, return and setting value; enum membership, and a member word with no enum expected; conditions not `bool` (an outcome without `outcome.error != nil`, an error without `!= nil`, a result without `match` or `??`); `.ok` read off a result or an outcome; a field an agent's kind lacks (9.3);
 a `T?` used as a `T` before a nil check (5.7), `nil` where no `T?` is expected, `x := nil`, `T??`, `== nil` on a plain `T`; `??` on a left side that is never `nil`; `??` or `== nil` on a call that hands its failure back as a value (7.9); mixed-type lists and maps; untyped empty literals; interpolating a list, map, result, error, handle or struct, a map key read or written with a dot (`m.k`, 6.5), `env[…]` and `env.NAME` (14.6); struct literals with missing or unknown fields, field defaults in a struct, a handle built from a literal; comparing or interpolating a struct holding a proc field, a field's default of the wrong type (5.8); a proc value compared or interpolated, a proc without a default its type marks `= _` (8.1), a prelude or std function, plugin action, withable or slot used as a value, a `proc(…)?` called before a nil check, `?` after several return types (8.1) |
| Constants | non-load-time expressions, cycles, a missing literal key of a constant map, a literal index past the end of a constant list, in a constant or in code (5.7, 6.5), a value or its type nested deeper than 256, a value larger than 100000 values or 4 MiB of text, constants that read more than 400000 values or 16 MiB of text in all, or in code and settings (4.1) |
| Procs | a path that ends neither on its value nor on a `return` or a call typed `!` such as `fail(…)`, a `-> !` proc with a path that returns or reaches its end, `!` written anywhere but alone after a proc's `->` (8.1), a last line that gives nothing in a proc with `-> T`, an `if` used as a value without `else`, branches of a value of two types or one that gives nothing (7.1), a struct constant's proc field that returns a value missing one on some path (5.11), value returned without `-> T`, a `return` giving another number of values than the proc returns, a multi-value call where one value is expected, `fs.read_file`, `afkd.get_capacity`, a `git` read such as `git.is_merged`, `time.parse`, a `from_str`, `json.decode`, `fs.sha256`, a `re` call and a `csv` decoder included (14.2, 14.4, 14.5, 14.8, 14.9, 14.10, 14.13, 14.14, 14.16), a destructuring with another number of names than values, a destructuring of only `_`, parameter without type or default, required after optional, an expression statement that is not a call |
| Settings | unknown keys, duplicate keys, missing required keys, enum values, list vs single value, relative paths, a setting reading run data (12.6), jitter ranges where not allowed or inverted; in a struct constant, a proc field written without its type's signature or a proc field where a value belongs (5.11) |
| Services | missing kind or `on_run`, unknown kind, `priority` without `queue`, `instances` out of range, reserved names `name+N`, `description` length and characters, a slot without `proc` or its parentheses, a written slot parameter type not matching the kind's declaration, more slot parameters than the kind provides, `self` outside a service's slots |
| Agents | an agent declared by its call, `critic :: claude.agent(…)`, a local written as a block, `x := agent(claude) { … }`, arguments invalid for the kind, invalid `timeout`, `session=Per_Item` under a service whose trigger claims nothing, reply fields the kind lacks |
| Calls | unknown functions and named arguments, missing or repeated arguments, a positional parameter passed by name, a named-only (`~`) parameter passed positionally, a `$` line's options checked as `sh`'s named arguments (7.11), `sh` with `detached=true` and `timeout`, a list passed to `sh` and a `str` to `exec`, an empty `exec([ ])`, an `exec` command that is not a `list[str]`, `afkd.start(self)`, `wait=true` on the running service, `timeout` with nothing to wait on, a declared service or lane written by its name where a daemon call takes it as a string (14.3), a literal service or lane name the config does not declare, `afkd.set_capacity` out of 0 to 32, an invalid `re` pattern written as a literal (14.14), an invalid `csv` separator written as a literal (14.16), `parallel(max=0)`, a handle of the wrong type, a proc taking an `afkd.Run` called from `on_start` or `on_stop` (12.6), an action, value or handle type a plugin's manifest does not declare |
| Scopes | a non-scope after `with`, a scope value outside `with`, `afkd.Scope` as a parameter, return or field type, assignment to outer locals inside `parallel`, `return`, `break` or `continue` inside a `parallel` branch, every slot of a service wrapped in the same sandbox or env.vars scope |
| Top level | a `for` at the top level of a file (4) |
| Habits | a keyword from another language (`let`, `var` or `const` before a name, `fn`, `def`, `function` or `func` before a top-level name, `while`, `elif` or `elsif` before a condition), `null`, `None` or `undefined` (write `nil`, 5.7), `True`, `False`, `yes` or `no` as a value, `=` to a name not declared yet, `in` used as an operator, `k in m` or `x in xs` (write `map.has_key(m, k)` or `list.contains(xs, x)`, 6.3); each hint writes the afk form |
| Daemon and plugins | `daemon` outside `main` or repeated, `listen` without `password`, `password none`, an empty `password`, a `password` that is `nil` at load or falls back to `nil`, missing required plugin config keys, import of a plugin that is not installed, use of a plugin the file does not import, a plugin name equal to an imported package |

### 18.3 Warnings

A warning is an `afkd lint` finding: `afkd validate`, `doctor`, the daemon's load and a script run print none, and none changes their exit code. `afkd lint` prints each in 18.1's shape with its rule's name leading the message, `daemon.afk:4:9: warning: monthly-day: day 31 never runs in a month shorter than 31 days`, and exits `1` on any. Carried over from the language before 1: paused lanes (`paused-queue`), weak webhook `secret` (`short-webhook-secret`), `instances auto` on a non-claim trigger or a lane of capacity 1 (`instances-auto`), monthly days above 28 and `fifth_<weekday>` (`monthly-day`), unresolved skill names (`unknown-skill`), `password nil` (`password-nil`), and a claude agent's `model` its worker does not know (`unknown-model`). New in the afk language 1:

- a sandboxed service whose `work_dir` is not under a bound path (`work-dir-unbound`)
- a sandbox that lists the run's scratch dir, which every sandbox binds (`scratch-dir-bound`)
- a plugin config file for a plugin that is not installed or has no config schema (`unread-file`)
- an `sh` command that duplicates a std function (`sh-duplicates-std`, 14.1)
- a list built by `list.push` in a `for` where one `list.map` or `list.filter` call gives it (`push-loop`, 7.5, 14.22, 22.134), at the head of the `for`, from `for` to the iterated value: `build names with list.map`, with the hint `list.map(labels, proc(l) { … })`, for a `for` over a list with one loop variable whose body is the one statement `list.push(mut names, <x>)`, and `build names with list.filter`, with the hint `list.filter(labels, proc(l) { … })`, for one whose body is an `if` with no pattern and no `else` whose block is `list.push(mut names, l)` of the loop variable itself. `names` is a `mut` local declared `= [ ]` in the block the `for` is a statement of, and the hint names `list` by whatever name the file binds it as. The rule is this narrow because a proc written inline copies the locals it reads and shares no variable with the code around it (22.134), so a loop whose body changes any other variable, passes a second place with `mut`, reads the list it builds or does more than the one push, one over a range or a map or with two loop variables, a `parallel for`, one nested in another block than the list's own, and one whose list starts non-empty, is read or changed between its `[ ]` and the loop, or is changed after it, is never reported
- a `match` arm that takes a member apart only to build the same value again (`rebuilt-arm`, 4.14), at the arm: `this arm gives back the value it took; write e => e`, with the hint `write e => e as the last arm`, for an arm with no guard whose pattern is `Member(a, …)` with a plain name in each place and whose one expression is a call of the same member on the same names in order, `Err(e) => Err(e)` or an enum's `Failed(why, code) => Failed(why, code)`, in a `match` that gives a value of the type the matched value has and has no catch-all arm. A `match` whose value is another type, as `Err(e) => Err(e)` over a `result[str, E]` in a proc that returns a `result[nil, E]`, is never reported, since the last arm `e => e` would give the other type. The name is the pattern's own for one value, else `e`, or `e2`, `e3`, … where a local, parameter, loop variable, outer arm name or local definition takes it; of several arms that qualify only the last is reported. The rule is raised by the checker, which knows the types, and `afkd fmt` does not rewrite the arm: it reads no types (22.159, 22.278), so a person writes the last arm by hand
- a `#{…}` in a string an `sh` call runs (`sh-interpolation`, 7.11, 14.1), which `sh` pastes into the shell line unquoted: at each `#{…}` of a string literal the command is made of, the whole argument or one joined to the rest by `+`, parentheses aside, `sh pastes #{branch} into the command unquoted` (a string inside any other expression of it, `m ?? "…"`, an `if` or a call, is not read), and at the call, once, for each `:=` local the command is made of the same way, alone or joined by `+`, that is given a `#{…}` by its `:=`, an `=` or a `+` anywhere in its body, directly or through another such local, with a note at the earliest, `cmd is given #{dir} here (daemon.afk:4)`, ending `, and more #{…} after it` when there are more. Parameters, fields, what a call returns, loop variables, names a `match` binds, destructured locals and constants are not followed: a command held as data is what `sh` is for. A local's value is followed into another local only when that one is a `:=` of the same block before the statement, or of a block around it, so a local declared in a block nested inside it is not: after `mut cmd := "make"` and `if v { f := " #{x}"; cmd = cmd + f }`, `_ = sh(cmd)` after the `if` does not warn, while `_ = sh(f)` inside it warns at `f`. The hint writes the call as a `$` line with its options wherever one runs the same command, each `#{…}` written inside shell quotes lifted out of them, so `sh("cp #{from} '#{to}'", timeout=1h)` gives `$(timeout=1h) cp #{from} #{to}`; a local given one string, by its `:=` alone, gives that string as the `$` line when each of its `#{…}` reads a name, or a name's field, that nothing assigns again. A place passed with `mut` (6.6) counts among a local's other assignments, as a destructuring's target does, so a local a call may change is a command no straight-line list spells. A local built up by `cmd = cmd + …` in the statements of its own block before the call gives the `exec` list of its words, `exec([ "cargo", "test", "-p", pkg ])`, a `#{…}` that is no `str` local written `"#{jobs}"`; a local given several strings any other way gets `build cmd as a list, adding items with list.push(mut cmd, …), and run it with exec(cmd), which passes each item as one argument`. A command no `$` line or list spells the same way, one over several lines, or holding `$(…)`, `${…}` or a backtick, gets `pass each value in env, as in env={ NAME: value }, and read it in the command as "$NAME"`
- code that never runs (`never-runs`): the first statement of a block after a `return`, a `break`, a `continue`, a statement that is a call typed `!` (7.10), or an `if`/`else`, a `match` or a block every path of which ends (7.6, 7.12), once per block, with a note at what ended the path: `code after fail(…) never runs`, `note: fail(…) ends the run here (daemon.afk:130)`, and after a call of a `-> !` proc `code after die(…) never runs`, `note: die(…) ends the run here (daemon.afk:131)`
- a `return` that ends a proc's body, or a branch or arm that ends it, where `afkd fmt` writes the value alone, or nothing at all for a declared proc that returns nothing (`needless-return`, 7.1), at the `return`: `this return is the body's last value; write the value alone`, with the hint `afkd fmt takes it out`. An early `return`, `return a, b`, `return $ …`, a slot's `return`, an inline proc's with no `-> T`, one inside a `// fmt: off` stretch and a conf pack's file are never reported
- a proc or a proc type with more than three positional parameters (`too-many-positionals`, 8.1), once per proc, at its name, and once per proc type, at the name it is the type of, a parameter's, a field's, an alias's or a local's, or where it starts when nested with no name, a defaulted parameter counted and a `~` one never: `` `ship` takes 4 positional parameters, and at most 3 read at a call ``, with the hint `make the rest named-only with ~, or pass them as one struct`. A slot written in place is not counted, since its kind or its schema sets its signature
- a proc whose body holds more than 100 lines of code (`too-many-lines`, 8), once per proc, at its name, and once per slot written in place, at its key: the lines between the body's `{` and its `}` that hold a token, so a blank line and a line of nothing but a comment are not counted, a string literal counts as the one line it opens on, and every other token counts each line it spans, a `$` line's continuations included; a proc declared inside another counts toward the outer one and is held to 100 on its own: `` `deploy` is 140 lines long, and a proc reads best at 100 or fewer ``, with the hint `split it into procs that each do one step`
- a read of a name that a local, a loop variable, a match binding or a parameter of the same proc or slot shadows (`shadowed-name`, 3.5). The body is a top-level proc or a slot written in place, with its local procs and local definitions. A read is a name written in it that means a top-level name of the package, an imported package, plugin or std package, or a prelude function, where the body also declares a local or a parameter of that name anywhere: as a value, a callee or the root of a dotted name before the local, in its own value, or after its block ends, inside a local proc, which captures nothing (4.4), and as the package a written type names, which a type reads in the local's scope too. Each read warns once, at the read, with a note at the first local of the name: `path here is the std package, and a loop variable of this proc shadows it`, `note: the loop variable path is here (daemon.afk:5)`, with the hint `rename the loop variable, so path means one thing in this proc`. A read of the local itself is none, and neither is a field name, a map or setting key, a named argument's name or a `$` line, which always runs the prelude's shell
- a name declared `mut` that nothing changes (`unused-mut`, 7.2): a local, a name an arm binds or a parameter, at the `mut` and its name, `` `tries` is mut but never changed ``, with the hint `drop the mut`. A change is an assignment, a field or item target at any depth, or a place passed with `mut` (6.6), `map.delete(mut m, k)` among them, in a branch, a loop, a `parallel` branch or a slot written without its parentheses alike. A `mut` parameter, the caller's variable (8.1), is warned as a local is when the proc only reads it
- a parameter that nothing reads (`unused-parameter`, 8.1; a local, a loop variable or a name an arm binds that nothing reads is a load error, 22.160): `` parameter `x` is never read ``, at the name, with the hint `rename it _x if it is unread on purpose`. A write is no read, and a `mut` parameter the proc changes or passes on with `mut` is read. A name that starts with one `_` is never reported, and a `~` parameter never is, its name being part of its proc's type. A slot names every parameter its kind passes, so one it does not read is written `_run`. The `args` of a script's `main` that is never read is hinted `drop it: write main :: proc()`
- a `name := proc(…) { … }` that reads nothing of the code around it (`proc-reads-no-locals`, 4.4, 22.134): a non-`mut` local with no written type whose proc writes every parameter's type and reads no local, parameter, `self` or type parameter of the code around it, at the local's name, `double reads nothing of the code around it, so name it with ::`, with the hint `double :: proc(x: int) -> int { x * 2 }`, or `name :: <header> { … }` for one over lines
- a described proc, top-level or local, whose `///` description leaves out a part (`proc-description`, 2.2, 22.139), at the proc's name: `the description of run_check has no item for dir` for each parameter without an item, with the hint `add ///   dir : <what it is> to its Parameters block`, or, with no block, `add a blank ///, then /// Parameters: and ///   dir : <what it is>, after its summary`; `run_check returns bool, and its description has no Returns paragraph`, with the hint `end it with a blank /// and /// Returns <what it gives>.`; `the Returns paragraph of run_check is not its description's last`, with the hint `put it last, after the Parameters block`; and `Parameters: of run_check has no blank /// line before it` or `the Returns paragraph of run_check has no blank /// line before it`, with the hint `add a /// line above it`. A proc with no description, a type parameter and a proc that returns nothing or `!` are not held to the part that does not apply
- an `as` equal to the name its import binds without it (`redundant-as`: `import "shared" as shared`, `import "@afkd/trello" as trello`, `import "std:fs" as fs`), once per import, at the `as` name, with a hint to drop it (3.4)
- a call whose value is never used, standing alone as a statement and no `result` (`unused-value`, 7.9), with a hint suited to the value's type: `the int that len returns is never used`, `hint: use it, as in a condition or an assignment, or drop it with _ = len(…)`. `_ = f()` silences it. A `result` that is never used is the load error `the result[afkd.Process_Result, afkd.Process_Error] that git.fetch returns is never used`, `hint: match it, as in match git.fetch(…) { .ok(v) => …; .err(e) => fail(e.message) }, or drop it with _ = git.fetch(…)` (22.160)
- a service in a file with a `main` proc, which a run by hand skips (`skipped-service`, 3.7)

## 19. Runtime semantics

### 19.1 When things are evaluated

| Evaluated | What |
| --- | --- |
| At load and on reload | constants, settings, parameter defaults, plugin config files, and `env.get(…)`, top-level procs and the std functions that run at load called from any of them |
| Per run | code slots and the procs they call, `env.get(…)` inside them, `fs.read_file(...)`, `fs.write_file(...)` |
| Never at runtime | types, names, imports, signatures: all fixed at load |

### 19.2 No deferred values

Nothing in a constant or setting depends on a run. Run data exists only as the `run` parameter of run slots (12.6), whatever code passes along from there, and `$AFKD_SCRATCH_DIR` in commands' environment. The late-bound `@{run:...}` references of the language before 1 are gone.

### 19.3 Current directory

Each run starts in the service's `work_dir`. `with git.worktree(...)` moves the current directory into the worktree for its block, and `with fs.temp_dir()` into its new directory. `sh`, `$ lines`, `fs.*` and `git.*` resolve relative paths against the current directory. Agents start in it.

### 19.4 Child environment

Commands and agents receive, later layers winning:

1. the daemon's own environment, or inside a sandbox only the variables its `env` passes (10.1)
2. the service's `env` map
3. `env.vars(...)` overlays, innermost last
4. afkd's injected variables: `AFKD_SCRATCH_DIR`, `AFKD_INSTANCE`, `AFKD_INSTANCE_COUNT`

`env.get(name)` in the language always reads layer 1 only.

### 19.5 Locals and state

Locals live for one run. Nothing in the language persists between runs; state that must survive goes to files, agent sessions or the tracker. Parallel branches get copies of outer locals at branch start.

### 19.6 Deferred actions on `self`

`afkd.stop(self)`, `afkd.restart(self)` and `afkd.run(self)` queue their action and return at once; it happens after the current slot returns. This is how `self` behaved before 1.

### 19.7 Stops, timeouts and teardown

When a service is stopped or restarted during a run (`afkd stop`, the dashboard's `x`, `afkd restart`, `afkd.stop`), the run drains, exactly as on a quit (12.3). The running step is not signalled: it runs to its end, and so does every statement after it, while the run's `time.sleep`s and `afkd.*` waits return early and `afkd.is_stopping()` is `true` (14.4). No further attempt, round, poll or claim starts. The run decides its own outcome, and the tracker's hooks run as they would have. Then `on_stop` runs to its end and the service parks (a restart re-arms instead). Only `afkd stop --abandon` on a service that is mid-stop, which kills the run's process group and makes the run fault `stopped` at its next statement, or a second interrupt (force quit) cuts a run. A step timeout signals that step only (SIGTERM, then SIGKILL after 10s), and every open `with` scope tears down innermost first; whether it fails the run follows 7.9.

### 19.8 Run tree

The run tree records one node per proc call (`pkg.proc`), `sh` call, `git` call but `git.worktree`, `fs` call that writes, $ line, agent call, `with` scope and `parallel` branch, each with duration, outcome and captured output. `afkd trace` and the dashboard render it as today.

## 20. Migration guide

Every construct of the language before 1 has a spelling in the afk language 1; most conversions are mechanical. The runtime model (services, triggers, lanes, sandboxes, agents, skills, run corpus) is unchanged. afkd carries no run history over: identities in the afk language 1 name new run directories (3.6), and a migrated service keeps its history from before 1 only if its run directories are renamed by hand (20.4, ADR-0069).

### 20.1 Breaking changes at a glance

- Directories are packages: a directory's `.afk` files are one package, named by its path from the config root; `include` is gone, and `import` names a package directory by its path from the config root.
- Files end in `.afk`, not `.conf`; the entry file is `daemon.afk`.
- Declarations are `name :: ...`; `const`, `workflow` and the definition keywords in front of names are gone.
- Bare words are names, never strings: quote models, paths and skill names.
- Lists need commas, and brackets everywhere but a settings line; maps need commas; one-line blocks need `;`.
- Steps are calls: commands are `$` lines, with `sh`'s options in `$(…)` where they need them, a command held in a string is `sh(...)`, and the rest are std functions with named arguments.
- Services name their trigger kind in the header and flatten its settings; `init`, `run` and `cleanup` become `on_start`, `on_run` and `on_stop`.
- "Fire" becomes "run" everywhere, in the language and around it (1.4).
- Comments are `//` and `/* */`; interpolation is `#{x}`; multi-line strings are backtick fences.
- Names are case-sensitive, and each is written in its case: `UPPER_SNAKE` constants, types cased as a type, `lower_snake` everything else (2.4). Booleans are `true`/`false` only. Logic is `!` `&&` `||`; conditions take `bool` only.
- `bind`, `runs_dir`, `top`, `keys` and `plugin` blocks move (17, 16.4). Plugins are imported per file: `import "@afkd/trello"`.

### 20.2 Construct mapping

| Before 1 | 1 | Notes |
| --- | --- | --- |
| `include "agents.conf"` | `import "agents"` | the target becomes a package directory |
| `include "conf.d/*.conf"` | a package directory + one `import` | drop-in order no longer matters |
| `const REPO "/srv/x"` | `REPO :: "/srv/x"` |  |
| `const Afkd::REPO "/srv/x"` | `REPO :: "/srv/x"` in package `selfdev`, the directory `selfdev/` | the directory names the package; `afkd/` would do too |
| `@REPO` | `REPO` |  |
| `@{REPO}` in a string | `#{REPO}` |  |
| `"@{env:HOME}/x"` | `"#{HOME}/x"`, with `HOME :: env.get("HOME") ?? "…"` | whole value: `env.get("HOME") ?? "…"` |
| `"@{run:scratch_dir}"` | `run.scratch_dir` | from the run parameter (12.6); sandboxes bind it automatically |
| `@TRUST "/etc/x"` (list splice) | `list.concat(TRUST, [ "/etc/x" ])` | lists no longer flatten |
| `map sites { blog "/srv/blog" "blog.x" }` | `SITES :: { blog: { dir: "/srv/blog", host: "blog.x" } }` | positional row values get names |
| `@{sites:blog}` | `SITES["blog"]` | a map read, a `T?` (5.7): `?? …` or a check before use |
| `foreach n d h in sites { service "deploy-@{n}" {...} }` | each definition written out: `deploy_blog :: service(...) {...}` | no top-level `for`; put the repeated steps in a proc each one calls |
| `foreach` inside steps | `for` |  |
| `service Afkd::Develop { ... }` | `develop :: service(kind) { ... }` in package `selfdev` | identity `selfdev.develop` |
| `trigger interval { every 1h }` | `service(interval)` + `every 1h` | trigger keys move into the service block |
| `trigger none` | `service(manual)` |  |
| `init { }, run { }, cleanup { }` | `on_start proc() { }, on_run proc(run) { }, on_stop proc() { }` | `on_run` names its kind's parameters, their types left to the kind (12.6) |
| `persist_runs false` | `keep_runs On_Fail` |  |
| `queue heavy { priority high }` (service) | `queue heavy` + `priority High` |  |
| `queue heavy { parallelism 2 }` | `heavy :: queue { capacity 2 }` |  |
| `sandbox S { ... }` | `S :: sandbox { ... }` |  |
| `agent A { timeout 1h; worker claude { ... } }` | `a :: agent(claude) { timeout 1h; … }` | worker keys become the block's settings; the file imports `"ai:claude"` |
| `permission_mode default` | `permission_mode=Manual` |  |
| `workflow W { ... }` | `W :: proc() { ... }` |  |
| `run_workflow W` | `W()` |  |
| `run_cmd "c"` | `$ c` |  |
| `run_cmd "c" { timeout 5m }` | `$(timeout=5m) c` | a `$` line on its own fails the run on a failure, as the old step did (7.9) |
| `run_cmd "c"` that can run past 10m | `$(timeout=1h) c` | the language before 1 had no default timeout; `$` and `sh` stop at 10m (14.1) |
| `run_cmd "c" { detached true }` | `$(detached=true) c` | it fails the run only if it cannot be launched |
| `run_agent A { prompt """...""" }` | ``r := A(`...`)`` (the `)` on the line after the closing fence) then `match r { .ok(_) => { }; .err(e) => fail(e.message) }` | as above |
| `run_agent A { prompt_file "p.md" }` | `match fs.read_file("p.md") { .ok(text) => …; .err(err) => … }`, `A(text)` in the `.ok` arm, checked as above | handle the `.err`: a failed read no longer fails the run by itself |
| `run_agent A { timeout 30m; worker { effort max } }` | `r := A("...", timeout=30m, effort=Max)`, checked as above | a call sets its own timeout, model and effort (9.3) |
| `run_plugin P verb { k v }` | `leaf.verb(k=v)` |  |
| `create_dir p { create_parents true }` | `fs.make_dir(p, parents=true)` |  |
| `delete_dir p { recurse true; force true }` | `fs.remove_dir(p, recursive=true, force=true)` |  |
| `delete_file p { force true }` | `fs.remove_file(p, force=true)` |  |
| `path_exists p` / `is_file p` / `is_dir p` | `fs.exists(p)` / `fs.is_file(p)` / `fs.is_dir(p)` | return `bool` |
| `if a && b \|\| not c { }` | `if a && b \|\| !c { }` |  |
| `if run_cmd "c" { timeout 5s } { } else { X }` | `match sh("c", timeout=5s) { .ok(_) => { }; .err(_) => X }` | the bag workaround is gone |
| `times 3 { ... }` | `for _ in 0..<3 { ... }` |  |
| `sleep 5s` | `time.sleep(5s)` | `import "std:time"` |
| `fail "r"` | `fail("r")` | a prelude call (7.10) |
| `in_worktree origin/main { }` | `with git.worktree("origin/main") { }` |  |
| `in_sandbox S { }` | `with sandbox(S) { }` |  |
| `in_env { A "x" } { }` | `with env.vars({ A: "x" }) { }` |  |
| `in_parallel { }` | `parallel { }` |  |
| `afkd_stop web { wait true; timeout 5m }` | `afkd.stop("web", wait=true, timeout=5m)` | also `start`, `restart` |
| `afkd_trigger web` | `afkd.run("web")` |  |
| `afkd_stop self` | `afkd.stop(self)` |  |
| `afkd_quit` / `afkd_reload` | `afkd.quit()` / `afkd.reload()` |  |
| `afkd_queue heavy { parallelism 1 }` | `afkd.set_capacity("heavy", 1)` |  |
| `yes` `on` `1` / `no` `off` `0` | `true` / `false` |  |
| `every 2m..3m` | `every 2m~3m` |  |
| `read_only "/usr" "/etc/ssl"` | `read_only "/usr", "/etc/ssl"` |  |
| `\` line continuation | brackets or parentheses; on a $ line, \\ still continues the command |  |
| `model opus`, `skills a b` | `model "opus"`, `skills "a", "b"` | strings are quoted |
| `days mon tue` / `at "09:00"` | `day Mon, Tue` / `at "09:00"` |  |
| `day 1 first-mon last` | `day 1, First_Mon, Last` |  |
| `env { NAME "v" }` | `env { NAME: "v" }` |  |
| `trigger webhook { id "s"; listen "a" }` | `service(webhook)` + `secret "s"` + `listen "a"` |  |
| `runs_dir "/x"`, `bind { listen; password }` | `daemon { runs_dir; listen; password }` | package main only |
| `top { ... }`, `keys { ... }` | dropped: `afkd top` takes no settings |  |
| `plugin NAME { ... }` | `plugins/@scope/name.afk` |  |

Renamed settings, values and fields:

| Before 1 | 1 |
| --- | --- |
| `# comment` | `// comment`, `/* block */` |
| `@{x}` in strings, `@@{` escape | `#{x}`, `##{` escape |
| `"""..."""` | backtick fence: `` ` `` on its own lines, or ``` `` ``` when the text holds backticks |
| `tools` and `allowed_tools` / `disallowed_tools` | `allow` / `deny`: `allow` lists the tools by name and the rules, and afkd splits it (210) |
| `permission_mode acceptEdits` / `bypassPermissions` / `dontAsk` | `Accept_Edits` / `Bypass_Permissions` / `Dont_Ask` |
| fswatch `glob` | `match` |
| `daily`/`hourly` `days` | `day` |
| tracker `poll_interval` | `every` |
| webhook `id` | `secret` |
| `stop_on_error` | `stop_on_fail` |
| `persist_runs false` | `keep_runs On_Fail` |
| `@{run:name}` | `run.id`, on the run parameter |
| `@{run:thread}` | `session=Per_Item` |
| `@{run:duration}` / `cost` / `turns` | `outcome.duration`; cost and turns per agent reply |
| `read_write "@{run:scratch_dir}"` | nothing: every sandbox binds the scratch dir |
| copies `develop`, `develop+1` | `develop.0`, `develop.1` |
| `afkd fire` | `afkd run` |
| `afkd force` | `afkd stop --abandon` |
| `run_cmd "git merge-base --is-ancestor A B"` | `match git.is_merged("A", into="B") { .ok(merged) => …; .err(err) => … }` |

### 20.3 Behavior that changes

- **Case.** `Afkd::Develop` and `afkd::develop` were one name; now references must match the declaration exactly. On-disk names follow the identity exactly (3.6).
- **Quoting.** The old `run_cmd "rm @{path}"` spliced `path` into the shell raw. On a `$` line, `#{path}` is shell-quoted as one argument. `sh("...")` still splices raw; `exec([ "rm", path ])` passes each item as one argument. A command from before 1 that relied on a value becoming shell syntax (a glob, a pipe) behaves differently on a `$` line (20.6).
- **Nested namespaces.** The old `a::b::c` drew nested dashboard groups. Packages are flat: the group is the package name.
- **What loads.** The language before 1 loaded every included file. The afk language 1 loads the entry file's directory and the package directories its imports reach; nothing else under the config directory is read (3.3).
- **Stricter errors.** Invalid agent `timeout`, `listen` without `password`, the boolean spellings of the language before 1 and relative paths that it accepted silently or leniently are now errors.
- **Failures you can inspect.** The language before 1 could only branch on success. Results can be assigned and inspected without failing the run (7.9).
- **Recursion.** Workflows that call each other in a cycle become procs that do, and they run: at most 256 proc calls are open at once on a run's path, and a call past that fails the run (8.2).
- **`keys`.** The old `keys { … }` blocks are dropped: `afkd top`'s keys are built in.
- **Plugin config.** Companion plugins read `plugins/@scope/name.afk` instead of a `plugin` block, delivered the same way, and run whenever installed rather than once a block names them.

### 20.4 Step by step

1. Back up the config directory.
2. Pick packages: one directory per old namespace (`Shop::` becomes a package directory such as `shop/`, package `shop`). Un-namespaced definitions go to package main, beside the entry file.
3. Rewrite the entry file as `daemon.afk`, with one `import` per package it uses, by its path from the config root. Move `runs_dir` and `bind` into its `daemon` block. Every other converted file ends in `.afk` too.
4. Drop `top` and `keys`: `afkd top` takes its daemon as `@host` and asks for the password. Move each `plugin` block into `plugins/@scope/name.afk`. An installed companion that no old `plugin` block named starts running in the afk language 1 (16.1): uninstall it if it should not.
5. Convert constants, maps and `foreach` (20.2): constants and maps become `UPPER_SNAKE` (2.4). Give map row values names. Write each `foreach`-made definition out.
6. Convert `queue`, `sandbox` and `agent` definitions to `name :: kind` form; flatten `worker` blocks.
7. Convert workflows to procs and their steps to calls and `$` lines. Merge duplicated workflows into parameterized procs where it helps.
8. Convert services: kind into the header, trigger keys flattened, `init`/`run`/`cleanup` to `on_start proc()`/`on_run proc(run)`/`on_stop proc()`, each slot naming its kind's parameters, with the run passed to every proc that reads it (12.6), `persist_runs` and priority bags rewritten.
9. Rewrite syntax: quote every string value; comma every list, and bracket it outside a settings line; `true`/`false`; `!` `&&` `||`; `//` comments; `#{}` interpolation; backtick fences for `"""`.
10. Check every converted command that interpolates a value (20.3, Quoting).
11. Run `afkd validate` and fix every error, starting with case mismatches and unknown names.
12. To keep history, rename run directories and worktree branches from the old `<ns>__<name>` to the identity `<pkg>.<name>` (`runs/shop__build/` to `runs/shop.build/`), and copies from `+N` to `.N`. afkd renames nothing, so do it by hand, one `mv` per service; skipped, every service starts with an empty history under its new identity, and the old `runs/<ns>__<name>/` directories stay until you delete them.
13. Run `afkd doctor`, then reload the daemon. If you renamed run directories, confirm with `afkd runs` that each service still lists its history from before 1.

### 20.5 Before and after

Before 1:

```
const REPO "/srv/widgets"

sandbox repo_only {
  network    "localhost:*"
  read_write @REPO
  read_only  "/usr" "/etc/ssl" "/etc/resolv.conf"
}

agent builder {
  timeout 45m
  worker claude { model opus; effort high }
}

agent critic {
  timeout 20m
  worker claude {
    model            opus
    effort           max
    disallowed_tools Edit Write "Bash(git push *)"
  }
}

workflow task {
  times 3 {
    run_agent builder { prompt """Implement the next item in TODO.md.""" }
    run_agent critic  { prompt """Review the tree. Write review.ok to $AFKD_SCRATCH_DIR if sound.""" }
    if is_file "@{run:scratch_dir}/review.ok" { break }
  }
  if not is_file "@{run:scratch_dir}/review.ok" {
    fail("the critic never signed off")
  }
  run_cmd "git commit -am 'automated change'"
}

service roadmap {
  work_dir @REPO
  sandbox  repo_only
  trigger interval { every 30m }
  run { run_workflow task }
}
```

The afk language 1:

```
REPO :: "/srv/widgets"

repo_only :: sandbox {
  network    "localhost:*"
  read_write REPO
  read_only  "/usr", "/etc/ssl", "/etc/resolv.conf"
}

builder :: agent(claude) {
  timeout 45m
  model   "opus"
  effort  High
}

critic :: agent(claude) {
  timeout 20m
  model   "opus"
  effort  Max
  deny    "Edit", "Write", "Bash(git push *)"
}

task :: proc(run: afkd.Run) {
  for _ in 0..<3 {
    match ask builder("Implement the next item in TODO.md.") {
      .ok(_) => { }
      .err(e) => fail("builder: #{e.message}")
    }
    match ask critic("Review the tree. Write review.ok to $AFKD_SCRATCH_DIR if sound.") {
      .ok(_) => { }
      .err(e) => fail("critic: #{e.message}")
    }
    if fs.is_file("#{run.scratch_dir}/review.ok") { break }
  }
  if !fs.is_file("#{run.scratch_dir}/review.ok") {
    fail("the critic never signed off")
  }
  $ git commit -am 'automated change'
}

roadmap :: service(interval) {
  every 30m

  work_dir REPO
  sandbox  repo_only

  on_run proc(run) { task(run) }
}
```

The sandbox of the afk language 1 lists no scratch path: every sandbox binds the run's scratch dir (10.1). The example from before 1 forgot it, which validate warned about.

### 20.6 Converting by hand

There is no converter, as a CLI command or otherwise (ADR-0069): configs are converted by hand with 20.2, by a person or by an agent reading this guide. Nearly all of it is mechanical. An old `run_cmd` without `@{...}` becomes a `$` line. One with `@{...}` becomes `sh("...")` with `#{...}`, which keeps the old unquoted behaviour, matched with `match r { .ok(_) => { }; .err(e) => fail(e.message) }` to keep the old stop on a failure (7.9); switch it to a `$` line, with options where it needs them, where quoting is what you want (20.3). Every old step that stopped the run on a failure (`run_agent`, `create_dir`, a plugin call) is likewise checked, or dropped with `_ =` where the failure should not matter: `afkd lint` reports each call whose value is never used. The judgment calls are naming map row values (or using a struct, 5.8), list splices, case fixes where old spellings disagreed, and package boundaries.

## 21. Implementation checklist

### 21.1 Grammar sketch

Informal EBNF. Newlines are terminators outside `( )`, `[ ]` and map braces, and after a settings line's `,`.

```
file        = [ "#!" RAWLINE NL ] { comment | NL } { import } { toplevel } ;   (* "#!" only on line 1, 2.1 *)
import      = "import" STRING [ "as" IDENT ] term ;   (* STRING: a path, "@scope/name", "afkd", "std:pkg", "svc:kind" or "ai:kind", 3.4 *)
toplevel    = decl | daemon | test ;
test        = "test" STRING block ;   (* STRING: plain, no "#{"; "test" starts a test only before a STRING, 3.8 *)
decl        = IDENT [ "[" IDENT { "," IDENT } "]" ] "::" ( proc | proctype | struct | enumdecl | type | defn | structbody | expr ) term ;   (* the brackets: type parameters, only on a proc, a struct or a type alias, and only at the top level, 8.7; "type": an alias, whose name is type-cased and whose value reads as a type to the end of its line, 5.12 *)
struct      = "struct" "{" field { "," field } [ "," ] "}" ;
field       = IDENT ":" type [ "=" expr ] | IDENT ":=" expr ;   (* a default, 5.8 *)
enumdecl    = "enum" "{" member { "," member } [ "," ] "}" ;
member      = IDENT [ "(" type { "," type } ")" ] ;   (* the types of the values it carries, no names, 5.2 *)
proctype    = "proc" "(" [ tparam { "," tparam } [ "," ] ] ")" [ "->" rets ] ;   (* positional names do not count, 5.1; a proc with no block after it, an alias, 5.12 *)
tparam      = "mut" IDENT ":" type | [ "~" ] IDENT ":" type [ "=" "_" ] ;   (* mut: the caller's variable, positional with no "= _", 8.1 *)
structbody  = qname body ;   (* a struct constant: the "{" on qname's line, not a struct literal's, 5.11: no IDENT ":", no field alone *)
defn        = ( "queue" | "jail" ) [ body ]
            | "service" "(" qname ")" [ body ]
            | "agent" "(" qname ")" [ body ] ;   (* an agent is a constant, 9.1; "queue" and "jail" are a definition bare or with a body, else a package's name, 22.144 *)
qname       = IDENT { "." IDENT } ;
proc        = "proc" "(" [ params ] ")" [ "->" rets ] block ;
rets        = "!" | type { "," type } ;   (* "!": a proc that never returns, 22.87; a whole list is read only on a declared proc, a proc-type alias and an inline proc on the right of ":=", "=" or "return", else one type, 8.1, 22.21; "(" T ")" "?" is T?, 5.1 *)
params      = param { "," param } [ "," ] ;
param       = "mut" IDENT ":" type | [ "~" ] IDENT ( ":" type [ "=" expr ] | ":=" expr ) ;   (* ~ = named-only; mut: the caller's variable, positional with no default, 8.1 *)
type        = ( "int" | "float" | "bool" | "str" | "duration" | "list" "[" type "]"
            | "map" "[" type "," type "]" | "result" "[" ( type | "nil" | "_" ) "," type "]" | proctype | "(" type ")"
            | qname [ "[" type { "," type } "]" ] ) [ "?" ] ;   (* "_": a parameter's own type only, as in res: result[_, E], 5.4; qname: struct, enum, type alias, handle, agent, afkd.* or other std type; "[" … "]": a generic struct's or alias's types, 5.8; an agent or session type takes none, 9.3; "?": T?, 5.7, binding to the nearest type *)
daemon      = "daemon" body ;
body        = "{" { setting } "}" ;
setting     = IDENT ( value | body ) term | slot ;       (* schema decides which; a "{" is read as a map or a body from its first entry, 4.3 *)
slot        = IDENT "proc" "(" [ sparam { "," sparam } [ "," ] ] ")" block ;
sparam      = IDENT [ ":" type ] ;   (* type optional, from the kind; a slot is passed copies, so it takes no mut, 8.1 *)
value       = expr { "," { NL } expr } | expr "~" expr ;   (* two items or more: a list, 4.3; "~": a jitter range, 4.3 *)

block       = "{" { stmt } "}" ;
stmt        = ( [ "mut" ] IDENT { "," [ "mut" ] IDENT } ":=" rhs | [ "mut" ] IDENT ":" type "=" rhs
            | lvalue { "," lvalue } "=" rhs | ifstmt | matchstmt | forstmt | par | jailed
            | "with" expr block | "return" [ rhs { "," rhs } ] | "break" | "continue"
            | block | decl | expr ) term   (* IDENT includes "_"; decl: 4.4; fail(…) is an expr; one assignment form, "=", 22.138 *)
            | shellval NL ;   (* a $ line *)
rhs         = expr | shellval ;   (* a shellval only last, in a statement starting its line *)
shellval    = "$" [ "(" args ")" ] RAWLINE { "\" NL RAWLINE } ;   (* raw shell to end of line; the "(" right after the "$", args sh's named options, 7.11 *)
lvalue      = IDENT { "." IDENT | "[" expr "]" } ;
ifstmt      = "if" [ pattern ":=" ] expr block [ "else" ( ifstmt | block ) ] ;   (* "pattern :=": the block runs when the pattern takes the value, 7.4 *)
jailed      = "jailed" IDENT [ "." IDENT ] block ;   (* a jail, or a package's and its jail, 22.146 *)
matchstmt   = "match" expr "{" { arm term } "}" ;   (* "match" where a statement starts, 7.12 *)
arm         = pattern [ "if" expr ] "=>" [ NL ] stmt ;   (* a "=>" ending its line takes its statement from the next, 7.12 *)
pattern     = "_" | "mut" IDENT | IDENT [ "(" [ place { "," place } [ "," ] ] ")" ] ;   (* a bare IDENT is a member, or binds the whole value as the last arm, 7.12; members are bare, 22.148 *)
place       = [ "mut" ] IDENT | "_" | STRING | INT | "true" | "false" | "nil" | "[" "]" | "{" "}" ;   (* a literal place: a plain STRING, no "#{", and only the empty list and map, 7.12 *)
forstmt     = "for" binds "in" ( expr | range ) block ;
binds       = ( IDENT | "_" ) [ "," ( IDENT | "_" ) ] ;
range       = expr "..<" expr ;
par         = "parallel" [ "(" "max" "=" expr ")" ] ( block | forstmt ) ;

expr        = orx ;
orx         = andx { "||" andx } ;
andx        = cmp { "&&" cmp } ;
cmp         = coal [ ( "==" | "!=" | "<" | "<=" | ">" | ">=" ) coal ] ;   (* comparisons do not chain, 6.3 *)
coal        = pipe { "??" pipe } ;
pipe        = add { "|>" add } ;   (* right side a name or a call, 6.8 *)
add         = mul { ( "+" | "-" ) mul } ;
mul         = unary { ( "*" | "/" ) unary } ;
unary       = ( "-" | "!" ) unary | postfix ;
postfix     = primary { "." ( IDENT | INT ) | "[" expr "]" | "[" type { "," type } "]" call | call } ;   (* ".INT": a service's instance copy, 12.5; "[" type "]" call: a generic proc's types, or a proc that takes a type, before its call, 8.7 *)
call        = "(" [ args ] ")" ;
args        = arg { "," arg } [ "," ] ;
arg         = [ IDENT "=" ] [ "mut" ] ( expr | type ) ;   (* mut: passes the variable a mut parameter is, 6.6 *)
primary     = INT | FLOAT | DURATION | STRING | FENCED | "true" | "false" | "nil" | "self"
            | IDENT | list | map | slit | "(" expr ")"
            | ifstmt | matchstmt | "with" expr block | jailed | par | inline | ask ;   (* a value is the block that runs: 7.4, 7.12, 7.8, 22.146, 7.7, 22.62; members are bare, 22.148 *)
ask         = "ask" primary { "." ( IDENT | INT ) | "[" ( expr | type ) "]" } call ;   (* an agent or a session called, 9.3; the run ends at the first call, so what follows it applies to the reply; "[" type "]": the reply type of this call, 9.3, an index when its type's head names a value, as in ask crew[i](p) *)
inline      = "proc" "(" [ iparam { "," iparam } [ "," ] ] ")" [ "->" rets ] block ;   (* a proc as a value, 22.21 *)
iparam      = param | "mut" IDENT | [ "~" ] IDENT ;   (* an inline proc may leave a type out: it is read off the proc type the value fits, 22.21 *)
list        = "[" [ expr { "," expr } [ "," ] ] "]" ;
map         = "{" [ key ":" expr { "," key ":" expr } [ "," ] ] "}" ;
slit        = qname [ "[" type { "," type } "]" ] "{" [ sinit { "," sinit } [ "," ] ] "}" ;   (* "[" … "]": a generic struct's types, 5.8 *)
sinit       = IDENT [ ":" expr ] ;   (* IDENT alone: IDENT ":" IDENT, 5.8 *)
key         = IDENT | STRING ;
term        = NL | ";" | (* before "}" *) ;
```

Settings bodies are parsed schema-directed: the definition's kind is in its header, so the parser knows for each key whether it takes a value, a nested settings body, a map or a slot. An agent's block is a settings body parsed like any other, its keys typed by its kind's schema. Unknown keys are parsed as values for error recovery and reported by the checker.

The sketch holds what the parser reads and the checker accepts, and nothing it refuses. A form the parser reads only to refuse it with a hint is not in it: `+=` and its like, `fail "x"`, a `~name=` argument, `<-`, `elif`, `in` as an operator (membership is a call, 22.24), a `.Member` value or pattern, `sandbox`, `map[int]`, a parenthesized return list `-> (A, B)`, a slot written without its `proc`, an agent's `-> T` or `claude.agent[T](…)`, and an agent declared by its call, `critic :: claude.agent(…)`, or as a local's block, `x := agent(claude) { … }`.

### 21.2 Work items

**Lexer and parser**

- [x] Tokens: `::` `:=` `->` `??` `?` (the optional type's mark) `!` `&&` `||` `~` (named-only marker and jitter range) `..<` `#{` `##{`, keywords `struct` (5.8), `enum` (5.2) and `nil` (5.7), the enum value `Member`, written bare, durations, backtick fences with closing-fence dedent, `//` and nested `/* */` comments, `#!` on line 1 (reference §1.1–§1.8, §2.4, §2.6)
- [x] `$` commands: raw rest of line, shell-quoted `#{}`, `\` continuation, `sh`'s options in `$(…)`, a statement or the right side of `:=`, `=`, `return` (reference §4.10)
- [x] Statement and settings terminators, `;` enforcement, comma and trailing-comma enforcement (reference §1.3)
- [x] Schema-directed settings parsing with recovery; full-file error collection (reference §5.3 and §16.1)
- [x] Source spans on every node for 18.1 diagnostics (reference §16.2)

**Loader**

- [x] Package directories per 3.1-3.3: the config root as `main`, path imports, one name per loaded package (reference §12.1–§12.3)
- [x] Import graph: missing directories, cycles, import of `main` (reference §12.4)
- [x] Plugin registry from installed manifests; default `@local` scope for unscoped installs, reserved-word checks; per-file plugin imports, `as` on any import (reference §13.1–§13.2)
- [x] Std imports (3.4): the runtime's own package and the `std`, `svc` and `ai` collections, per-file `import "afkd"`, `import "std:<pkg>"`, `import "svc:<kind>"` and `import "ai:<kind>"` with `as`, and a std name without its import an error naming the import (reference §12.5)
- [x] Plugin config file loading (reference §13.9)

**Resolver and checker**

- [x] Scopes per 3.5; shadowing and case-only-duplicate errors (reference §12.6)
- [x] Type checker for 5 and 6, including enum membership, `T?` and narrowing, `??` and its left side, reply types per kind, `afkd.*` built-in types with no subtyping (reference §2 and §3)
- [x] Constant evaluator with cycle detection (reference §5.2)
- [x] Local definitions (4.4): block scopes, top-level-only kinds, load-time reads, no capture, hoisting under `<owner>::<name>` (reference §5.4)
- [x] Proc checks: return paths; slot signatures against trigger kinds; struct declarations and literals; handle types from manifests (reference §6, §10.3, §2.5 and §2.10)
- [x] Every check in 18.2 and warning in 18.3, one golden test each (reference §16.3–§16.5, whose cases are the conformance suite's)
- [x] Record types, once parked: structs with field defaults (reference §2.5) and struct constants (reference §5.3)

**Runtime**

- [x] Expression evaluator and per-run local frames with value semantics (reference §2.12 and §17.5)
- [x] The `result[afkd.Process_Result, afkd.Process_Error]` of `sh`: stdout, stderr and duration on both sides, message and code on the `.err`; capture=false streaming; per-call cwd and env; $ lines with shell-quoted interpolation; instance copies named develop.N (reference §2.8, §4.10, §10.6 and §14.2)
- [x] No call fails the run by itself (7.9); the unread-result error and the unused-value warning (reference §4.13 and §4.2)
- [x] At most 256 proc calls open at once on a run's path, a call past it the fault naming the proc and the depth (8.2) (reference §6.3)
- [x] Run slots receive `afkd.Run` and the kind's payload, with no ambient run; post-run hooks receive `afkd.Outcome`; `self` only inside a service's slots; `session` `Fresh`/`Per_Item`/`Shared`; the scratch dir bound in every sandbox (reference §10.3, §10.7, §7.5 and §8)
- [x] Agent and session calls return a result of their kind, a plugin kind's declared reply type in its `.ok`; per-run spend on the agent and the session (reference §7.3–§7.5)
- [x] `with` scopes with guaranteed teardown; `env.vars` overlay stack; `git.worktree` as scope, and a config's own proc that returns an `afkd.Scope` as a withable of its own, once parked (reference §4.12, §14.4, §14.5 and §14.6)
- [x] `parallel` blocks and loops with `max`, fail-fast cancellation, branch-local copies (reference §4.11)
- [x] Std functions of 14 mapped onto existing step implementations (reference §14)
- [x] Qualified identities and on-disk names per 3.6; dashboard groups by package (reference §12.7)
- [x] `keep_runs`, `priority` key, `daemon` block wiring (reference §10.5, §9.2 and §15.1)

**Plugins**

- [x] A proto 2 manifest: at most one main kind, checked at install; typed settings, enums, jitter flags, code slots with pre/post-run marking and parameter lists, action signatures with handle-typed parameters, handle types and their fields, withables, reply types, config schema (reference §13.3–§13.8)
- [x] Install refusals: non-identifier or reserved-word leaf, reserved service keys, more than one main kind, colliding names among a plugin's kinds, actions, withables and handle types, a `[[value]]` table (reference §13.3)
- [x] Actions callable as `leaf.action(...)`, taking their item's handle explicitly; the post-run `outcome` parameter (reference §13.5)
- [x] Hook action calls, each its own request over the plugin wire; afkd never retries one (13.8) (reference §11.9)
- [x] Companions run whenever installed (16.1); conf packs imported by `@scope/name` (16.6) (reference §13.9–§13.10)

**CLI and client**

- [x] `validate` and `doctor` on packages; diagnostics text and JSON (`docs/cli.md`)
- [x] `afkd top` reads no settings file; its keys are built in (the built-in keymap, `afkd_lang::Keymap`)
- [x] `afkd fire` renamed `afkd run`, `run` reserved again (`./run` for a file); `afkd force` becomes `afkd stop --abandon`; dashboard "run now"; keymap action `service_fire` renamed `service_run` (`docs/cli.md`'s `afk run` and `afk stop --abandon`)
- [x] Seeded starter config in the afk language 1 (`crates/app/assets/default-config.afk`)
- [x] No `afkd migrate`: conversion is manual (20.6)

**Docs and examples**

- [x] Rewrite `llms.txt` for the afk language 1, keeping its rule that every `conf` block validates (`llms.txt`)
- [x] Convert the gallery and `examples/` to package trees (`examples/`)
- [x] Update the concepts and glossary pages: proc, package, withable, result, reply, run (`docs/concepts.md` and `docs/glossary.md`)
- [x] Apply the 1.4 vocabulary across docs, CLI help, dashboard, status output, logs, error messages, plugin protocol and source identifiers (1.4, gated by `crates/cli/tests/no_retired_words.rs`)
- [x] CI check that fails on retired words (`fire`, `workflow`, `init`/`cleanup` as slot names, `namespace`, `include`) in user-facing strings and docs (`crates/cli/tests/no_retired_words.rs`)

### 21.3 Build strategy

The afk language 1 is built as a new crate, `crates/lang`, which the daemon does not use until step 15 of ADR-0083's build order (the 24 steps that implement this spec). From step 15, an entry file whose name ended in the language's extension loaded as the afk language 1, with the packages it imports, and any other entry file loaded as the language before 1, until step 23 deleted it. Since then an entry file that does not end in `.afk`, an `afkd.conf` among them, is refused and never read (2.1). This was a staging path for building the afk language 1, not a user-facing compatibility window: nothing converts a config from before 1 (20.6).

## 22. Decisions made in this spec, for review

The spec needed an answer to each of these to be complete. Each names the section it lives in and the obvious alternative. The records show a language file's extension as decision 232 spells it, `.afk`, an agent kind's import path as decision 236 spells it, `ai:claude`, and a service kind's as decision 237 spells it, `svc:daily`, whatever they were when they were written.

### 22.1 Syntax

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 1 | `\` line continuation removed (kept on $ lines, where it is the shell's); newlines are insignificant inside `( )`, `[ ]` and map braces | 2.3 | keep `\` |
| 2 | Backtick strings process interpolation but not escapes | 2.6 | process both |
| 3 | Ints and floats allow `_` separators; ints are 64-bit, floats IEEE doubles with digits on both sides of the point; no exponent or hex | 2.6 | exponent forms, `.5` |
| 4 | Compound durations (`1h30m`), units largest first and each once, and a `d` unit | 2.6 | one unit per literal, no `d` |
| 5 | Map keys may be quoted strings when not identifiers | 2.6 | identifiers only |
| 6 | "One or more" settings are lists, and take a single value too: `at "09:00"` is a list of one (amended by 100) | 13 | always brackets, even for one item |
| 7 | Monthly tokens use underscores: `first_mon` (`First_Mon` since 282) | 13.4 | quoted strings `"first-mon"` |
| 8 | `self.name` gives the service's qualified identity | 8.4 | no fields on `self` |
| 9 | `fail()` with no reason is allowed and reads `failed` | 7.10 | reason required |

### 22.2 Modules

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 10 | A package is exactly one directory, named by it, with no `package` line, so every file beside the entry file is package main | 3.1, 3.2 | a `package` line naming the package; several packages per directory |
| 11 | Imports are per file | 3.4 | per package |
| 12 | Imports are paths from the config root, nothing else is read, and symlinks are followed; `plugins/` is never a package path | 3.3, 3.4 | scan the tree and import by package name |
| 13 | Qualified identity is `pkg.name`; on-disk `<pkg>.<name>`; afkd does not rename the old `<pkg>__<name>` directories, an operator may by hand; nested namespaces flatten | 3.6, 20.4 | nested packages by directory path |
| 14 | In one file, a plugin name equal to an imported package is an error; a std import of the same name is renamed with `as` (amended by 22.11). Superseded by 151: either import may be renamed with `as` | 16.2 | plugin wins, warn |
| 15 | Plugin kinds: a plugin may mark one main kind (install refuses more than one), written as the bare leaf; all others are `<leaf>.<kind>` with no platform prefix | 16.3 | every kind qualified |

### 22.3 Types and semantics

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 16 | No truthiness: conditions take only `bool`; results, replies and errors need a `nil` check | 5.5 | strings and lists truthy when non-empty |
| 17 | Results, errors and replies are ordinary types: passed, returned and stored like any value; only `afkd.Scope` is bound to `with` | 5.1, 5.4, 5.10, 7.9 | results and replies only as locals |
| 18 | A string is not an enum value, nor an enum value a string: the checker keeps them apart, and only `"#{t}"` converts | 5.2 | implicit conversion both ways |
| 19 | `list + list` concatenates, replacing `@LIST` splicing | 6.2 | a spread form `[ ..TRUST, "x" ]` |
| 20 | Int `/` truncates; overflow and division by zero fail the run, a NaN or infinite float too; an int and a float never mix implicitly, as in Odin | 6.2 | widen an int to a float implicitly |
| 21 | Locals may not shadow package-level names either. Superseded by 256: a local or a parameter may shadow a top-level, imported or prelude name, `afkd lint` warning where its proc or slot reads that name too | 3.5, 7.2 | block-level rule only |
| 22 | Loop variables cannot be assigned | 7.5 | mutable per iteration |
| 23 | Map iteration is in byte-wise key order | 7.5 | declaration order |
| 24 | An expression statement must be a call or a send. Superseded in part by 194: a value stands alone as the last statement of a block whose value is used | 7.9 | allow and warn |
| 25 | `parallel` branches get copies of outer locals and may not assign them; cancellation grace is 10s | 7.7 |  |
| 26 | Recursion is forbidden, checked on the call graph. Superseded by 230: a proc may call itself, up to 256 proc calls open at once on a run's path | 8.2 | allow with a depth limit |
| 27 | Positional parameters with defaults come after those without; `~` named-only parameters come last | 8.1 | any order, since named args exist |
| 28 | `fs.is_file`, `fs.is_dir` and `fs.exists` return `bool`, not an error: they cannot fail, only answer. `git.is_merged` was one of them; superseded for it by 136 | 14.2, 14.5 | return an error like the old guard steps |
| 136 | `git.is_merged` returns `(bool, git.Error?)`, always two values: `true, nil` when merged, `false, nil` when not, and `false` with an error whose `message` is git's exit status and stderr when git cannot answer. It has no one-value form, and that error's hint writes `merged, err := git.is_merged(…)` | 5.4, 7.9, 14.5 | `bool`, failing the run when git cannot answer |
| 29 | `fs.read_file()` always returns two values, its text and an `fs.Error?`; there is no one-value form | 14.2 | return the error alone |
| 30 | A claude reply's `cost` is a `float` of US dollars, as claude reports it | 9.3 | a formatted `str` (`$0.42`), or int cents, which lose fractions of a cent |
| 31 | `len`, `delete_key`, `int` and `float` join the prelude | 6.7 | methods or a `list`/`map` namespace |
| 32 | `sh` timeout: SIGTERM to the process group, SIGKILL after 10s | 14.1 | configurable grace |

### 22.4 Stricter than before 1

| # | Decision | Section | Behavior before 1 |
| --- | --- | --- | --- |
| 33 | An invalid agent `timeout` is an error | 9.1 | fell back to 1h silently |
| 34 | `permission_mode default` alias removed | 9.1 | loaded as `manual` |
| 35 | `listen` without `password` is an error | 17.1 | endpoint silently disabled |
| 36 | Sandboxed service with an unbound `work_dir` warns | 10.1 | silent |
| 37 | The dashboard's keys are built in | 20.3 | a `keys` block |
| 38 | `sandbox` serves as kind, setting and prelude function, and `queue` as kind and setting; `daemon` is the settings-block word and, imported, a std package, but is no longer reserved (22.11; amended by 196: the daemon's calls are `afkd`'s, so `daemon` is the settings-block word alone) | 2.5 | agreed as deliberate; listed for completeness |

### 22.5 Return values and discards

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 39 | `-> (T)` is `-> T`, and `afkd fmt` prints `-> T`; `-> ()` is an error | 8.1 | refuse one type in parentheses |
| 40 | `_ := expr` alone is an error; `_ = expr` drops a value | 7.2, 7.3 | accept both spellings |
| 41 | `_ = f()` drops every value of a multi-value call, with no count rule | 7.3 | require `_, _ = f()` |
| 42 | A multi-value call alone as a statement is the 7.9 discarded-value error; drop its values with `_ = f()`. Superseded by 145: it is the unused-value warning | 7.9 | allow the bare call |
| 43 | The targets of `a, b = f()` are what `=` takes: a local or parameter, a field or item of one, or `_` | 7.3 | bare names only |
| 44 | `return g()` in a two-value proc does not spread `g`'s values: it is one return-count error | 7.6 | spread a multi-value call into a `return` or call |

### 22.6 Optionals and nil

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 45 | A struct literal still sets every field; a `T?` field is written out, as `nil` when it has nothing | 5.8 | an omitted `T?` field defaults to `nil` |
| 46 | `nil` takes its type only from its context: an argument, a return, a field, an `=` to a `T?` place, a list item whose type is known, the other side of `==` or `!=`, a parameter default. `[ "a", nil ]` and `x := nil` are errors | 2.6, 5.7 | infer a `T?` from the other items or a later use |
| 47 | Narrowing goes through `&&`, `\|\|`, `!` and parentheses: `x != nil && x.f` reads `x` as a `T` on the right | 5.7 | a bare `x != nil` condition only |
| 48 | An `=` or destructuring to the local ends its narrowing from there on, and a `for` that assigns it anywhere has it un-narrowed in the whole loop; `+=` keeps it. Sound with no flow analysis, since `for` is the only back edge and a `parallel` branch assigns no outer local | 5.7 | full flow-sensitive narrowing |
| 49 | A read is judged by its value: off a constant with every key a literal (`SITES["blog"]["dir"]`, `SITES["web-ui"]`, `(SITES)["blog"]`) it is a plain `V`, its keys checked at load in code too, whatever parentheses wrap the base, a part of the path or a key. A computed key, a key taken from a name, a local's map and a map literal are `V?`. Superseded by 260: every map read is a `V?`, off a constant too, and a literal key path off a constant keeps its check at load | 5.7, 6.5 | the spelling decides: a parenthesized base is read at run time |
| 50 | `a ?? b` with `b` a `T?` is a `T?`, so `a ?? b ?? c` chains; `x ?? nil` is an error | 6.4 | require a plain right side |
| 51 | `m[k] += v` on a missing key still fails the run: a write reads nothing, so it is never `nil` | 7.3 | treat the missing key as the type's zero |
| 52 | `nil == nil` and `x == nil` with a plain `x` are errors; `afkd.Scope?` is refused as `afkd.Scope` is; a `map[T?]`'s read is a `T?`, never `T??` | 5.7, 6.3 | allow them as always-true or always-false |
| 53 | `env.get(name)` is a `str?` wherever it is written, so `h := env.get("HOOK")` then `h != nil` narrows, and a `str` setting asks for `?? …` | 5.7, 14.6 | a plain `str` read at load that `??` lets be unset |
| 124 | `env.get(name)` is the one read, evaluated when it is evaluated like any expression: in a constant at load, in code when the line runs. There is no implicit "required at load"; a config that needs a variable gives it a default or checks it | 14.6, 19.1 | keep `env.NAME` (a `str` read at load) beside `env[name]` (a `str?` read when evaluated), where the spelling picks the phase |

### 22.7 fs.read_file's error

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 54 | `_ = fs.read_file(p)` takes both values, so a missing file does not fail the run | 7.3, 14.2 | fail the run, as if only the text were dropped |
| 55 | The error's `message` is the reason alone (`no such file`, `permission denied`, `is a directory`, `not UTF-8 text`, else the host's text) | 14.2 | name the path in the error too |
| 56 | Only a destructuring and `_ =` take both values: `return fs.read_file(p)` is the text, so in a `-> (str, fs.Error?)` proc it is 44's return-count error. Superseded by 29: there is no one-value form, so `return fs.read_file(p)` is 6.6's one-value error in a `-> str` proc, and 44's return-count error in a two-value one | 7.6, 14.2 | spread both into a `return` |
| 57 | A bare `fs.read_file(p)` statement is 7.9's discarded-`str` error, not the multi-value one. Superseded by 29: a bare `fs.read_file(p)` is 42's multi-value statement error, whose hint drops the values with `_ =`; and by 145: that is the unused-value warning, with the same hint | 7.9 | name its two values |
| 58 | On failure the text is `""`, not `nil` | 14.2 | make the text a `str?` too |

### 22.8 `$` commands as values

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 59 | A `$` command is a value only as the whole right side of `:=`, `=` (`_ =` included) or `return`, in a statement that starts its line: inside no `(` or `[`, with no `{` or `;` before it on the line. Anywhere else it is a load error at the `$`, so `{ r := $ make }` is reported there, not as an unclosed `{` | 7.11 | accept a `$` wherever an expression goes, the command ending the line |
| 60 | `+=` and `-=` never take a `$` command | 7.3, 7.11 | append the command's output |
| 61 | `a, b := $ ls` is 7.2's count error: a `$` command is one value | 7.2, 7.11 | spread `stdout` and `stderr` |
| 62 | `afkd fmt` prints a `$` value as written from the `$` on, continuation lines included; only the blank before the `$` is canonical, so `x :=$ ls` prints `x := $ ls` | 7.11 | re-space the command |
| 63 | The value form captures stdout and stderr, as `sh` does by default, and still streams them to the run log; the statement form only streams | 7.11, 14.1 | capture both forms, or neither |

### 22.9 `afkd fmt` writes `sh` as `$`

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 64 | `afkd fmt` rewrites `sh("…")` to a `$` line or `$` value when the call is a statement or the whole right side of `:=`, `=` or a one-value `return`, and its one argument is a plain `"…"` string not empty, with no `#{…}`, control character (a newline or tab among them), blank at either end or trailing `\`. Superseded by 146 for the statement: a bare call stays as written | 7.11 | leave both spellings |
| 65 | A call with a comment inside its parentheses stays a call; a comment after it moves to the line above the `$` line | 7.11 | move the inside comment too |
| 66 | A string holding a literal `#{` (written `##{`) stays a call | 7.11 | re-escape it as `##{` on the `$` line |

### 22.10 Package error types

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 67 | An error's `path` is the path as the call was given it, not the one the current directory resolves it to, for every `fs` call `fs.read_file` included | 5.4, 14.2 | the resolved path |
| 68 | An error's `message` is what the result's `error` held: the step's fault for `fs.*` and `afkd.reload`, `quit` and the capacity calls, the bare reason for `fs.read_file`, `timed out after 30s` for a wait, the plugin's error for an action. Since no call fails the run by itself (143), there is no failure text beside it | 5.4 | a shorter message beside a longer failure |
| 69 | `afkd.Daemon_Error`'s `service` is the identity `start`, `stop`, `restart` and `run` named, and `""` for `reload`, `quit`, `get_capacity`, `set_capacity` and `reset_capacity` | 5.4, 14.3, 14.4 | a `service?`, `nil` when none |
| 70 | afkd provides `<leaf>.Error` for every imported provider plugin, whatever its manifest says, and install refuses a manifest declaring a handle type named `Error` | 5.4, 16.3 | let a declared handle type shadow it |
| 71 | `Process_Result` is a prelude type: a bare `Process_Result` names it after the file's package's own structs and enums, as a package's own `sh` would shadow the prelude's. Superseded by 22.11: it is `core.Process_Result`, a type of `import "core"` (amended by 196: `afkd.Process_Result`, of `import "afkd"`) | 5.1, 5.4 | keep it in `afkd` |
| 72 | Errors are not comparable with each other: `==` between two is refused, as between two `Process_Result`s; `err == nil` and `err != nil` work. They do not interpolate, and no literal builds one | 5.4, 6.3 | compare them field by field |
| 73 | A proc returning an error type, `E` or `E?`, is fallible on its own line as the call it wraps is: a non-nil error it returns fails the run with that call's failure text. Superseded by 143: no call fails the run by itself | 7.9 | only the std call itself is fallible |
| 74 | `.ok` and `.error` read off an error, `E` or `E?`, are reported as missing fields with a hint to test against `nil` and read `message`; the lowercase type word `result` is an ordinary unknown type | 5.4 | keep `afkd.Result` as an alias |

### 22.11 Std imports

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 75 | Nothing outside the keywords and the prelude is ambient or reserved: the runtime's types, `fs`, `git`, `env`, `daemon` and the compiled-in service kinds come from the `core` collection, imported per file, `import "core"` and `import "core:fs"` (amended by 168, by 195: `import "std:fs"`, and by 196: the runtime's types and the daemon's calls are `import "afkd"`, in no collection) | 2.5, 3.4 | keep them reserved, with imports as no-ops |
| 76 | `import "core"` binds `core`; each other std package binds its last segment, the five schedule kinds' packages included (amended by 156, and by 196: `import "afkd"` binds `afkd`) | 3.4, 13 | a `base:` collection for the runtime's types; `schedule.daily` |
| 77 | `afkd.*` becomes `core.*`, `Process_Result` `core.Process_Result` and `afkd.Webhook_Request` `webhook.Request`, so `afkd` is special nowhere (amended by 196: `core.*` becomes `afkd.*`, the runtime's own package). The agent types lived in `core` until the vendor collection landed (22.12) | 3.4, 5.10 | leave `afkd.*` special for agents |
| 78 | `as` renames any std import, clash or not (amended by 156). A std import's name equal to another import of the file is an error at the std import, so the fix is always its `as`. Superseded by 151: the error stays at the std import, but either import may be renamed, and every import, package or plugin, takes `as` clash or not | 3.4, 16.2 | `as` only on a clash, as plugins have it |
| 79 | `core` and any path with a `:` are always std imports; a directory directly under the root named `core` is no longer importable as `import "core"` (amended by 196: the path is `afkd`, and a root `afkd/` directory with a `.afk` file is a load error) | 3.4 | look for the directory first |
| 80 | A std name a file uses without importing its package resolves as it did when ambient, after the file's own names, packages and plugins, with one warning per file and missing import at its first use; a file that imports the package under another name gets no fallback. A later release makes the warning an error. Superseded by 157: the warning is an error | 3.4, 3.5, 18.3 | an error at once |
| 81 | The settings-only files take no imports, so a plugin's config file reads `env.get(…)` without one | 14.6, 16.4 | let settings files import |
| 82 | A plugin manifest keeps writing a slot parameter's type `afkd.Run` and `afkd.Outcome`: that is the plugin protocol, not the language | 16.3 | rename the wire with the language |
| 83 | A doc example of a fragment (a `decl` or `steps` block) is checked inside a frame that imports every std package the block does not declare, bind or import itself; a complete example carries its own imports | 3.4 | an import line in every fragment |

### 22.12 Agent packages

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 84 | The compiled-in agent kinds are packages of a second std collection, `vendor` (amended by 187: `agent`, and by 236: `ai`): `import "ai:claude"` gives `agent(claude)` (amended by 188: `claude.agent(…)`), `claude.Agent` and `claude.Reply`, and `ai:codex` the same for codex. No namespace is reserved, after Odin's collections | 3.4, 9.2 | `claude` and `codex` stay ambient |
| 85 | Every agent kind has its own agent type and reply type, and there is none shared: `core.Agent` and `core.Reply` are removed, an error at once whose hint names the kind's type. An agent keeps its kind in every local, parameter, loop variable and list item, so agents of two kinds share no type and a proc cannot take any agent. Superseded in part by 193: a call returns a result, and the reply types of claude and codex are gone | 5.10, 9.3 | a kind-neutral `core.Agent` and `core.Reply` that every agent and reply fits |
| 86 | A plugin's main worker kind gives `<leaf>.Agent` and `<leaf>.Reply`; any other worker kind `fast` gives `<leaf>.Fast_Agent` and `<leaf>.Fast_Reply`. The manifest declares only the reply's extra fields. Superseded in part by 193: a kind's reply type exists only when it declares reply fields, as a call's `Ok` | 9.3, 16.3 | one `<leaf>.Reply` per plugin |
| 87 | Install refuses a handle type named as one of the plugin's worker agent or reply types, as it refuses one named `Error` | 16.3 | let the handle type shadow afkd's |
| 88 | The `as` suggested for an agent import that clashes is `<kind>_agent`, `import "ai:claude" as claude_agent`; for a `core` package it stays `std_<name>` | 3.4 | `std_claude` |
| 89 | `agent(claude)` and `agent(codex)` (amended by 188: `claude.agent(…)` and `codex.agent(…)`) without their import, and the old `core.Claude_Reply` and `core.Codex_Reply` (or `afkd.`), load with the staging warning of 80, whose note now reads "a name from a std collection needs its import in each file that uses it" (amended by 157: an error) | 3.4 | an error at once |
| 90 | An unknown `ai:` package is an error whose note lists the two, `ai:claude` and `ai:codex` | 3.4 | the unknown-collection error |
| 91 | A local may be annotated, `name: T = value`; this reverses 5.3's "locals are never annotated" (constants still are). The proposal's example names a send's kind-specific reply type at the send, after Odin's `x: T = v`; the value must fit `T`, and `afkd fmt` keeps the annotation | 5.3, 7.2, 8.1 | `:=` only, the reply type named only in signatures |

### 22.13 Session values

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 92 | A conversation is a value opened with a proc of the kind's package, `claude.session_open(agent)` (amended by 187: `claude.session(agent)`), named type first as Odin's `strings.builder_make`; plain sends to an agent stay, governed by its `session` setting | 9.5 | a method, `coder.session()`; retire the setting |
| 93 | A key is the setting's key space, scoped by service and agent and used as given: `claude.session(coder, key="shared")` is the conversation `session Shared` keeps, and `@{run:` in a key is not substituted | 9.4, 9.5 | a key space of its own |
| 94 | A session opened without a key is keyed `<run token>/session-<n>`, `n` counted across the run's slots, procs and branches, so no other send can name it | 9.5 | a key the provider mints and afkd remembers |
| 95 | Sends on one conversation are serialized per conversation within a run, whichever handle they go through; a branch cancelled while it waits ends `stopped` without sending | 7.7, 9.5 | per handle; across runs too |
| 96 | `==` on sessions is true when they name the same conversation, the same agent and key | 5.10, 9.5 | identity of the `claude.session` call |
| 97 | No plugin worker kind has sessions yet: `<leaf>.session` on a plugin with worker kinds is a load error naming them, until a manifest field and the plugin protocol carry a session | 9.5, 16.3 | a no-op that sends cold |

### 22.14 Waiting

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 98 | Waiting moves to `time.sleep` in `import "core:time"`, after Odin's and Go's `time` packages: the top level keeps `sh` and the language's own helpers. `sleep` is no longer reserved, and a bare `sleep` that names nothing is an error whose hint writes the `time.sleep` call. Like every `core:` namespace, `time.` used without its import loads with the staging warning (amended by 157: an error) | 2.5, 3.4, 14.1, 14.8 | keep `sleep` in the prelude |

### 22.15 Text to numbers

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 99 | Text becomes a number with `strconv.parse_int` and `strconv.parse_float` in `import "core:strconv"`, named and placed as Odin's `core:strconv`. Each returns `int?` or `float?`, `nil` for text that is not one number once whitespace is trimmed; the digits and `_` are a literal's, and `strconv.parse_float` also reads `.5`, `1.` and an exponent, but never `nan` or `inf`. Superseded by 135: each returns the number and a `strconv.Error?` (amended by 203: `int.from_str` and `float.from_str` in `import "std:int"` and `import "std:float"`) | 6.7, 14.9 | a second `ok` value, as Odin's; widen `int(x)` to take a string |
| 135 | Every failure is an error value, and `T?` means absence only. `strconv.parse_int` and `strconv.parse_float` return `(int, strconv.Error?)` and `(float, strconv.Error?)`: on failure `0` or `0.0` and an error whose `message` is `not a number` or `out of range`. A parse has no one-value form, and `??` or `== nil` on one is a load error whose hint writes the destructuring. `afkd.Process_Result` keeps `.ok`, until 166 (amended by 203: the parses are `int.from_str` and `float.from_str`, each returning a result) | 5.4, 5.7, 6.4, 7.9, 14.9 | keep `int?` and `float?`, `nil` on failure |

### 22.16 Settings lists

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 100 | A settings line writes a list as its items with commas between them and no brackets, as it writes an enum as a bare word (amended by 254): `paths "docs", "README.md"`. A lone value of a list key is a list of one, a value that already is a list is that list, a trailing `,` carries the list onto the next line, and `[ ]` is the one bracketed form `afkd fmt` keeps. Brackets still load; code and constants keep them, where a bare comma list would clash with multiple values and call arguments | 2.3, 2.6, 4.3, 13 | brackets always |

### 22.17 Local definitions

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 101 | Enums may be declared in a block like structs: both are type declarations, and the proposal's list names neither as top-level-only. A local struct or enum is its own nominal type, distinct from a same-named one elsewhere | 4.4, 5.2 | enums at the top level only |
| 102 | A local agent, sandbox or proc is hoisted at load to an ordinary definition named `<owner>::<name>` (`review::critic`, `selfdev.review::critic`, nested `review::helper::critic`), shown only where an agent or proc name already is (the run tree, a worker task), never in `afkd status` or the dashboard | 3.6, 4.4 | created per run at proc entry; `.` as the separator, which clashes with package-qualified identities, or `/`, the session store-key separator |
| 103 | (replaced by 303) A hidden name already taken, by a same-named local in a sibling block or another slot of the service, gets `#2`, `#3`, … in source order. Reordering those blocks renumbers them, and a renumbered agent's `session <key>` and `shared` conversations start fresh, since a session is keyed by agent identity | 4.4, 9.4 | a suffix stable under reordering; an error for same-named locals in one owner |
| 104 | The local definitions of a templated proc or service existed once per expansion. Withdrawn with templated definitions: a `for` stands only in a proc or a slot (7.5), and generating definitions from data is parked (23) | 4.4, 7.5 | refuse local definitions under a template `for` |
| 105 | A local definition or proc that reads an enclosing local, parameter or loop variable is a load error whose hint adds a parameter; nothing is closed over | 4.4, 8 | closures over the enclosing values |

### 22.18 Writing a file

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 106 | `fs.write_file`'s error `message` is the bare reason, as `fs.read_file`'s is, and a missing parent reads `no such directory`: the file itself never has to exist, so only its parent can be missing | 5.4, 14.2 | the step-style `could not write <path>: …` |
| 107 | A write through a symlink that resolves replaces the file it points at, so the link stays a link; a dangling link is replaced like any path | 14.2 | replace the link with a regular file |
| 108 | An existing file keeps its permission bits; a new one gets the mode a plain write would, `0666` under the umask. A read-only file in a writable directory is replaced, since the rename needs only the directory | 14.2 | refuse a read-only target |
| 109 | A write is a node of its own in the run tree, `write_file <path>`, as `fs.make_dir` and the removals are; `fs.read_file` stays without one | 14.2, 19 | no node, as for a read |

### 22.19 Struct constants

These decisions were taken when a config declared its own settings types with a `schema` and filled each in with an instance. That declaration is gone: a struct (5.8) is the settings type and a struct constant (5.11) the filled-in value, so each row reads with "struct" for its schema, "struct constant" for its instance and "proc field" for its slot.

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 110 | A slot field's type is `proc(name: T, …)` or `proc(…) -> R`, a proc header's return grammar, each parameter named so a hint can write the whole signature. Amended by #125–#133: a proc type goes wherever a type goes; as a schema field's whole type it is still a slot | 5.11 | unnamed parameter types, `proc(int)` |
| 111 | An instance writes a slot's parameters, not its return type: `pick proc(xs: list[str]) { … }`, every parameter in order with the schema's type, names free, `_` skipping one, as a service's slot does (amended by 243: a type may be left out, and is then the schema's) | 5.11, 12.6 | the whole signature again, `-> T` included |
| 112 | A field is required when it has no default and is not a `T?`, and a slot when it returns a value; a slot field takes no default and is never optional | 5.11 | every field required, as a struct's |
| 113 | An instance's identity is a definition's (3.6), and each written slot runs as a proc named `<instance>::<slot>`, the run tree's call node; a slot left out has no proc, and calling it evaluates the arguments and does nothing | 3.6, 5.11 | a node named after the slot alone; calling a missing slot an error |
| 114 | A schema's slot is code a caller runs, walked as a proc's body: `self` is an error in it, and `run` is a plain name | 5.11, 8.4 | the running service as `self` |
| 115 | An empty schema is an error, as an empty struct is | 5.11 | allowed, as a marker |
| 116 | `name :: QName {` declares an instance when the `{` is on the name's line and does not open a struct literal (`IDENT :` first, a field alone after a type-like name, or `{}` touching the name), so `Target{ host: "x" }` stays a literal for the checker to refuse with a hint | 5.11, 21.1 | a keyword before the schema's name |
| 117 | A schema's values never compare and never interpolate: an instance is a named configuration, not data | 5.11, 6.3 | compare by identity |
| 118 | A schema slot's code is attributed like a proc's: the agents it names are used by every service that reaches it, through its instance or through any value of its schema's type | 5.11, 9.4 | per instance only, through a static call |
| 119 | §5.11 is a new section after 5.10, which the code cites by number, rather than a renumbering | 5 | schemas beside structs as 5.9 |
| 120 | A call through a value of a schema's type reaches every instance's slot of the name in the recursion check, so a cycle only an instance never passed could close is still refused; the engine has no recursion guard, and a load error naming the chain beats a stack overflow at run time. Amended by 230: recursion runs, under a depth limit the engine holds, and the reach counts only for which services use an agent (#118) | 5.11, 8.2 | no edge for such calls; a run-time depth fault |
| 121 | A slot's `_` parameter takes its argument and binds nothing, so the arguments after it keep their places | 5.11, 12.6 | refuse `_` in a schema's slot |

### 22.20 `fail` is a call

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 122 | `fail` is a prelude call, `fail(reason: str = "failed")`, taking any `str` expression, as Odin's `panic` is a built-in procedure; it never returns | 7.10, 14.1 | a keyword taking only a string literal |
| 123 | The name stays `fail`, not Odin's `panic`: `panic` reads as a bug, and a failed run is an ordinary outcome, such as a critic saying no | 7.10 | `panic` |
| 139 | `fail(…)` is typed `!` (amended by 223), which fits every type and joins to the other side, so it stands wherever a value is expected and `m[k] ?? fail("…")` is a plain `T`, as Odin's `panic` (`-> !`) and Go's `panic` do | 6.4, 7.10, 14.1 | `fail` a statement only |
| 140 | `x := fail()`, `a, b := fail()` and `_ = fail()` stay errors: nothing gives the value a type to bind (amended by 223: a call of a `-> !` proc too, the error naming its callee) | 7.10 | a local of type `!` |
| 141 | `fail`'s type is its alone: a name for the docs and diagnostics, not a type a program writes, and not a reserved word. Superseded by 223: the type is written `!`, and a proc may return it | 7.10 | a written return type on user procs |
| 142 | Code after a path ends is a warning, not an error: it is harmless, and an error would refuse a config mid-edit for a line commented out above it | 18.3 | an error |

### 22.21 Proc values

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 125 | A proc type's parameters are written `name: T`, as a slot's are, so a hint can write the whole signature, but only the types count: two proc types are one when their parameter types match in count and order and their return types match. There is no subtyping or variance between them (amended by 215: a `~` parameter's name counts, and a type writes `= _` where a call may leave one out, which a proc with more defaults fits) | 5.1, 8.1 | unnamed parameter types, `proc(str) -> bool`; names that count |
| 126 | `?` binds to the nearest type, so `proc() -> bool?` returns a `bool?` and `(proc() -> bool)?` is an optional proc; a type in parentheses is the type itself, and `afkd fmt` drops parentheses that change nothing. `-> (T)?` returns a `T?`, and `?` after several return types is an error rather than an optional proc | 5.1, 21.1 | `?` binding to the whole proc type; a mark after a list of returns meaning the proc |
| 127 | A proc type has no defaults and no named-only parameters, so a proc with a `~` parameter is a value of no proc type, and one with positional defaults is a value of its full signature, a call through it passing every argument. Superseded by 215: a proc type keeps a proc's `~` parameters and marks its defaults `= _` | 8.1 | defaults kept in the type; `~` parameters dropped from it |
| 128 | Prelude and std functions, plugin actions and withables, agents and a schema's slots are not values: only a named proc is, and a slot is still written inline, never filled with a named proc. Superseded for agents by 172: an agent is a value of its kind's agent type, never a proc value. Amended by 199: a slot takes a proc by its name. Amended by 203: `int.to_str` and `float.to_str` are also values, and by 205: `bool.to_str` too | 8.1, 5.11 | wrapping built-ins as values; a slot filled by name |
| 129 | Proc values neither compare nor interpolate, as schema values do not (#117): a proc is code, not data. A `proc(…)?` compares with `nil` only, and a struct with a proc field does not compare | 6.3 | compare by identity |
| 130 | A call through a value of a proc type reaches every proc of that type the program uses as a value anywhere, in any package (amended by 215: every proc whose type fits it), as a call through a value of a schema's type reaches every instance's slot (#120), in the recursion check and in deciding which services use an agent (#118). The check that a proc taking an `afkd.Run` is not called from `on_start` or `on_stop` (12.6) still follows only calls by name: a value's target is not known statically, and such a call faults at run time. Amended by 230: the reach counts only in deciding which services use an agent, since recursion is no error | 8.2, 9.4 | an edge only to the procs a value could hold by flow analysis; checking every same-typed value's target for an `afkd.Run` parameter |
| 131 | A schema's value field may hold proc values only inside a list or map, `checks: list[proc() -> bool]`; a field whose whole type is a proc type is a slot, so an optional one, `(proc() -> bool)?`, is the "never optional" error rather than a slot filled by name | 5.11 | an optional proc value field |
| 132 | A local constant may hold a local proc, `CHECKS :: [ helper ]` in a block, by the proc's hidden identity (4.4): a proc value is never a closure, so it carries no state of the code around it | 4.4, 8.1 | refuse local procs in constants |
| 133 | A call through a proc value takes no named arguments, since the type's parameter names do not count; each argument is passed in its place. Superseded by 215: a call through a value binds as a direct call does, `~` arguments by name | 6.6 | names bound by the type's spelling |

### 22.22 String `+`

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 134 | `+` joins two strings and `+=` appends; no implicit conversion, `"n=#{n}"` converts | 6.1, 6.2, 7.3 | strings built only by interpolation |

### 22.23 Plugin values

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 137 | Plugins expose no values: `<leaf>.<name>` read as a value is a load error and install refuses a `[[value]]` table. "Myself" is an action parameter's `default` or an action that takes no argument; other data the config supplies as a constant or `env.get` | 16.1, 16.3 | values filled by the trigger child's `hello`, readable only in that kind's services |

### 22.24 Membership

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 138 | Membership is a prelude call: `has_key(m, k)` for a map's keys and `contains(xs, x)` for a list's items. `in` keeps only the `for` header, and `in` as an operator is a load error whose hint writes the call. Being calls, neither is load-time, so a constant cannot test membership (amended by 217: both run at load, so a constant may test membership) | 6.3, 6.7 | keep the `in` operator; add `not_in` |

### 22.25 No call fails the run by itself

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 143 | No call fails the run by itself: `sh`, `git.fetch`, the `fs` writes, `afkd.*`, plugin actions, `<-` and procs returning their types return their value wherever they stand. Only a `$` line on its own, `fail`, a failed proc and the run-time faults end the run (amended by 227: each of them returns a `result[T, E]`) | 7.9 | the use-dependent rule: an unused failure fails the run, a used one does not |
| 144 | A call or send whose value is never used is a load warning (amended by 207: an `afkd lint` finding; by 297: a `result` is a load error), for every call, with a hint suited to the type; `_ = f()` drops the value on purpose and silences it | 7.9, 18.3 | a fault at run time (the use-dependent rule); a load error |
| 145 | The discarded-value error (a non-fallible value, or a multi-value call, alone as a statement) folds into 144's warning: one rule for every call (amended by 297: a `result` nobody reads is a load error, any other value stays the warning) | 7.9, 18.2 | keep it an error beside the warning |
| 146 | `afkd fmt` leaves a bare `sh("…")` statement as written, and still rewrites the whole right side of `:=`, `=` (`_ =` included) and a one-value `return` | 7.11 | keep rewriting the statement, which would turn a dropped failure into a failed run |
| 147 | A timed-out call is a failed result like any other; only a `$` line on its own fails the run on it | 7.9 | "a timeout on anything not assigned" fails the run |

### 22.26 Std writes every default

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 148 | A std parameter is optional only when its signature writes a default, as a proc's is: `afkd.*`'s `~wait: bool? = nil` and `~timeout: duration = 10m`, `claude.session`'s `~key: str? = nil`, and `sh`'s `~timeout: duration = 10m` (150) | 8.1, 9.5, 14.1, 14.3 | std-only optional parameters without a default, explained in the notes |

### 22.27 `sh` commands

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 149 | `sh`'s `cmd` also takes a `list[str]`, run through `/bin/sh` as `"$@"` with each item one positional argument, so a command built from data has a safe spelling that takes every option; it is shown as its items, shell-quoted (amended by 209) | 7.11, 14.1 | quoting `#{}` inside `sh` strings, which would make one string mean two things inline and in a variable; a separate exec-style call that bypasses `/bin/sh` |
| 150 | A `$` line, a `$` value, `sh` and `git.*` stop at 10m unless an `sh` call writes another `timeout`; `detached=true` has none; there is no spelling for no limit (amended by 222: a `$` line writes it in its options) | 7.11, 12.3, 14.1 | no default timeout, where a wedged command holds its run and the drain forever |

### 22.28 `as` on every import

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 151 | `as` renames any import, package, plugin (conf packs included) or std, whether or not anything clashes. In its file the import binds only the `as` name; the rename is per file, and a package's identity stays its directory's name (amended by 295: its whole path from the config root, so `as` still leaves it as it is). A clash of two bound names, or of one with a top-level name, is fixed by renaming either side, and the hints offer both | 3.4, 3.5, 16.2, 16.6 | `as` only on a plugin import whose leaf clashes in the file, and never on a package import (ADR-0083, amended 2026-09-28) |
| 152 | An `as` equal to the default name (`import "shared" as shared`) renames nothing: a warning at the `as` name, once per import, whose hint drops it. Name resolution raises it, so `afkd fmt` still formats the file | 3.4, 18.3 | an error; no diagnostic |
| 153 | A hint that renames a package import suggests its last segment and `_pkg`, `import "clients/acme" as acme_pkg`; a plugin's suggests its scope and leaf, `acme_trello`, and a std package's `std_fs` or `claude_agent`, as before | 3.4, 16.2 | a hint with no name in it |
| 154 | Two package imports binding one name, which only `as` can make (amended by 295: two packages with one last segment bind one name without `as`, as `harbor/webapp` beside `wharf/webapp` do; `import "shared" as util` beside `import "tools" as util` is the same error), are an error at the later one, with a hint renaming either | 3.4 | the later import wins |
| 155 | A default name the file imports under another name is unknown, with a hint naming the `as` name: beside `import "clients/acme" as acme_client`, `acme.QUOTA` is `write acme_client.QUOTA`, as a renamed std import's default already was; beside `import "@afkd/trello" as board`, `service(trello)` is `write service(board)` | 3.4, 3.5 | the "add import" hint, which would import the package twice |

### 22.29 One package per schedule kind

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 156 | The five schedule kinds are each their own std package, `core:interval`, `core:daily`, `core:hourly`, `core:monthly` and `core:manual`, binding its kind's name as `core:fswatch` does, so every std package binds a name and takes `as`. None wins over a plugin of its leaf: beside one, the import is the ordinary clash. `import "core:schedule"` is a load error whose hint writes, in its place, the imports of the schedule kinds the file writes bare. A setting's bare word stays the key's beside a std package of that name, so `permission_mode manual` beside `import "core:manual"` is the word (amended by 168) | 3.4, 3.5, 4.3, 13, 18.2 | keep `core:schedule` binding nothing, with its kinds written bare, `as` on it an error, and its kinds winning over a plugin of their leaf |

### 22.30 Std names need their import

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 157 | A std name used without its import, and a recognised misspelling of one, is a load error, once per file and missing import or spelling, whose hint writes the import or the name to write; the name still resolves as it did, so it is the only diagnostic. Configs carry their imports, so the staging of 80 and 89 ends (ADR-0069) | 3.4, 3.5, 13, 18.2, 18.3 | an unknown name with an import hint |

### 22.31 Maps are read with brackets

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 158 | In code a map is read and written with brackets, whatever the key: `m["b"]`, `m["b"] = v`. `m.b` on a map there is a load error, one per path, whose hint writes the whole path in brackets; a settings line keeps `m.b` (amended by 169). A dot in code therefore always reads a field, a member or a copy | 4.3, 5.6, 6.5, 7.3 | the key's spelling picks the syntax: `m.b` for an identifier key, with `m["b"]` an error |

### 22.32 A lone interpolation

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 159 | A string that is one `#{x}` and nothing else loads for every type that interpolates, a `str` included, and is `x`'s text: `"#{name}"` is `name`. No warning marks the redundant form, and `afkd fmt` leaves it as written, since it can tell `x` is a string only where the file shows it | 2.6, 18.2 | an error whose hint writes `x` |

### 22.33 Reading the clock

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 160 | `import "core:time"` reads the clock with Odin's names (amended by 175): `time.now() -> time.Time`, `time.since(t) -> duration`, and `time.to_unix(t) -> int` for Odin's `time_to_unix`; there is no plain `time.unix`, which in Odin builds a `Time`. A `time.Time` holds a wall-clock and a monotonic reading, as Go's does: `time.since` and the order read the monotonic one, so a clock change moves neither, and `to_unix` and `#{…}` the wall one, RFC 3339 in the daemon's zone | 2.6, 5.10, 6.3, 14.8 | a `time.unix()` that returns the seconds directly, or reading the clock through `sh("date +%s")` and `strconv.parse_int` |

### 22.34 Reading JSON

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 161 | `import "core:json"` reads values out of JSON text by a path (amended by 257: the getters go, and `json.decode` is the one way to read JSON), so a loop over an API's answer is written in afk: typed getters `json.string`, `json.int`, `json.float` and `json.bool`, each `(T?, json.Error?)`, and `json.strings` and `json.ints`, each `(list[T], json.Error?)`. A path is keys, `[n]`, `[]` and `["key"]`, nothing more. A value the path does not reach is `nil`, one of another type an error; in a list every item must be there. `json.int` refuses a number written with a fraction or an exponent rather than test its value, which past 2^53 a double cannot hold exactly. Each call parses its text again, within 16 MiB and 128 levels, and an object's last duplicate key wins | 5.4, 14.10 | a generic `json.decode` into a struct, or jq or python inside `sh`, or an agent asked to read the answer |

### 22.35 Reading the terminal

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 162 | `import "core:io"` reads the terminal: `io.read_line(prompt = "") -> str?`, its prompt on stderr and its line from stdin, terminal or pipe, `nil` at end of input. `io` is the terminal's streams and `fs` files and directories, as Rust splits `std::io` and `std::fs`. A service run has no user, so there it is `nil` at once, and no error: the call is reached from a service only at run time, and no call fails the run (143) | 3.7, 14.11 | a top-level `read_line`, `fs.read_line`, or a load error for a call a service can reach |

### 22.36 Writing to the terminal

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 163 | `core:io` writes to the terminal: `io.print(text)`, `io.println(text = "")` and `io.eprintln(text = "")`, one `str` each, formatted by interpolation, so there is no format string and no variadic call, and none is top-level. A script writes to its terminal; a service run writes where a `$` line's output goes, so one proc prints the same way from both. A closed stdout ends a script quietly with exit code 0, as a CLI piped into `head`; a service run never ends or fails on a print (143) | 3.7, 14.11 | Odin's variadic `fmt.println`, a format-string language, a top-level `print`, or `$ echo` |

### 22.37 A file with main and services

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 164 | A file with a `main` proc and services is a script when run by hand and a daemon config when the daemon loads it, so a file whose services are triggered by hand can also be run as a script. By hand each service is skipped with one warning (amended by 207: an `afkd lint` finding, which the run does not print); loaded by the daemon `main` is a proc nobody calls, with no warning. A std function has one signature in either load (amended 2026-10-30): a service or lane is the declared value, and by hand code outside the services cannot name one, since the script skips them. `afkd --install FILE` copies such a file into the config folder, validates and reloads | 3.7, 14.3 | an error at `main` saying to pick one; `main` naming services by a string in every load |
| 165 | A slot is a setting whose value is a proc: `on_run proc(run: afkd.Run) { … }`, every slot and hook alike, its parameter rules unchanged. `on_run` is a setting on the service, like `description`, so it is not declared with `::`, which names something in the package. The form `on_run(run: afkd.Run) { … }` is an error whose hint writes the `proc` in, and nothing rewrites old files | 4.3, 12.6 | `on_run :: proc(…)`, which reads as a package declaration; `on_run(…) { … }` kept, a slot unlike every other proc |

### 22.38 A failure is its error

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 166 | A failure is `r.error != nil` everywhere: an `afkd.Process_Result`, a reply and an `afkd.Outcome` drop `ok`, and their `error` is an error of their own domain, `nil` when it worked, as a std call's is: `afkd.Process_Error` (`message`, `code`) on a result, `claude.Error`, `codex.Error` or the plugin's `<leaf>.Error` on a reply, and `afkd.Error` on an outcome. Reading `ok` is an error whose hint writes `r.error != nil`, and a manifest may not declare a reply field `ok`. Their fields are read-only, so the `error` of a local or parameter narrows as the local would, the one field path that does; a call's, an item's and a struct field's do not. The field stays `error`, since afkd's fields are whole words. Superseded by 227 for a process result, which is a `result[afkd.Process_Result, afkd.Process_Error]` read with `match`; an outcome keeps its `error` | 5.4, 5.7, 5.10, 9.3, 12.6 | keep `ok` beside a string `error`; name the field `err`; narrow no field path, so every check copies `r.error` into a local first |

### 22.39 A block on a lane

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 167 | `with queue(heavy) { … }` runs one block on one place of a lane, a prelude withable like `sandbox(s)`, so a run that needs a lane for one step takes it for that step alone. The block waits in the runs' line at its service's `priority`, counts against the capacity, and on a lane the run already holds goes straight through, so a lane of one never waits on itself. The wait is part of the run and has no bound of its own; a stop ends it and fails the run at the `with`. A whole `on_run` in one `queue(…)` is an error whose hint is the service's `queue` setting, unless that setting names another lane. Two runs taking two lanes in opposite orders are not detected | 11.2, 15.1, 15.2 | the whole run on the lane only, through the service's `queue` setting |

### 22.40 The service kinds' own collection

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 168 | The seven compiled-in service kinds are a third std collection, `service` (amended by 237: `svc`): `import "svc:daily"` gives `service(daily)`, and `svc:webhook` gives `webhook.Request` too, each taking `as`. `core` keeps the runtime's own packages: `import "core:manual"` read like a manual, not a service kind, and the kinds now sit as the agent kinds do in `vendor`. `import "core:<kind>"` is a load error at the whole import whose hint writes the `svc` import, `as` and all, and the import still binds the kind, so it is the only diagnostic. A plugin's kinds still come from importing the plugin | 3.4, 13 | the kinds staying in `core`; the kinds in `vendor`, beside the agent kinds; `core:<kind>` as a plain unknown package, which would add a missing-import error at every `service(<kind>)` |

### 22.41 A setting reads a map with brackets

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 169 | A settings line reads a map key with brackets, as code does: `m.b` on a map in a setting, in an interpolation too, is 158's error with its hint, and a dot still reads a struct's or an instance's field, a handle's or a package's member. No version has been released, so the dotted form is not kept (ADR-0069) | 4.3, 6.5 | a settings line reads `m.b` as well as `m["b"]` |

### 22.42 An agent's reply type

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 170 | An agent declares its reply's type, `agent(kind) -> T` (amended by 187 and 188: `claude.agent[T](…)`; amended by 301: an agent takes no reply type, a call names its own), and the reply carries it as `value`, a `T?`. Without the arrow it is `-> str`, the text, and `reply.text` goes, so an answer is read one way; a manifest may not declare a reply field `text` either. `T` is JSON data, a struct, enum, list, map or optional of the primitives, on a claude or codex agent only, since the plugin wire carries no schema. afkd hands the CLI a schema with `T` under an object's `value`, claude's open form and codex's strict one, which writes a map as key and value pairs afkd folds back. The reply is decoded whole, strictly: an extra key, a missing plain field and a fraction for an `int` are misfits. A misfit, or claude giving up after its own retries, is a failed send that keeps its usage, its `error` saying where with a `json.Error`'s path. `value` narrows on its own check as `error` does, and each nil-use hint shows the check and `??`. A written `claude.Agent`, `claude.Session` or `claude.Reply` replies with text, so a typed agent fits none of them (amended by 172). Superseded in part by 193: a call returns a result, and the reply types of claude and codex are gone | 5.7, 5.10, 9.3, 9.5, 16.3 | `reply.text` kept beside `value`; the bare type as the schema's root, which codex refuses; refusing `map` on codex; a lenient decode that drops unknown keys; a misfit that fails the run |

### 22.43 The host's platform, name and programs

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 171 | A std package `core:os` reads the host: `os.platform()` is the system afkd was built for, `os.hostname()` the machine's name and `os.which(name)` a program's path on `PATH`, or `nil`. None can fail, so none returns an `os.Error?`: `platform` is fixed at build, `gethostname` fails only on a buffer too short, which afkd's is not, and a program that is not there is absence (5.7). `which` searches the `PATH` a `$` line in the same place would, the run's overlay's when it sets one, and skips empty and relative entries. `platform` is the build target's own name, so a fourth system is named, not misread as one of three | 14.12 | an `os.Error?` beside `hostname`; `which` over the daemon's `PATH` only, as `env.get` reads; a platform fixed at `"linux"`, `"macos"` and `"windows"` |

### 22.44 A written typed agent

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 172 | A type writes a typed agent, session or reply as messages print it (amended by 187: in brackets, `claude.Agent[T]`; amended by 301: `claude.Agent` and `claude.Session` take no reply type, and `claude.Reply -> T` goes with them): `claude.Agent -> T`, `claude.Session -> T`, `claude.Reply -> T`, for codex alike, so a proc takes, returns and stores one like any other value. A `-> T` one fits a written `-> T` and a written `-> T?` of its own kind, as a `list[T]` fits a `list[T?]`: an agent, session and reply only produce their value. Without the arrow the type is `-> str`, the text. `?` after the arrow is the reply type's, so an optional typed agent is written in parentheses, `(claude.Agent -> T)?`. A plugin worker kind's agent and reply types, and any other type, take no arrow, and the written reply type is JSON data, as an agent's own is. Superseded in part by 193: a call returns a result, and the reply types of claude and codex are gone | 5.1, 9.3, 9.5, 21.1 | an invariant fit, where `-> T` refuses a `-> T?`; a generic spelling, `claude.Agent[T]`; `claude.Agent -> T?` as an optional typed agent; a written typed form for plugin worker kinds |

### 22.45 Checksums of text and files

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 173 | A std package `core:hash` gives SHA-256 checksums, so a job that skips unchanged work needs no `sha256sum`: `hash.sha256(text)` hashes a string's UTF-8 bytes and `hash.sha256_file(path)` a file's bytes, each as 64 lowercase hex digits. `hash.sha256` cannot fail, so it returns no error; `hash.sha256_file` returns its digest and a `hash.Error?`, as `fs.read_file` does, with `fs.Error`'s `message` and `path` and `fs.read_file`'s reasons. The file is read in pieces through the hash, so its size is not bounded by memory, and its bytes are hashed, not its text, so a binary file is fine. SHA-256 only: it is what `sha256sum` prints, and no other algorithm is needed (amended by 233: `str.sha256` and `fs.sha256`, whose error is `fs.Error`, and `std:hash` goes) | 14.13 | `fs.read_file` then `hash.sha256`, which holds the whole file and refuses a file that is not UTF-8; a `hash.file(path, algo)` taking the algorithm as a string; md5 and sha1 beside it |

### 22.46 Regular expressions

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 174 | A std package `core:re` matches and replaces text by regular expression, so a config needs no `grep` or `sed` for it: `re.match`, `re.find_all` and `re.replace`, each `(T, re.Error?)` with the pattern first. The syntax and the engine are Rust's `regex`, linear in the text, so no pattern hangs a run, and backreferences and look-around are invalid. `find_all` gives group 1 when the pattern has a group, else the whole match. A literal pattern is compiled at load, an invalid one a load error with the message the call would give; any other is compiled when the call runs. The third parameter is `replacement`, since `with` is a keyword (2.5) and no parameter could be named it. The site's checker parses a literal pattern but does not compile it, since the Unicode tables would outgrow it, so an unknown `\p{…}` class and the size limit are `afkd validate`'s alone | 14.14, 18.2 | the parameter named `with`; a backtracking engine with backreferences and look-around; an invalid pattern that fails the run; a compiled `re.Regex` value; the full compile in the site's checker |

### 22.47 Dates: formatting, parsing and arithmetic

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 175 | `core:time` formats, parses and moves a time, so a job needs no `date` in a `$` line: `time.format(t, layout)`, `time.parse(text, layout)`, `time.today()`, `time.add(t, d)`, `time.weekday(t)` and `time.from_unix(seconds)`. A layout is strftime's, as `date +FORMAT` and the configs it replaces write it, run by the Rust crate `jiff`, and a `%` that names no conversion is written as it is, so `time.format` cannot fail. `time.parse` returns `(time.Time, time.Error?)`, `time.from_unix(0)` beside an error, since `T?` is absence only (5.7, 135); its text is trimmed, its place in time is the offset or zone the text gives, else the daemon's zone, where a skipped local time moves on by the gap and a repeated one is the earlier, and its error's `message` quotes the text and the layout and gives `jiff`'s reason. The zone of every calendar call is the daemon's own, as `#{t}`'s is. A time made from seconds holds no monotonic reading, as in Go, so two times compare by their monotonic readings when both hold one and by their wall seconds otherwise; `time.add` moves the wall reading by whole seconds rounded down and the monotonic one exactly. `time.weekday` is ISO's, Monday 1 (amended by 259). A time's seconds are `jiff`'s range, about the years -9999 to 9999, and `time.from_unix` or `time.add` outside it fails the run, as an overflow does | 5.4, 6.3, 14.8 | Go's reference-date layout, `"2006-01-02 15:04"`; `(time.Time?, time.Error?)`; a `time.format` that returns an error, or fails the run, on an unknown conversion; a `time.Error` from `time.from_unix` and `time.add` |

### 22.48 Numbers

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 176 | A std package `core:math` rounds and totals numbers, so adding up what runs cost needs no `sh`: `math.round`, `floor`, `ceil` and `pow` over floats, `math.abs` over an int or a float, and `math.min`, `max` and `sum` over a `list[int]` or a `list[float]`, each of its argument's type. None returns an error: an empty `min` or `max`, a `pow` with no finite real value, an overflow and a negative `places` fail the run, as `int(x)` out of range does. `round` is half away from zero on the decimal the float is written as, so `2.675` rounds to `2.68` as it reads, and it, `floor` and `ceil` give no `-0.0`, since their results are for display. `sum` is `+` from left to right, with `+`'s faults and rounding; an empty list sums to `0` or `0.0`. `round`, `floor`, `ceil` and `pow` take no int, since nothing converts implicitly and an int needs no rounding | 14.15, 7.9 | a `math.Error?` beside each call; scale-and-round on the double, which makes `2.675` `2.67`; separate int and float names (`abs_int`, `sum_float`); an empty sum that fails; `round` taking an int; `-0.0` kept; a compensated (Kahan) float sum |

### 22.49 Sorting, slicing and a map's keys

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 177 | The prelude sorts, slices and takes keys and values, so a job needs no `sort` in a `$` line: `sort`, `reverse`, `slice`, `unique`, `keys` and `values`. None can fail, so each returns one value and no error. `sort` takes strings, ordered byte-wise as map keys iterate, ints and floats, by value, and is stable, so `-0.0` and `0.0` keep their order. `slice` counts from 0 up to an exclusive `to`, as `..<` does, `nil` being the end, and clamps each index to the length, so an index past the end gives what is there and a negative one is 0; over a string it counts characters as `len` does. `unique` drops an item `==` an earlier one, so its items must compare. `keys` lists a map's keys in byte-wise order and `values` its values in that order. A result has the type of its argument. The six are reserved words like the rest of the prelude, so the json list getters' destructuring hint names `items` (ADR-0069) | 2.5, 6.7, 14.1 | a `list` and a `map` namespace, or methods; `slice` failing the run on an index out of range, as `xs[i]` does; a negative index counting from the end; `sort` over enums; the six left unreserved, so a local could hide one |

### 22.50 Comma-separated values

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 178 | A std package `core:csv` reads and writes comma-separated values, so prices and reports need no `sh`: `csv.decode` maps each row after the header by the header's names, `csv.decode_rows` gives every row as its fields, and `csv.encode` writes rows back, each with a named-only `sep`, `","` by default. The decoders return `(T, csv.Error?)`, `[]` beside an error; `encode` cannot fail. Reading is RFC 4180's, strictly: a stray `"` in a field, quoted or not, is an error, a line with nothing on it is a row of one empty field, so a blank line in a file of several columns is the field-count error, and a `\r\n` inside quotes is kept, so the round trip holds. A `csv.Error` carries `line` and `column` as ints, the first std error with a field that is not a string, counting lines as an editor does and columns in characters, and its `message` starts with them, so `fail(err.message)` alone says where. `encode` quotes a first field that starts with a byte order mark, which decoding drops, so `csv.decode_rows(csv.encode(rows))` is `rows` for every rectangular `rows`. The separator is one character other than `"`, `\r` and `\n`; a literal one is judged at load, as `re`'s pattern is (174), and a computed one fails the run, as `math`'s faults do (176). Every field is a `str`. The codec is afkd's own, over 16 MiB refused as json's text is | 14.16, 5.4, 7.9 | a `header=false` flag, which would make a result type depend on an argument's value; a lenient-quotes mode; skipping blank lines, as Go's reader does; `\r\n` inside quotes normalised to `\n`, as Go's reader does; the Rust `csv` crate, which reads a stray quote as data and counts bytes and records, not lines and characters; a message without the position; fields typed by their text |

### 22.51 Decoding JSON

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 179 | `json.decode(text, T)` reads a whole JSON text as a value of a type the call names (amended by 238: the type in brackets, `json.decode[T](text)`; amended by 257: its `path` is written as 14.10 says, with no getters beside it), so a job loops over an array of objects without reading each field by its own path. `T` is a type argument, written as a parameter's type is, the first and only call that takes one: tokens that read only as a type, `list[Row?]`, parse as one wherever they stand, and a name that also reads as a value, `Row` or `list[Row]`, is read by what it names, so `json.decode(t, int)` decodes an int and a local or constant there is the value error. The target set is a typed reply's JSON data (9.3), since decoding is the reply's own walk without its wrapper, so the two read a text alike and word a misfit alike; a schema is a settings type and is no target. The result is `(T?, json.Error?)`, `nil` beside an error, with the error's `path` where the value fell short in the getters' path syntax | 6.6, 14.10, 5.4 | a schema as the target; `T` as a string naming the type; a `decode[T](text)` syntax of its own; one getter per type, `json.rows`; a partial value beside the error; extra keys ignored |

### 22.52 Encoding JSON

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 180 | `json.encode(value, ~indent := false)` writes a value as JSON text, so a job that posts to an API builds no JSON by hand. `value` is the JSON data `json.decode` reads, judged by the same walk and worded as the reply's misfit with the lead `json.encode writes`, so the two calls take one set and the checker hands the engine the value's shape: at run time a struct is a map in byte-wise order and an enum a string, so the shape alone gives a struct's declaration order and tells an enum from a string. It cannot fail, so it returns one value (7.9). A struct keeps its declaration order and writes a nil field as `null`, so an object's shape is fixed; a map's keys are byte-wise, as `keys` gives them. Strings are escaped as RFC 8259 requires and no further, so unicode stays readable. A float is the shortest text that reads back as the same double, and the parser is correctly rounded, so `json.decode(json.encode(v), T)` is `v` for every value. `indent` is a bool, two spaces per level, as most formatters write | 14.10, 9.3, 7.9 | an `indent=<int>` width; struct keys sorted; a nil field left out; non-ASCII escaped as `\u`; a `json.Error?` beside the text; floats written with 17 significant digits; any value, its kind told at run time |

### 22.53 Git without a shell

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 181 | `core:git` commits, checks out and pushes, so a build job needs no `$ git`: `git.rev_parse`, `git.current_branch`, `git.is_clean` and `git.changed_files` read the repository, each returning its value and a `git.Error?`, `""`, `nil`, `false` or `[]` beside an error, and `git.checkout`, `git.reset`, `git.rebase`, `git.add`, `git.commit`, `git.push` and `git.clone` write it, each returning a `git.Error?`. Each runs one command line in the current directory, as `git.fetch` does; a revision, ref, remote or url follows `--end-of-options` and a path `--`, so a value starting with `-` is never a flag (git 2.30 or later). `changed_files` is two-dot, `git diff --name-only --no-renames` with `core.quotePath` off, one path a line, so a rename lists both paths, and the call undoes git's C-quoting of a name with a `"`, a `\` or a control character, so a name comes back as git stores it. A rebase that stops is aborted, since a job without `$` can neither resolve nor abort one, and a half-done rebase fails every later checkout and commit. The error's `message` is the exit status and git's stderr, else its stdout, where `git commit` says there is nothing to commit. `current_branch` is `nil` on a detached head, absence and not a failure. `sh`'s duplicate warning still names only `git fetch` and `git merge-base --is-ancestor`, since the new verbs commonly take flags no call expresses | 14.5, 5.4, 7.9 | three-dot `changed_files`, against the merge base; `-z`, whose NUL-separated list lands in the run's log and a script's stdout as one line; a stopped rebase left in progress; `--force-with-lease` for `force`; a duplicate warning on every `sh("git <verb> …")` the calls cover; argv requests, one per call; a `git.Error` with the exit code and stderr as fields of their own |

### 22.54 HTTP requests

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 182 | A std package `std:net` calls an API without `curl`: `net.http_get`, `net.http_post` and `net.http_request`, each with named-only `headers` and `timeout`, `30s` by default, and `net.http_request`'s named-only `body`. Each returns `(net.Http_Response, net.Http_Error?)`: a status of 400 or more is a response, and the error is only a request that got no answer. Beside an error the response is empty, status `0`, as `time.parse` gives a time beside its error (175), since `T?` is absence only (5.7) and `net.Http_Response` is one type with an obvious empty value; `json.decode`'s `T?` (179) is no precedent, as its `T` is any JSON type and has none. A body that parses as JSON is sent as JSON unless the call gives a content type. The request is afkd's own, so the call applies the sandbox's composed network itself, by the same meet a spawn's policy takes: `off` and `loopback` send nothing, since a sandbox's loopback is its own, and the error names the sandbox whose setting decided. Redirects are followed up to 10, a body over 16 MiB is an error as json's text is, and the timeout bounds the whole call. Each call is a step labelled `<METHOD> <host>` and then its status, never the path or query, which may hold a token. The client is `ureq`, which `afkd install` already uses | 14.17, 10.2, 5.4, 19.8 | `(net.Http_Response?, net.Http_Error?)`; a 4xx or 5xx as an error; a request from a confined `curl`, so the sandbox confines it as a process; the host's loopback allowed under `loopback`; the whole URL in the step's label; retries and cookies |

### 22.55 Paths

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 183 | A std package `core:path` joins and splits paths, so a path is not built by interpolation, `"#{dir}/#{name}"`, which doubles or drops a separator: `path.join(parts)`, `path.base`, `path.dir`, `path.ext`, `path.abs` and `path.home`. `join` takes one list, since a call has no variadics; it drops empty parts and writes one separator where two parts meet, so `["/srv/", "/site"]` is `"/srv/site"`, and keeps everything else as written. The calls read text only: no `.` or `..` is resolved and no file is read, so a path need not exist. `dir` is `base`'s complement, `"/a"` beside `"b"` for `"/a/b/"`, and `base("")` is `""`, so an empty name never becomes a file named `.`. `abs` anchors on the current directory made absolute as a `$` line's cwd is, so `path.abs("x")` is the `$(pwd)/x` of a `$` line in the same place. `home` is `str?`, `nil` when `HOME` is unset, empty or not UTF-8, as `os.which`'s absence is (171). None can fail, so there is no `path.Error`. The separator is the platform's, by Rust's `std::path` | 14.18, 3.5, 8.1, 19.3 | a variadic `join(a, b, …)`, which the language has not; Python's `join`, which restarts at an absolute part; Go's `Clean` inside `join` and `dir`, resolving `..`; Go's `base("")` of `"."` and `dir("/a/b/")` of `"/a/b"`; a `path.Error`; `home` failing the run on a value that is not UTF-8, as `env.get` does |

### 22.56 Files without a shell

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 184 | `core:fs` lists, copies, moves and locks, so a job needs no `cp`, `mv`, `ln -sfn`, `touch`, `ls` or `find`: `fs.list_dir` and `fs.glob` return a sorted `list[str]` and an `fs.Error?`, `fs.stat` an `fs.Stat?` and an `fs.Error?`, and `fs.copy`, `fs.move`, `fs.append_file` and `fs.symlink` an `fs.Error?`, each worded as `read_file` and `write_file` are, the error's `path` the side that failed. `fs.Stat` reads the entry itself, so `is_link` can be true, with bools for its kind, as the predicates answer; beside an error it is `nil`, unlike `net.Http_Response` (182), since there is no entry and an empty one would read as a zero-byte entry of no kind. `glob` has `*`, `?` and `**` only, no `[…]` and no escape, skips hidden names unless a pattern's name starts with `.`, and never enters a symlinked directory under `**`, so it cannot loop. A directory copy needs a `to` that does not exist, so `to` is always the destination and never a directory to copy into, as `cp` guesses. `symlink` replaces only a link, in one rename, which is `ln -sfn`. The withables return `afkd.Scope`, so a failure to set one up fails the run, as `git.worktree`'s does: `fs.temp_dir()` moves the current directory into `temp-<n>` under the scratch dir, since `with` binds no name and a sandbox always binds the scratch dir, and `fs.lock(path)` takes an `flock`, polled every 25ms on the run's stop-aware clock, re-entrant within a run as a held lane is, the file left behind. The writes and the withables are steps of the run's tree; the reads are not. `sh`'s duplicate warning names none of the new calls, since `cp`, `mv` and `ln` commonly take flags they do not express (181) | 14.2, 15.2, 5.4, 5.7, 19.3, 19.8 | an empty `fs.Stat` beside an error, as `net.Http_Response` has (182); a `kind` string; `stat` following links; `glob` with `[…]` and escapes, or following links under `**`; `list_dir` decoding a name that is not UTF-8 lossily; `copy` into an existing directory, as `cp` does; a temp dir under `/tmp`, which a sandbox may not bind; `with` binding the temp dir's name; a blocking lock on a helper thread, which a stop cannot cut; a lock that errors at once when held; removing the lock file after the block |

### 22.57 Text

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 185 | A std package `core:str` works on text, so a job needs no `sed`, `cut`, `tr` or `grep` in a `$` line to split, trim or search a string: `str.split`, `join`, `lines`, `trim`, `replace`, `contains`, `starts_with`, `ends_with`, `lower` and `upper`, named `str` in line with `strconv`. Every input has a value, so none can fail and there is no `str.Error`. `split` is Go's: an empty `sep` gives the characters `len` counts, and `n` separators give `n + 1` items, so `join` undoes `split`. `replace` with an empty `old` puts `new` around every character, as Go, Python and Rust do. `lines` is Rust's: `\n` or `\r\n` ends a line, a lone `\r` does not, and a final line end gives no empty last line, so a command's output splits into its lines. `trim` takes Unicode whitespace, and `lower` and `upper` take Unicode's default case mapping with no locale, so `"straße"` upper-cases to `"STRASSE"`. Matching is exact, with no case folding or normalization | 14.19, 3.5, 6.7 | a `str.Error` or a fault for an empty `sep` or `old`, as Python's `split` raises; Python's `split()` on runs of whitespace; Rust's raw `split("")`, which adds an empty item at each end; a lone `\r` as a line end; a locale's case mapping, such as Turkish's dotless `ı` |

### 22.58 An agent is called

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 186 | An agent or a session is called with its prompt, `critic(prompt)`, and `<-` goes. `critic :: claude.agent[int]()` reads as a proc's signature, a prompt in and a typed reply out, and `<-` is the arrow other languages give a send that returns nothing, so a call reads as what it does. The call binds against one positional parameter, `prompt: str`, so a missing, second, named or mistyped prompt is the argument error of any call, naming the callee as written; the reply type, timeout, session setting and failure rules are those of the arrow. `critic <- prompt` is a load error, `` unexpected `<-` ``, whose hint writes the call from the source, a part over several lines shown as `…`, and the unused-reply warning names `critic(…)`. A backtick prompt sits inside the parentheses, the `)` on the line after its closing fence. No migration and no staging warning: no version has been released. Superseded in part by 189: a call takes `timeout`, `model` and `effort` after its prompt | 6.1, 6.6, 9.3, 9.5 | keep `<-`; take both forms; a call with options, `critic(p, timeout=…)`; agents as proc values, `proc(prompt: str) -> claude.Reply` |

### 22.59 Agents and sessions made by calls

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 187 | The agent kinds' collection is `agent` (amended by 301: the `[T]` of `claude.agent[T](…)` and of `claude.Agent[T]` is refused, a reply type is named at the call; amended by 236: `ai`, `import "ai:claude"`), as the service kinds' is `service` (amended by 237: `svc`): `vendor` said nothing of what is in it. A reply type is written in brackets, `claude.Agent[list[Bad_File]]`, as `list[T]` writes its item's, so a type does not read as a proc's signature, and a `?` after the brackets makes the agent optional without parentheses. A conversation is made by a call named for its type, `claude.session(agent, key=…)`, its key named-only. `import "vendor:claude"`, a reply type after `->` and `claude.session_open(…)` are load errors whose hint writes the new form, and each still binds or types as the new one, so nothing more is reported. No migration and no staging warning: no version has been released | 3.4, 5.1, 9.3, 9.5, 16.3 | keep `vendor`; keep the arrow; take both spellings; `claude.open_session` |
| 188 | An agent is a value a call makes, `claude.agent[T](…)`, as a constant, `name :: claude.agent(…)`, at the top level or in a block, or as a local, `name := claude.agent(…)`, whose arguments may be any values of their types and are checked when the call runs where load cannot know them. A local agent takes the identity a local definition of its name would, and keeps no conversation: a `session` other than `.fresh`, or a session key on it, is a load error whose hint declares it with `::`. The call stands only as the value of a declaration or a local, since an agent is known by its name. Its settings are the call's named-only arguments, built once from the kind's schema so a call to the agent that overrides one takes the same names and types; an enum setting takes its member, `.high`, and a list a list, as any argument does. `effort` takes the kind's own enum, `claude.Effort` or `codex.Effort`, so a local, a field or a parameter can hold one, and `effort := .high` is the enum error whose hint writes `effort: claude.Effort = .high`, as any local `.member` of an enum the file sees is. A plugin's main worker kind is `<leaf>.agent(…)`, any other `<leaf>.<kind>_agent(…)`, so a manifest may not name an action `agent` or `<kind>_agent`. The old `name :: agent(kind) -> T { … }` is a load error whose hint writes the call, and still declares the agent, so nothing more is reported; `agent` leaves the definition kinds and the reserved words (amended by 265: a top-level agent is the block `name :: agent(kind) -> T { … }`, which is no longer an error, and `agent` is a definition kind and a reserved word again). No migration and no staging warning: no version has been released | 2.5, 4.2, 4.4, 5.2, 9, 9.1, 9.2, 9.3, 9.5, 16.3 | keep the definition form; settings in a body after the call; bare words in the arguments; an anonymous enum for `effort`; `<leaf>.agent(kind=…)`; an unnamed agent wherever an expression goes |

### 22.60 A call sets its own timeout, model and effort

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 189 | A call to an agent or a session takes `timeout`, on every kind, and `model` and `effort`, on claude and codex, as named-only arguments after its prompt, each winning over the agent's setting for that one call: `critic(prompt, model="opus", effort=High, timeout=2h)`. So one send that needs more time, another model or more effort needs no second agent declared beside the first. The call's parameters are those of the call that makes the agent (188), cut to the three, so they take the same types and the same checks: `effort` its kind's enum, `timeout` above `0s`, at load where the value is known and when the call runs where it is not. The agent the call runs is the agent with those settings replaced, so its identity, reply type, skills and conversation stay, and a call on a session keeps its conversation and its reply's `session`; nothing is stored, so the next call uses the agent's own settings. Every other setting is the agent's: a different permission set, skills or session is a second agent, and a plugin kind takes `timeout` alone, its manifest's settings included, with `effort` noted as claude's and codex's. A second positional argument is the error of the setting that takes its type, `model is named-only` for a string, or `critic takes 1 positional argument` when none does. No migration and no staging warning: no version has been released | 9.1, 9.3, 9.5 | a second agent per variant (186); every setting overridable per call; a plugin manifest's settings overridable per call |

### 22.61 Results and `match`

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 190 | A `result[T, E]` holds a value or an error, built by `Ok(…)` and `Err(…)`, and read with `match` or `??`, so a call that can fail with a value beside its error is one value, tested once. `E` is any type. `Ok` and `Err` take their other type from where they stand, as `nil` and `[ ]` do, and `x := Ok(3)` is an error whose hint types the local. A result has no fields, never compares and does not interpolate, so it is read only by the two forms that see both cases (amended by 202: built `.ok(…)` and `.err(…)`, a result's members) | 5.4, 6.4 | an error beside the value, `(T, E?)`, tested twice; fields `value` and `error` on the result |
| 191 | `match` is a statement whose arms cover every case, checked at load: a missing case, an arm after `_` and a doubled case are errors, and a match whose every arm ends its path ends it. `match` is reserved but lexed as a name, and starts a match only where a statement starts and no `::`, `:=`, `=`, `:`, `,`, `.`, `+=` or `-=` follows it, so fswatch's `match` setting and `re.match` keep the word. An arm is `pattern => statement` with no `\|` before it, and a `$` line may be the statement of an arm that starts its line. Superseded in part by 194: `match` is a value too | 7.12 | a lexer keyword, which would rename the setting and the call; `match` as an expression; arms joined by `\|` |
| 192 | Every std call that can fail and gives a value returns a `result[T, E]`, its package's error in the `Err`: `fs.read_file`, `fs.list_dir`, `fs.glob`, `fs.stat`, `afkd.get_capacity`, the `git` reads, `time.parse`, the `strconv` parses, the json getters and `json.decode`, `hash.sha256_file`, the `re` calls, the `csv` decoders and the `net` calls. Its `T` is the value it gave on success, `fs.Stat` and `json.decode`'s `T` no longer optional, and `str?` where `nil` is a value of its own (`git.current_branch` on a detached head, a json getter whose path reaches nothing). A destructuring of one is an error whose hint writes the `match`. A call that returns only its error keeps its `E?` (superseded by 227: it returns a `result[nil, E]`). Supersedes the two values of 29, 136, 173, 175, 178, 179, 181, 182 and 184, and the `??` and `== nil` errors on them (amended by 233: `fs.sha256` gives an `fs.Error`; amended by 257: the json getters go) | 5.4, 6.6, 7.9, 14 | keep `(T, E?)` for the std calls beside results for procs |
| 193 | A call to an agent or a session returns a `result[T, E]`, its kind's error in the `Err`: `result[T, claude.Error]` and `result[T, codex.Error]` with `T` the agent's reply type, and for a plugin worker kind `result[<leaf>.Reply, <leaf>.Error]`, whose reply holds `value: str` and the declared fields, or `result[str, <leaf>.Error]` when it declares none. `claude.Reply` and `codex.Reply` go with a reply's `error`, `session`, `cost`, `turns` and `duration`, and the `core` reply renames with them. `cost` (claude), `turns` (claude, codex) and `duration` (every kind) become fields of an agent and of a session, summed over the run's calls under the agent's identity or on the conversation, `0` before the first. A send that ends with neither a value nor an error is an `Err`, `no reply`. Supersedes the reply fields of 85, 86, 170 and 172 | 5.4, 5.10, 9.3, 9.5, 16.3 | keep the reply beside a result; cost and turns per call on the `Ok`; a reply's conversation id as a field |

### 22.62 Blocks give values

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 194 | `if … else`, `match` and `with` are values where an expression stands, and a block whose value is used gives its last expression, as Rust's do, so a value picked by a condition needs no local assigned in each branch. A proc with one return type returns its body's last expression, and `return` is for leaving early; `afkd fmt` drops a `return` that ends a body, so one form is written. A branch that ends its path with `return`, `break` or `fail(…)` gives no value and fits beside any type. An `if` without `else` used as a value is an error whose hint adds the `else`, and branches of two types are a mismatch at the later one with a note at the first. Only a value counts: a proc without `-> T`, a proc with `-> (A, B)`, a slot and a `parallel` branch end on statements, and a `$` line is never a value. A statement keeps its place: an `if`, `match` or `with` that starts a line is still a statement, given a value only as the last statement of a block whose value is used. Supersedes 7.6's "every path MUST end in `return`" and, in part, 24 and 191. No migration and no staging warning: no version has been released | 6.1, 7.1, 7.4, 7.6, 7.8, 7.9, 7.12 | a statement-only `if` with a local assigned in each branch; `return` required on a proc's last line; the three as expressions only, with a statement as an expression statement |

### 22.63 The library is its own collection

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 195 | The library is the `std` collection, `import "std:fs"`, as a library is `std` in most languages: its fifteen packages, `fs`, `git`, `env`, `time`, `strconv`, `json`, `io`, `os`, `hash`, `re`, `math`, `csv`, `net`, `path` and `str`, hold nothing of afkd, so `core` no longer names both them and the runtime's own types. `import "core:fs"`, and so for each of the fifteen, is a load error at the whole import, `unknown collection "core"`, whose hint writes the `std` import, `as` and all, and the import still binds the package, so nothing more is reported. `import "core"` and `import "core:daemon"` stay until the runtime's own package is renamed (amended by 196: `import "afkd"`; amended by 203: sixteen packages, `int` and `float` in `strconv`'s place; amended by 205: seventeen packages, `bool`; amended by 221: eighteen packages, `rnd`; amended by 224: nineteen packages, `fn`). No migration and no staging warning: no version has been released | 3.4, 14 | keep `core:` for the library; take both spellings |

### 22.64 The runtime's own package is `afkd`

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 196 | The runtime's own package is `afkd`, `import "afkd"`, in no collection, since once the library is `std` (195) all that is left of `core` is afkd's own: its ten types, `afkd.Run`, `afkd.Outcome`, `afkd.Scope`, `afkd.Service`, `afkd.Sandbox`, `afkd.Queue`, `afkd.Process_Result`, `afkd.Process_Error`, `afkd.Error` and `afkd.Daemon_Error`, and the daemon's nine calls, `afkd.start`, `stop`, `restart`, `run`, `reload`, `quit`, `get_capacity`, `set_capacity` and `reset_capacity`. The daemon calls' error is `afkd.Daemon_Error`, since `afkd.Error` is an `afkd.Outcome`'s. `import "core"` and `import "core:daemon"` are load errors at the whole import, `unknown collection "core"`, whose hint writes `import "afkd"`, `as` and all, and the import binds `afkd` under the name the hint writes, so a `core.Run` in the same file reports its own fix, `unknown type "core.Run"` with the hint `write afkd.Run`. `daemon.reload()` is an unknown name whose hint writes `afkd.reload()`. The collections are `std`, `service` (amended by 237: `svc`) and `agent` (amended by 236: `ai`). `afkd` is a std name like the others, free in a file that does not import it, and the path `afkd` is always the std import, so a root `afkd/` directory with a `.afk` file is a load error, `afkd/ is not read, since "afkd" is the runtime's package`, rather than services that vanish without a word. The `daemon { }` block and `daemon.afk` keep their names. No migration and no staging warning: no version has been released | 3.4, 5.4, 5.10, 14.3, 14.4 | keep `core` for the types and `core:daemon` for the calls; a `runtime` package |

### 22.65 Daemon calls name a service by string and can name a daemon

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 197 | The service of `afkd.start`, `stop`, `restart` and `run`, and the lane of `afkd.get_capacity`, `set_capacity` and `reset_capacity`, are a `str`, `self` aside, in a daemon config's code as in a script, so the two write a call alike and a script can make one at all: `afkd.stop("develop")`, `afkd.stop("develop.#{i}")` for a computed copy. The string is the identity the CLI prints, `lunchbox.develop`, whatever package the call is in. A literal in a daemon config's code is checked at load against its own services or queues, with the unknown name's did-you-mean and the declaration's `(file:line)`, so a misspelt name still fails the load; a copy's literal names a declared service, whatever its index. A computed name is judged when the call runs, and in a daemon's own run one it has no service by is a no-op, as `develop[i]` past the last copy was. A script's call goes to the local daemon over the control socket, with the frames `afkd stop` and `afkd queue` send, and the daemon judges its name. The declared service or queue written by its name is an error whose hint writes the string; any other `afkd.Service` value is a mismatch whose hint writes `s.name`. No migration and no staging warning: no version has been released | 3.7, 14.3, 14.4, 18.1 | keep `afkd.Service` and `afkd.Queue` arguments, which a script cannot write |
| 198 | A daemon is a value, `afkd.Daemon`, which `afkd.connect(endpoint, ~password = nil)` names as the CLI's `@host[:port]` target does, and every daemon call takes `~daemon: afkd.Daemon? = nil` last, `nil` the local daemon over the control socket. With a daemon the call sends the frames the CLI's verbs send, over TCP, with the same waits, `timeout` and results, so a script and a service steer another machine's daemon as `afkd @orion stop` does. `afkd.connect` dials nothing and never fails, and each call made with it dials: a host that is down, a refused or missing password, or an endpoint that is not a `host[:port]` is that call's `afkd.Daemon_Error`, its `message` naming the endpoint; a literal endpoint that is not one is a load error. A `nil` password dials with none, and never prompts. `self`, a service of this daemon, with a `daemon` is a load error. The handle prints no password in a message, trace or log | 14.3, 14.4 | a `@host` prefix on the service string, which has no place for a password |

### 22.66 A slot takes a proc by its name

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 199 | Every slot takes the name of a proc, its package's own or an imported one, beside `proc(…) { … }` written in place: a service's `on_start`, `on_run` and `on_stop`, a plugin's hooks and a struct constant's proc field, `on_run build`, `on_claim deploy.claim`, `pick first_host`. The proc's type is the slot's signature, the names free, and another is a load error at the name whose hint writes the whole signature (amended by 243: the head, each parameter's name without its type); a proc taking an `afkd.Run` named in a slot that has no run is 12.6's error alone. The proc is the slot's code, run as the slot written in place with its body would be, so a parameter a run does not pass faults only where it is read, and a service's run tree shows the slot; an instance's slot runs as the proc, under its name. The call graph has an edge from the slot to the proc, so recursion through it, the services that use an agent and a reload's drift all follow it (amended by 230: a cycle through it is no error). Naming a proc in a slot does not make it a proc value (130). Anything that is not a proc's name is still `<slot> is a code slot`. Amends 128. No migration and no staging warning: no version has been released | 5.11, 8.2, 12.6 | a slot that calls the proc, `on_run proc(run: afkd.Run) { build(run) }`, which faults on a payload the run does not pass; keep slots written in place only |

### 22.67 Members carry values

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 200 | An enum's member may carry values, each member its own, as Rust's and Swift's do, so a state that brings something with it, a build's lane or why it failed, is one enum and not an enum beside a struct of `T?` fields only some members fill. A member declares its types in order, `failed(str, int)`, at least one and nameless, each any type a struct field may have; it is built with its values in order wherever `.member` stands, `.failed("red", 101)`, or written in full, `Build.failed(…)`, a constant and a default included, and only a `match` reads them, by position, `.failed(why, _)`. Such an enum compares by member and values when every place's type compares, and neither interpolates nor keys a map. A typed reply gives it as an `anyOf` on a `$defs` entry: the plain members as one string case, each carrying member as an object of its one key, holding its value, or an object keyed `"0"`, `"1"`… for several, and `json.decode` and `json.encode` read and write the same form. A member that carries nothing stays a word at run time, so an enum of plain members is unchanged. No migration: no version has been released | 2.2, 5.2, 6.3, 7.12, 9.3, 14.10 | a struct of `T?` fields beside a plain enum; named places, `failed(why: str)`, read as fields; a several-value member as a `prefixItems` tuple array, which claude's structured output refuses; an inline `anyOf`, which a recursive enum cannot end |

### 22.68 The text type is written str

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 201 | The text type is written `str`, as in `name: str` and `list[str]`, since it was the longest primitive name and stands in nearly every signature, beside `int` and `bool`. `str` is read as the type wherever a type is written and the std package `str` only before a `.` in code, so the two never meet and neither is reserved. `string` where a type is written is a load error, `unknown type "string"`, whose hint is `write str`, and `string` is otherwise a plain name. A plugin manifest that types a setting, a parameter or a field `string`, `list[string]` or `map[string]` is refused by `afkd install` and `afkd update`, and an installed one is a load fault at its manifest, naming the plugin and the field. Messages, the printer and the highlighter write `str`. No migration and no staging warning: no version has been released | 2.5, 3.4, 5.1, 16 | keep `string`; take both |

### 22.69 A result's members are `.ok` and `.err`

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 202 | A result is the built-in enum of two members that carry values, `ok(T)` and `err(E)`, built `.ok(v)` and `.err(e)` and matched `.ok(v)`, `.err(e)`, `.ok(_)`, `.err(_)` and `_`, as every member is written, and as Swift writes its `Result`, `.success(v)` and `.failure(e)`. Each carries one nameless value and takes its result type from where it stands, so `x := .ok(3)` is still an error whose hint types the local. `.ok(…)` and `.err(…)` are claimed by the syntax, not by the expected type, so a constant, a default and the lowering read them without types, and an enum's own `ok` or `err` member carries no values; a plain `ok` member stays. `Ok` and `Err` leave the prelude and the reserved words; `Ok(…)` and `Err(…)`, as a value or a pattern, are load errors whose hint writes the member form, and the file is checked on as if it said so. No migration: no version has been released | 2.5, 5.2, 5.4, 7.12, 14.1 | `Ok` and `Err` kept beside `.member`, two spellings for one kind of value; `.ok(…)` resolved by the expected type, so a user enum could declare `ok(int)` |

### 22.70 A number type's package converts it

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 203 | Text becomes a number through the number type's own package, `int.from_str(s)` and `float.from_str(s)` in `import "std:int"` and `import "std:float"`, as Rust reads one with `i64::from_str`, and a number becomes text through `int.to_str(n)` and `float.to_str(x)`, the text `#{n}` gives. `int` and `float` stay the prelude's reserved words: where a type is written each is the type, a bare one in code is the prelude's conversion, imported or not, and one a `.` follows is the package, which an import binds only under that default name. Every `from_str` returns a `result[T, E]`, in these packages and in any std package that gets one later, never a `T?` and never a value beside an error, and `float.from_str` reads only real numbers. `std:strconv` goes: its import, and `core:strconv`'s, are a load error at the whole import, `unknown std package "std:strconv"`, whose hint writes the imports the file's calls need, and `strconv.parse_int(…)` and `strconv.parse_float(…)` are errors whose hints write `int.from_str(…)` and `float.from_str(…)`. `int.to_str` and `float.to_str` are also values of their proc types, passed where a `proc(n: int) -> str` is wanted; every other std function is only called. The library has sixteen packages. No migration and no backwards compatibility: no version has been released | 2.5, 3.4, 3.5, 5.4, 6.7, 14.9 | keep `strconv`, named for Odin's, which says nothing a reader looks for; `int("42")` in the prelude, which would give the conversion two meanings; a package named apart from its type, such as `num` |

### 22.71 Only the primitives are written in small letters

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 204 | Only the five primitives, `int`, `float`, `bool`, `str` and `duration`, are types written in small letters, as Rust keeps them for its own primitives and writes `Vec`, `HashMap` and `Result` with a capital (amended by 234: the eight global built-in types are written in small letters). The global types that take other types in brackets are `Ada_Case`, as every other type is: `List[T]`, `Map[T]` and `Result[T, E]`, the same types with the same rules, wherever a type is written, a typed agent's reply and `json.decode`'s type argument included. `list`, `map` and `result` where a type is written are load errors, each the unknown type at its word, whose hint writes the capitalised word, and the file is checked on as if it said so; as names the three stay free. A struct, enum or schema declared as `List`, `Map` or `Result` is a load error, since every type written with the name is the global one. A plugin manifest writes `List[T]` and `Map[T]`, and one that types a setting, a parameter or a field with `list` or `map` is refused by `afkd install` and `afkd update`, and an installed one is a load fault at its manifest, naming the plugin and the field, whose fix writes the type anew. Messages, the printer, the highlighter and the std lexicon write the new names. No migration and no backwards compatibility: no version has been released | 2.4, 5.1, 5.4, 16 | keep `list`, `map` and `result` lowercase; take both spellings |

### 22.72 A bool's package converts it

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 205 | Text becomes a `bool` through the type's own package, `import "std:bool"`, as a number does through its own (203): `bool.from_str(s)` returns a `result[bool, bool.Error]`, and reads, trimmed, only `true` and `false` as the literals are spelled, so a value `#{b}` wrote reads back and nothing else does; `bool.to_str(b)` is the text `#{b}` gives, and a value of its proc type. A flag as people write it, `yes`, `On` or `1`, reads through `bool.parse_str(s)`, trimmed and in any ASCII case, which returns a `bool?`, `nil` for any text outside its twelve words, since a text that holds no flag has no reason worth giving. `bool` is not reserved, as `str` is not: where a type is written it is the type, and in code before a `.` the package, bound only in a file that imports it. The library has seventeen packages. No migration and no backwards compatibility: no version has been released | 2.5, 3.4, 5.4, 8.1, 14.9 | compare with `"true"` by hand; a lenient `from_str`, which would make `#{b}` and its read disagree; `parse_str` as a result, whose error says nothing the `nil` does not |

### 22.73 A named argument is written with ~ at the call

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 206 | A call writes a named argument with the `~` its parameter is declared with, `~name=value`: `sh("make", ~timeout=5m)`, `json.encode(row, ~indent=true)`, `claude.agent[int](~model="opus")`, on every call that binds a `~` parameter, a proc, a std call, a plugin action, a withable, an agent, a session and a call to either. The `~` says at a glance which arguments are named, and gives the common case a short form, as OCaml's labels do: `~effort` alone passes the `effort` in scope, a local, a parameter or a constant, typed as any argument is. Only a plain name has the short form, so `~a.b` and `~f()` are `` `~` alone takes a plain name ``, whose hints write `~b=a.b` and `~name=f()`, and `~effort` with nothing of that name in scope is `"effort" is not declared`, whose hint is `pass a value: ~effort=…`. `name=value` at a call is the load error `named argument needs ~`, whose hint writes `~name=value`, and every message that writes a named argument writes the `~`. `~` on a positional parameter is `<name> is positional`, whose hint is `pass it in its place`. `afkd fmt` writes `~x=x` as `~x`. A jitter range, `every 1m~3m`, is unchanged, and the `` unexpected `~` `` hint names both uses. `parallel(max=N)` is a statement head, not a call, and keeps its `max=N`. No migration and no backwards compatibility: no version has been released. Superseded by 220: a call writes `name=value` without the `~`, and has no short form | 2.6, 6.6, 8.1, 20, 21 | keep `name=value`, with the `~` in the declaration only; take both spellings |

### 22.74 A warning is afkd lint's

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 207 | A warning is an `afkd lint` finding, reported under its rule's name, and no load prints one: `afkd validate`, `doctor`, the daemon's start and reload and a script run print errors alone, and their exit codes and `validate`'s verdict count none (`invalid — 1 error`). `validate` says whether a config can run; a value that loads and runs but may be a mistake, a model the list does not know or `day 31`, is a guess, and a guess is `afkd lint`'s to make, which exits `1` on any finding. The checker still finds each warning, so an editor and the conformance suite see it, and the claude worker's unknown model, which no checker raises, is a rule over the loaded config | 18, 18.3, 3.7, 7.9 | warnings printed by every load beside the verdict |

### 22.75 A struct field takes a local of its own name alone

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 208 | A struct literal's field written alone, `Check{ name, ok: true, log }`, is `name: name`: the local or parameter `name` in scope, typed as any field value is, mixed with written fields in any order, as Rust and JavaScript write it and as `~name` passes an argument (206). Only a plain name has the short form, so `Check{ a.name }` and `Check{ f() }` are `a field alone takes a plain name`, whose hints write `name: a.name` and `name: f()`; a value with no name, `f()`, fills no field, so the literal is also missing one. A bare `name` with nothing of that name in scope is `"name" is not declared`, whose hint is `give it a value: name: …`, and so is every bare name in a constant's value, where only `UPPER_SNAKE` constants are in scope and no field is named so. A bare name that is no field is the error a written one gets. The `{` after a name opens such a literal only when the name's last segment is type-like, a capital first and a lower-case letter in it (`Repo`, `shared.Http_Request`), and a name follows: a type's name is never a value, so `if ok { name }` stays a block, and a constant's `MAX` or a one-letter struct's `T` is not type-like, so a struct named `T` writes its first field as `field: value`. After `name :: QName {` the name must be followed by `,` or `}`, which no setting line is, so an instance's body keeps its form, as a map's keys keep theirs. `afkd fmt` writes `name: name` as `name`, as it writes `~x=x` as `~x`, unless it is the first field after a name that is not type-like, where it would not read back as a literal; every other `field: value` is kept as written. No migration and no backwards compatibility: no version has been released | 5.8, 21 | always write `field: value`; or read any `name {` with an identifier after it as a literal, which turns `if ok { name }` into one |

### 22.76 A list runs through `exec`, a string through `sh`

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 209 | `sh(cmd: str, …)` takes a string and runs it in the shell, as a `$` line does, and `exec(argv: list[str], …)` takes a list and runs `argv[0]` with each further item as exactly one argument, which no shell reads: one name for two ways of running hid which one a call does, and a reader had to know the argument's type to know whether a shell parses it. Both take the same named parameters and give the same `afkd.Process_Result`, and `exec` keeps 149's launcher, `/bin/sh -c '"$@"'` with the items as positional arguments, so a missing program is `code=127` under either name and a per-call `cwd`, which the shell enters, never widens a sandbox. A list passed to `sh` is `sh takes a string`, whose hint writes the call as `exec(…)`, and a `str` passed to `exec` is `exec takes a list[str]`, whose hint writes it as `sh(…)`. `exec` joins the prelude, and so the reserved words (2.5). No migration and no backwards compatibility: no version has been released | 2.5, 7.11, 14.1 | one `sh` taking either form; spawning `argv[0]` without `/bin/sh`, which would make a missing program a spawn failure and let `cwd` widen a sandbox |

### 22.77 An agent's own tools are what ~allow gives

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 210 | An agent's own tools are set by two lists, `allow`, what it has and may use, and `deny`, what it may never use: `claude.agent(~allow=[ "Bash" ], ~deny=[ "Bash(glab *)" ])`. An agent runs with `-p`, where nobody answers a prompt, so in every permission mode but `.bypass_permissions` a call that no rule allows is refused anyway, and a list of the tools it has beside a list of the rules it may use said one thing twice. Each item is a tool's name or a rule in Claude's grammar, whose tool is the text before its `(`, and afkd splits `allow` itself: each built-in item's tool to `--tools` once and every item as written to `--allowed-tools`, so `[ "Read", "Bash(make *)" ]` gives `--tools Read Bash` and `--allowed-tools Read "Bash(make *)"`. No `allow` emits no `--tools`, every tool of the kind, and `~allow=[ ]` emits `--tools ""`, none. An `mcp__` item, a tool's full name or `mcp__<server>__*`, bounds MCP tools too: an agent with an `allow` is started with `--strict-mcp-config` and only the servers its items name; a full name bounds one tool only under a mode that refuses, and under `.bypass_permissions` it would give its server's every tool, so it is an error there. `deny` is `--disallowed-tools` as written and wins in every mode. A rule in `allow` under `.bypass_permissions` bounds nothing and is an error, as is a bare name in `deny` whose tool `allow` gives, and a plugin kind takes names alone. `tools` given a list of strings is `an agent's own tools go in allow`, whose hint writes `~allow=[…]`, and `allowed_tools` and `disallowed_tools` are unknown parameters whose hints write `~allow=[…]` and `~deny=[…]`; a local agent's values known only at run time fail the run with the same messages. That frees `tools` for the procs an agent may call. No migration and no backwards compatibility: no version has been released | 9.1, 9.7, 20 | keep `tools` as the tool universe beside `allow` and `deny`; keep the old names `allowed_tools` and `disallowed_tools` in the lowered settings |

### 22.78 A proc describes itself, `bind` sets some of its parameters, and an agent calls procs

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 211 | The `///` lines directly above a proc are its description, as a struct's are (2.2), and in them (amended by 276: a `Parameters:` block and a `Returns` paragraph replace the tags) `@param <name> <text>` describes a parameter and `@return <text>` what the proc returns, as Javadoc writes them. A tag is `@` and a word of ASCII letters, then a space or the end of the line, so `/// @local/inbox/triage` stays text, and a line after a tag that is no tag continues it. The checker holds every proc's tags to its signature: an `@param` naming no parameter or one already named, a second `@return`, `@return` on a proc that returns nothing, a tag without its name or text, and an unknown tag, whose hint writes the nearest, such as `write @return` for `@returns`, are errors at the tag's line. A struct's `///` text takes no tags. No migration and no backwards compatibility: no version has been released | 2.2, 8.1 | a `@param` block in a `/** */` comment; tags checked only where something reads them |
| 212 | `bind(p, ~name=value, …)` is a proc value of `p`'s signature less the parameters it sets, each set by name with `~` (`~card` alone passes the local), positional or named-only, and its values are evaluated and copied when it runs, so a later change to a local does not reach it and a proc value stays no closure. `p` names a proc directly, since a proc type keeps no parameter names; a named-only parameter left unset makes it no proc value (amended by 215: a proc type keeps no positional parameter's name, and an unset named-only one stays in the value's type). A `bind` of load-time values is a load-time value. It uses `p` as a value of the type it gives, for recursion (amended by 230: a call cycle is no error). `bind` joins the prelude, and so the reserved words (2.5). No migration and no backwards compatibility: no version has been released | 2.5, 8.1, 8.6, 14.1 | closures that capture locals; partial application by position, which a later parameter could not be set by |
| 213 | `~tools` hands a claude or codex agent a list of procs it may call, on the agent and at a call, whose list takes the agent's place for that call (amended by 276: the description is the summary and the `Returns` paragraph, and each property its item's text). Each item is a proc named directly or a `bind` of one, so a tool's name is its proc's, its description the proc's `///` text with `Returns: ` and the `@return` text after it, and its input a JSON object of the parameters a `bind` leaves, each a property of its type's reply schema with its `@param` text, a positional one required, a named-only one optional when it has a default. A tool proc must be described, each parameter it hands the agent tagged, a value it returns tagged, and each of those JSON data. A string in the list is the agent's own tool, which goes in `allow`, and a plugin kind takes no tools, but keeps a setting `tools` its manifest declares. Naming a proc in `~tools` is no call and no use as a value, since the agent decides. No migration and no backwards compatibility: no version has been released | 9.1, 9.3, 9.8 | `~tools` of any value of a list of procs, whose names and descriptions a proc type does not keep; a call's tools added to the agent's |
| 214 | The process that runs the agent serves its tools, the daemon or a script's own `afkd FILE`, each call to an agent with tools on a server of its own that lives as long as the call: a Unix socket in a private directory, which the agent's CLI reaches as a stdio MCP server named `afkd`, the afkd binary run as `afkd tool-proxy <socket>`. A confined agent is given the directory and the binary, so `network []` still reaches it, and it calls every tool without a prompt, `~deny` still winning. A tool call runs as the caller's code, in its context, and a failure answers the agent as a tool error without failing the run; the agent's end stops the tool calls still running. No migration and no backwards compatibility: no version has been released | 8.3, 9.8 | an HTTP MCP server, which `network []` cannot reach; one server per process, which two agents at once would share |

### 22.79 A proc value is called as its proc is

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 215 | A proc value is called exactly as the proc it holds is: `f := retry` gives `f` the proc's whole type, so a call through `f` binds as a direct call does (6.6), positional arguments in order and `~` ones by name, and leaves out what a call to `retry` may, the held proc filling a left-out parameter with its own default when the call runs; a failing call fails with a direct call's message, the callee named as written. A proc type is written as a declaration's parameters are, `proc(cmd: str, tries: int = _, ~pause: duration = _) -> bool`, `= _` saying a call may leave the parameter out, never what it gets, so a value there is `a proc type marks a default with _, not a value`, and its parameters keep a declaration's order. A positional parameter's name does not count and a `~` one's does. A proc fits a proc type when their positional parameter types match in order, their `~` parameters match by name and type in any order, their returns match, and the proc has a default for every parameter the type marks; a default the type does not mark fits too, since every call through the type passes that argument, and one short of a mark is told which, at the proc, with the hint `give tries a default, or write tries: int in the type`. A list of procs is of the type that marks only what all of them do, and a call through a value reaches every proc used as a value whose type fits its own (8.2). A proc with a `~` parameter is a value, in every place a proc value goes, `~tools` and `bind` included. A schema's slot types keep 131's positional, required parameters. Supersedes 127 and 133. No migration and no backwards compatibility: no version has been released | 5.1, 6.6, 8.1, 8.2, 8.6 | keep 127's type with no defaults and no `~` parameters; a value fitting only a type exactly its own, so `g: proc(c: str, t: int) -> bool = f` would fail where `= retry` loads |

### 22.80 A type has an alias

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 216 | `Name :: type` declares a type alias, as Odin writes it: a second name for exactly the type written, not a new type, so a value of the one is a value of the other in both directions and an alias goes wherever a type is written, top-level or in a block. No new word marks it: an `Ada_Case` name with a type after `::` is one, told by spelling, a type that ends the line and whose name, if it is one, reads as a type's, so `Step :: retry` is a constant out of case whose note says the name declares a type alias and whose hint writes `STEP :: retry`. A name both cases share, a lone capital, declares one only where no value is written so, which keeps `A :: B` the constant 4.1 reads. A `::` with a proc type declares a proc when a block opens on its line and a type otherwise, so a `lower_snake` proc with no block is `proc "step" has no block`, whose hint names both. An alias of a struct, enum or schema builds and names it as the type does. An alias that reaches itself through aliases is `alias cycle: A -> A`, reported once at the chain's first alias, since a struct, which a cycle may pass through, holds a type that holds itself. A mismatch, a struct literal's message and an enum member's name the type as written, the alias where one was written, with a note writing out each alias it names and where it is declared, and an alias's `///` description reaches a typed agent's schema wherever the alias is written. No migration and no backwards compatibility: no version has been released | 2.2, 2.4, 3.5, 4.4, 5.1, 5.12, 9.3 | a `type` keyword, `type Step = proc(…)`; a distinct named type, which `retry` would not fit unconverted |

### 22.81 Std functions run at load

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 217 | A std function whose result depends on its arguments alone runs at load, wherever a top-level proc may be called there, so `USER :: str.lower(env.get("USER") ?? "afkd")` is a constant: the prelude's `len`, `has_key`, `contains`, `sort`, `reverse`, `slice`, `unique`, `keys`, `values`, `int`, `float`, `fail` and `bind`, all of `str`, `math` and `re`, `path.join`, `path.base`, `path.dir` and `path.ext`, the number packages' conversions, `csv` and `hash.sha256`, with `env.get`, `os.platform` and `os.hostname`, which read the loading machine. Each signature carries the mark, and the reference's §14 shows it. Each runs on a twin over the load-time value that shares its core with the run's function, and a parity test holds every twin to the run's answer. `delete_key`, which changes a local's map, and `path.abs` and `path.home`, which read the host, do not run at load, and any other std function called there is `time.now() cannot run at load`, at the call, or, in a proc, names it and the chain. An empty list's `math.sum` at load is `0` or `0.0` by the item type its list is written with, a parameter's or a local's type or the return type of the proc whose call gives it, through untyped locals, constants and type aliases, as the run's is; with no written type it is `… cannot run at load: math.sum of an empty list is 0 or 0.0 by the list's item type, which is not known at load`. The site's checker, which compiles no regex, gives a `re` call at load no value. `json` and the time calculators follow (amended by 233: `str.sha256` runs at load, as all of `str` does). No migration and no backwards compatibility: no version has been released | 4.1, 4.3, 8.1, 14, 19.1 | every std function at load; none but `env.get`; a `const fn` keyword |

### 22.82 An action returns the handle it made

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 218 | An `[[action]]` may name what it gives back, `returns = "Message"`, one of its own manifest's handle types, so a write that makes something hands it to the config: such an action's call gives `result[<leaf>.Message, <leaf>.Error]`, as an agent call gives its result (193), and an action that names none still gives `<leaf>.Error?`. The handle is the type a trigger of the plugin hands a run, so `telegram.edit(msg, …)` takes a message the plugin sent and one a service was passed alike. The plugin's ok reply carries it as `"handle"`, the `id`, `key` and typed `fields` of a unit (16.3); an ok reply without one, or one that breaks its type, is malformed, and a `handle` beside a refusal is ignored. A `returns` naming anything else, a scalar included, is refused at install and at load, naming the plugin and its handle types, and a `[[withable]]` names none (amended by 247: `returns` may name a list of a handle type, and a handle parameter may sit anywhere). No migration and no backwards compatibility: no version has been released | 5.4, 7.9, 16.3 | a plugin that exposes values, which a write's product is not; an action returning any value type, which nothing a write makes needs before a handle |

### 22.83 A skill resolves through three tiers

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 219 | afkd bundles no skill: a skill name resolves first hit wins through the project root (`<work_dir>/.afkd/skills/`), the config directory's `skills/` and installed plugins (`<install name>/<skill>`), so the Telegram skill is `@afkd/telegram/telegram`, shipped by the plugin. `afkd lint` reports a name no installed plugin provides as `unknown-skill`, beside `unknown-model`. | 9.6, 18.3 | Keep a fourth, compiled-in tier for `telegram`; rejected, since the plugin carries the skill and a binary-embedded copy would shadow nothing and drift from it. |

### 22.84 A named argument is written without ~ at the call

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 220 | A `~` in a signature says that a call must pass that parameter by name, and a call passes it as `name=value`, without the `~`, as Odin and Python do, since the `=` already says the argument is named: `sh("make", timeout=5m)`, `json.encode(row, indent=true)`, `claude.agent[int](model="opus")`, on every call that binds a `~` parameter, a proc, a std call, a plugin action, a withable, an agent, a session and a call to either. There is no short form: a local passed to the parameter of its own name is written `pause=pause`, and `afkd fmt` keeps it so. A `~` at a call, `~name=value`, `~name`, `~a.b` or `~f()`, is the load error `a named argument takes no ~`, whose hint writes the argument as `name=value`, `name=name`, `b=a.b` or `name=f()`, and the argument is bound as the hint writes it. A named-only parameter passed by position stays `<name> is named-only`, whose hint writes it by name, and a positional one passed by name stays `<name> is positional`, whose hint is `pass it in its place`. Every message and hint that writes a named argument writes it without `~`, and one that names a parameter alone writes its bare name, `bind sets card twice`, `scribe.agent takes no tools`. `~` keeps its other uses, the named-only marker in a signature and the jitter range `every 1m~3m`, and the `` unexpected `~` `` hint names both. Replaces 206. No migration and no backwards compatibility: no version has been released | 2.6, 6.6, 8.1, 20, 21 | keep `~name=value` and `~name` at the call (206) |

### 22.85 A std package rnd draws random values

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 221 | `import "std:rnd"` binds `rnd`, the library's randomness: `rnd.int(from, to)` a whole number from `from` up to but not including `to`, as `slice` counts, each as likely, where a `to` at or below `from` fails the run; `rnd.float()` a multiple of 2^-53 from `0.0` up to but not including `1.0`; and `rnd.uuid_v4()` a version 4 UUID, lowercase and hyphenated. All three draw from the operating system's secure random source with no seed, so a value never repeats a run's and a UUID is fit for an id nobody may guess, and none runs at load, where a random value is not yet known: a constant that calls one is a load error that says its value is only known at run time. The engine reads the source through a seam of its own, so its tests draw from scripted bytes. The library has eighteen packages. No migration and no backwards compatibility: no version has been released | 3.4, 4.1, 14.20 | a seed for reproducible runs, which would make a UUID guessable; the jitter's clock-seeded stream, which is not secure; `rnd.uuid`, which would not say which version |

### 22.86 A `$` line takes `sh`'s options

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 222 | A `$` line takes the named options `sh` takes, `timeout`, `detached`, `capture`, `cwd` and `env`, in parentheses right after its `$`: `$(timeout=10m) cargo test`. So a command that needs a longer timeout, its own `cwd` or `env`, or to run detached stays a `$` line, its `#{…}` still quoted, where it had to move into `sh(…)` and paste `#{…}` into the shell line raw. The options are bound and checked as an `sh` call's named arguments are, against `sh`'s signature without its command and under `sh`'s own rules, and evaluated when the line runs, before the command's `#{…}`. The `(` follows the `$` at once, and the options close on the `$`'s line; `$ (…)`, with a blank, is a command that starts with a subshell. `$()` is an error, `` `$()` sets no option ``. A statement with options still fails the run on its command's failure; `capture` changes nothing on it, since a statement keeps no result. A value with options is `sh` with a quoted line. `afkd fmt` keeps a `$` line's options as written, and still writes as a `$` value only an `sh("…")` call without options. Amends 150. No migration and no backwards compatibility: no version has been released | 7.9, 7.11, 12.3, 14.1, 20.2, 21.1 | a `with timeout(…)` scope, which covers only `timeout` and reads as covering a whole block; `sh` quoting its string, which 149 rejected; the options read as raw text, out of the checker's reach |

### 22.87 A proc that never returns is declared -> !

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 223 | `fail`'s type is written `!`, as Odin and Rust write the type of a call that never returns, and a proc may declare it, `die :: proc(msg: str) -> ! { … }`, alone after the `->` of a proc or a proc type and nowhere else, never optional. Every path through such a proc ends in a statement that is a call typed `!`, `fail(…)` or a call of another `-> !` proc, so a path that reaches the body's end and a `return` in it are errors on their lines. A call of one is typed `!` as `fail(…)` is: it fits every type, a statement that is one ends a path, narrows and makes the code after it never run as a `fail(…)` statement does, and binding one is 140's error naming its callee. A schema's slot type never returns `!`, since afkd waits on a slot to return. | 5.1, 7.6, 7.10, 8.1, 18.3 | a word for the type, which would take a name programs use as a local |

### 22.88 A std package fn holds the functions that take or give a proc

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 224 | `import "std:fn"` binds `fn`, the library's functions that take or give a proc: `fn.map`, `fn.filter`, `fn.any`, `fn.all`, `fn.find` and `fn.sort_by` over a list and a proc they call on its items, and `fn.compose` of two procs. Each takes its proc as a proc value and calls it with positional arguments in the caller's context, as a call through a value does, so a config that filters, maps or sorts a list of structs writes no `for` loop and `sort_by` orders what `sort` cannot. The proc fits the shape its parameter writes as any proc fits a proc type, `T` being the list's item type and `U`, `K`, `B` and `C` the one value the proc returns, checked at load with the shape and the proc's type in the error. `any`, `all` and `find` stop at the item that settles them. `compose`'s value carries its two procs and nothing else, so 8.1's no closures holds, and a call through it reaches what a call through either reaches. All seven run at load, each call through the proc paying the load's steps, with the procs they call written in the call. The library counts nineteen packages. No migration and no backwards compatibility: no version has been released | 4.1, 8.1, 14.21 | a method syntax on lists, `xs.map(f)`, which the language has nowhere else; generic procs, which would need type parameters in every signature |

### 22.89 A sandbox's network is a list of the hosts and ports it reaches

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 225 | A sandbox's `network` is a list of `name:port` entries, and `off`, `loopback` and `host` go: a sandbox reaches only what every list of its stack names, connecting or listening, and `network []` or none reaches nothing. It has no network of its own, so `localhost` is the machine's, reached only by a `localhost` entry; a name is reached only at that name, through a proxy afkd runs outside the sandbox, an IP-address entry at that address, and no UDP leaves. Landlock holds the ports and a seccomp supervisor in afkd checks and performs every `connect`, `bind` and `listen` (ADR-0084). A request afkd sends itself checks its URL and each redirect against the same lists. | 10.1, 10.2, 14.17 | per-host lists deferred and three coarse modes, ADR-0008's first version; Landlock alone, which opens a port to every address; a network namespace with relays, whose `localhost` is not the machine's |

### 22.90 `fn.partial` sets some of a proc's parameters

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 226 | Setting some of a proc's parameters is `fn.partial(p, name=value, …)` of `std:fn`, the library's package of functions that take or give a proc, under the name partial application goes by. It gives the proc value of the parameters it leaves, each as `p`'s type writes it, a named-only one with its default included, so `fn.partial(add, x=1)` of `add :: proc(x: int, y: int, ~effort := Effort.high)` is a `proc(y: int, ~effort: Effort = _)` whose calls leave `effort` out or set it. Its rules, at load and at run, are 212's, and its errors name `fn.partial`. The prelude reserves no word for it. Amends 212. No migration and no backwards compatibility: no version has been released | 3.5, 8.6, 9.8, 14.2, 14.21 | a prelude word, reserved in every file; a syntax of its own, `add.(1)`, whose leading `.` already means an enum member and which sets only the first parameter |

### 22.91 Every call that can fail returns a result

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 227 | Every std call that can fail returns a `result[T, E]`, read with `match` or `??`. The writes, `fs.make_dir`, `fs.write_file`, `fs.remove_file`, `fs.remove_dir`, `fs.copy`, `fs.move`, `fs.append_file` and `fs.symlink`, the `git` writes, `git.checkout`, `git.reset`, `git.rebase`, `git.add`, `git.commit`, `git.push` and `git.clone`, the daemon calls `afkd.start`, `stop`, `restart`, `run`, `reload`, `quit`, `set_capacity` and `reset_capacity`, and a plugin action that names no `returns` give a `result[nil, E]`, `.ok(nil)` when they worked, where they gave an `E?`; `nil` is a type only as a result's value type. A call that runs a program, `sh`, `exec`, `git.fetch` and a `$` value, gives a `result[afkd.Process_Result, afkd.Process_Error]`: `.ok` of its `stdout`, `stderr` and `duration` when it exited 0, and `.err` of those, its `message` and its `code` when it did not, so a program whose exit status is data is matched on the `.err`'s `code`. A failure is read one way, the call's `.err`, and each old read, `err != nil` on a result, `r.error`, `r.code` or `p.ok`, is a load error whose hint writes the `match`. Only an `afkd.Outcome`, which a hook is handed and no call returns, keeps its `error`, and only its `error` narrows. Supersedes 166 for a process result and 192's `E?` for a call that returns only its error, and amends 143. No migration and no backwards compatibility: no version has been released, and a config written for an earlier afkd is rewritten by hand | 5.4, 5.5, 5.7, 5.10, 7.9, 7.11, 14.1, 14.2, 14.3, 14.4, 14.5, 16.3 | a `?` after a call that fails the run on its `.err`, put off; keep the `E?` of the calls that give nothing and a process result's `error` beside results for the rest, two ways to read one failure |

### 22.92 A type named in PascalCase loads with a warning

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 228 | A struct, enum, schema or type alias named in `PascalCase`, `DeployTarget`, the spelling of most languages, loads and means the same as any type's name, where it was a load error that refused a config over a name's case. `Ada_Case` stays the language's style: `afkd lint`'s `pascal-case` warns once at each such declaration, at its name, with the `Ada_Case` spelling as its hint, and its uses, written as declared, report nothing. A name is `PascalCase` when it holds no `_` and its `Ada_Case` spelling with the `_`s dropped is the name, so `HTTPRequest` and `deployTarget` stay errors. A plugin's handle type stays `Ada_Case`, since its manifest is no config `afkd lint` reads. `afkd fmt` renames nothing. No migration and no backwards compatibility: no version has been released | 2.4, 5.12, 18.3 | an error, as it was; `DeployTarget` and `Deploy_Target` as one name, which a case-sensitive language has nowhere else; a rename by `afkd fmt`, which would rewrite every use across packages |

### 22.93 A `for` takes `continue`

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 229 | `continue` ends the innermost `for`'s iteration and goes on with its next, so skipping the rest of one iteration takes no `if` around everything after the check. Its limits are `break`'s: a statement of a `for` only, an error outside one and out of a `parallel` branch, `parallel for`'s body included, whose `for` is the branch. It ends a path as `break` does, for code that never runs and for a branch that gives a value, and never ends a proc's. A block after `if x == nil { continue }` or `{ break }` with no `else` sees `x` narrowed, as after `{ return }`: the rest of the iteration runs only when the check failed, and the guard is what `continue` is for. `break` gains that narrowing here too, one rule for every block that ends its path, the loop's exits included. `continue` is reserved (2.5). No std `retry` and no `for … else`. No migration and no backwards compatibility: no version has been released | 2.5, 5.7, 7.1, 7.5, 7.7, 7.12, 15, 18.3 | an `if` around the rest of the body, which 23 parked `continue` for, and which a guard clause buries one level deeper per check; a std `retry` or a `for … else`, left out |

### 22.94 A proc may call itself, up to 256 calls deep

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 230 | A proc may call itself, directly or through other procs, through a proc value, a list of procs, `fn.partial`, `fn.compose` and `fn.map` included, through a struct constant's proc field and across packages, and no cycle of calls is a load error, where every cycle was one and so no code could walk a recursive struct, which a typed reply or `json.decode` may give, past a fixed depth. At most 256 proc calls are open at once on a run's path, the call being made included, so a call a slot or `main` makes is 1 deep, and every proc call counts, not only one that recurses; a `parallel` branch and a tool call count on from the calls open where they start. The call that would be the 257th open one is a fault at the call, before the proc runs, `countdown() nests 257 calls deep, past the limit of 256`, naming the proc by its identity, `shared.countdown()` for package shared's, and it fails the run as any fault does, out of reach of `match` and `??`. 256 is the depth afkd lets every other nesting reach, so a proc that calls itself once for each level walks any value afkd holds, a `json.decode` document being at most 128 deep, and a list is walked with `for`. At load a constant may call a recursive proc, `FACTORIAL :: fact(5)` being `120`, under the load's own bound on nesting, whose error is `spin() nests deeper than 256 at load`, at the constant. The call graph still reaches every instance's slot and every proc of a fitting type, for which services use an agent (#118), and no longer for recursion. Supersedes 26, and amends 120 and 130. No migration and no backwards compatibility: no version has been released | 5.11, 7.9, 8.2, 8.6, 9.8, 14.21, 18.2, 20.3 | Python's limit of 1000, whose stack and run tree a config would carry four times over for no value it holds; the call graph's edges cut to the values that can flow to a call, which still leaves a recursive struct no code can walk |

### 22.95 A proc takes at most three positional parameters

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 231 | `afkd lint`'s `too-many-positionals` warns at a proc that takes more than three positional parameters, at its name, since a call names none of them: `ship(t, m, site, names)` reads only with the declaration open beside it, where three still read, as `slice(xs, start, end)` does. A defaulted positional parameter is counted and a `~` one never, and the cap is fixed at three, as `line-length`'s 100 is, with no setting. A proc type is counted the same way, at the name it is the type of, so a proc that fits a proc type fits the rule too, both having the same positional parameters (8.1). A slot written in place is not counted, since its kind or its schema sets its signature, and a schema's code slot is counted once, at its field. The hint offers a struct beside `~`, for a proc used as a value, whose `~` parameters would each need a default. No migration and no backwards compatibility: no version has been released | 8.1, 18.3 | a load error, which refuses a config over its style; a cap setting; `~` parameters counted too, which would warn at a proc type a passing proc fits |

### 22.96 The language is called afk and its files end in .afk

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 232 | The language is called afk, and every file of it ends in `.afk`: the entry file is `daemon.afk`, and a package file, a plugin companion's settings file and a script end in `.afk` too. A script runs with no daemon, so a file named for the daemon read as the daemon's own; the language takes its own name, and the editor's language id is `afk`, its scope `source.afk` and a docs fence ```` ```afk ````. The binary, the daemon, its directories and the runtime's package `import "afkd"` keep the name afkd, and so does the `#!/usr/bin/env afkd` line. The first-run seed keeps `afkd.conf` as its one retired name (3.2; superseded 2026-12-20 per ADR-0069: the seed no longer looks for an `afkd.conf`). No migration and no backwards compatibility: no version has been released | 2.1, 3.2, 3.7 | keeping the daemon's name as the extension |

### 22.97 Hashing lives in str and fs

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 233 | `std:hash` and `hash.Error` go: a text's digest is `str.sha256(text)`, among the other text functions, and a file's is `fs.sha256(path) -> result[str, fs.Error]`, among the other file functions, so hashing lives where the thing hashed does. The digests, the streamed read and the error's reasons are 173's, and the error is the `fs.Error` every `fs` read gives. `import "std:hash"` is the unknown std package error, with no alias, and its note lists the eighteen std packages. A bare `sha256(…)` hints `str.sha256()` alone, though `fs` holds a `sha256` too, since a bare call reads as a text's digest. Amends 173, 192 and 217. No migration and no backwards compatibility: no version has been released | 14.2, 14.13, 14.19 | keeping `std:hash` beside them; an alias for `import "std:hash"`; `fs.sha256_file` |

### 22.98 The global built-in types are written in small letters

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 234 | The eight global built-in types, `int`, `float`, `bool`, `str`, `duration`, `list`, `map` and `result`, are written in small letters, and every declared or package type is `Ada_Case`, so a type's case tells whether it is built into the language or declared somewhere, `Repo`, `fs.Error`, `claude.Agent`: `list[T]`, `map[T]` and `result[T, E]`, the same types with the same rules, wherever a type is written, a typed agent's reply, a type alias and `json.decode`'s type argument included (amended by 255: a map's type names its key, `map[K, V]`). `List`, `Map` and `Result` where a type is written are load errors, `unknown type "List"`, `unknown type "Map"` and `unknown type "Result"`, each at its word and whose hint writes the word in small letters, and the file is checked on as if it said so; as names `list`, `map` and `result` stay free. A struct, enum, schema or type alias declared as `list`, `map` or `result` is a load error, `"list" is a global type and cannot be declared`, and so is one declared as `List`, `Map` or `Result`, which every written type reads as the global one. A plugin manifest writes `list[T]` and `map[T]`, and one that types a setting, a parameter or a field with `List` or `Map` is refused by `afkd install` and `afkd update`, and an installed one is a load fault at its manifest, naming the plugin and the field, whose fix writes the type anew. Messages, the highlighter and the std lexicon write the new names. Amends 204. No migration and no backwards compatibility: no version has been released | 2.4, 5.1, 5.4, 16 | keep `List`, `Map` and `Result`; take both spellings |

### 22.99 A sandbox passes on only the environment variables it names

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 235 | A sandbox's `env` lists the names of the daemon's environment variables its commands and agents get, and they get no others: a sandbox with no `env` passes none, not even `HOME` or `PATH`, where every confined step inherited the daemon's whole environment, its credentials included. A listed name passes the daemon's value and one the daemon lacks stays unset. What the config sets for the run is added whatever the list names: the service's `env` map, `env.vars(...)`, an `sh` call's `env`, afkd's `AFKD_*` variables, a network list's proxy variables and an agent kind's own. Nested sandboxes pass the names every level that sets `env` lists, a level that sets none inheriting, as `network` and the paths compose. An entry that is not a variable's name is a load error with a hint. `env` alone does not count as one of `network`, `read_only` and `read_write`. A step outside every sandbox still inherits the daemon's whole environment. ADR-0085 records the mechanism. No migration and no backwards compatibility: no version has been released | 10.1, 10.2, 14.12, 19.4 | a default list such as `HOME`, `PATH` and `LANG`, which passes a name nobody chose; a deny list, which leaks every name nobody thought of; a level silent on `env` read as `env []`, which makes every nested sandbox repeat its parent's list; bwrap's `--clearenv` with `--setenv`, which puts every passed value, a token among them, in an argv |

### 22.100 The agent kinds' collection is ai

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 236 | The agent kinds' collection is `ai`: an agent kind is imported as `import "ai:claude"` and `import "ai:codex"`, its package's path is `ai:<kind>` wherever one is named, a note or a did-you-mean included, and the compiled-in kinds' manifests are named `ai:claude` and `ai:codex`. Only the collection's name changes: the kinds, `claude.agent(…)`, `claude.Agent` and the error `unknown agent package` keep the word agent. Amends 84, 90, 187 and 196. No migration and no backwards compatibility: no version has been released | 3.4, 9.2 | keeping `agent` |

### 22.101 The service kinds' collection is svc

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 237 | The service kinds' collection is `svc`: the seven compiled-in kinds are imported as `import "svc:interval"`, `"svc:daily"`, `"svc:hourly"`, `"svc:monthly"`, `"svc:manual"`, `"svc:fswatch"` and `"svc:webhook"`, and a package of the collection is `svc:<kind>` wherever one is named, a note, a did-you-mean and a hint included. Only the collection's name changes: `service(daily)`, the `service` keyword, `afkd.Service` and the errors `unknown service package` and `unknown service kind` keep the word service. Amends 168, 187 and 196. No migration and no backwards compatibility: no version has been released | 3.4, 13 | keeping `service` |

### 22.102 json.decode takes its type in brackets

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 238 | `json.decode[T](text)` takes its type in brackets before the parentheses, as an agent's reply type is written, `claude.agent[Verdict](…)`, since a type is not a value and has no place among a call's arguments. `T` is written as a parameter's type is, and a word inside the brackets is a type whatever local, parameter or proc of that name is in scope, so a local named `list` or `map` takes nothing from `json.decode[list[str]](raw)`; a name that is no type is the parameter's own error. The call takes one argument, the text. Without brackets, `T` is the declared type of the local the call's value goes to through `??`, `rows: list[Row] = json.decode(raw) ?? [ ]`, the one place a reader sees the type beside the call. Brackets that spell no type are `the brackets after json.decode hold the type it reads`, and a call with no `T` to read `json.decode has no type to read the text as`, whose hint names both ways. Amends 179. No migration and no backwards compatibility: no version has been released | 14.10, 6.6, 7.2 | `T` as the second argument (179); `T` inferred from any expected type; a `T=` name |

### 22.103 A proc takes type parameters in brackets

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 239 | A proc takes type parameters in brackets on its name, `first[T] :: proc(xs: list[T]) -> T?`, so one proc works over any type, as `list[T]`, `claude.agent[T]` and `json.decode[T]` (238) do. The brackets go on the name, not after `proc`, since the type parameters hold for the whole of what `::` binds; only a top-level proc with a block takes them, and each is named as a type is. Inside the proc a `T` goes wherever a type is written and fits only a `T`, and the body may only pass, store and return one or put it in a list or a map: anything else, `x + 1`, `x.name`, `x == y`, `"#{x}"`, `json.encode(x)` or `json.decode[T]`, is a load error at the proc, whether or not anything calls it, with a hint that says what a `T` allows. A call writes its types in brackets, `first[int](nums)`, `pair[int, str](…)`, or leaves them to be read: from its arguments first, a later argument checked against a type an earlier one read, then, for one only its returns name, from the declared type of the local the value goes to through `??`, as 238 reads `json.decode`'s. No other expected type is read, and one read from neither is `cannot tell which type T of first is`, whose hint writes the brackets. A proc with type parameters passed as a value takes its types from the proc type it fits, `fn.map(names, wrap)` included; at load, where a value names its proc before any type is read, it is no value (amended by 240: a value read at load takes its types as one in code does), and `fn.partial`, an agent's `~tools` and a script's `main` take none. Generic structs and aliases of generic types are left to their own decisions | 8.7, 4.4, 3.7 | brackets after `proc`; brackets on a proc value; a `T` read from any expected type; a `T` bounded by an interface; a local proc with type parameters |

### 22.104 A proc with type parameters is a value at load

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 240 | A proc with type parameters is a value at load as it is in code: a struct field or list item of a known type in a constant or a setting, a parameter's default under its parameter's type and a slot that names it under the slot's signature each read its types off the proc type it fits, `CHECKS :: [ Check{ name: "first", pick: first } ]`, and one read from nothing is `cannot tell which type T of first is` with a hint for the place: a constant or setting with no proc type written, an untyped parameter, and a slot whose signature names none of the proc's type parameters. The build erases the types, so the one proc the value names runs for every type it is read as, as it does when passed in code. Amends 239. No migration and no backwards compatibility: no version has been released | 8.7, 4.1, 8.1, 12.6 | keep the refusal, `first takes type parameters, so it is no value at load`; record each place's instance now, which waits for one proc built per type list |

### 22.105 One proc is built per list of types

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 241 | A proc with type parameters is built once for each list of types its uses give it, an instance named by those types, `first[str]`, `shared.first[list[int]]`, `#2` after one written alike, which the run tree names its calls by; so `json.decode[T]` inside one reads the type its call gives, where it was `json.decode reads JSON data, not a T`. The instances are made from the uses outside every such proc and, through each instance, from the uses in its body, and a value read at load names the instance the proc type it stands at gives, once for each instance of the proc whose default holds it. A `T` that is not JSON data is the error at the use that gives it, a type nesting deeper than 32 levels or made of more than 256 types and a 1025th instance are load errors at the use that would build them, a proc no use gives types is built for none, and its local definitions are built once under its own identity. Amends 239 and 240: the build no longer erases the types. No migration and no backwards compatibility: no version has been released | 8.7, 8.5 | erase the types and pass a decode its shape when the call runs; keep refusing `json.decode[T]` in such a proc; bound the instances by their types' depth alone |

### 22.106 A struct takes type parameters in brackets

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 242 | A struct takes type parameters in brackets on its name, `Box[T] :: struct { value: T, seen: list[T] }`, as a proc does (239), so one struct holds any type. Where a type is written it is written with its types, `Box[int]`, and goes wherever a struct does, a reply type and `json.decode[…]` included, whose shape is the struct's with its types written in; a bare `Box` or another count is `Box takes 1 type: write Box[…]`. Its types are matched exactly, as a proc type's parameters are, since a field of a proc type would otherwise take what it must not. A literal reads its types from its brackets, `Bag[int]{ items: [ ] }`, then from the type expected where it stands, then from its fields, those that give a type first and an empty `[ ]`, `{ }` or `nil` last, whatever their written order; one read from none is `cannot tell which type T of Box is`. A struct holds itself only with its own type parameters, as they are or swapped, and reaches others with types that do not grow; one that reaches itself with a type holding its own type parameter is a load error, as its types would have no end, and so is one whose fields reach a type past an instance's bounds (241), deeper than 32 levels or made of more than 256 types. Such a struct is declared at the top level, as such a proc is. No migration and no backwards compatibility: no version has been released | 5.8, 8.7 | brackets after `struct`; a struct's types matched loosely, each fitting; a literal's types read only from an annotated local; fields read in their written order; generic enums and schemas in the same step |

### 22.107 A slot leaves its types to its kind

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 243 | A slot written in place may leave out the type of any of its parameters, and the parameter then takes the type its kind or its schema passes there: `on_run proc(run) { … }`, `on_done proc(run, card, outcome) { … }`, `pick proc(xs) { … }`, each checked exactly as if the types were written, its body getting the same errors. The kind already fixes every type a slot's head could write, so writing them was text the author could not choose, and a file needed `import "afkd"` for `afkd.Run` alone. A type that is written must still be the kind's, a head may mix the two, the slot still names every parameter in order, and `_` still skips one. Only a slot written in place takes its types from its place: a declared proc, top-level or local, a proc type and a schema's slot field write every type, and a declared proc's missing one keeps `parameter `x` needs a type or a default`, with the note `only a slot written in place takes its parameters' types from its kind or its schema`. Every hint that writes a slot's head writes the names alone, `write on_run proc(run, changes)`, the shortest text that loads and one that names no type the file may not import, while a message that says what a kind passes keeps the types, `too many parameters: on_run under service(daily) gives (run: afkd.Run)`. The docs and the examples write slot heads without types. Amends 111 and 199, and the 2026-10-01 amendment of ADR-0083. No migration and no backwards compatibility: no version has been released | 12.6, 5.11, 8.1 | every type written, as before; a declared proc taking its types from the slot that names it, which has many places and is a value of its own whole type (6.4) |

### 22.108 A type alias takes type parameters

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 244 | A type alias takes type parameters in brackets on its name, `Slot[T] :: Box[T]`, as a struct does (242), and is written with its types, `Slot[int]`, the type it names with them in place, everywhere and in both directions; a bare `Slot` or another count is the error a bare generic struct is. One with none names one whole type, `Ints :: Box[int]`: a bare generic struct in it is `Box takes 1 type: write Box[…]` with the hint `write Slot[T] :: Box[T]`, and brackets after it are `Ints takes no types: it is Box[int]`, but for an agent or session type's, which hold its reply type. One that takes type parameters is a type of its own, never followed to the declaration a bare name in it names. A literal through it reads the alias's own types, from its brackets, the type expected and the struct's fields, so `Dup[T] :: Pair[T, T]` gives both of `Pair`'s types one type. Every alias's type, one with no type parameters too, and the type an alias makes with the types it is given are held to 256 types, an instance's bound on its parts (241), so a chain whose type doubles at each step is a load error once, where it first passes it, and unknown above; a deep type written through an alias loads as it does written out. A type parameter's name is read before an alias's of that name, and the load-time evaluator reads a type and a literal through an alias as the checker does. A mismatch names `Slot[int]` as written, with the note `Slot[T] is Box[T]`, and a description carries to each position written so. Such an alias is declared at the top level. No migration and no backwards compatibility: no version has been released | 5.12, 5.8, 8.7 | aliases of generic types only filled in, with no type parameters; a literal through one reading the struct's types, which can give a type the alias cannot name; an alias's type left unbounded, since its text is written once; an alias's type held to an instance's 32 levels too, which would refuse a deep type that loads written out |
| 245 | `afkd lint`'s `too-many-lines` warns at a proc whose body holds more than 100 lines of code, at its name, and at a slot written in place, at its key, as clippy's `too_many_lines` holds a function: a body past a screen does several steps in one, and a reader has to hold all of it to follow any of it. Counted are the lines between the body's braces that hold a token, so a blank line and a line of nothing but a comment are not, and a string literal counts as the one line it opens on, since a prompt or a script held in a proc is text to read, not steps to follow; a `$` line counts each line it continues over, being a command. A proc declared inside another counts toward the outer one and is held to the cap on its own. A slot's body is held as a declared proc's is, its kind setting only its signature. The cap is fixed at 100, as `line-length`'s 100 and `too-many-positionals`' three are, with no setting. No migration and no backwards compatibility: no version has been released | 8, 18.3 | a cap setting; blank and comment lines counted; each line of a string counted; slots left out, as `too-many-positionals` leaves out their parameters; a load error, which refuses a config over its style |

### 22.109 A plugin declares enums and structs

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 246 | A plugin's manifest declares enums, `[[enum]]` with a `name` in `Ada_Case` and its `values` in `lower_snake`, and structs, `[[struct]]` with `[[struct.field]]`s each typed as a setting is, with an optional `default` and `secret = true` on a `str`, so a plugin types what its API exchanges beyond its handles: `tracker.Priority`, `tracker.Workspace`. Each is a type a config names `<leaf>.<Name>` and the manifest names bare, sharing the plugin's one namespace with its kinds, actions, withables and handle types. A declared enum is an enum as a config's own is (5.2), its members `.urgent` or `tracker.Priority.urgent`, a bare word in a setting (amended by 254), crossing the wire as its name. A struct is built and read as a config's own (5.8) and crosses as an object of every field. Each goes where its site can hold it: an enum in a setting, a parameter, a return, a slot value, a handle's, a struct's or a reply's field and a config setting; a struct in a kind's setting, a parameter, a return, a slot value and a reply field with no secret, never in a handle's or another struct's field (amended by 302: a struct nests, in a handle's field too) nor in a plugin's settings file, which imports nothing; a `map` holds an enum's members, never a struct. A plugin's struct takes field defaults, the one departure from 5.8 and its parked "Record types" note: a config cannot see the manifest to repeat every field, and a plugin that adds a field with a default leaves its configs loading; a config's own struct still has none. A trigger kind's slots may be passed values of these types between the run and the item, the same in each slot, which the plugin hands over in each unit's `args`, and an action may return one of them, a list of either or a map of an enum, as its ok reply's `value` (amended by 261: it may return any type a parameter takes but `enum`). A `secret` field's value is masked as `***` in every log line, the trace, `afkd top` and every error from the moment it enters such a field, however it enters: a literal, a value read at load, a value a plugin's reply or unit hands over, and an assignment to the field; so is each form afkd itself writes it in, shell-quoted in a `$` line, escaped in the JSON a plugin is sent and in a value afkd shows, so a `'`, a `"` or a `\` in it shows nothing. The command or plugin it is passed to still gets it, and a string code derives from it is a new value, not masked. What a run registers is the run's: each run masks with a copy of what its trigger holds, so it ends with the run, while a trigger child's wire keeps every secret it sent the child, which may echo any of them, for as long as the arming lives. An alias of a plugin's struct or enum builds and names it as the plugin's own name does (5.12). A secret is never quoted by a fault, so a reply short of a field or of another type names the field alone. No migration and no backwards compatibility: no version has been released | 16.3, 5.2, 5.8, 5.9, 12.6 | a struct built from the kind's settings, which ties every call to one service's settings; the values handed over once in `hello`, which no per-item account fits; structs in a plugin's settings file, which has no imports to name one; a mask threaded through the worker seam, which every runner would carry; refusing to assign to a secret field, which leaves the masking unsaid for a value built another way; refusing a plugin struct literal or enum member through an alias, which every other alias builds or names (5.12); masking the raw text alone, which a `$` line's quoting or a JSON escape slips past; one mask for a trigger's whole arming, which grows with every run |

### 22.110 An action returns a list of handles and takes a handle in any parameter

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 247 | An `[[action]]`'s `returns` may name a list of one of its manifest's handle types, `returns = "list[Issue]"`, so a read that finds many items hands them all to the config: its call gives `result[list[<leaf>.Issue], <leaf>.Error]`, and the plugin's ok reply carries them as `"handles"`, an array of handles each written as a returned `"handle"` is (218) and typed as one, so one element that breaks the manifest makes the whole reply malformed; an ok reply with no `handles` is malformed too, `[]` is the empty list, and `handles` beside a refusal is ignored. A `list[…]` of anything but a declared handle type, enum or struct (246) is refused at install and at load (amended by 261: a `list[…]` of what a parameter's list holds is a type it returns too). An action or withable takes a handle in any parameter, positional or named-only, of any handle type its manifest declares, so one call relates one item to another, `tracker.relate(team, issue, .blocked_by, lead)`, or takes a handle after a value that is no handle, under a parameter's usual rules (8.1): a positional one is required, a named-only one may be optional and is left out of the request when absent, and none takes a `default` or `values`. Each crosses as `{"id","key"}`, and a handle of another type is a load error. The reply to a `call` may be up to 8 MiB with its newline (amended by 302: so may a `call` request and a `poll` reply), so a page of handles with their fields fits; every other line of a plugin's wire keeps its 64 KiB. No migration and no backwards compatibility: no version has been released | 5.4, 7.9, 16.3 | a list return spelled as a key of its own, `returns_list = true`, a second spelling of a type the manifest already writes as `list[T]`; a `list[Issue]` parameter, which nothing needs before a listing is passed whole; every line's cap raised to 8 MiB, which would let any line of a long-lived child hold that much |

### 22.111 The network calls live in std:net

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 248 | The network calls are `std:net`'s, `import "std:net"` bound as `net`, each named for the protocol it speaks, so more of the network can join them there: `net.http_get`, `net.http_post` and `net.http_request`, with 182's parameters, defaults and results, and the types `net.Http_Response` and `net.Http_Error`, `Ada_Case` as every package type is (234). An unknown package whose name and a `_` begin the calls of exactly one package of its collection gets that package's import and those calls as its hint, `write import "std:fs" for fs.remove_file and fs.remove_dir` for `import "std:remove"`, ahead of a did-you-mean, since a name that begins a package's calls is an exact match where an edit distance is a guess; where they begin calls of more than one package, the did-you-mean or the note stands alone. Amends 182. No migration and no backwards compatibility: no version has been released | 3.4, 14.17 | a package per protocol; the types in PascalCase; a hint naming every package whose calls the name begins |

### 22.112 A name that holds a known proc is an agent's tool

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 249 | An item of `tools` may be a name that holds a proc known at load: a constant, top-level, a local definition or a package's, or a local declared with `:=` or `name: T =` that no later statement of its block assigns again, in a nested block either, whose value is a proc named directly, an `fn.partial` of one or another such name, followed to the end of the chain. It is the tool its value written in place is, its name, description, input and bound values alike, with every check an item gets in place, each error at the item with the note `add_one holds add, declared here (daemon.afk:7)`. A parameter, a loop variable, a name a `match` arm binds, a local assigned again, and a field or a list or map item read in code off one of them, off another local or off a call, hold a proc known only as the run goes, and are `tools takes procs known at load, and which proc step holds is known only as the run goes`, with a note at the place the run fills; any other proc value, a call's result itself, an `fn.compose(…)`, an `if` value or a field of a constant, is `tools takes procs by name, and check is a proc(name: str) -> bool value`. A held generic proc is refused as one written in place. Amends 213. No migration and no backwards compatibility: no version has been released | 7.2, 8.6, 9.8 | an assignment counted only where it can run before the agent is made, which needs flow analysis; the refusal of every name, which makes a reader write the `fn.partial` inline or twice |

### 22.113 The git calls take the checkout they act on

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 250 | Every `std:git` call but `git.clone` takes a last, named-only `~repo: str? = nil`, the checkout it acts on: `nil` is the current directory's, as before, and a relative path is resolved against the current directory. A call runs `git -C <repo>`, so a `repo` that is no checkout is git's own failure, with git's own message. `with git.worktree(rev, repo=dir)` cuts the worktree under `dir`'s `.afkd/worktrees/`, on the run's branch name in that repository, and tears both down there; one of another checkout may be cut inside a worktree of the run's own. `git.clone` makes a checkout, so it takes none. No migration and no backwards compatibility: no version has been released | 14.5, 15.2 | a `git.in(dir)` withable that moves the current directory; a shell `cd` before each line, which fails before git runs on a missing directory; `repo` on `git.clone` |

### 22.114 A plugin's types are optional and times

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 251 | A manifest writes `T?` wherever it writes a type, for any `T` that place takes, a handle type on a parameter or a `returns` included, and `time`, a `time.Time` crossing as an integer of unix milliseconds, so a plugin's API says when a value is absent and when it is a moment, without a stand-in that collides with a real value, an estimate of 0, or an integer code converts by hand. `nil` is JSON `null` both ways: a `T?` field sent `null` reads `nil`, a `T` one sent `null` is malformed, and an argument `nil` is `null` while a named-only parameter left out is no key, so a plugin tells "clear it" from "keep it". The `?` ends the whole type, once: `int??` is refused, and `list[int?]` is no type. A `T?` struct field with no `default` is `nil` when a literal leaves it out. A time is read to the whole second, as `time.Time` holds one, and is no setting's, since a setting is read at load, when no time exists; it has no `default`. A slot's run, outcome and item are never optional. No migration and no backwards compatibility: no version has been released | 16.3, 5.7, 14.8 | `null` read as a field left out, which cannot tell "clear" from "keep"; a stand-in value for absence; a time as text, which every plugin would format and parse; milliseconds kept on `time.Time`, which changes every `std:time` call; `T?` items inside a container, which no API named needs |

### 22.115 A script prints only what it prints

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 252 | A script run's stdout is only what the script prints, and afkd writes on its stderr only what went wrong: each failed step with the lines above it and its `✗ <step> failed: <why>` line, or an agent's end line, `failed after <time>: <why>`, which names its deadline, an agent's own stderr when it did not finish, and the error a failed run ends with, which the run's own failure leaves out of the tree, so it is said once. `-v` or `--verbose` before the path adds the narration, every step as a line indented under the proc it ran in, as the daemon console writes them but with no time and no label. `--log-format json` before the path writes each of afkd's lines as a JSON record, the daemon's own form, its `service` the script's name; the closing `afkd:` lines stay text, as every verb's fault line does. A script that does not load prints `afkd validate`'s card, its verdict line on stderr too. Only these two options may come before the path, each once and in any order; any other word there is the daemon route's, and `-v` with no script is refused with exit 2. The daemon's services narrate in their run logs as before. Someone who runs a script wants what it prints, and the narration buried it. No migration and no backwards compatibility: no version has been released | 3.7 | narration on stderr by default with a `-q` to quiet it; hiding every narration line and printing only the closing error, which says nothing of a failed call the script handles |

### 22.116 An sh string holding #{…} warns

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 253 | `afkd lint` warns at each `#{…}` of a string an `sh` call runs (`sh-interpolation`), since `sh` pastes the value into the shell line as shell syntax, where the same `#{…}` on a `$` line passes it shell-quoted as one argument: `sh("git checkout #{branch}")` runs what `branch` holds, and `$ git checkout #{branch}` does not. A string literal that is the call's whole argument, or is joined to the rest by `+`, warns at each `#{…}`; one under `??`, an `if` or a call is not read. Moving the string into a local must not silence it, so a `:=` local the call runs, alone or in a `+`, warns once at the call when it is given a `#{…}` by its `:=`, an `=`, a `+=` or a `+` anywhere in its body, directly or through another such local, with a note at the earliest. The hint writes the safe form wherever it runs the same command: the `$` line with the call's options, each `#{…}` lifted out of the shell quotes it is written in; for a local given one string, that string as the `$` line; for a local built up by `+=` in straight-line code before the call, the `exec` list of its words; otherwise it names the list or `env`. Parameters, fields, what a call returns and the rest are not followed: a command held as data is what `sh` is for. Like every warning it is `afkd lint`'s alone (207), and nothing turns it off yet. No migration and no backwards compatibility: no version has been released | 7.11, 14.1, 18.3 | a load error, which refuses a config over a command it may mean; quoting each `#{…}` of an `sh` string, which 149 refused; a warning at the call's own string only, which a local silences; following parameters, fields and what a call returns, where a command held as data is what `sh` is for |

### 22.117 A setting takes a value as code writes it

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 254 | A setting takes any value as code writes it beside its own spelling: `.high` for afkd's and a plugin's words, and for the words of `instances` and a `monthly` `day`; for a declared enum, a config's or a plugin's, also the member in full, a constant or a call at load that gives one; a list in brackets, as before. Each loads to what its own spelling does. A dotted word that is no member is the bare word's error; a declared enum's value of another type is the mismatch every typed setting gives, where afkd's one-off words, which code cannot type, keep `takes a bare word`. `afkd fmt` keeps a member as written, since a member of an enum whose members carry values has no bare spelling. Code keeps only its own: a bare word is still `unknown name` hinted `.high`, and a list without brackets a syntax error. No migration and no backwards compatibility: no version has been released | 4.3, 5.2, 5.11 | the bare word only, which makes every move between code and a setting a respelling; `afkd fmt` dropping the dot, which a carrying enum's member does not survive; code taking the bare word, which would make a bare name in code mean two things |

### 22.118 A map's type names its key

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 255 | A map's type names its key and its value, `map[K, V]`, as a result's names its two, and the key type is always written: `map[str, int]`, `map[Target, int]`. A key is `str` or an enum whose members carry no values, since a key is a name at run time and only such an enum's value is one; any other key type, a type parameter's included, is `<K> cannot key a map` where the type is written. A map written with one type, `map[int]`, is a load error, `a map's type names its key and its value`, whose hint writes `map[str, int]`, and the file is checked on as if it said so, as for a capitalised `List`. An index, a `for`'s key, `has_key` and `delete_key` take exactly `K`, so a `.member` key takes the map's enum, a `str` map takes no enum value and an enum map no string, and `keys` gives a `list[K]`, so an enum key comes back as its member, and `values` a `list[V]`. A literal where a `map[E, V]` is expected, the other side of `==` or `!=` included, writes each key as a member's name, and one where no map type is expected is keyed by `str`. A user schema's `map[E, V]` field takes the members as keys in its settings, a typed reply's and `json.decode`'s map keyed by an enum refuses a key that is no member, its schema naming the members, and a plugin manifest's map is keyed by `str` alone. Amends 234. No migration and no backwards compatibility: no version has been released | 2.6, 5.1, 5.2, 5.11, 6.5, 6.7, 8.7, 14.10, 16.3 | keep `map[T]`, keyed by `str` or an enum; write `map[K]V` as Go does; a `str` map that also takes an enum value as its member's name; a type parameter as a key, checked at each instance |

### 22.119 A local may shadow a name from outside its proc

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 256 | A local, a loop variable, a match binding or a parameter may take a top-level name of its package, a name its file imports or a prelude function's name, and shadows it in its scope: there the name means the local, as a value, a callee and the root of a dotted name, while a written type still reads the package or the import. A file that imports `std:path` may loop `for path in …`, and a new top-level proc in one file breaks no local of its name in the package's other files. Every read of the shadowed name elsewhere in the same top-level proc or slot, its local procs included, is `afkd lint`'s `shadowed-name`, at the read, and like every warning it is `afkd lint`'s alone (207). The rule stays between a proc's own blocks, a local definition shadows nothing (4.4), the keywords and `sandbox`, `queue` and `service` stay reserved for every name, and no prelude word is declared at the top level. No migration and no backwards compatibility: no version has been released | 2.5, 3.5, 7.2, 18.3 | Go's rule, shadowing with no warning; the rule kept at package scope; a warning at the shadowing declaration, where a body that never reads the outer name has nothing to fix; local definitions freed too |

### 22.120 JSON is read only by json.decode

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 257 | `json.decode` is the one way to read JSON. The path getters `json.string`, `json.int`, `json.float`, `json.bool`, `json.strings` and `json.ints` go, and so does the path language they read, so a second small language is not learnt for one value. `std:json` holds `json.decode`, `json.encode` and `json.Error`. An answer is read whole as a type the config declares, each object as a struct that names every key it holds (179). A `json.Error`'s `path` is where the text falls short, written as 14.10 says. A getter's name is the std namespace's no-member error, whose hint lists `decode` and `encode`. Amends 161, 179 and 192. No migration and no backwards compatibility: no version has been released | 3.4, 5.4, 6.4, 6.6, 7.9, 14.10, 14.16, 14.17, 18.2 | the getters kept as the shortcut for one value, the finding's other proposal; extra keys ignored by a decode, which 179 refused |

### 22.121 A run reads whether a stop is draining it

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 258 | `afkd.is_stopping() -> bool` reads whether a stop, a restart or a quit is draining the run, named as std names a yes-or-no read (`fs.is_dir`, `git.is_clean`), so a polling loop and a loop of agent calls can end their work when a stop lets the run finish, rather than run their remaining iterations back to back while every `time.sleep` returns at once. It reads the drain that wakes `time.sleep`: `true` wherever a drain wakes a sleep, in the run's code, a `parallel` branch, an agent's tool, `on_start` and `on_stop`, and in a quit from the moment its band reaches the run's service; a tracker's hooks, which run to completion under a stop of their own, read `false`. It reads the run, not a daemon, so it takes no `daemon`, and a script, which nothing drains and whose Ctrl-C cancels, reads `false` until the run ends at its next statement. It is not at load: no run exists there, and a constant would freeze `false`. `time.sleep` keeps its behaviour, and the guide's polling and agent loops check before each try. No migration and no backwards compatibility: no version has been released | 3.4, 3.7, 7.5, 12.3, 14.4, 14.8, 14.10, 19.7 | `daemon.stopping()`, the review's name, where `afkd` is the runtime's package and a yes-or-no read starts `is_`; a `time.sleep` that ends the run as `stopped` during a drain, which takes the outcome from the run; a `~daemon` parameter, which would read another daemon's quit, not this run's drain; `true` in a tracker's hooks, which needs a second flag beside the token they run under; a script's Ctrl-C as a drain |

### 22.122 A weekday is one enum in code and in a setting

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 259 | `time.weekday(t)` returns a `time.Weekday`, `std:time`'s enum of `mon`, `tue`, `wed`, `thu`, `fri`, `sat` and `sun`, Monday first, and a `daily` or `hourly` service's `day` takes a list of it, so a weekday read in code compares with `==` against a setting's day: `day PAYDAY` beside `time.weekday(time.now()) == PAYDAY`, with `PAYDAY :: time.Weekday.fri`. It is an enum of plain members as a config's own is (5.2): `.fri` where the type is known, `time.Weekday.fri` elsewhere, compared with `==` and `!=`, not ordered, interpolated as its name. `day` takes it as a setting takes a declared enum (254): the bare word, `.fri`, the member in full, or a constant or a call at load giving one or a list of them. `monthly`'s `day` tokens stay words, since `first_mon` and `last` are no weekdays. `time.format(t, "%u")` gives the ISO number. Amends 175. No migration and no backwards compatibility: no version has been released | 5.2, 5.10, 13.2, 13.3, 14.8 | an int from 1 to 7 on both sides, which a setting would write as numbers; a `str` from `time.weekday`, which no check ties to the setting's words; an ordered weekday enum, a rule no other enum has |

### 22.123 Every map read is a V?

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 260 | Every map read is a `V?`, off a constant too, so a copy of a constant into a local changes no read's type. A literal key path off a constant is still checked at load, in code, in a setting and in a constant, whatever parentheses wrap it, and a key the constant lacks is a load error, `constant map SITES has no key "shop"`, its hint the nearest key or the keys, on the left of `??` too, where the fallback does not stand in for it. A read past a key reads a `V?`, so `SITES["blog"]["dir"]` is the nil error, as off a local. Supersedes 49. No migration and no backwards compatibility: no version has been released | 5.7, 6.4, 6.5 | keep 49 and say at the error that a copy into a local reads `V?`, the finding's other proposal; a missing key on the left of `??` read as `nil`, which lets a misspelt key fall back silently |

### 22.124 An action returns any type a manifest writes

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 261 | An `[[action]]`'s `returns` names any type a parameter takes but `enum`, for which an action has no `values`: a scalar, `int`, `float`, `bool`, `str`, `duration` or `time`, a `list[…]` or a `map[str, …]` of what a parameter's list or map holds, or one of the plugin's enums or structs, each optional by one trailing `?`, beside a handle type, `Issue?` and `list[Issue]`. So a plugin hands back a count, a url, a time or a list of names as it is: `returns = "list[str]"` gives `result[list[str], <leaf>.Error]`, `.ok` of the `value` the ok reply carries, typed as a struct's or an enum's is (246), so a value of another type, or none where the type is not optional, is a malformed reply and the call's `.err`, and a `null` or absent one is `nil` for a `T?`. A `returns` that names no type, a misspelt handle type or a `list[…]` of one included, gets the fault every other type a manifest writes gets, "declares action `send` returning type `Mesage`; a type is …", listing every type the plugin declares, its handle types among them. Amends 246 and 247. No migration and no backwards compatibility: no version has been released | 16.3, 7.9 | a struct of one field wrapping the value, as a plugin had to write before; only `list[str]`, the one type the tracker needs |

### 22.125 A required read fails the load where it is written

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 262 | `fail(…)` may stand as the right side of `??` in a constant's own value, top-level or local, in a setting of a queue, a sandbox, a service or the `daemon` block, the arguments of a call either makes included, and in a plugin's config file. It runs only when the left side is `nil` or a result's `.err` at load, and then fails the load at the `fail` with its reason, `failed at load: TOKEN is unset`, as a `fail` a proc reaches at load fails it at the call. So `TOKEN :: env.get("TOKEN") ?? fail("TOKEN is unset")` is a `str` the load requires, read where it is written, and the docs read every secret so, with no proc of the config's own around the read. The reason is evaluated with the rest of the value, as both sides of a constant's `??` are, so a name in it resolves whether or not the fail runs. Any other `fail(…)` in a constant is still refused, with a hint naming this form, and so is one in a field default, an instance's field or an agent's argument, which call nothing, and in a parameter's default, which stands in only for an argument a call leaves out. Amends 124. No migration and no backwards compatibility: no version has been released | 4.1, 4.3, 6.4, 7.10, 14.6, 16.4 | a proc of the config's own around the read, which every config repeats; an `env.require(name)` std function, a second read beside `env.get`; the fallback in every load-time value, defaults included, which fails the load for a value no call may read; a lazily evaluated reason, which leaves a name in it unchecked while the variable is set |

### 22.126 The reference states the rules, and this record is history

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 263 | The [language reference](language/reference.md) states each rule of the language, in one place, and this record is history: its sections are the design the language was built from and §22 each decision as it was made, so a rule here may not hold, and a decision may stand beside a later one that replaced it. The record opens with a banner that says so; the overview's and the guide's `Full rules` lines link the reference, and no page but the ADRs names this record for a rule. | 1 | keep this record to the decisions still in force and cut its rules, the finding's other proposal, which rewrites a record the ADRs, the conformance cases and the code's comments cite by section and decision number |

### 22.127 A #{…} on a $ line is quoted for the quote it stands in

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 264 | A `#{…}` on a `$` line is quoted for the place it stands in, read at load from the line's quotes and kept on each interpolation for the run: outside quotes it is one word, as before; inside the line's `"…"` its value takes a `\` before each `$`, backtick, `"` and `\`; inside `'…'` each `'` of the value is written `'\''`. Either way the value is text of the author's quoted word, so `$ notify "tests failed: #{e.message}"` passes one argument and a `$(…)`, a backtick or a `'` in the message stays text. A `#{…}` where a quoted value could still run is a load error with a hint that moves it out: inside `$(…)`, `${…}`, `$[…]`, backticks, `$'…'` or `$"…"`, right after an escaping `\`, a `$` or a `$name` inside `"…"`, after a shell comment's `#`, and in or after a here-document; so is one after shell text that sh, bash and dash read differently, where the reading stops. `sh(…)` still inserts its `#{…}` as is. No migration and no backwards compatibility: no version has been released | 7.11 | lift every value out as one single-quoted word inside the author's quotes, which put afkd's quotes into the text and let a `'` inside `'…'` close the author's; refuse every `#{…}` inside quotes, which the repo's own hundreds of `$` lines write |

### 22.128 A constant agent is a block

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 265 | A constant agent is declared as a block with its kind in parentheses, as a service is: `name :: agent(claude) -> T { … }`, `agent(acme)` for a plugin's main worker kind and `agent(acme.fast)` for another, so the declarations that shape a configuration read alike. At the top level the block is the only form: `name :: claude.agent(…)` there is a load error, `a top-level agent is declared as a block: agent(claude) { … }`, whose hint writes the block with the same settings and reply type, and the call is still checked. In a proc's block a `::` agent may be either, and a block and a call with the same settings make the same agent; a local is made by the call alone, and `x := agent(claude) { … }` is a load error, `a local agent is made by a call: claude.agent(…)`, whose hint writes the call. `-> T` gives the reply type `[T]` does, and without it the reply is text. The block's lines are the settings the kind's schema gives the call's named arguments, of the same types and rules, written as any body's setting is, a key the kind does not take worded as a body's unknown setting with its did-you-mean; a call to the agent overrides the same four settings as before (189). `agent` is a definition kind and a reserved word again. Amends 188. No migration and no staging warning: no version has been released | 2.5, 4.2, 4.3, 4.4, 9, 9.1, 9.3 | keep the call everywhere (188); the block in blocks too, the call for locals only; the block as a local's form too, whose values the code picks when it runs |

### 22.129 A queue place takes its priority and a weight

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 266 | A service's place on a lane is the arguments of its `queue` setting written as a call, `queue heavy(priority=.high, weight=99)`, bound against the prelude `queue`'s two named-only parameters, `~priority: afkd.Priority = .normal` and `~weight := 1`, so `with queue(heavy, priority=.high)` takes a place the same way; a bare `queue heavy` is `.normal` at weight 1. `afkd.Priority` is an enum of the runtime's, `low`, `normal` and `high`. The call runs nothing and a lane is called nowhere else, so `afkd.Queue` stays no proc. The service setting `priority` is gone: written, it is a load error, `priority is an argument of the queue, not a service setting`, whose hint writes the service's queue call with the level added. A weight is 1 to 1000, a load error outside it where it is known at load and a fault at the `with` where it is not. The highest level waiting still goes next; within a level the lane is shared by stride scheduling: each service, its copies together, keeps a pass, a grant adds a stride divided by the weight, and the lowest pass goes next, ties by arrival. A service that joins the line again is lifted to the pass its level last granted at, so time away banks no turns; a block on a lane its run holds takes no turn, and a claim-bearing beat that claims nothing gives its turn back. A block waits at its own call's place, not at its service's: amends 167. No migration and no backwards compatibility: no version has been released | 11.2, 15.2 | keep `priority` as a service setting and add `weight` beside it |

### 22.130 A plugin action takes the run it is called in

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 267 | An `[[action.param]]` or a `[[withable.param]]` may be typed `afkd.Run` or `afkd.Run?`, so an action that writes to a remote service can tell it which run made the change: `board.move_card(b, card, "Review", run=run)`. The checker types the argument as the run, so only a slot's `run`, a proc's `afkd.Run` parameter or, for `afkd.Run?`, `nil` fits, and a string is a load error. It follows a parameter's rules and takes no `default` or `values`, which install refuses: "declares run parameter `run` on action `note` with a `default`; …". It crosses as `{"machine","service","instance","id"}`, the facts `afkd trace` names a run by, and the run's `scratch_dir` stays on this machine. `afkd.Run` stays no setting's, field's or `returns`' type. No migration and no backwards compatibility: no version has been released | 16.3 | a `run` sent with every action call, implicit, which a plugin gets whether or not it declared it; a plugin's own `machine` and `service` string parameters the config fills from `run.*` at every call |

### 22.131 `tools` takes any list of procs

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 268 | `tools` takes any expression of a list of procs, in a call and in an agent's definition: a list written in place, a local, a parameter, a field such as `project.tools`, a constant or a call's result, so a config lets each project name its own tools, `chat(p, tools=project.tools)`. A proc value carries its tool wherever it goes: the checker builds a card on each proc's own declaration for the proc as a whole and for each set of parameters an `fn.partial` of it sets, the tool it is or the load's messages for why it is none, and the run finds a value's card by its proc and the parameters it has bound. A list written in place keeps every check 249 gives an item whose proc the load knows. Every other item of a proc type, and every list given as a value, is held at load to its type alone, a list of procs whose parameters and returns are JSON data, and resolved by the run: a proc that is no tool fails the call with the load's words for it, and a declared agent's list is folded after every proc is built and fails the load with the run's. `tools is a list of procs written in place` and `tools takes procs known at load, and which proc step holds is known only as the run goes` are gone; `tools takes procs by name, and … is a … value` stays for a chain that ends at an `fn.compose(…)`, which no declaration gives, and a list given as a value names its procs no more than a written one does (8.2). Amends 249 and 213, which are history. No migration and no backwards compatibility: no version has been released | 7.2, 8.6, 9.8 | a refusal of every list not written in place, which makes a config repeat each project's tools in code; a tool read off the proc type alone, which keeps no name or description; a check of each proc a list holds at load, which flow analysis alone could give |

### 22.132 A local or parameter changes only when it is declared `mut`

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 269 | A local, a name a `match` arm binds or a parameter changes only when it is declared `mut`, so a reader no longer scans a whole proc to learn whether a name still holds what it was given, though in a configuration most names never change. `mut` is a keyword (2.5) that stands before the name it marks: `mut n := 0`, `mut hint: str? = nil`, `a, mut b := f()`, `.ok(mut v) =>`, and on a parameter `mut tries: int` and `mut ~pause := 5s`. It covers the whole value (5.6): through a `mut` name its fields and items change too, at any depth. `=`, `+=`, `-=`, a destructuring `=`, a field or item target and `delete_key(m, k)` on a name that is not `mut` are a load error, `` `x` is not mut ``, hinted `declare it mut x := …` for a local, the parameter as written with `mut` in front for a parameter and `write mut before it where the arm binds it: mut x` for an arm's name. A `mut` name nothing changes is the `unused-mut` warning (18.3), hinted `drop the mut`. `mut` before a constant, a loop variable, a struct or schema field or `_` is a load error, `` `mut` marks only a local, an arm's binding or a parameter ``. The `let` hint keeps the `mut` it is given: `let mut tries = 1` is answered with `write mut tries := 1`. The hints that sent a reader to `:=` or `=` name `mut`, so following one no longer ends in the new error. No migration and no backwards compatibility: no version has been released | 2.5, 5.6, 7.2, 7.3, 7.12, 8.1, 18.3 | a `var` and `let` pair, as other languages write it, which declares the other half in the same keyword; mutable by default with a `const` marker, which keeps every proc's scan; the `mut` on a type rather than a name, which cannot tell a copy a name holds from the one it was given |

### 22.133 A type parameter only the return names is read from the type the value is expected to have

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 270 | A type parameter that only a proc's return types name is read from the type the call's value is expected to have, wherever the checker knows that type, so with `empty[T] :: proc() -> list[T]`, `rows: list[str] = empty()` loads without the brackets `empty[str]()`. The places are an annotated local, an assignment to a local or a field of a known type, a `return` under the proc's declared return and the proc's last value, an argument for a parameter of a known type, a struct literal's field, and an item of a list or a value of a map of a known type; `??` into an annotated local reads as before. A type is read from the arguments first, then from the `??` local, then from the expected type, and only where the call gives one value, so a type an argument read is never overridden: when the arguments and the expected type disagree, `rows: list[str] = wrap(1)` is the usual `expected list[str], found list[int]` at the call, and a proc passed as an argument is checked against the type that was read. Where nothing is expected, `rows := empty()`, the error is unchanged: `cannot tell which type T of empty is`, with the same hint. Amends 239, which said no other expected type is read. No migration and no backwards compatibility: no version has been released | 8.7 | reading the expected type before the arguments, which lets a return type override what an argument says and moves a mismatch from the argument to the call; keeping the brackets, which make a call write a type the checker already has |

### 22.134 A proc written inline copies the locals it reads

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 271 | `proc(params) -> T { body }` with no name is an expression wherever a proc value stands: an argument, the right side of `:=` or `=`, a `return`, a struct field, a list item. It is read as one where a `{` follows its parameters and `-> T` before a line break, `;`, `}`, `,`, `)` or `]`; with no block it is a proc type, as before. It is made each time the code around it runs, and it copies in each local or parameter of that code that it reads, the way `fn.partial` copies what it sets: a later change to the local is not seen, and assigning to a copy is a load error, `prefix is a copy the proc took when it was made, and cannot be assigned`, hinted `copy it into a local of the proc's own, as in mut own := prefix, and change that`. Its own parameters and locals take no name of a local around it (7.2), so each copy is one name. The resolver records the copies, the IR builder lifts the proc to a hidden one, `<holder>::proc@<line>`, with the copies as trailing named-only parameters, and the value is the proc itself or, with copies, the proc bound to their values, so a call through it, `fn` and the run tree work as they did. `self` and the type parameters of the proc around it are read as that code reads them, and are no copies. A `::` proc, top-level or local, still reads no local or parameter, now said as `helper is bound at load with ::, so it cannot read the local tag`, hinted `make it a value made when the code runs: helper := proc(…) { … }`, in place of `cannot capture`. The types it leaves out are read off the proc type it fits: an `fn` function's shape, a struct field, a declared return, a list item, a typed local or an `=`; where that leaves the return open, `fn.map`'s `U`, `fn.sort_by`'s `K` or `fn.compose`'s `C`, a left-out `->` is its body's last expression's type, and a `return` with a value is `cannot tell the type this proc returns`. Where no proc type is expected, as after `:=`, a parameter with no type is `cannot tell the type of n`, hinted `write it, proc(n: str) -> bool { … }`, and a left-out `->` returns nothing. A parameter takes no default, since a default is read at load. A constant, a setting and a parameter's default are read at load and refuse one: `a constant must be known at load: a proc written inline is not`, and `a proc written inline is made when code runs, so a setting or a default cannot hold one`. Its calls, agents and a runless slot's check belong to the code that holds it, and `tools` keeps refusing it by name. The `proc-reads-no-locals` warning (18.3) is a `name := proc(…) { … }` that reads nothing of the code around it, so `::` would declare the same proc. Amends 132, whose "never a closure" now reads: an inline proc carries copies of values, and shares no variable. No migration and no backwards compatibility: no version has been released | 4.4, 5.6, 7.2, 8.1, 8.3, 8.4, 8.6, 14.21, 18.3, 19.8 | a closure that shares the locals it reads, which lets a proc and its caller change one name and puts a run's state in a value that outlives it; a `::` proc that reads locals, which binds at load where no local exists; a `fn.partial` for each such test, which writes the parameter's name and the values twice |

### 22.135 A `mut` parameter is the variable its caller passes with `mut`

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 272 | A parameter declared `mut` is the caller's variable, not a copy of it: `push :: proc(mut xs: list[str], x: str)` changes the list its caller passes, and the caller writes `mut` before the argument, `push(mut problems, "x")`, so whoever reads the call sees that it changes the variable. Under 269 a `mut` parameter only made the proc's own copy changeable, so no proc could change a list it was given, and a std call such as `list.push` could not be written as a proc. The argument is a place an assignment may change (7.3): a name declared `mut`, or a field or item of one, `mut card.labels`, `mut runs[i]`. The call is copy-in, copy-out: the place is resolved once, at the call, its value goes in as the parameter, and when the callee returns the parameter's final value is written back to the place, so nothing is ever shared between two names (5.6); on a fault in the callee nothing is written back, and the run fails anyway. The checker refuses whatever would make copy-out differ from sharing: a `mut` parameter given an argument without `mut`, `` xs of push is mut, so the call changes it ``, and a `mut` before an argument whose parameter is not, `` xs of push is not mut `` (so a std, plugin or agent argument, none of which has a `mut` parameter, and a piped value, never `mut`, are refused too); one variable passed `mut` twice, or a variable and a field or an item of it, any two index steps counting as the same item, `a is passed mut twice`; a `mut` argument of an outer local in a `parallel` branch, the error assigning it is (7.7); `mut` with a `~` or a default, which the parser reports, since the parameter is positional and the call always passes it; a place whose declared type is not exactly the parameter's, so a `str` is no `str?` variable for a callee that may set `nil`; an `fn.partial` that sets a `mut` parameter, `fn.partial cannot set mut xs`, since a bound value is no variable; a tool's proc with a `mut` parameter, which an agent calls with values only (9.8); a slot's parameter, which the daemon passes copies of, and a script's `main`. A proc type writes `mut` on a parameter, `proc(mut xs: list[str])`, and a proc fits one only when the two mark the same parameters, since a call through the type passes the argument either way (8.1). A call that passes a variable `mut` ends every narrowing of it, as an assignment does, and counts as an assignment of it to a loop's narrowing, to an agent's `tools` that follows a local and to the `sh` interpolation lint. 269's copy-changing `mut` on a parameter is gone: a proc that changes what it is given copies it into a local, `mut t := tries`, and the hint of a change to a parameter that is not `mut` says so, `copy it into a local with mut copy := tries, and change that`, where `declare it mut xs: T` stays for a parameter passed on with `mut`. No std function takes a `mut` parameter yet, and `delete_key(m, k)` keeps its form. Amends 269. No migration and no backwards compatibility: no version has been released | 5.6, 6.6, 7.7, 8.1, 8.6, 9.8, 18.3 | a `&mut`-style reference parameter that shares the variable, which makes two names the same value, and lets a callee change a list a caller holds while the caller reads it; a proc that returns the changed value for the caller to assign back, `xs = push(xs, "x")`, which stays the way of a std function and is what a tool's proc does; the call marked at the callee only, which the reader of the call cannot see |

### 22.136 A std package `list` adds to and joins lists

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 273 | `import "std:list"` gives two functions: `list.push(mut xs: list[T], x: T)`, which adds `x` at the end of the caller's `xs` through a `mut` parameter (272), `list.push(mut problems, "subject ends in a full stop")`, and `list.concat(a: list[T], b: list[T]) -> list[T]`, which gives a new list, `a`'s items then `b`'s, and leaves both as they were. `push` is the first std function with a `mut` parameter, so 272's "no std function takes a `mut` parameter yet" no longer holds: `xs` of `list.push` is the one, and the checker's `mut` rules (place, type, narrowing, one variable passed once) apply to it unchanged. `x` is typed as an assignment to the list's item type is, not as `contains` joins its two sides, so a stored `str?` does not enter a `list[str]` and a `.member` takes the list's enum; `b` is typed the same way against `a`, and an empty `[ ]` on either side takes the other's type, the error otherwise naming both types, `expected str, found int`. `concat` runs at load (4.1); `push` is a statement of a run, as `delete_key` is, and a proc called at load that pushes is refused as one that calls `delete_key` is. `list` stays the type's name where a type is written, as `str` is (14.19), and a bare `push(…)` is an unknown name whose hint writes `list.push()`, in place of `git.push()`, the std function of that name that an import of `std:git` binds. `+` and `+=` keep appending lists. Amends 272's no std `mut` parameter. No migration and no backwards compatibility: no version has been released | 3.4, 5.6, 6.6, 14.22 | methods, `xs.push(x)`, which the language has no syntax for and which would hide that the call changes `xs`; `xs = list.push(xs, x)`, a function that returns the grown list, which copies the list at each call and leaves the call looking like a read; keeping `+=` alone, which reads as Python and has no `concat` a constant can call by name |

### 22.137 A test sits beside the code it tests

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 274 | A configuration's procs, such as `check_conventional_commit` or a pacer's arithmetic, are tested in the language, beside the code they test, and `afkd test` runs them. `test "<name>" { … }` at the top level of a `.afk` file declares a test, and `test` is a reserved word (2.5), read by its spelling only at the top level before a string, as `service` is read. A file whose name ends in `_test.afk` is a test file of its directory's package: it sees every name of the package, holds tests, procs other than `main` and constants, and what it declares only tests see, a package file that names one getting an unknown name. Every load but `afkd test`'s and `afkd lint`'s skips test files and drops test blocks after parsing, the daemon's, `afkd validate`'s, the app's and the site's checker included, so a test adds nothing to the program, its call graph or its bounds, and a test file that does not load never breaks a configuration; `afkd lint` reads them as any file and runs none. A test's body runs as a proc a constant calls runs at load (4.1), on a full step budget of its own: it calls what a constant may call, and any other call, `sh`, `exec`, a `$` line, an agent or a `with`, is a load error at the call naming the test, in the words a proc called at load gets. A test passes when its body ends and fails at its first `fail(…)` or fault, with the reason and the file and line of the innermost statement running. `afkd test [PATH] [NAME…]` prints a line a test and the totals, and exits 1 when a test fails or the load does. `afkd fmt`, `afkd lint` and the highlighter take test files and blocks as any `.afk`. No migration and no backwards compatibility: no version has been released | 2.5, 3.3, 3.8 | a test runner over `sh`, a script or a `$` line that calls the procs, which cannot call a proc at all, since a proc runs only in a run; tests as `main` scripts, one file a test, which a configuration repeats for every proc and which load as a daemon's files |

### 22.138 There is one way to assign, and `+` joins no lists

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 275 | A place changes one way, `=`: `n = n + 1`, `label = label + " ✓"`, `list.push(mut xs, item)` (273) and `list.concat(a, b)`. There is no `+=` and no `-=`, and no other `<op>=` either, `*=`, `/=`, `&&=`, `||=` or `??=`, which the language never had: each is a load error at the operator, `there is no +=`, whatever the place holds and whatever the value is. The hint writes the assignment out, `n = n + 1`, `left = left - 5s`, `label = label + " ✓"`, `m[k] = m[k] + v`, the value in parentheses when it is itself a binary expression, `n = n - (1 + 2)`. The map hint is the plain one, `m[k] = m[k] + v`, though a read of `m[k]` is a `V?` (2.6) that `+` then refuses, so a reader meets the `??` fix at the next error. On a list the hint knows the place's type: `xs += [ item ]` with one item written in place gets `list.push(mut xs, item)`, and any other `xs += ys` gets `xs = list.concat(xs, ys)`. The lexer reads each `<op>=` as one token and the parser keeps the operator and its span, so a program that writes one parses, is reported once, at the operator, by the checker, and cascades nothing; the IR and the evaluator see only `=`, since only a program that checked clean is lowered. `+` on two lists is a load error too, at the `+`, `+ takes no lists`, whose hint writes the call, `list.concat(a, b)`, the operands as written, and `+` on a list and anything else is the error of any operand `+` does not take; `str + str` and every other operator are unchanged, and `+`'s hint no longer ends in "or two lists". A constant joins lists by `list.concat`, which runs at load (4.1). The run fault of a missing map key moves with the update: with no read-modify-write left, `m[k] += v` is gone, and `list.push(mut m[k], x)` on a key `m` lacks fails the run with `no key "<key>"` as any `mut` argument's missing place does, and adds no key; an index past the end of a list fails it as before (7.9). The `sh` interpolation lint's built-up form reads `cmd = cmd + …` where it read `cmd += …`, and its hint says `adding items with list.push(mut cmd, …)`. Amends 19, 48, 51, 60, 134 and 273, which stay as written: 19's `+` on lists, 48's `+=` that keeps a narrowing (an `=` ends it, so `n = n + 1` does), 51's `m[k] += v` on a missing key, 60's `+=` and `-=` that take no `$` command (`x = x + $ ls` is the `$` error of an operand, 7.11), 134's `+=` that appends, and 273's `+` and `+=` that keep appending lists. No migration and no backwards compatibility: no version has been released | 4.1, 6.2, 7.3, 7.9, 7.11, 14.22, 18.3 | keeping `+=` as Python has it, which leaves two ways to write one assignment and `+` on two lists beside `list.concat`, and has no form a constant or a hint can name for a list; `+=` for numbers alone, which still needs the hint and the lexer's token for every other `<op>=`, and leaves a list's one way to grow unlike a number's |

### 22.139 A proc describes its parameters in a Parameters block and its return in a Returns sentence

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 276 | A proc's `///` description is plain text of one fixed form, which replaces 211's Javadoc tags: a summary of one or more lines, then after a blank line a line `Parameters:` and one item `name : text` for each parameter at two spaces, with no bullet and no backticks, a line that wraps indented deeper, then, for a proc that returns a value, after a blank line a last paragraph that starts with `Returns`. Any spaces before an item's colon are fine, so `name: text` reads the same and colons may be lined up by hand, and a wrapped line put at two spaces that itself starts with a word and a colon, `Default: 30 when nil.`, is an item of its own and names no parameter, where indented deeper it goes on with the item above it. The checker holds the block to the signature: an item that names no parameter or one already named, an item with no text and a line of the block that is no item and goes on none are errors at the line. The `proc-description` lint (18.3) asks every described proc, top-level or local, for an item for each parameter and a `Returns` paragraph when it returns a value, at the proc's name, and for the order and the blank lines: a proc with no description, a type parameter and a proc that returns nothing or `!` are not held to it. A tool's description (amends 213) is the summary, a blank line and the `Returns` paragraph as it is written, and each property of its input is described by its item's text, wrapped lines joined by single spaces; the load's faults for a tool with no item or no `Returns` paragraph say so. `@param` and `@return` are plain text, `afkd fmt` leaves a description as it is written, and the reference, the guide, the overview, the examples, the tests and every `.afk` file use the new form. No migration and no backwards compatibility: no version has been released | 2.2, 8.1, 9.8, 18.3 | keeping Javadoc tags, which a reader of the source has to know and a tool's text had to be cut from; a bulleted list or a table of parameters, which `afkd fmt` would have to align |

### 22.140 `inspect` writes a value's snapshot into its test, and `///` examples are tests

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 277 | A test compares a value by writing out the text it expects, and `afkd test --update` writes it. `inspect(x, want="…")` is a prelude function, a reserved word as `fail` is (2.5), that only a test may call, directly in its own body: anywhere else, a proc even in a test file, a constant, a setting, a default or an inline proc, it is the one load error `inspect is only for tests`, hinted `call inspect in a test block`, and the load evaluator says nothing more. It writes `x` as 5.8's source form, on one line, with two changes: a member with no values is written `.name`, which a load tells from a `str` by the type the checker gave `x`, so a load that runs tests is checked before it runs them, and a struct the configuration declares lists its fields in declaration order, under the name the test's package writes it, bare in its own package and `pkg.Name` otherwise. The test fails at the `inspect` with `inspect got <text>, want <want>`, or, with no `want`, `inspect has no want yet, run afkd test --update`. Under `--update` an `inspect` records its text in place of failing, a call reached twice in a test is held to the text it first wrote, and a test that ends any way but passing, a failure or a stop, records nothing. Each record replaces the text of the `want` argument or adds `want="…"` inside the written parentheses, which a piped `x |> inspect` takes too. A statement that stands alone on its lines, with no comment on them, is reprinted by `afkd fmt`'s printer; any other changes only its literal. A fenced block written ```` ```afk test ```` in the `///` description of a top-level declaration is a test named `<declaration> (<file>:<line>)`, the file relative to its package's directory and the line the opening fence's, read from a copy of the file whose every other byte is blank, so its spans, its diagnostics and a failure are the comment's own lines; a fence left open ends with its comment run. Only a load that reads tests builds them. No migration and no backwards compatibility: no version has been released | 2.2, 2.5, 3.8, 5.8, 6.7, 14.1 | an `inspect` in a proc, which one call site could hand a different value each time, so a `want` would hold only the last; a snapshot kept in a file of its own beside the test, which the reader of the test cannot see the value in; `want` written by `afkd fmt`, which reads no run; rewriting the whole file in fmt's form on every update, which changes bytes the update has no reason to touch; a doc example in a `///` that is shown and never run, which drifts from the proc it describes |

### 22.141 A setting takes an enum's member as the bare word only

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 278 | A setting, an agent block, a struct constant's body and a plugin's settings file take an enum's member as the bare word and as nothing dotted: `keep_runs on_fail`, `stage canary`, `effort high`. That holds for afkd's words, a plugin's enums and a config's own enums alike, in a key, a list item and a map entry. A setting's type is always known, so the bare word says it all, and one spelling is enough. A bare word is always the enum's member, whatever else is in scope by that name, since a key's own words are matched before a name is resolved: with `mon :: queue { … }` declared, `day mon` is `time.Weekday.mon`. A setting still takes any other value of its enum that code writes: the member in full, `Stage.canary`, a constant that holds one, or a call at load that returns one. `.member` is no setting value: written there it is the load error `.on_fail is no setting value`, hinted `write on_fail`. An enum with a member that carries values (2.4) has no bare word, so it is set in full, `Build.running(2)` or `Build.queued`, and its dotted `.queued` is the same error hinted with the member in full, `write Build.queued`; a dotted word that is no member of it is the enum's `Build has no member "…"` error, hinted in full, so no hint writes a dot or a member that does not exist. A dotted word that is no word of a key's own set keeps `<key> has no value "<word>"`. 254 gave the dotted spelling to `instances`, `.n(2)`, and to a `monthly` day token, `.fifth_mon`, as it gave it to an enum's word, so those lose the dot too: `instances n(2)`, `day [ 1, fifth_mon ]`, and a dotted form is the same error, hinted with the form as written without its dot, `write n(2)`. Code is unchanged: a call, a parameter's default, a field default and every expression write `.member`, as `effort=.high` does, because there a member's enum is known only from the place it stands and the dot is what says it is a member. The reference, the guide, the overview, the plugin guide, the examples and every `.afk` file write a setting's member as the bare word. Amends 254 and 259. No migration and no backwards compatibility: no version has been released | 2.4, 5.3, 5.5, 10.6, 11.3, 11.5, 13.3, 13.9 | keeping both spellings, which gave a reader two ways to write one value and every checker, formatter and doc a second form to carry; `afkd fmt` dropping the dot, which reads no types and cannot tell a member from the `.word` of a call's argument |

### 22.142 An agent declared with :: is a block in every block

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 279 | `::` declares an agent as a block everywhere: `name :: agent(claude) -> T { … }` in a proc's block, a slot's, a nested block and a local proc's, as at the top level. `critic :: claude.agent(…)` there is the load error 265 gave the top level, `an agent declared with :: is a block: agent(claude) { … }`, whose hint writes the block with the same settings and reply type, and the call is still bound and checked, so nothing more is reported of the agent. The call, `claude.agent(…)`, `codex.agent(…)` or a plugin kind's, makes an agent only as the value of a `:=` local, `writer := claude.agent(model=model)`, whose settings the code works out when it runs; anywhere else it is `claude.agent(…) makes an agent only as the value of a := local`. A hint that tells a local agent to be declared with `::`, such as `a local agent cannot keep a conversation`'s, writes the block with the local's settings as they are, `writer :: agent(claude) { model "opus"; session shared }`, and adds no `session` line to one that has none. `::` binds at load, as the block does everywhere, so one way is enough. Amends 265, which let a proc's block take either, and 188's constant by the call. No migration and no backwards compatibility: no version has been released | 4.4, 9, 9.1, 9.5 | keep both forms in a proc's block (265) |

### 22.143 A result's members are `Ok` and `Err`

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 280 | A result's members are written `Ok` and `Err`: `Ok(v)` and `Err(e)`, each then written with a leading dot (removed by 285), built and matched as 202 has them, `Ok(v)`, `Err(e)`, `Ok(_)`, `Err(_)` and `_`. Only the case of the names changes. The result is still the built-in enum of two members that carry one nameless value, `Ok(T)` and `Err(E)`, claimed by the syntax and not by the expected type, and a member written bare is no part of this. A bare `Ok(3)` or `Err(e)`, as a value or a pattern, was then a load error whose hint wrote the member with its leading dot, and the file was checked on as if it said so (replaced by 285). An enum's own member named `Ok` or `Err` carries no values, `a member named Ok cannot carry values`, hinted `Ok(…) builds a result; pick another name for the member`, and, written with a capital, it is no lower_snake name either, which a config's members stay: a plain `ok` or `err` member is an ordinary enum's, written `.ok`, and a written `.ok(…)` or `.err(…)` is no result's member but the error any member is where a result is expected. A result member built at load encodes to JSON and decodes from it under its exact name, `{"Ok":3}`. Amends 202. No migration and no backwards compatibility: no version has been released | 2.4, 2.13, 4.14 | keeping `.ok` and `.err` |

### 22.144 A sandbox is called a jail

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 281 | A confinement policy is a jail: a process with its own view of the files, the network and the environment. The definition is `name :: jail { … }`, a service names its own with the setting `jail NAME`, the withable is `jail(j)` with its one parameter `j: afkd.Jail`, and the type is `afkd.Jail`. `sandbox` is no word of the language: it is not reserved, and it is an unknown name, an unknown setting or an unknown type wherever one is read, with no hint toward `jail` and no alias. `jail` is a reserved word, a definition kind as `queue` is (2.5), so a policy, a local or a reference once named `jail` is renamed, to `work_jail` in the shipped material. Every message, hint, lint rule, `afkd fmt`, `afkd validate` and `afkd doctor` line that names the policy says jail: `jail "<name>" sets none of network, read_only and read_write`, `jail cycle: …`, `declare it: work_jail :: jail { … }`, `not sent: jail "<name>" does not list …`, the `doctor` row `jail`, a failing check's id `jail/<policy>` and the daemon's exit reason `jail-refused`. The launcher's subcommands are renamed with it, `afkd jail-net` and `afkd jail-connect`, since a config's `ProxyCommand` types the second, and the old names are unknown commands. What stays names no policy in a config or a diagnostic: the trace's wire kind name, the plugin wire fields `sandbox` and `sandbox_context`, `AFKD_SANDBOX_PROXY`, codex's own `--sandbox` flag, the Rust crates, types and identifiers, and the text of the decision records. Every earlier decision that spells the policy with the old word is read as `jail`. No migration and no backwards compatibility: no version has been released | 2.5, 10.1, 10.2 | keeping `sandbox`, which names the mechanism and not the policy a config writes; an alias, `sandbox` read as `jail` with a hint, which gives every config two spellings and every checker, formatter and doc a retired word to carry; leaving `jail` unreserved so a policy named `jail` loads, which makes `with jail(jail)` read two ways |

### 22.145 Every other std enum's members are Ada_Case

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 282 | Every enum that std declares writes its members in Ada_Case, as a result's do (280): `time.Weekday`, `Mon` to `Sun`; `afkd.Priority`, `Low`, `Normal` and `High`; the words of the trigger settings, an `fswatch` `events` word, `Create`, `Modify` or `Delete`, a `daily` or `hourly` `day`, and a `monthly` day token, `First_Mon`, `Last` and `Last_Weekday`, which `monthly` reads by splitting on its first `_`; the words of the service settings, `session`, `Fresh`, `Per_Item` or `Shared`, and `keep_runs`, `Always` or `On_Fail`; and an agent kind's words, `Effort`, `Low` to `Max`, and `permission_mode`, `Accept_Edits`, `Auto`, `Bypass_Permissions`, `Dont_Ask`, `Manual` and `Plan`. Only the case of the names changes. A member was then written with a leading dot in code (removed by 285), `time.Weekday.Mon` in full as now, and bare in a setting, `keep_runs On_Fail` (278), and the other spellings of a setting, `On_Fail` with a dot and `on_fail`, are the errors they were. A config's own enum stays lower_snake, as a plugin's own do, and the retired network words stay as written. `if day == time.Weekday.Mon { … }` parses: a qualified name whose segment before its last is a type's, `time.Weekday.Mon`, is a member and no struct's name, so the `{` after it opens the block. On the wire a member is its exact name: JSON writes and reads `"High"`, an agent's reply schema lists the Ada names, and `queue_priority` carries `High`. The agent CLIs keep their own spellings: a kind's manifest maps each word to the one its CLI takes, `[agent.words]`, `High = "high"` and `Bypass_Permissions = "bypassPermissions"`, so `claude` is launched with `--effort high` and `--permission-mode bypassPermissions`. `session Shared` still keys its conversation `shared`, so no conversation id changes, and nothing persisted changes: a run record, a session file and a state file hold none of these words as written. Amends the spellings of 254 and 278. No migration and no backwards compatibility: no version has been released | 2.4, 5.2, 9.2, 13.4, 14.8 | keeping the std members lower_snake beside an Ada_Case result, which leaves two cases in one expression, `Ok(.high)`, and tells a reader which enum is afkd's by its spelling |

### 22.146 `jailed NAME { … }` confines a block and gives its value

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 283 | A block is confined by `jailed NAME { … }`, the one way to confine a block of code. `jailed` is a keyword, a statement, and where an expression stands a value: the last expression of its block, as any block's whose value is used (4.1), given once the jail is left. NAME is a declared jail only, bare or through its package, `jailed ops.build_jail { … }`; a local, a parameter or any other expression is `jailed takes a declared jail, not the parameter j` (or `the local j`), hinted `name the jail, as in jailed work_jail { … }`, so a proc no longer takes its jail as an argument. An unknown name is the error a service's `jail` setting gives, `unknown name "<name>"`, with its did-you-mean or `declare it: work_jail :: jail { … }`, and a queue is `expected afkd.Jail, found afkd.Queue`, with the note `jailed takes a declared jail`. The block reads the locals and parameters around it as copies taken when it starts, as a proc written inline does (271), and changing one, by assignment, as a `mut` argument or by `delete_key`, is the load error `dir is a copy the jail took when the block started, and cannot be assigned`, hinted `give the new value back as the block's value, as in new_dir := jailed j { … }`; nothing is copied when the code runs, for a block that changes none reads what a copy holds. `return`, `break` and `continue` do not leave the block, as they do not leave a `parallel` branch: `return cannot leave a jailed block`, hinted `give the value as the block's last line, as in x := jailed <jail> { … }`, and `<word> cannot leave a jailed block` for the others, hinted `the block ends at its last line; skip the rest with if`. Where `parallel` and `jailed` nest the inner one decides, a `for` inside the block takes its own `break`, and a proc written inline in it its own `return`. A `jailed` inside another narrows by the composition rules and never widens, and a service's `jail` setting is a `jailed` of that jail around every slot, so the rule is one; wrapping every slot in the same `jailed` is `every slot of service "<name>" runs inside the same jailed <jail>`. A block used as a value that ends on nothing is `the jailed block is used as a value, but its last line gives nothing`, a constant, a test and a proc a constant calls refuse a `jailed` as they refuse a `with`, and anything but a name after the keyword is `` expected a jail's name after `jailed`, found `(` ``. `jailed` is reserved. The prelude's `jail(j)` is gone, and `with jail(j)` is the unknown name `jail`, with no hint toward `jailed`, as `sandbox` is (281). Amends 281's withable `jail(j)`, and draws on 271's copies. No migration and no backwards compatibility: no version has been released | 1.6, 4.1, 4.12, 6.5, 8.2, 10.2, 14.2 | keeping `with jail(j)` beside the new form, which gives a block two ways to be confined and the word `jail` a use as a function and another as a kind; a jail taken as a value, `jailed j` on a parameter, which lets a proc confine by its argument and leaves the checker no declared jail to read |

### 22.147 A config's and a plugin's enum members are Ada_Case

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 284 | An enum's members are written in Ada_Case wherever the enum is declared: a config's own, `Target :: enum { Staging, Production }`, and the `[[enum]]` of a plugin's manifest and the words of its `enum` settings, parameters and fields, as std's are (282) and a result's are (280). A member is held to the rule a type's name is (1.5): `In_Review` is Ada_Case; `InReview`, in PascalCase, loads and means the same, with the `pascal-case` lint warning at its declaration, `enum member "InReview" is PascalCase, not Ada_Case`, hinted `rename it to "In_Review"`; every other spelling is the load error `enum member "in_review" is not Ada_Case`, hinted `rename it to "In_Review"`, or, for a member no case can spell, such as `_1`, `start it with a letter`. A member differing only in case from an earlier one is still the duplicate error of 2.4 and not this one, and a reserved word or `_` is no member name at all. A member named `result`, `list` or `map` is a member like any other, reported as out of case, not as a global type declared (1.5). A member named `Ok` or `Err` is Ada_Case and carries no values (280): `Verdict :: enum { Ok, No }` is an ordinary enum, `Ok` where a `Verdict` is expected is its member and not a result's, and `Ok(int)` is the error 280 gave it. A plugin's manifest has no PascalCase exception: install refuses ``declares member `in_review` on enum `Status`, which is not Ada_Case; name it `In_Review` `` and ``declares setting `tier` on kind `deep` with enum word `large`, which is not Ada_Case; name it `Large` ``, and a member that is a keyword is refused as it was. What is read from a manifest follows its words: a `default` names a member as spelled, `default = "Normal"`, a setting's bare word, a code member and an action's argument are all that same spelling, `Normal` (a code member with a leading dot until 285), and on the wire a member is its exact name, `"Normal"`, both ways. Only the case of the names changes, and the code spelling with its leading dot (removed by 285) and the bare setting word of 278 were as they were. Amends 202 and 280, whose plain `ok` member is now `Ok`, 254 and 259, whose settings words and day tokens are written as 278 and 282 have them, 277, whose `inspect` writes a member `Name`, and 278 and 282, whose `canary` and `stage` examples and whose `A config's own enum stays lower_snake, as a plugin's own do` this retires. No migration and no backwards compatibility: no version has been released | 1.5, 2.4, 5.3, 5.5, 13.3, 16.4 | keeping a config's and a plugin's members lower_snake beside Ada_Case std members, which leaves two cases in one expression, `Ok(High)` beside `.staging`, and tells a reader which enum is the config's by its spelling; checking no case at all on a member, which leaves a rule a type's name already has unsaid for the members its enum owns |

### 22.148 An enum's member is written bare wherever its enum is expected

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 285 | An enum's member is written bare wherever its enum is expected, and the leading dot is gone: `Ok(v)`, `Err(Lookup_Failed(why))`, `effort=High`, `stage Running(2)` and, in a pattern, `Ok(v) =>`. The places are a return, an argument by position and by name, a parameter's and a field's default, a typed local, a comparison with a value of the enum, a struct field, a list item, a map's key and value, a setting and a match arm's pattern, for a result, every std enum, a plugin's enums and a config's own. Where its enum is expected a bare word is that member before any other name of its spelling, a local, a constant or a type's included: with `Staging :: struct { … }` beside `Target :: enum { Staging, Production }`, `t: Target = Staging` is the member and the struct is still built with its literal, `Staging{ … }`, and a struct `Ok` beside a result is no `Ok` where a result is expected. A pattern is a bare name, `Queued`, or a name with places, `Failed(why, _)`, and `_` is any; a pattern that is no member of the type matched is `X is not a pattern of a result[int, str]` or the enum's `has no member` error. Where no enum is expected, `x := Err(e)` with no type, a default that shows no type or a bare `High`, a member is `unknown name "X"`, and its hint writes it in full, `did you mean Level.High?` (or `Level.High or afkd.Priority.High?` when several enums have it, a member that carries values with a `…` for each, `Build.Running(…)`); a result's `Ok` and `Err` have no form in full, so the hint types the local or the parameter, `type the local: x: result[…, str] = Err(e)`, with the argument's type on its own side and `…` on the other, or, where the word stands anywhere else, `a result is built where one is expected: a return, a typed local or an argument`. A word that is no member of the enum its place expects, where another enum has it, is that enum's `has no member` error, and a word no enum has is the unknown name any word is. A setting takes a member that carries values bare as code writes it, `stage Running(2)` and `state Queued`, which amends 278, whose carrying enum was set in full only; its mismatch hint writes the member as a build does, `write Queued`, with a `…` for each value it carries. The dotted forms 202, 254, 277, 278, 280, 282 and 284 repeat, `.Ok(v)`, `.high`, `effort=.High`, `.Queued` and `.n(2)`, are removed with nothing left to remember them: `.High` is the plain `` expected an expression, found `.` ``, and a leading dot in a pattern is `expected a pattern: Member, Member(…) or _`, with no hint, and no setting writes `.word` as a form `is no setting value`. A `{` after a bare type-like name in the head of an `if`, a `match`, a `for … in` or a `with` opens the head's block, so `if level == High {` is a block; there the name opens a struct literal only with `name:`, a touching `{}` or several fields written alone, `Point{ x: 1 }`, and inside brackets the head's rule is off. A load that reads a word that names a value, a constant, an instance or a proc, and is also spelled as a member of an enum the file sees, guesses neither: `"A" could be the constant A or the member Grade.A`, hinted `write Grade.A for the member, or rename the constant`; a word that names nothing, or only a type, is the member's word, and the checker alone judges its place. Every display of a member, `inspect`, a trace and a runtime fault, writes it bare, `Running(2)`, `Ok(3)`. Amends 202's and 254's dotted code spelling, 277's `inspect` text, which writes a member `Name`, 278's carrying enum, and 280's, 282's and 284's `.Ok`, `.High` and `.Staging`, whose names, cases and wire forms stand. No migration and no backwards compatibility: no version has been released | 2.4, 2.13, 4.14, 5.2, 5.3, 9.2 | keeping the leading dot, which says a word is a member where its enum is known and so never needed saying, and gives every place two spellings of one value; writing a member in full wherever it stands, `Target.Staging`, which the bare word already says; a bare member where no enum is expected read as the enum that alone has it, which makes a word mean different enums as the config grows |

### 22.149 An agent is asked with ask

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 286 | A call to an agent or a session is written with `ask` in front of it: `r := ask critic(p, model="opus", timeout=2h)`, `ask chat("and now?")`, `match ask critic(p) { … }`. A call that runs an agent for minutes at a cost reads differently from a proc call that builds a string, so the reader sees it where it is written. `ask` is a reserved word, a keyword as `mut` is (2.5), and stands only in front of a call to an agent or a session: `ask` before a proc's call, a std function's, an action's, a proc value's or anything that is no call is the load error `ask takes a call to an agent or a session`, hinted `drop the ask: format_plan(p)`, and a call to an agent or a session without it is the load error `critic is an agent, call it with ask` (`chat is a session, call it with ask`), at the callee, hinted with the call written with `ask`, each argument as written. Either way the call is still bound and typed, so nothing more is reported of it. `ask` binds to the postfix run that follows it, through its first argument list and no further, so `ask critic(p) ?? ""` falls back on the reply and `ask c.critic(p).cost` reads the field off the result; a callee that is a call is written in parentheses, `ask (pick())(p)`. A piped prompt is no longer a call: `p |> critic` is the missing-`ask` error, hinted `ask critic(p)`, and `p |> ask critic` is no syntax. The `<-` hint and the unused-reply warning write `ask critic(…)`. A local, a parameter or a proc named `ask` is a load error, and every `.afk` file, test, page and example writes the call with `ask`; a proc that was named `ask` in the shipped material is renamed `consult`. Amends 186, 189 and 268, whose calls are written without it. No migration and no backwards compatibility: no version has been released | 1.6, 2.5, 6.1, 6.8, 9.3, 9.5 | keeping the bare call, which hides a long, costly send among cheap calls; a marker on the agent's declaration, which leaves each call unmarked where it is read; `ask` as a prelude function taking the agent, which cannot read as a statement or bind to a call's arguments |

### 22.150 `fs.stat` gives the entry's ctime as `changed`

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 287 | `fs.Stat` gains `changed`, the entry's ctime, a `time.Time` in whole seconds, read off the entry itself as `size` and `modified` are, so a link's own and not its target's. A sweep can then age files by when they arrived in a directory, `time.since(stat.changed) > 7d`, where `modified` cannot, as a `cp -p` or an unpacked archive keeps the source's mtimes. The fields are `size`, `modified`, `changed`, `is_file`, `is_dir` and `is_link`, and the `fs.Stat has no field` hint lists the six. Amends 184 | 14.2 | birth time, which not every filesystem keeps; `changed` following a link, which reads the target and not the entry `stat` is asked about; leaving it to `find -cmin` in a `$` line, which a config then needs a shell and its output parsed for |

### 22.151 The list and map functions are those of `std:list` and `std:map`

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 288 | The nine collection functions leave the prelude. `contains`, `sort`, `reverse`, `unique` and `slice` become functions of `std:list`, beside `push` and `concat` (273): `list.contains(xs, x)`, `list.sort(xs)`, `list.reverse(xs)`, `list.unique(xs)` and `list.slice(xs, from, ~to=nil)`. `keys`, `values` and `has_key` become functions of a new package, `import "std:map"`: `map.keys(m)`, `map.values(m)` and `map.has_key(m, key)`. `slice` of a string is `str.slice(s, from, ~to=nil)`, a function of `std:str` (14.19) that counts characters, as the others of the package do. Their types, their faults and their running at load (4.1) are as they were, and a string is no longer a `list.contains` or a `list.slice` argument: `list.contains("abc", "b")` is a type error hinted `did you mean "str.contains()"?`. `delete_key(m, k)` is replaced by `map.delete(mut m: map[K, V], key: K)`, which removes `key` from the caller's `m` through a `mut` parameter (272), `map.delete(mut counts, Staging)`, the second std function with a `mut` parameter after `list.push` (273), and checked by the same rules: the argument is a place an assignment may change (7.3), a `mut` local, a parameter passed on with `mut` or a field or an item of one, written with `mut` before it, and `key` is typed against the map's key type, so a `.member` takes its enum. `map.delete` is a statement of a run and never fails when the key is absent; it never runs at load, and a proc called at load that calls it is refused as one that calls `list.push` is. `map` stays the type's name where a type is written, as `list` does, since the parser reads `map[` only in a type position, and `list`, `map` and `str` are the packages' names where an import binds them. A bare call of a moved name, `contains(xs, x)` or `delete_key(m, k)`, is an unknown name hinted with the functions that have it, `list.contains()` or `str.contains()`, and `delete_key` has no alias. The prelude keeps `sh`, `exec`, `queue`, `unqueue`, `len`, `int`, `float`, `fail` and `inspect`; the highlighter paints the nine words as any other name. Amends 31, whose `delete_key` is in the prelude, 138, whose membership is a prelude call, and 272 and 273, which lean on `delete_key`. No migration and no backwards compatibility: no version has been released | 3.4, 6.3, 6.7, 7.3, 14.1, 14.19, 14.22 | keeping the nine in the prelude, which leaves list and map functions in the one place a std package is not, and a string and a list sharing `slice` and `contains` by a type each has to say twice; `delete_key` kept as an alias, which gives one deletion two spellings; methods, `m.delete(k)`, which the language has no syntax for and which hide that the call changes `m`; a `map.remove` that gives a new map, `m = map.remove(m, k)`, which copies the map at each call and leaves the call looking like a read |

### 22.152 A result that gives nothing is written Ok()

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 289 | A `result[nil, E]` carries no value, so it is built and matched with `Ok()`, with nothing written where nothing is carried. `Ok()` builds one wherever its type is known, a return, a typed local, an argument, a field and the right of `??`, and is the pattern that matches it, binding nothing. On a `result[nil, E]`, `Ok(nil)` and `Ok("x")` as a value are the load error `result[nil, str].Ok takes no values`, hint `write Ok()`, and `Ok` alone is `result[nil, str].Ok is written Ok()`, hint `a result that gives nothing carries no value: write Ok()`; as a pattern `Ok(_)`, `Ok(v)` and `Ok(nil)` are `Ok carries no values`, hint `write Ok()`, and `Ok` alone is `Ok is written Ok() on a result that gives nothing`, hint `write Ok()`; a missing `Ok` is added as `Ok() => …`. On a `result[T, E]` whose `T` is not `nil`, `Ok()` stays the error it was, `Ok takes 1 value, found 0` as a value and `Ok carries 1 value, found 0` as a pattern. `Err` is as it was, and a `result[T?, E]` keeps `Ok(nil)`, which carries the `nil` of a `T?`, as `git.current_branch` gives on a detached head. The printed form of a run's value stays `Ok(nil)`, since a value does not carry its type. Amends 227, whose writes gave `.ok(nil)` when they worked. No migration and no backwards compatibility: no version has been released | 5.4, 7.12 | keeping `Ok(nil)` and `Ok(_)`, which write a value that is not there; accepting both spellings, which gives one success two ways to read and leaves a reader to wonder whether `Ok(nil)` carries something |

### 22.153 `parallel` gives its branches' values

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 290 | `parallel` gives its branches' values, so a result comes out of a branch without a file. Where an expression stands, `parallel { … }` gives one value per branch, in written order, each of its branch's own type: a statement branch's expression, or a bare block's last expression; `parallel for …` gives a `list[T]` of its body's last expression, in the loop's order, whatever order the iterations end in. Two or more branches are a multi-value, so they stand only on the right of `a, b := …`, `a, b = …` or `_ = …`, with exactly as many names as branches; one branch is an ordinary value, and an empty `parallel { }` gives none. A `parallel` that starts a line stays a statement and gives nothing, even as the last line of a block whose value is used, so a config that uses it only as a statement loads and runs as before, and `afkd fmt` keeps the `return` of `return parallel …`. `return parallel { a; b }` is not spread into several values, as `return g()` is not: it is `parallel gives 2 values, where one value is expected`. A branch that gives nothing, such as a `$` line, is `branch 2 of this parallel gives no value`, at its last line, hinted `end the branch on the value it gives, or use the parallel as a statement`, and a `for` whose body gives none is `the body of this parallel for gives no value`, with the same hint; a count that does not match is `parallel gives 3 values, where 2 names take them`, and several values where one stands `parallel gives 2 values, where one value is expected`, both at the `parallel` keyword, hinted `destructure them first, one name per value: a, b := parallel { … }`. Failing, cancelling, `max` and the outer-locals rule are as they were. Amends 194's `parallel` clause, by which a `parallel` branch ends on statements only. No migration and no backwards compatibility: no version has been released | 7.2, 7.7 | values only through files, which a branch writes and the code after the `parallel` reads back; a `parallel` that starts a line giving a value, which changes what every statement-only config means and leaves 194's rule that a statement gives nothing unsaid for `parallel`; spreading `return parallel { a; b }` into several values, which gives `return` a way to take a multi-value that a call does not have |

### 22.154 A type's name only has to start with a capital and not be all capitals

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 291 | A type's name only has to tell it from a constant, whose `name :: value` is otherwise written the same: it starts with a capital and holds a small letter, or is `Ada_Case` without one, as `T`, `T2` and a lone capital are. A struct, enum, schema, type alias, type parameter, enum member and plugin handle type, enum and struct so named load as written with no finding: `Repo`, `Http_Request`, `HttpRequest`, `Http_request`, `HTTP_request` and `HTTPRequest`, and every name that was `Ada_Case` before. A name in capitals only, `HTTP_REQUEST` or `HTTPREQUEST`, and one that starts with a small letter stay errors, `struct "HTTP_REQUEST" is not cased as a type`, whose hint names the rule and the `Ada_Case` spelling, which always passes, `a type's name starts with a capital and holds a small letter: rename it to "Http_Request"`, or `…: start it with a letter` for a name no case can spell; an enum member's hint says `an enum member's name`. A plugin's manifest is refused alike, ``declares handle type `HTTP_REQUEST`, which is not cased as a type; a type's name starts with a capital and holds a small letter: name it `Http_Request` ``, but a plugin's enum members and the words of its `enum` settings, parameters and fields stay `Ada_Case`. The `pascal-case` lint rule is removed, as `PascalCase` is a type's case like any other, and the highlighter and the editor grammar paint every name so cased as a type. `Ada_Case` stays how the docs and std write their own types. Amends 228 and 284. No migration and no backwards compatibility: no version has been released | 2.4, 5.2, 5.8, 5.9, 5.11, 5.12, 8.7, 18.3 | `Ada_Case` and the `pascal-case` warning, as they were, which asks more than telling a type from a constant needs; the strict rule of a small letter after one capital or a lone capital, which would refuse `T2` and `W2`, names that load today; holding a plugin's members and words to the new rule too, which would let an enum's words differ in spelling from std's own |

### 22.155 A parameter takes a result of any value type as result[_, E]

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 292 | A parameter takes a result of any value type as `result[_, E]`. A proc that only looks at a result's error wrote its value type out, so `check_file_result :: proc(path: str, res: result[nil, fs.Error])` took `fs.write_file(…)` but not `fs.read_file(…)`. `_` in the value's place says the proc never uses the value, so `res: result[_, fs.Error]` takes any `result[X, fs.Error]`, a `result[nil, fs.Error]` and a `result[str, fs.Error]` alike. In the body such a result is read only by its error: `Ok(_)` and `Err(e)` match it and it may be passed on to another `result[_, E]` parameter, while passing it where a `result[str, E]` is wanted is an ordinary mismatch, and a `mut` argument still needs the exact type. `Ok(x)` and `Ok("x")` as its pattern, `res ?? …` and `ok(res)` are the load error `the value of result[_, fs.Error] is never read`, hint `write Ok(_)`, or `write Ok(_): match res { Ok(_) => …; Err(e) => … }` for the last two; the hints of `res.error`, `res.value`, `if res` and a destructuring `:=` write the `Ok` arm `Ok(_)` and drop the `ok(res) ??` alternative, as a `result[nil, E]`'s write `Ok()`; `result.is_ok` and `result.is_err` read nothing of the value and stay. `_` is a type only as a result's value at the top of a proc parameter's own type, a declared proc or one written inline, with a `?` after it allowed: anywhere else, a return, a local, a field, an alias, `list[_]`, `result[T, _]`, a proc type's parameter, a type in brackets, it is the load error `` `_` stands only for a result's value in a parameter's type ``, hinted with the form `res: result[_, E]`. A type parameter bound by a `result[_, E]` argument is `_`, so a value read through it is an ordinary mismatch. No migration and no backwards compatibility: no version has been released | 2.4, 5.4 | naming the value type, with `nil` as a type argument, which takes `fs.write_file(…)` but not `fs.read_file(…)` and leaves `nil` standing as a type for a value that is not there |

### 22.156 A name that nothing reads is a warning

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 293 | A local, a loop variable, a name an arm binds or a parameter that nothing reads is a warning at its name (amended by 297: all but a parameter are a load error), `` local `x` is never read `` or `` parameter `x` is never read ``, hinted `rename it _x if it is unread on purpose`, under the lint rules `unused-variable` and `unused-parameter` beside `unused-mut`. A name that starts with one `_` is never reported, so a binding's name may start with one `_` as `_run` does, which the naming rule (decision 228) allows on a binding and on nothing else: not on a field, a proc or a schema slot's type. A `~` parameter is exempt, since its name is part of its proc's type, and a `mut` parameter the proc changes or passes on with `mut` is read. A slot keeps naming every parameter its kind passes (decision 243), so one it does not read is written `_run`, and the hint is the rename, not a drop; the `args` of a script's `main` that is never read is hinted `drop it: write main :: proc()`. The repo's own fences, examples, gallery lessons and fixtures read every name they bind. No migration and no backwards compatibility: no version has been released | 7.2, 8.1, 18.3 | a warning for a local only, which leaves the parameter of a slot to the kind's signature; dropping an unread slot parameter, which would let a slot name fewer parameters than its kind passes and read the others by position |

### 22.157 map, filter, any, all, find and sort_by live in std:list

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 294 | `map`, `filter`, `any`, `all`, `find` and `sort_by` are functions of `std:list`, beside `push` and `concat` (273) and the five of 288: `list.map(xs, f)`, `list.filter(xs, keep)`, `list.any(xs, test)`, `list.all(xs, test)`, `list.find(xs, test)` and `list.sort_by(xs, key)`, each taking a list and working on its items as `str.split` works on a string and is `std:str`'s. `std:fn` keeps what works on procs, `compose` and `partial`, and nothing else. Their signatures, their typing, their faults and their running at load (4.1) are as they were: `T` is read off the list, so a `.member` in `[ Stage.Review, Draft ]` takes the list's enum, a proc fits the shape its parameter writes (8.1), a `fail` in it is the caller's and a call at load runs the procs the call writes. What changed is the namespace: `fn.map(…)` and the other five under `import "std:fn"` are `std namespace fn has no member "map"`, and a bare `sort_by(…)` is hinted `did you mean "list.sort_by()"?`. Amends 224, which put the six in `std:fn`; its rows and the older rows of this chapter stay as the history they are. No migration and no backwards compatibility: no version has been released | 3.4, 6.3, 6.7, 8.1, 14.1, 14.21, 14.22 | keeping the six in `std:fn`, which leaves list functions in a package named for procs while `contains` and `sort` are in the one named for lists; `fn.map` kept as an alias of `list.map`, which gives one call two spellings; methods, `xs.map(f)`, which the language has no syntax for |
### 22.158 A package is named by its whole path

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 295 | A package is named by its import path from the config root, which amends 151 and 154, so `harbor/webapp` and `wharf/webapp` are two packages, `harbor/webapp.build_service` and `wharf/webapp.build_service`, where both used to load as `webapp` and the second import was `two packages named "webapp"`. The path is the name everywhere a package's name shows: the CLI, `afkd top`, the dashboard group (`harbor/webapp`), the run directory (`runs/harbor/webapp.build_service/`) and the worktree branch (`afkd/run/harbor/webapp.build_service/<token>`), both nested below the path; `afkd runs` lists each nested service. An import still binds the path's last segment in its file, and two imports of one file with the same last segment take `as` on one, the error that was already there. A package at the root keeps its one segment, and a conf pack's package its leaf, so two packages clash only when their names are the same: a conf pack against a directory at the root of its leaf's name, or two conf packs. Every segment of a path MUST be a package name (`lower_snake`, not reserved), not only the last, so an identity is a valid git ref, holds no `.` in its package part, and folds without a collision; `Clients/acme` is `directory "Clients/acme/" cannot be a package: "Clients" is not a lower_snake name`. A service of package main named like the first segment of a loaded package's path is the load error `the service "harbor" and the package "harbor/webapp" share runs/harbor/`, at that package's first import, hint `rename the service or the directory`, since both would keep runs under `runs/harbor/`. A name's configuration on a daemon that runs several is data the daemon sets with the name, not read out of the name by its first `/`, which a package path holds too. No migration and no backwards compatibility: no version has been released | 3.1, 3.3, 3.4, 3.6, 16.6 | the last segment as the name, which is the clash this removes; a path's separator other than `/`, which a directory is not written with and a name with a configuration would still share; reading the configuration out of the name, whose configuration names and path segments overlap (`develop`) |

### 22.159 A list read is a T?

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 296 | A list read `xs[i]` is a `T?`, as a map read is (2.6): the item, or `nil` for a negative index and for one at or past `len(xs)`, in code, in a constant and at load, where it used to fail the run, `index 5 is out of range for a list of 2 items`. Code that split a string had to count the parts before it read one; now it reads `str.split(tag, ".")[1]` and says what happens on `nil`, with `??`, a check against `nil` or a local that narrows once, `checks[0] ?? ""`. A read past an index, `xs[0][1]` and `xs[0].name`, indexes or reads a `T?`, the error a map read past a key gives, with its hint to read the item into a local or give a fallback first. A literal index off a constant list is still checked at load, as a literal key off a constant map is (5.2, 3.6): only a literal path rooted at a constant name, an int literal or `-` before one, parentheses seen through, `PORTS[5]` or `ONE[-1]`, and one the list lacks is the load error `index 5 is out of range for a list of 3 items`, hinted `its indexes are 0 to 2` or `the list is empty`, in code, in a setting, in a default and in a constant, on the left of `??` too. A list literal's read, `[ 1, 2, 3 ][5]`, a computed index, an index held in a name and a read off a copy of the constant in a local are `nil` past the end, as `{ a: 1 }["b"]` and `SITES[KEY]` are, so copying a constant into a local changes no read (2.6). A write is not a read and does not change: `xs[i] = v` and a `mut xs[i]` argument fail the run on an index the list lacks, as `list.push(mut m[k], x)` does on a missing key (4.4, 4.13). Amends the rule of 3.6 that a negative or out-of-range index fails the run. No migration and no backwards compatibility: no version has been released | 2.6, 3.6, 4.4, 4.13, 5.2, 6.3 | an index read that fails the run, which makes code count a list before it reads it and leaves `xs[0]` and `m["k"]` unlike; failing the load on any list read past the end at load, which would let a constant's copy into a local change behaviour, as 2.6 rules out for maps; a `list.get(xs, i)` beside the index, which gives one read two spellings |

### 22.160 A result nobody reads and a name nobody reads are load errors

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 297 | A `result[T, E]` that a call standing alone as a statement gives and nothing reads is a load error, `the result[afkd.Process_Result, afkd.Process_Error] that sh returns is never used`, hinted `match it, as in match sh(…) { Ok(v) => …; Err(e) => fail(e.message) }, or drop it with _ = sh(…)`, for `sh`, `exec`, an agent call, the std writes, a plugin's action and a proc of a config's own that returns one. A call whose one value is any other type, an `E?` or a single value, and a multi-value call that holds a result stay the `unused-value` warning, so the rule keeps its name for what is no result. A local, a typed local, each name of a destructuring, a loop variable and a name a `match` arm binds that nothing reads are a load error too, `` local `x` is never read `` or `` loop variable `x` is never read ``, with the hint `rename it _x if it is unread on purpose`, so the lint rule `unused-variable` is removed and `afkd lint` runs 32 rules; `unused-parameter` stays a warning, since a slot keeps naming every parameter its kind passes (243), and a name that starts with `_` is never reported. A `$` line standing alone is unchanged: it yields nothing and its failure fails the run (7.9, 4.13), so nothing is left unread, and a `$` command is a result only as a value, after `:=`, `=` or `return`, where `_ = $ …` drops it on purpose. A `match` that misses a case of its enum or result and has no `_` arm is the load error `match does not cover <cases>` it already was, and a `T?` is refused before any arm is judged, `cannot match a T?, which may be nil`. The repo's own fences, examples, gallery lessons, fixtures and conformance cases read every result and every name they bind or drop it with `_ =`. Amends 144 and 145, which made every unused value a warning, and 293, which made a local's unread name a warning. No migration and no backwards compatibility: no version has been released | 7.9, 4.13, 7.2, 8.1, 18.3 | keeping the warning, which lets a config load while it ignores a failure it never read; making a bare `$` line an error too, which contradicts 4.10's statement that fails the run and breaks every `$ echo`; an error for an unread parameter too, which leaves a slot no way to name a parameter its kind passes and does not read |

### 22.161 A test fakes the commands it reaches

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 298 | A test may fake `sh`, `exec` and `$` lines, with `import "std:test"` and `test.fake_sh(command, answer)`. A test whose own body calls a `test.*` function, anywhere in its block, is a faked test: the `sh`, `exec` and `$` lines it reaches, in its body and in the procs it calls, are answered by its fakes and run nothing, where every test used to refuse them with `test "<name>" cannot run at load`; an agent, a `with` and the rest of 3.8's list are still refused. A fake answers from the moment its call runs to the end of its test; `*` in `command` is any text and every other character is itself, the whole command must match, and the fake set last that matches answers. `sh` matches its text after interpolation, `exec` its argv joined by single spaces and a `$` line its text with each `#{…}` quoted as a run quotes it (264). The answer is a `result[str, afkd.Process_Error]`: `Ok("text")` gives a `Process_Result` of that `stdout`, an empty `stderr` and `0s`, and `Err({ code, message, stdout, stderr })` a `Process_Error` of `code` 1, `message` `exit status <code>` and empty output unless the literal says, `duration` always `0s`. The brace literal is typed as that error in a fake's `Err(…)` answer and nowhere else, so 72's "no literal builds one" has this one exception, and a key other than those four is `afkd.Process_Error has no field "<name>"`. A command no fake answers fails the test, `no test.fake_sh answers <command>`, and a `$` statement that gets an `Err` fails it as a run does, `command failed: <line> (<message>)`. `std:test` is the one package bound by a reserved word, `test` (2.5): `import "std:fs" as test` stays refused. A `test.*` call outside a test block is the load error `test.<name> is only for tests`, hinted `call it in a test block`, as `inspect`'s is (277), and `afkd test -h` has a screen of its own that shows the fakes. Amends 72, whose "no literal builds one" the answer's literal is the one exception to, and 274, whose test body reaches only what a constant's proc does, less the `sh`, `exec` and `$` lines a faked test's fakes answer. No migration and no backwards compatibility: no version has been released | 3.8, 2.5, 5.4, 4.10, 14.28 | a mock that runs a real command's twin, which makes a test depend on the machine; faking by the exact command string, which makes a test spell every interpolated argument it cannot know; an `afkd.Process_Error` struct literal, which would add a literal the language has no other use for; letting every test run its commands, which makes a test a run |

### 22.162 An sh #{…} of a safe constant does not warn

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 299 | The `sh-interpolation` warning leaves out a `#{…}` whose value is read from the source alone, which amends 253: the warning at the call's own string and the one for a `:=` local the call runs count only the `#{…}` that is not such. The value comes from a constant, a local constant or a `pkg.NAME` named bare, or a string literal built only of those, each followed through the expression it is declared with, and it is not counted when it is not empty and holds only ASCII letters, digits, `-`, `_`, `.`, `/` and `:`. The empty string is counted, since `sh` drops an empty word that a `$` line keeps, and so is any other character, a letter that is not ASCII included. A constant that reads `env.get(…)` or a call at load such as `os.hostname()`, directly or through another constant, is counted too, as `env.get(…)` written in the `#{…}` is: the daemon's environment can differ from the one `afkd lint` runs in, so the verdict does not depend on the linting machine. A local given only `#{…}` that are not counted is given nothing, so a call that runs it is not flagged, while a `#{name}` of a `:=` local given nothing stays a paste of its own, and a `#{…}` that is not counted stays among the pieces, so the `$` line and `exec` hints of another one still write it. The shipped rule and 253, which refused "a warning at the call's own string only, which a local silences", supersede one fixed message and hint and an unflagged name | 18.3 | the checker's load-time evaluator, which reads `env.get` from lint's own environment and exempts `env.get(…)` written inline, though that value is read when the run executes; exempting every value known at load; exempting non-ASCII letters; one fixed message `` `#{x}` reaches the shell unquoted `` with one fixed hint; an unflagged name, which 253 refused |

### 22.163 An agent call names its reply type

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 300 | An asked call names its reply type after the callee, `ask critic[Report](diff)`, `ask c.critic[T](p)` or `ask chat[T](p)` on a session, as `claude.agent[T](…)` names an agent's. The brackets hold any type a reply may be, `str` included, and the call returns `result[T, claude.Error]` (`codex.Error` for codex), decoded and failed as a typed agent's call is (7.9): afkd hands the CLI `T`'s schema for that call alone, and `[str]` hands none and replies in text. The `[T]` wins over the agent's reply type for that call, as a call's `model` wins over its agent's, and a call without brackets keeps the agent's own, so nothing that loads today changes (amended by 301: a call without brackets replies with text). A session's next turn is its own call and names another type or none. Claude takes a new `--json-schema` on each turn of a resumed conversation (`claude -p --resume` answers in the new form and remembers the turns before), so the type is a property of the call, not only of the agent. Only an `ask` takes the brackets, and an index whose type's head names a value, a local, a prelude function, or a constant, proc or agent, stays an index, `ask crew[i](p)`. On a plugin worker kind the brackets are the refusal an agent's own reply type gets, `only a claude or codex agent declares its reply type`, at the brackets and for any `T`, `str` too, hinted `drop the brackets: ask writer(…)`; a type that is not JSON data is `a reply is JSON data, not a duration`, at the brackets. A `[T]` that holds a proc's type parameter is not supported, as with `claude.agent[T](…)`. No migration and no backwards compatibility: no version has been released | 9.3, 9.5, 7.9, 21.1 | fixing the reply type only where the agent is made, which makes one agent per type for what is one conversation, and lets no session answer in another form on its next turn; a setting of the call, `ask critic(p, reply=Report)`, which takes a type where a setting takes a value and puts a type in a place the language reads as an expression; a method-like `critic.ask[T](p)`, which the language has no syntax for |

### 22.164 Agents and sessions take no reply type

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 301 | A reply type is written at the call alone, `ask critic[Report](diff)`, which 300 added, so an agent and a session take none, and four forms are load errors with hints, no longer spellings. `name :: agent(claude) -> T { … }` is `an agent takes no reply type`, at the arrow and the type, hinted from the source: `drop the -> and its type, and name it at each call: ask counter[int](…)` for `counter :: agent(codex) -> int`, the agent's name and the type as written. The `[T]` of `claude.agent[T](…)` and `codex.agent[T](…)` is the same error at the brackets, hinted `drop the brackets, and name the type at each call: ask finder[int](…)` for `finder := claude.agent[int](…)`, and so it is as the value of `::`. A plugin's kind takes no type at its calls, so there the hints only drop the type, `drop the -> and its type` and `drop the brackets`, and brackets that hold no type, `claude.agent[1 + 2](…)`, are hinted `drop the brackets: claude.agent(…)`. `claude.Agent[T]` and `claude.Session[T]`, and codex's and a plugin's, are `claude.Agent takes no reply type`, the name as written, hinted `write claude.Agent`, and `claude.Agent -> T` in a type is `a reply type is named at the call`, with the same hint; each reads as the plain type, so nothing cascades. Brackets after any other type that takes none, `afkd.Run[int]`, are `afkd.Run takes no type in brackets`, hinted `drop the brackets and their type`. `claude.session(agent)` makes a plain `claude.Session`, a `claude.Agent` and a `claude.Session` fit by their kind alone, and a call without brackets replies with text. The checker, the IR and the engine carry the reply type on the call alone: the IR drops the agent's own reply shape and a send's `Own` form. This amends 170 (an agent declares its reply type after `->`), 172 (a typed agent fits only its own reply type, and a text one only text) and 187 (a written typed agent is `claude.Agent[T]`, and `claude.agent[T](…)` its call). The examples, docs, conformance cases, shipped config and plugin directories move to the call form in the same change. No migration and no backwards compatibility (ADR-0069): no version has been released | 5.1, 9.1, 9.3, 9.5, 21.1 | keeping the typed forms beside the call's, which makes two spellings of one thing and an agent whose type the call may override; a quiet fallback that reads `-> T` as the default of the calls on it, which hides a retired spelling; a plain `claude.Agent` that accepts a typed one, with the typed forms kept |

### 22.165 A plugin's structs nest and its lists hold lists

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 302 | A plugin's struct may hold another struct of its manifest, and a handle's field may be one, so a plugin types what its API sends as nested objects: `Message` holds a `Chat` and the `Message?` it replies to, and a handle `Update` holds a `Message`. A struct is known before it is declared, in any order of `[[struct]]` tables; one may hold itself, or reach itself through others, only behind a `?` or a `list[T]`, since a value is finite, and a cycle with neither is refused at install, ``declares struct `Node` that reaches itself through `next` with no `?` or `list` on the way``. A struct field that holds a struct, by itself, in a list or behind a `?`, takes no `default`, since a default is a scalar, a word or a list of them: an optional one is `nil` when a literal leaves it out. A list may hold a list, `list[list[Button]]`, wherever a type is written: a parameter, a `returns`, a field, a reply field and a setting; `?` still ends the whole type, so `list[list[int]?]` stays refused, and so does a list of lists of handles, and a `map` of a struct. What stays refused: a struct's field typed as a handle, a `[config]` setting typed as a struct, and a reply field whose struct holds a `secret` field at any depth, now named by its path, `owners.api_key`. A struct crosses as an object of every field at every depth and a list of lists as an array of arrays, typed back as a value of that type at each; a fault names the path to what is wrong, `chat.id`, `reply_to_message.chat` or `[1][0].text`, and quotes the value only when its type holds no struct, so a nested secret is never quoted. A `secret` field is masked wherever it sits: a struct in a struct, a list of them, a handle's field a unit or a reply hands over, and a returned handle's. A `call` request, a `call` reply and a `poll` reply, the unit, may each run to 8 MiB with the newline (`MAX_CALL_LINE`), since a nested message is larger than the 64 KiB a line of the rest of the wire keeps; this amends 246 and 247's line cap, which named the reply to a `call` alone. The language reads a field down a struct as it reads any, so `update.message.chat.id` is a read; a field is never read through a `T?` (2.6), so the config's read of an optional struct is a local that is checked first, `reply := update.message.reply_to_message` then `if reply != nil { … }`, and optional chaining, `update.message.reply_to_message?.text`, is out of scope: it is a change to the language that no plugin needs to land this, and may follow. No migration and no backwards compatibility: no version has been released | 16.3, 5.9, 13.3, 2.6 | a language change that reads a field through a `T?` or chains `?.`, which this change does not need and a follow-up can add with its own decision; a struct's field typed as a handle, which would need a handle to cross inside a value; one cap for every line raised to 8 MiB, which would let any line of a long-lived child hold that much; quoting the JSON of a nested value in a fault, which would print a secret the value holds; a `default` on a field that holds a struct, which a manifest has no way to write for the whole depth |

### 22.166 A local agent is named by its slot, and a file's main by its file

| # | Decision | Section | Alternative |
| --- | --- | --- | --- |
| 303 | A local agent, sandbox or proc is named by the owner and slot whose code holds it, with no number: a `critic` in the `on_run` of the service `ship` and one in its `on_done` are `ship::on_run::critic` and `ship::on_done::critic`, as a struct constant's proc field written in place is `<CONSTANT>::<field>` (5.3). Each file of package main names its `main` by its file's stem, `main~a`, so its locals are `main~a::critic`; every char of the stem other than a letter, a digit, `_` or `-` is written as `~` and two uppercase hex digits per UTF-8 byte, so `deploy.v2.afk` is `main~deploy~2Ev2`. The escape is one-to-one, since `~` escapes itself, so `a.b.afk` (`main~a~2Eb`) and `a~b.afk` (`main~a~7Eb`) stay apart, and the name holds no `.`, so §3.6's split at the last `.` and an instance copy's `<base>.<index>` never misread it. A `~` is in no identifier, so nobody can write the name by hand and it cannot collide with a local's or a package's identity, and an inline proc's tail is matched only as `proc@<digits>`, so it is never taken for one. Reordering blocks, adding one above them or loading files in another order then renames nothing, and the `session <key>` and `shared` conversations, keyed by the service and this identity (9.4), carry on. Two locals of one name in one slot or one proc, in sibling blocks or the arms of an `if`, are a load error at the second, `"critic" is declared twice in ship::on_run`, worded as the resolver's, with the note `first declared here (daemon.afk:12)` and its hint `rename one of them, or delete one`; the same name in two slots, or in a proc and in a local proc it holds, is two identities. An agent's node in the run tree and `run.log` is labelled with its identity, so the slot shows there, with a file's `main` shown as `main`, `main::critic`, never its hidden name (19.8). Replaces 103, which numbered a same-named local `#2`, `#3`, … in source order. A local inside a proc written inline is named by the enclosing owner and slot as if it stood in the code around the proc: `critic :: agent(claude)` in a `helper := proc() { … }` of `ship`'s `on_run` is `ship::on_run::critic`, with no `proc@<line>` or `#<n>` in it, so adding a line above the inline proc keeps the agent's name and conversation, and the same name there and in the rest of the slot or proc is the same load error. A proc written inline stays `<holder>::proc@<line>`, with `#2` for a second on one line, and an instance of a proc with type parameters stays `first[Row]#2`: both name a proc that has no name of its own, by its line or its types, and this change leaves them as they are. No migration and no backwards compatibility: no version has been released | 4.4, 3.6, 3.7, 9.4 | a suffix of the source line, `ship::critic@12`, which moving code still renames; keeping `#n`, which renames the agents after one that a reordered or added block moves; the whole file name, `main~a.afk`, whose `.` would split as package `main~a`, name `afk` |

## 23. Parked items

Deliberately out of the first cut of the afk language 1. None blocks implementation.

**Parked in discussion**

- Generating definitions from data, the dropped top-level `for`: to be rethought from scratch.

**Surfaced while writing the spec**

- Catching a proc's failure. A proc's caller cannot catch it: a failed proc always fails the run (reference §4.9).
- Invoking a proc from the CLI (`afkd run selfdev.ship production`). Needs a rule for which service context it runs in. Its simplest form, a single file's `main` run once, is a script (3.7).
- Nested dashboard groups. A group is a package's whole path (reference §12.7), so a package nested in another is one flat group.

## 24. Complete example

A whole pipeline as a package tree of the afk language 1. It validates against this spec; the discussion prompt body is elided.

```
~/.config/afkd/
  daemon.afk                 package main
  shared/queues.afk          package shared
  selfdev/selfdev.afk        package selfdev
  plugins/@afkd/trello/       installed plugin, leaf "trello"
  plugins/@afkd/web_top/      installed companion plugin
  plugins/@afkd/web_top.afk  that companion's settings, beside its directory
```

```
// daemon.afk
import "selfdev"
```

```
// shared/queues.afk
develop :: queue { capacity 1 }
discuss :: queue { capacity 2 }
```

```
// selfdev/selfdev.afk - Trello-driven pipeline: agents build a board's cards.
// Phases prep -> plan -> implement -> commit, each gated by a critic `.ok` with retries;
// on exhaustion the card returns to Backlog. Markers live in the run's scratch dir.

import "afkd"
import "std:env"
import "std:fs"
import "std:git"
import "ai:claude"
import "shared"
import "@afkd/trello"

HOME       :: env.get("HOME") ?? "/root"
PROMPTS    :: "docs/agents"
REPO       :: "/home/user/Projects/webshop"
PLUGINS    :: "/home/user/Projects/webshop-themes"
PNPM_STORE :: "/home/user/.pnpm-store"

TRELLO_BOARD   :: "https://trello.com/b/BOARDID/shop"
TRELLO_API_KEY :: env.get("TRELLO_API_KEY") ?? fail("TRELLO_API_KEY is unset")
TRELLO_TOKEN   :: env.get("TRELLO_TOKEN") ?? fail("TRELLO_TOKEN is unset")

// gh's keyring is unreachable inside the sandbox, so the token travels by env.
GH_TOKEN :: env.get("GH_TOKEN") ?? fail("GH_TOKEN is unset")

// Git commands the review-only agents may never run.
GIT_WRITES :: [
  "Bash(git checkout *)",
  "Bash(git clean *)",
  "Bash(git commit *)",
  "Bash(git push *)",
  "Bash(git reset *)",
]

// Plans, implements, commits. Unattended, so Bypass_Permissions.
builder :: agent(claude) {
  timeout         4h
  model           "opus"
  effort          High
  permission_mode Bypass_Permissions
  skills          "@afkd/trello/trello"
  allow           "Bash", "Edit", "Glob", "Grep", "Read", "WebFetch", "WebSearch", "Write"
}

// Gates each phase, review-only. Commits stay denied even under Bypass_Permissions.
critic :: agent(claude) {
  timeout         1h
  model           "opus"
  effort          High
  permission_mode Bypass_Permissions
  skills          "@afkd/trello/trello"
  allow           "Bash", "Glob", "Grep", "Read", "WebFetch", "WebSearch", "Write"
  deny            GIT_WRITES
}

// Confines the pipeline to the repo plus its Rust/claude toolchain.
// The run's scratch dir is bound automatically.
repo_jail :: sandbox {
  network "api.anthropic.com:443"
  read_write REPO,
             PLUGINS,
             "#{HOME}/.config/afkd/",
             "#{HOME}/.cargo/",
             "#{HOME}/.cache/pnpm/",
             "#{HOME}/.claude/",
             "#{HOME}/.claude.json",
             "#{PNPM_STORE}/"

  // NOTE: granting ~/.ssh exposes private keys to the agent.
  read_only "/etc/ca-certificates/",
            "/etc/group",
            "/etc/hosts",
            "/etc/nsswitch.conf",
            "/etc/passwd",
            "/etc/resolv.conf",
            "/etc/ssl/",
            "/usr/",
            "#{HOME}/.gitconfig",
            "#{HOME}/.local/bin/",
            "#{HOME}/.local/share/claude/",
            "#{HOME}/.local/share/nvm/",
            "#{HOME}/.rustup/",
            "#{HOME}/.ssh/"

  // The toolchain is found on PATH, and claude's login under HOME.
  env "HOME", "LANG", "PATH"
}

// Fresh marker state each run, and a tree that starts where master is.
prep :: proc() {
  match git.fetch("origin", "master") {
    .ok(_) => { }
    .err(fetched) => fail("git fetch: #{fetched.message}")
  }
  $ git reset --hard
  $ git checkout -B master origin/master
  $ rm -f $AFKD_SCRATCH_DIR/plan.md $AFKD_SCRATCH_DIR/*.ok \
      $AFKD_SCRATCH_DIR/*.blocked $AFKD_SCRATCH_DIR/*-feedback.md
}

// How a gated phase ended.
Verdict :: enum { blocked, approved, rejected }

// A prompt file's text; a missing or unreadable one fails the run.
prompt :: proc(name: str) -> str {
  match fs.read_file("#{PROMPTS}/#{name}") {
    .ok(text) => text
    .err(err) => fail("cannot read #{err.path}: #{err.message}")
  }
}

// Builds, then critiques, up to three times.
gate :: proc(run: afkd.Run, phase: str, ~build: str, ~critique: str) -> Verdict {
  for _ in 0..<3 {
    match ask builder(prompt(build)) {
      .ok(_) => { }
      .err(e) => fail("builder: #{e.message}")
    }
    if fs.is_file("#{run.scratch_dir}/#{phase}.blocked") { return .blocked }

    match ask critic(prompt(critique)) {
      .ok(_) => { }
      .err(e) => fail("critic: #{e.message}")
    }
    if fs.is_file("#{run.scratch_dir}/#{phase}.ok") { return .approved }
  }
  .rejected
}

plan :: proc(run: afkd.Run) {
  verdict := gate(run, "plan", build="20-plan-build.md", critique="21-plan-critique.md")
  if verdict == .blocked {
    fail("card unimplementable as written - see card comment")
  } else if verdict == .rejected {
    fail("plan not approved within retries")
  }
}

implement :: proc(run: afkd.Run) {
  verdict := gate(run, "impl", build="30-implement-build.md", critique="31-implement-critique.md")
  if verdict == .blocked {
    fail("implementation blocked - see card comment")
  } else if verdict == .rejected {
    fail("implementation not approved within retries")
  }
}

// Commits the approved work, then checks the fact rather than the agent's word.
commit :: proc(run: afkd.Run) {
  match ask builder(prompt("40-commit.md")) {
    .ok(_) => { }
    .err(e) => fail("builder: #{e.message}")
  }
  if fs.is_file("#{run.scratch_dir}/commit.blocked") {
    fail("commit blocked: approval stale, real change needed - see card comment")
  }

  match git.fetch("origin", "master") {
    .ok(_) => { }
    .err(fetched) => fail("git fetch: #{fetched.message}")
  }
  match git.is_merged("HEAD", into="origin/master") {
    .ok(merged) => {
      if !merged { fail("the commit never reached origin/master - the push did not land") }
    }
    .err(err) => fail("cannot tell whether HEAD reached origin/master: #{err.message}")
  }
}

task :: proc(run: afkd.Run) {
  prep()
  plan(run)
  implement(run)
  commit(run)
}

develop :: service(trello) {
  board        TRELLO_BOARD
  api_key      TRELLO_API_KEY
  token        TRELLO_TOKEN
  pick_from    "Ready"
  min_age      1m
  max_attempts 2
  every        1m~3m

  on_claim proc(card) {
    match trello.add_member(card) {
      .ok() => { }
      .err(added) => fail("trello.add_member: #{added.message}")
    }
    match trello.move_to(card, "In Progress", at=Top) {
      .ok() => { }
      .err(moved) => fail("trello.move_to: #{moved.message}")
    }
  }
  on_done proc(run, card, outcome) {
    match trello.move_to(card, "Review", at=Top) {
      .ok() => { }
      .err(moved) => fail("trello.move_to: #{moved.message}")
    }
    match trello.comment(card, "afkd landed this card in #{outcome.duration}.") {
      .ok() => { }
      .err(commented) => fail("trello.comment: #{commented.message}")
    }
  }
  on_park proc(run, card, outcome) {
    match trello.comment(card, "parked after #{outcome.duration}: waiting for a reply.") {
      .ok() => { }
      .err(commented) => fail("trello.comment: #{commented.message}")
    }
  }
  on_fail proc(run, card, outcome) {
    match trello.move_to(card, "Backlog", at=Bottom) {
      .ok() => { }
      .err(moved) => fail("trello.move_to: #{moved.message}")
    }
    match trello.add_label(card, "Problem") {
      .ok() => { }
      .err(labelled) => fail("trello.add_label: #{labelled.message}")
    }
  }

  work_dir    REPO
  sandbox     repo_jail
  queue       shared.develop
  description "Builds a card promoted to Ready through prep, critic-gated planning and implementation, then commit and push"

  env {
    GH_TOKEN:              GH_TOKEN,
    PNPM_CONFIG_STORE_DIR: PNPM_STORE,
  }

  on_run proc(run, card) { task(run) }
}

DISCUSS_PROMPT :: ``
You are refining a card on the Trello board with the person who asked for it.
... (the rest of the prompt; its backticks need no escaping inside a double fence) ...
``

// Discusses a card until it is a buildable spec. One conversation per card.
discusser :: agent(claude) {
  timeout         1h
  model           "opus"
  effort          High
  permission_mode Bypass_Permissions
  skills          "@afkd/trello/trello"
  allow           "Bash", "Glob", "Grep", "Read", "WebFetch", "WebSearch"
  deny            GIT_WRITES
  session         Per_Item
}

// Fetches refs in the shared checkout, read inside a throwaway worktree.
discuss_task :: proc() {
  match git.fetch("origin", "master") {
    .ok(_) => { }
    .err(fetched) => fail("git fetch: #{fetched.message}")
  }
  with git.worktree("origin/master") {
    match ask discusser(DISCUSS_PROMPT) {
      .ok(_) => { }
      .err(e) => fail("discusser: #{e.message}")
    }
  }
}

discuss :: service(trello) {
  board        TRELLO_BOARD
  api_key      TRELLO_API_KEY
  token        TRELLO_TOKEN
  pick_from    "Discussion"
  discuss_with Anyone
  min_age      1m
  max_attempts 1
  every        1m~3m

  work_dir    REPO
  sandbox     repo_jail
  queue       shared.discuss
  instances   auto
  description "Refines a card on Discussion together with a person and files it into Ready in dependency order"

  env {
    GH_TOKEN: GH_TOKEN,
  }

  on_run proc(run, card) { discuss_task() }
}
```

Identities: `selfdev.develop` and `selfdev.discuss`, which are also their run directory names and worktree branch segments.

# Configuration / DSL reference

afkd is programmed in the afkd language, a hybrid scripting language: one language for
scripts you run now, services the daemon runs on a schedule, agents you send prompts to,
and the shell lines between them. This page is its full reference.

Your config is a tree of **packages** rooted at one entry file,
`~/.config/afkd/daemon.afkd` by default; any entry file can be passed positionally to the
bare invocation, `validate`, or `doctor`. Every file ends in `.afkd`, and a package is a
directory: the directory a file sits in names its package.

afkd keeps its files in two XDG base directories (ADR-0075): the **config**
directory (`$XDG_CONFIG_HOME/afkd`, else `~/.config/afkd`) holds `daemon.afkd`, the
packages it imports, the client file `top.afkd`, your `skills/` and the installed
`plugins/`; the **state** directory (`$XDG_STATE_HOME/afkd`, else `~/.local/state/afkd`)
holds the run lock, the control socket, `status.json`, `claims.json`, `due.json`,
`codex-sessions.json`, the daemon log and the run corpus in `runs/` — a transcript
history, which is what the XDG spec files under state. The `daemon` block's `runs_dir`
puts the corpus somewhere else on its own. Setting `$AFKD_HOME` to an absolute path
collapses both into that one directory, used verbatim — it names afkd's own directory,
not a `$HOME` stand-in — and wins over both `$XDG_*` and `$HOME`. A relative or blank
value of any of them counts as unset.

An entry file may begin with a `#!/usr/bin/env afkd` line, which the language ignores on
a file's very first line. A bare path is a run, so with the executable bit set
(`chmod +x daemon.afkd`) the file runs directly (`./daemon.afkd`), and editors can detect
the filetype by content rather than name.

The language has two halves. **Definitions** say what exists — a service, an agent, a
sandbox, a lane — as blocks of `key value` settings, evaluated once at load. **Code** says
what happens — the statements of a `proc` and of a service's slots, run when they are
called or their event happens. A settings block holds code only in the keys its schema
names as code slots (`on_start`, `on_run`, `on_stop` and a tracker's hooks), so a reader
always knows which braces contain code.

Every name is resolved and every type checked at load, before anything runs, and all the
errors are reported at once.

> **Verify before you depend on it.** `afkd validate` loads and checks the whole tree
> offline; `afkd doctor` adds a host-readiness probe. Unknown keys and names are
> rejected with a "did you mean …?" hint, never silently ignored.

---

## Packages and imports

A package is a directory, and its name is the directory's name. The entry file is
`daemon.afkd`, named for the daemon it configures, and its directory — the **config
root** — is `package main`, whatever the directory is called: every other `.afkd` file
directly in it is part of `main` too, except the client file `top.afkd`. No file name
besides the entry is special — a `main.afkd` beside it is one more file of `main`. Any
other package is one directory, its `.afkd` files directly in it, named by the directory's
last path segment; each subdirectory is a package of its own, and a file loads one with
`import`:

```text
~/.config/afkd/
  daemon.afkd                 package main       the entry file
  agents.afkd                 package main       one more file of main
  shared/queues.afkd          package shared
  clients/acme/billing.afkd   package acme       imported as "clients/acme"
  plugins/@afkd/trello/       an installed plugin, imported as "@afkd/trello"
  plugins/@examples/web_ui.afkd  a companion plugin's settings (not a package)
  top.afkd                    the dashboard client's settings (not a package)
```

No file says which package it is in, so a file cannot disagree with its folder. There is
no `package` line: a file that has one fails to load with `a file's package is its
directory; delete this line`. A package
directory's name must be a `lower_snake` identifier and not a reserved word; a directory
that is not (`Acme-Corp/`, `05-jobs/`, `queue/`) is an error at the import that names it,
saying to rename the directory.

**Nothing is scanned.** afkd reads the config root's own files and the directories imports
reach, and nothing else under the config directory, so a directory nothing imports — an
old copy, drafts, a broken file — never affects a load. Within a directory it reads, only
files ending in `.afkd` count, anything whose name starts with `.` is skipped, and
symlinks are followed. A leftover root `top.conf` is not read and warns naming
`top.afkd`. A `#!` line is allowed only as a file's very first line.

The rules a load enforces:

- `main` is the config root's package, and it cannot be imported.
- A package's name is its directory's: a `lower_snake` identifier, not a reserved word.
- Two loaded packages may not share a name, since a definition's identity is
  `package.name`: importing `a/util/` and `b/util/` both is an error at the later import,
  naming both directories. A conf pack's package joins the same check.

### `import`

```text
import "shared"          the package in shared/, a path from the config root
import "clients/acme"    the package in clients/acme/, named acme
import "core:fs"         a std package of afkd's core collection, bound as fs
import "vendor:claude"   the agent kind claude, of afkd's vendor collection
import "@afkd/trello"    an installed plugin (see Plugins)
```

- An import names a package directory by its `/`-separated path from the config root,
  whichever file imports it, so moving a file never changes its imports. The package's
  name is the path's last segment: `import "clients/acme"` reaches `acme.<name>`.
- An absolute path, a `..` or `.` segment, an empty segment, a trailing `/`, an empty path
  or a path into `plugins/` is an error. A path to a directory that does not exist, or that
  holds no `.afkd` file, is an error listing the importable directories under the root,
  with a "did you mean …?" hint.
- Imports come before any other declaration. Each file lists its own: an import in one
  file does not make a package visible in its siblings.
- Importing a package loads it, services included, even when no name from it is used.
- `as` renames any import, clash or not: with `import "clients/acme" as acme_client` the
  file writes `acme_client.<name>`, and the path's last segment names nothing there. The
  rename is that file's own, and the package's identity stays `acme.<name>` wherever afkd
  shows it. An `as` equal to the default, `import "shared" as shared`, renames nothing and
  warns.
- An import cycle is an error naming the chain.
- Every top-level name of a package is visible to every file of that package and to every
  file that imports it, as `package.name`. There is no private visibility.

#### Std imports

What the language provides outside its keywords and the prelude comes from afkd's own
**`core` collection**, and its compiled-in agent kinds from its **vendor collection**. A
file imports each std package it uses the way it imports a package or a plugin:

| Import                   | Gives                                                                    |
|--------------------------|--------------------------------------------------------------------------|
| `import "core"`          | the runtime's types: `core.Run`, `core.Outcome`, `core.Process_Result`, … |
| `import "core:fs"`       | `fs.read_file`, `fs.write_file`, `fs.is_file`, `fs.is_dir`, `fs.exists`, `fs.make_dir`, `fs.remove_file`, `fs.remove_dir`, `fs.Error` |
| `import "core:git"`      | `git.fetch`, `git.is_merged`, `git.worktree`, `git.Error`                |
| `import "core:env"`      | `env.get`, `env.vars`                                                    |
| `import "core:daemon"`   | `daemon.start`, `daemon.stop`, `daemon.restart`, `daemon.run`, `daemon.reload`, `daemon.quit`, `daemon.set_capacity`, `daemon.reset_capacity`, `daemon.Error` |
| `import "core:time"`     | `time.sleep`                                                             |
| `import "core:strconv"`  | `strconv.parse_int`, `strconv.parse_float`, `strconv.Error`              |
| `import "core:interval"` | the service kind `interval`                                              |
| `import "core:daily"`    | the service kind `daily`                                                 |
| `import "core:hourly"`   | the service kind `hourly`                                                |
| `import "core:monthly"`  | the service kind `monthly`                                               |
| `import "core:manual"`   | the service kind `manual`                                                |
| `import "core:fswatch"`  | the service kind `fswatch`                                               |
| `import "core:webhook"`  | the service kind `webhook`, and `webhook.Request`                        |
| `import "vendor:claude"` | the agent kind `claude`, `claude.Agent`, `claude.Reply`, `claude.Session` and `claude.session_open` |
| `import "vendor:codex"`  | the agent kind `codex`, `codex.Agent`, `codex.Reply`, `codex.Session` and `codex.session_open` |

- A std import binds its name — `core`, `fs`, `git`, `env`, `daemon`, `time`, `strconv`,
  `interval`, `daily`, `hourly`, `monthly`, `manual`, `fswatch`, `webhook`, `claude`,
  `codex` — in that file only, like every import. A service kind's package binds the kind:
  `import "core:daily"` gives `service(daily)`.
- `as` renames a std import: `import "core:fs" as std_fs` gives `std_fs.read_file` and
  `std_fs.Error`, and `import "core:webhook" as hook` gives `service(hook)`. A file that
  imports two things with one name renames either one, so a config package named `fs`
  sits beside `import "core:fs" as std_fs`, or comes in as `import "fs" as fs_pkg`; one
  named `claude` sits beside `import "vendor:claude" as claude_agent`, whose agents are
  `agent(claude_agent)`.
- None of these names is reserved: without its import, `fs` is a name like any other, free
  for a package, a constant or a local.
- The prelude — `sh`, `len`, `delete_key`, `has_key`, `contains`, `int`, `float` and
  `sandbox(…)` — needs no import. A value of a `core` type that arrives without the import
  (a slot's `run`, what `sh` returns) is usable; only naming the type needs `import "core"`.
- An unknown package (`import "core:filesystem"`, `import "vendor:gemini"`) or collection
  (`import "acme:x"`) is an error at the import, and so is a std package imported twice in
  one file.
- A std name a file uses without its import is an error whose hint is the import to add,
  `agent(claude)` without `import "vendor:claude"` among them; `afkd.Run`, the bare
  `Process_Result` and `core.Claude_Reply` are errors whose hint writes `core.Run`,
  `core.Process_Result` and `claude.Reply`.
- The client's `top.afkd` and a plugin's settings file take no imports, and read
  `env.get(…)` without one.

A two-package tree, as three files; the entry file also holds the `daemon` block
([Daemon and client](#daemon-and-client)):

<!-- validate: file daemon.afkd -->
```conf
import "reports"

daemon {
  runs_dir "/srv/afkd/runs"
}
```

<!-- validate: file shared/queues.afkd -->
```conf
// One expensive build host, shared by every package that imports this one.
heavy :: queue { capacity 2 }
```

<!-- validate: file reports/nightly.afkd -->
```conf
import "core"
import "core:daily"
import "shared"

nightly :: service(daily) {
  at       "02:30"
  timezone "Europe/Oslo"

  work_dir "/srv/reports"
  queue    shared.heavy

  on_run(run: core.Run) {
    $ ./build-report.sh
  }
}
```

`daemon.afkd` never names `shared`: the reports package imports it, and that is enough
to load it.

### Qualified identity

Every definition has a qualified identity: `package.name`, or plain `name` in
`package main`. It is one spelling everywhere:

| Use                                 | Form                     | Example                                          |
|-------------------------------------|--------------------------|--------------------------------------------------|
| a reference from another package    | `package.name`           | `shared.heavy`                                   |
| the CLI and `afkd top`              | `package.name`           | `afkd start reports.nightly`                     |
| the dashboard's group               | the package name         | `reports.nightly` in the group `reports.*`; `main` renders at the top level |
| the run directory and the worktree branch | `package.name`, verbatim | `runs/reports.nightly/`, `afkd/run/reports.nightly/<token>` |

Names are case-sensitive and a name differing from another only in case is an error, so
identities stay distinct on a case-insensitive filesystem too. An `instances` copy has the
identity `develop.0`.

---

## The language

**Comments.** `//` runs to the end of the line; `/* … */` is a block comment and nests, so
commenting out code that already holds one works. Neither is recognized inside a string or
on the raw part of a `$` line. `#` starts no comment: it appears only in `#{…}`
interpolation and a first-line `#!`.

**Separators.** A statement or setting ends at a newline, at `;`, or at a closing `}`.
Two statements or two settings on one line **must** be separated by `;`:
`agent(claude) { model "opus"; effort high }` is legal, `{ model "opus" effort high }` is
an error. Inside `( )`, `[ ]` and a map's `{ }` newlines do not count, so an expression
that must span lines is wrapped in parentheses. There is no `\` line continuation, except
on a `$` line, where it belongs to the shell.

**Names.** An identifier is `[A-Za-z_][A-Za-z0-9_]*` — ASCII — and is case-sensitive: a
reference must match the declared spelling exactly. Every declared name is written in its
case, and a name that is not is an error whose hint spells it right:

- **types are `Ada_Case`**: structs, enums, schemas, and the handle types plugins declare
  (`Repo`, `Http_Request`);
- **constants are `UPPER_SNAKE`**: every top-level `name :: value` that is not a
  definition, a proc, a struct, an enum, a schema or an instance (`REPO`, `GIT_WRITES`);
- **everything else is `lower_snake`**: procs, definitions, schema instances, parameters,
  locals, loop variables, struct and schema fields, enum members and package names.

A case splits a name into words at each `_` and where its case changes, so the hint for
`myRepo` names `"my_repo"`, for `MyStruct` `"My_Struct"`, and for a constant spelled in
lower case, `"SITES"`. Map
keys, afkd's and plugins' enum words and a plugin's own kind, action and field names are
data and are not checked. `_` alone is the discard name, legal only as a `for` binding.

**Reserved words.** None of these may be declared as a name of any kind:

| Group            | Words                                                                                              |
|------------------|----------------------------------------------------------------------------------------------------|
| keywords         | `package` `import` `proc` `if` `else` `for` `in` `return` `break` `with` `parallel` `struct` `enum` `schema` `true` `false` `nil` `self` |
| definition kinds | `agent` `sandbox` `queue` `service`                                                                |
| prelude          | `sh` `sandbox` `len` `delete_key` `has_key` `contains` `int` `float` `fail`                        |

`sandbox` and `queue` deliberately serve several roles (a definition kind, a service
setting, and for `sandbox` a prelude function). Nothing else is reserved: `core`, `fs`,
`git`, `env`, `daemon`, `time`, `strconv` and the service kinds are names a std import binds in
the file that writes it ([Std imports](#std-imports)), and free names anywhere else; `daemon { … }` is
the settings block wherever it stands.

### Literals

- **Integers**: decimal digits, `_` allowed between them: `3`, `1_000`. A negative value
  is unary `-`. No hex.
- **Floats**: digits, a `.` and digits: `0.92`, `3.0`, `1_250.50`, with `_` between digits
  on either side of the point. `.5` and `1.` are errors (write `0.5`, `1.0`); there is no
  exponent form, and a duration is never a float (`1500ms` or `1s500ms`, not `1.5s`).
- **Durations**: one or more parts, each an integer and a unit, with nothing between
  them. The units are `d` (24 hours), `h`, `m`, `s` and `ms`, largest first and each
  once: `500ms`, `4h`, `7d`, `1h30m`, `2d12h`. A part may exceed the next unit up
  (`90m`, `1h90m`), so `1h30m == 90m`. Out of order (`30m1h`), repeated (`1h2h`) or with
  a blank inside (`1h 30m`) is an error whose hint writes it the one right way.
- **Jitter ranges**: `lo~hi`, two durations with `lo < hi`, legal only where a setting
  allows one (see [Durations and jitter](#durations-and-jitter)).
- **Booleans**: `true` and `false`, and nothing else.
- **Strings**: `"…"` on one line, with the escapes `\"` `\\` `\n` `\t`; any other
  backslash is an error. `"…"` is the only single-line string.
- **Multi-line strings**: a run of backticks, then a newline, opens one; it ends at the
  next line holding only the same run. The newline after the opener and the one before
  the closer are dropped, and the closer's indentation is stripped from every line — a
  line indented less than the closer is an error. There are no escapes. Text holding
  single backticks uses a double fence, and a markdown code fence is content inside one.
- **Lists**: `[ a, b, c ]`, commas required, items of one type. A list on one line has no
  trailing comma; a list over several lines ends **every** item with one, the last
  included. `[ ]` is the empty list.
- **Maps**: `{ key: value, key: value }`, with the same comma rule. A bare identifier key
  is the string of its spelling and is never looked up; any other key is quoted
  (`{ "web-ui": 1 }`). `{ }` is the empty map.

**Interpolation.** `#{expr}` inside a string or a multi-line string inserts the value of a
`string`, `int`, `duration` or `bool` expression; `##{` is a literal `#{`. Interpolating a
list, map, struct, result or handle is an error. A string that is one `#{x}` and nothing
else is `x` as text — the way to turn a number or an enum into a string; of a string it is
that string, so `work_dir "#{REPO}"` is `work_dir REPO`. `$NAME` is never touched by afkd:
it reaches the shell or the agent as written. In an ordinary string — the argument of
`sh(…)` included — interpolation inserts the text as is; only on a `$` line is it
shell-quoted.

<!-- validate: decl -->
```conf
REPO    :: "/home/user/Projects/widgets"
TRIES   :: 3
BIG     :: 1_000
PAUSE   :: 30s
POLL    :: env.get("POLL_EVERY") ?? "2m"
HOME    :: env.get("HOME") ?? "/root"
CACHE   :: "#{HOME}/.cache/widgets/"
LITERAL :: "##{x} stays text; $HOME is the shell's"
GREET   :: "héllo, 世界 — try #{TRIES} of #{BIG}, every #{PAUSE}"
TOOLS   :: [ "Bash", "Edit", "Read" ]
SITES   :: { blog: "/srv/blog", "web-ui": "/srv/web-ui" }
PROMPT :: ``
  Say "looks good" when done, and quote `cargo test`'s last line.
  ```
  refactor(tui): rip out the sparkline
  ```
  ``
```

---

## Declarations

Every top-level declaration has the shape `name :: value`. Top-level names are immutable,
order-independent within a package, and unique across all of its files.

### Constants

The right side of a constant is a load-time expression: literals, other constants (from any
package), `env.get(…)`, operators, interpolation, and list, map and struct literals. Calls
are not allowed, but for `env.get(…)`, and neither is anything a run knows — run data
reaches code only as a slot's `run` parameter. Constants referencing each other in a cycle
are an error naming the cycle. A constant is fully immutable, its list items and map entries
included, and there is no splice: a list constant is one value, and `list + list`
concatenates two.

<!-- validate: decl -->
```conf
REPO       :: "/home/user/Projects/webshop"
GH_TOKEN   :: env.get("GH_TOKEN") ?? "REPLACE_ME"
GIT_WRITES :: [ "Bash(git push *)", "Bash(git reset *)" ]
TRUST      :: [ "/usr/", "/etc/ssl/" ]
TRUST_NET  :: TRUST + [ "/etc/resolv.conf" ]
SITES :: {
  blog: { dir: "/srv/blog", host: "blog.example.com" },
  shop: { dir: "/srv/shop", host: "shop.example.com" },
}
```

`env.get("NAME")` reads the daemon's own environment when it is evaluated, which for a
constant is at load. It is a `string?`: an unset variable is `nil`, which `??` replaces,
and an empty one is `""`.

### Definitions

| Form                               | Defines                                               | Section                       |
|------------------------------------|-------------------------------------------------------|-------------------------------|
| `name :: queue`, `name :: queue { … }` | a lane                                            | [Queues](#queues)             |
| `name :: sandbox { … }`            | a confinement policy                                  | [Sandboxes](#sandboxes)       |
| `name :: agent(kind) { … }`        | an agent of a worker kind                             | [Agents](#agents)             |
| `name :: proc(params) -> T { … }`  | a proc                                                | [Procs](#procs)               |
| `name :: service(kind) { … }`      | a service and its trigger kind                        | [Services](#services)         |
| `Name :: struct { … }`             | a struct type                                         | [Types and values](#types-and-values) |
| `Name :: schema { … }`             | a schema: a settings type of your own                 | [Schemas](#schemas)           |
| `name :: Schema { … }`             | an instance of a schema                               | [Schemas](#schemas)           |

The kind in parentheses is fixed at declaration and cannot be computed. `daemon { … }` is
not a definition but a singleton settings block, valid only in `package main` (see
[Daemon and client](#daemon-and-client)).

### Settings blocks

The bodies of `queue`, `sandbox`, `agent`, `service` and a schema's instances are settings: `key value`, one per
line or separated by `;`. Every key has a schema type and the value is an expression of
that type — a literal, a constant, `env.get(…)` with its `??` fallback, a list or map
literal. A key typed as an enum takes a bare word (`effort high`, `network none`), and an
unknown one is an error listing the valid words. An unknown key is an error with a
did-you-mean, and a key written twice is an error naming both lines. The keys a schema
marks as code slots take a parameter list and a block (`on_run(run: core.Run) { … }`), and
a map-valued key takes a map literal (`env { GH_TOKEN: GH_TOKEN }`).

<!-- validate: decl -->
```conf
builder :: agent(claude) {
  timeout 4h
  model   "opus"
  effort  high
  tools   "Bash", "Edit", "Read"
}
```

---

## Types and values

The language is statically typed: every expression's type is known at load. Constants
take their type from their right side and are never annotated; a local takes its type from
its value, or carries one, `reply: claude.Reply = coder <- task`, which its value must fit;
parameters and return types are written.

| Type         | Values                               | Written                             |
|--------------|--------------------------------------|-------------------------------------|
| `int`        | whole numbers, 64-bit                | `3`, `-1`, `1_000`                  |
| `float`      | IEEE doubles, 64-bit, never NaN or ∞ | `0.92`, `-1.5`, `1_250.50`          |
| `bool`       | truth values                         | `true`, `false`                     |
| `string`     | text                                 | `"…"`, a multi-line backtick string |
| `duration`   | lengths of time                      | `500ms`, `30s`, `4h`                |
| `list[T]`    | ordered items of one type            | `[ "a", "b" ]`                      |
| `map[T]`     | string keys to values of one type    | `{ blog: "/srv/blog" }`             |
| enum types   | a member of a set you declare        | `Target.staging`, `.staging`        |
| struct types | records you declare                  | `Repo{ path: "/srv" }`              |
| schema types | settings types you declare           | `staging :: Target { … }`           |
| handle types | items a plugin declares              | `trello.Card`                       |
| `core` types | the runtime's values                 | `core.Run`, `core.Process_Result`   |
| error types  | why a call failed                    | `fs.Error`, `trello.Error`          |

`int`, `float`, `bool`, `string`, `duration`, `list` and `map` are the primitives, and only
they are global: every declared type lives in a namespace — `core` for the runtime's own, a
std package for its error type, a plugin's name for its handles and its error type, a
package for its structs, enums and schemas. An
empty list or map literal takes its element type from context, and where there is none
(`x := [ ]`) it is an error. An `int` and a `float` never mix: `1 + 0.5` is an error whose
hint writes `float(1) + 0.5`, and `int(x)` drops a float's fraction, rounding toward zero.
`#{x}` writes a float as the shortest decimal that reads back the same, always with a `.`:
`2.0`, `0.92`.

**Enums** are closed sets of names you declare at the top level:
`Target :: enum { staging, production }`. A value is `.member` wherever its type is known —
an argument, a return, a default, an assignment to a local that holds the enum, one side
of `==` or `!=`, a list item of a known type — and `Target.staging` anywhere else. A
`.member` with no enum expected, or one the enum lacks, is an error: `ship(.stagng)` fails
at load with `did you mean .staging?`. Enum values compare only with `==` and `!=`,
interpolate as the member's name, and serve as list items and map keys, but are never
strings: `ship("staging")` is an error whose hint is `.staging`, and `"#{t}"` is how a
member's name becomes a string. `"staging" | "production"` is not a type; the error's hint
is the enum to declare.

**afkd's and plugins' enums** are the closed sets afkd or a plugin defines for a setting or
an argument. In code their values are written the same way, `at=.top`; in a setting they
are bare words, `effort high`, `network none`, `keep_runs on_fail`, valid only where that
enum is expected.

### Results, errors and conditions

A call that runs a program returns a `core.Process_Result`. Every other failure is an
error value: a call that can fail returns its package's error last, `nil` when it worked,
after its value if it has one:

| Type                  | Fields                                                | Returned by                                                                                      |
|-----------------------|-------------------------------------------------------|--------------------------------------------------------------------------------------------------|
| `core.Process_Result` | `ok`, `code`, `stdout`, `stderr`, `error`, `duration` | `sh(…)`, `git.fetch(…)`, a `$` value                                                             |
| `fs.Error?`           | `message`, `path`                                     | `fs.make_dir`, `fs.write_file`, `fs.remove_file`, `fs.remove_dir`, `fs.read_file`'s second value |
| `daemon.Error?`       | `message`, `service`                                  | every `daemon.*` call                                                                            |
| `git.Error?`          | `message`                                             | `git.is_merged`'s second value                                                                   |
| `strconv.Error?`      | `message`                                             | `strconv.parse_int`'s and `strconv.parse_float`'s second value                                   |
| `trello.Error?`       | `message`                                             | a plugin's actions, `trello.move_to` here                                                        |

`ok` says whether the program succeeded; `code` is the exit status (`-1` when there is
none, as after a timeout); `stdout` and `stderr` are the process's own output; `error` says
why the call failed (`timed out after 10m`), empty when it did not; `duration` is its wall
time. An error's `message` says why its call failed; an `fs.Error`'s `path` is the path as
the call was given it, and a `daemon.Error`'s `service` the service the call named (empty
for `reload`, `quit` and the capacity calls). afkd provides `<leaf>.Error` for every provider
plugin. An error has no `ok`: test `err != nil`, and read `err.message` there.

```
err := fs.make_dir("cache", parents=true)      // err: fs.Error?
if err != nil { fail("cannot make cache: #{err.message}") }

text, read_err := fs.read_file(NOTES)          // read_err: fs.Error?
n, parse_err := strconv.parse_int(text)        // parse_err: strconv.Error?
merged, git_err := git.is_merged("HEAD", into="origin/master")   // git_err: git.Error?
stop_err := daemon.stop(develop, timeout=2h)   // daemon.Error?
move_err := trello.move_to(card, "Review")     // trello.Error?
```

Neither a result nor an error is a condition: `if`, `&&`, `||` and `!` take `bool` only, so
write `if r.ok`, `if err != nil`, `if name != ""`, `if len(items) > 0`. There is no
truthiness anywhere.

### Values, `nil` and `??`

Every value is **copied** on assignment and on every call, so nothing is shared between
names and a proc can never change its caller's variables. A collection is changed through
the name that holds it: `m["key"] = v`, `m[name] = v`, `delete_key(m, "key")`,
`xs += [ item ]`, `xs[0] = v` (out of range fails the run).

`nil` is the only "no value", and only a type that says so holds it: `T?` is a `T` or
`nil`, and a plain `T` never is. A `T` fits where a `T?` is wanted, not the other way
round. Before a `T?` is used as a `T` — a field read, an argument, an operand,
interpolation — it is checked: inside `if x != nil { … }`, and after
`if x == nil { return }`, `x` is a `T`. `left ?? right` gives `right` when `left` is
`nil`, so `name ?? "unnamed"` is a `string`. A map key read is a `V?` (a missing key is
`nil`) and so is `env.get(name)` (an unset variable is `nil`); a constant read with literal
keys, `SITES["blog"]["dir"]`, is checked at load instead and is a plain `V`. In code a map
is read with brackets only: `m.b` on a map is an error whose hint writes `m["b"]`; a
settings line may still write `dir SITES.blog.dir`.
`env.get("NAME") ?? "fallback"` covers an unset variable, and
`env.get("NAME") ?? fail("NAME is unset")` refuses one: `fail(…)` never gives a value, so
the result is a plain `string`, and the `fail` runs only on `nil`. An empty variable
is `""`, not `nil`. `??` is not a falsy check: a left side that is never `nil` is an
error. A `T?` means absence, never a failure: a call that can fail says so with an error
value, so `??` and `== nil` on `strconv.parse_int(s)` or `fs.read_file(p)` are errors
whose hint destructures the call instead.

<!-- validate: decl -->
```conf
Problem :: struct { reason: string }

check :: proc(path: string) -> (int, Problem?) {
  if !fs.is_file(path) {
    return 0, Problem{ reason: "missing" }
  }
  return 1, nil
}

report :: proc(path: string, name: string?) {
  n, problem := check(path)
  if problem != nil {
    fail(problem.reason)
  }
  $ echo #{n} #{name ?? "unnamed"}
}
```

### Structs

`Name :: struct { field: type, … }` declares a record type. A literal is
`Name{ field: value, … }` and names every field — there are no defaults, and a missing or
unknown field is an error. Fields are read with `.`, `==` compares them all, a struct is a
type anywhere a type is (`list[Repo]`, a field of another struct), and a constant of one is
fully immutable. Interpolating a struct is an error; interpolate a field.

<!-- validate: decl -->
```conf
Repo :: struct {
  path: string,
  branch: string,
  checks: list[string],
}

MASTER    :: "master"
AFKD_REPO :: Repo{ path: "/home/user/Projects/webshop", branch: MASTER, checks: [ "cargo test" ] }

nightly :: proc(repo: Repo) {
  fetched := git.fetch("origin", repo.branch)
  if !fetched.ok { fail("git fetch: #{fetched.error}") }
  for check in repo.checks {
    r := sh(check, timeout=30m)
    if !r.ok { fail("#{check}: #{r.error}") }
  }
}
```

### Schemas

`Name :: schema { field: type, … }` declares a settings type of your own, and
`name :: Name { … }` fills one in at the top level with a settings body, as an agent or a
service is filled in: the same `key value` lines, the same did-you-mean for an unknown
key, the same error for one written twice. A field may carry a default,
`retries: int = 3`, a load-time value of its type. A `T?` field left out is `nil`. A
field whose whole type is `proc(…)` is a code slot, written in the instance with the
schema's whole signature; one that returns nothing may be left out, and calling it then
does nothing. A value field may hold procs inside a list, `checks: list[proc() -> bool]`,
filled by name: `checks lint, run_tests`.
A field with no default that is not a `T?`, and a slot that returns a value, must be
written.

An instance is a value of its schema's type: a proc takes it as a parameter,
`staging.host` reads a field, `staging.on_done()` calls a slot in the caller's context,
and a constant list holds instances by name. Instances are fixed at load, so assigning a
field is an error; they neither compare nor interpolate. An instance inside a proc is an
error, and so is one written as a struct literal. Schemas and instances are exported like
other definitions: `deploy.Target`, `deploy.staging`.

<!-- validate: decl -->
```conf
Target :: schema {
  host: string,
  retries: int = 3,
  notify: string?,
  on_done: proc(),
}

staging :: Target {
  host "staging.example.com"

  on_done() {
    $ ./notify.sh staging
  }
}

production :: Target {
  host    "example.com"
  retries 5
}

TARGETS :: [ staging, production ]

deploy :: proc(t: Target) {
  $ ./deploy.sh #{t.host} --retries #{t.retries}
  t.on_done()
}
```

### Handles and built-in types

A **handle** is an item a plugin declares in its manifest — `trello.Card`, `gitea.Issue`
— and afkd delivers to a slot. It has read-only fields (`card.title`, `card.url`), can be
passed, returned, stored and compared, and is never built from a literal. An action that
acts on an item takes its handle first: `trello.move_to(card, "Review", at=.top)`, and a
handle of the wrong type is a load error. Every handle carries `id`, the plugin's own id
for the item, and `key`, the key afkd holds its claim under.

The runtime's own types live in `import "core"`, a webhook's request in
`import "core:webhook"`, and each agent kind's types in its vendor package
([Std imports](#std-imports)):

| Type                              | Fields                                                        | Where it comes from                         |
|-----------------------------------|---------------------------------------------------------------|---------------------------------------------|
| `core.Run`                        | `id`, `scratch_dir`                                           | a run slot's first parameter                |
| `core.Outcome`                    | `ok`, `duration`, `error`                                     | the last parameter of a post-run hook       |
| `claude.Reply`                    | `ok`, `text`, `duration`, `error`, `cost`, `turns`, `session` | `<-` to a claude agent                      |
| `codex.Reply`                     | `ok`, `text`, `duration`, `error`, `turns`, `session`         | `<-` to a codex agent                       |
| `webhook.Request`                 | `method`, `path`, `body`, `headers`                           | a webhook service's run slot                |
| `core.Service`                    | `name`                                                        | `self`, a service name                      |
| `claude.Agent`, `codex.Agent`     | none                                                          | an agent's name, of that kind               |
| `claude.Session`, `codex.Session` | none                                                          | `claude.session_open`, `codex.session_open` |
| `core.Sandbox`, `core.Queue`      | none                                                          | a definition's name                         |
| `core.Scope`                      | none                                                          | a withable, only directly after `with`      |

A plugin's worker kind has its own two types too: `acme.Agent` and `acme.Reply` for its
main kind, `acme.Fast_Agent` and `acme.Fast_Reply` for `agent(acme.fast)`
([Plugins](plugins.md)).

There is no subtyping, and no type every agent or every reply fits: an agent of one kind
fits no other kind's agent type. Results and replies are ordinary types: a parameter, a
return, a field, an item or a local. `core.Scope` is valid only directly after `with`.

---

## Statements

Statements appear in proc bodies and in code slots, and run in order. `{ … }` groups
statements and opens a scope; a bare block is itself a statement, mostly used to make
several steps one `parallel` branch.

| Statement                             | Does                                                                   |
|---------------------------------------|------------------------------------------------------------------------|
| `name := expr`                        | declares a local, typed by its value, visible to the end of its block  |
| `name: T = expr`                      | declares a local of type `T`; its value must fit `T`                   |
| `name = expr`, `+=`, `-=`             | assigns a local or parameter; `+=` also appends to a list or a string  |
| `if cond { … } else if … { … } else { … }` | branches; braces required, parentheses not, `else` on the `}` line |
| `for v in xs { … }`                   | loops; see the forms below                                             |
| `break`                               | leaves the innermost `for`                                             |
| `return`, `return expr`               | ends a proc (with its value) or a slot, early                          |
| `fail()`, `fail("reason")`            | ends the run with a fault carrying the reason (`"failed"` by default)    |
| `parallel { … }`, `parallel for …`    | runs branches at once, joining fail-fast                               |
| `with scope { … }`                    | runs a block inside a scope, tearing it down after                     |
| `$ command`                           | runs the rest of the line as a shell command                           |
| a call or a send                      | `sh("make")`, `ship("production")`, `builder <- prompt`                |

A local may not reuse any name visible where it is declared — a local of an enclosing
block, a parameter, or a top-level name — so nothing is ever shadowed; the same-block case
hints "use `=` to reassign". Assigning a constant, a definition, a loop variable or anything
in another package is an error. An expression statement must be a call or a send: `len(xs)`
alone is an error.

The `for` forms, every one of them bounded — there is no `while`:

| Form                | Binds                                  |
|---------------------|----------------------------------------|
| `for v in list`     | each item                              |
| `for i, v in list`  | the index from 0, and the item         |
| `for v in map`      | each value                             |
| `for k, v in map`   | the key and the value                  |
| `for k, _ in map`   | the key only                           |
| `for i in a..<b`    | the ints from `a` up to `b - 1`        |
| `for _ in 0..<3`    | nothing: the body runs three times     |

Maps iterate in byte-wise key order; the collection and the range are evaluated once,
before the first iteration; loop variables are fresh per iteration and cannot be assigned.
Poll with `for _ in 0..<n { … time.sleep(…) }`.

<!-- validate: steps -->
```conf
tries := 0
for _ in 0..<3 {
  tries += 1
  if sh("cargo test", timeout=20m).ok {
    break
  } else if tries == 3 {
    fail("tests still red after #{tries} tries")
  }
  time.sleep(30s)
}
```

### Failure

**No call fails the run by itself.** A call that can fail returns its failure as a value,
wherever it stands: a `core.Process_Result` (`sh`, `git.fetch`, a `$` command used as a value),
a package's error (the `fs` actions, `daemon.*`, plugin actions) or a reply (`<-`). The run
continues, and the caller decides — check it with `if` and call `fail` to stop, or drop it
with `_ =` on purpose:

| Use                                         | On failure                                      |
|---------------------------------------------|-------------------------------------------------|
| read: `if sh("cargo test").ok { … }`        | `.ok` is `false` and the run continues          |
| read: `if fs.make_dir(p) != nil { … }`      | the error is not `nil`, the run continues       |
| assigned: `r := sh(…)`, `err := fs.make_dir(p)` | inspect `r.ok`, `r.code`, `r.error`, or `err.message` |
| discarded: `_ = sh(…)`, `_ = $ make lint`   | the value and its failure are dropped           |
| passed, returned or stored: `check(sh(…))`  | the receiver decides                            |
| alone as a statement: `sh(…)`, `bot <- task` | dropped, and the load warns                    |

A call or send whose value is never used, alone as a statement, is a **load warning** whatever
it returns, with a hint suited to its type — `check it, as in r := git.fetch(…) then if !r.ok
{ fail(r.error) }, or drop it with _ = git.fetch(…)`. A call that returns nothing never warns.
An expression statement that is not a call or a send, such as `x + 1`, is an error.

`fs.read_file`, `git.is_merged` and the `strconv` parses hand their failure back as a second
value, the package's error: `text, err := fs.read_file(p)` uses it, so the run carries on
with the reason in `err.message`, and `n, _ := strconv.parse_int(s)` ignores it. None has a
one-value form: `fs.read_file` always returns two values, so destructure it, or drop the
error with `_`. Where one value is expected, as in `builder <- fs.read_file(p)`,
`if !git.is_merged(c, into=b)` or `x := strconv.parse_int(s)`, it is a load error whose hint
writes the destructuring, `text, err := fs.read_file(…)`, `merged, err := git.is_merged(…)`
or `n, err := strconv.parse_int(…)`.

What fails the run: a `$` line on its own whose command fails or times out, `fail(…)`, a proc
whose body failed (a proc's failure propagates to its caller and cannot be caught), an index
out of range, adding to a missing map key (`m[k] += v`), a division by zero, and an overflow (a
float that would be infinite too). A timed-out call is a failed result like any other.

<!-- validate: steps -->
```conf
r := sh("./migrate.sh --dry-run", timeout=5m)
if !r.ok {
  fail("dry run exited #{r.code}: #{r.error}")
}
if r.stdout != "" {
  $ ./migrate.sh
}
```

### `$` lines

A line starting with `$` runs the rest of the line with `/bin/sh -c`. It is the everyday
way to run a command.

- **A statement, or a value.** On its own line a `$` command yields nothing, and a non-zero
  exit fails the run — the one statement that does, where a bare `sh(…)` does not. It stops
  at `sh`'s default timeout, 10m, and that fails the run too, as `command failed: <cmd>
  (timed out after 10m)`. As the
  whole right side of `:=`, `=` (`_ =` included) or `return`, its value is the
  `core.Process_Result` that `sh` returns: stdout and stderr are captured, the output still
  reaches the run log, and its failure does not fail the run, as no call's does.
  Anywhere else — a condition, an argument, after `+=` — a `$` is a load error.
- **The raw rest of the line.** Everything after `$ ` goes to the shell as written, with
  no quoting and no escapes; `//`, `/*`, `;` and `}` there are the shell's. So a `$` command
  always ends its line: `on_run(run: core.Run, request: webhook.Request) { $ make }` on one line is an error.
- **Quoted interpolation.** `#{x}` on a `$` line inserts the value **shell-quoted**, as
  exactly one argument, so `touch #{path}` is safe for any `path`, spaces and `;`
  included. Shell syntax you do want — globs, pipes, `$VAR` — goes in the literal text.
- **Continuation.** A `$` line ending in `\` continues on the next, and the `\` and the
  newline reach the shell unchanged. It is still one command in one shell: a `cd dir` holds
  for the continued lines, not for the next `$` line.
- **`sh` for the rest**: timeouts, `detached`, conditions, and a per-call `cwd` or `env`.
  `sh` is a plain function and does **not** quote a string: `sh("touch #{path}")` inserts
  `path` as shell syntax. A command built from data takes a list instead,
  `sh([ "touch", path ])`, each item exactly one argument with nothing in it read as shell
  syntax, and every option works with it. A `$` command that needs longer than 10m becomes
  `sh("…", timeout=1h)`, or the list form when it has `#{}`, which keeps its quoting.

<!-- validate: steps -->
```conf
$ git fetch origin master
$ git reset --hard
$ touch #{run.scratch_dir}/started "$AFKD_SCRATCH_DIR/also started"
$ cd web && \
    pnpm install --frozen-lockfile && \
    pnpm build
```

<!-- validate: steps -->
```conf
status := $ git status --porcelain
if status.stdout != "" {
  fail("dirty tree:\n#{status.stdout}")
}
_ = $ docker stop web
```

### `parallel`

`parallel { … }` runs each direct statement as a branch, a bare block as one branch;
`parallel for …` runs each iteration as one. `parallel(max=N)` starts at most `N` at once,
in written or iteration order. The statement completes when every branch has. A branch fails
only when something in it fails the run — a `$` line, `fail(…)`, a failed proc — not on a
call's failed result it drops; the first failing branch cancels the rest (a running command
gets SIGTERM, then SIGKILL after 10s; an agent is stopped) and fails the run. A branch reads the outer locals as they were when
it started and may not assign them; `return` and `break` inside a branch are errors.

<!-- validate: steps -->
```conf
parallel {
  $ cargo clippy -- -D warnings
  {
    $ pnpm install
    $ pnpm build
  }
}

parallel(max=2) for check in [ "cargo test -p afkd-lang", "cargo test -p afkd-app" ] {
  r := sh(check, timeout=15m)
  if !r.ok { fail("#{check}: #{r.error}") }
}
```

### `with` and withables

`with scope { … }` runs its block inside a scope: setup before, teardown after, always —
whether the block ends normally, by `return`, `break` or `fail`, by a run failure, a
timeout or a stop. `with` takes exactly one `core.Scope` value, and a scope value is valid
nowhere else. Scopes nest: sandboxes meet (an inner one only tightens), env overlays stack
with the inner value winning, and the current directory moves into a worktree. Every proc
called and every agent sent to inside runs in the scope.

| Withable              | Setup                                                        | Teardown                       |
|-----------------------|--------------------------------------------------------------|--------------------------------|
| `sandbox(s)`          | confine every step inside                                    | none                           |
| `git.worktree(rev)`   | cut a throwaway worktree from `rev`, move the current directory in | remove it and its branch |
| `env.vars(vars)`      | overlay variables for child processes                        | remove the overlay             |
| a plugin's withable   | declared in its manifest                                     | the plugin's                   |

A service whose every slot is wrapped whole in the same `with sandbox(…)` or
`with env.vars(…)` is an error: that is what the service's own `sandbox` and `env`
settings are for. Wrapping some slots is how a scope covers part of a service.

<!-- validate: steps -->
```conf
fetched := git.fetch("origin", "main")
if !fetched.ok { fail("git fetch: #{fetched.error}") }
with git.worktree("origin/main") {
  with sandbox(repo_only) {
    with env.vars({ DEPLOY_ENV: "staging", RUST_LOG: "info" }) {
      r := sh("./deploy.sh", timeout=15m)
      if !r.ok { fail("deploy: #{r.error}") }
    }
  }
}
```

---

## Procs

A **proc** is a named, typed, reusable sequence of statements, called like a function from
any slot or proc. Its parameters are `name: T`, `name := default` or
`name: T = default`; positional ones come first, those with defaults after those without,
and a `~` before a name makes it **named-only** — callers write `name=value`, and the `~`
appears only in the declaration. A proc that returns a value declares `-> T`, and every
path through it ends in `return` or `fail`; a proc without `-> T` returns nothing and can
only be called as a statement. A parameter is an ordinary local, so a proc may reassign
its own copy.

<!-- validate: decl -->
```conf
PROMPTS :: "docs/agents"

Verdict :: enum { blocked, approved, rejected }

// A prompt file's text; a missing or unreadable one fails the run.
prompt :: proc(name: string) -> string {
  text, err := fs.read_file("#{PROMPTS}/#{name}")
  if err != nil { fail("cannot read #{err.path}: #{err.message}") }
  return text
}

gate :: proc(run: core.Run, phase: string, build: string, critique: string) -> Verdict {
  for _ in 0..<3 {
    built := builder <- prompt(build)
    if !built.ok { fail("builder: #{built.error}") }
    if fs.is_file("#{run.scratch_dir}/#{phase}.blocked") { return .blocked }
    critiqued := critic <- prompt(critique)
    if !critiqued.ok { fail("critic: #{critiqued.error}") }
    if fs.is_file("#{run.scratch_dir}/#{phase}.ok") { return .approved }
  }
  return .rejected
}

retry :: proc(cmd: string, tries := 3, ~pause := 5s) -> bool {
  for _ in 0..<tries {
    if sh(cmd).ok { return true }
    time.sleep(pause)
  }
  return false
}

ship :: proc(run: core.Run) {
  verdict := gate(run, "plan", "20-plan-build.md", "21-plan-critique.md")
  if verdict == .blocked {
    fail("blocked - see the card")
  } else if verdict == .rejected {
    fail("not approved within three tries")
  }
  if !retry("cargo test", 5, pause=1s) {
    fail("tests stayed red")
  }
}
```

- Arguments bind positionally, in order, and a named-only parameter is always passed by
  name: `sh("x", timeout=5m)` is the one spelling. A positional argument after a named
  one, an unknown name, a missing required parameter and a type mismatch are errors.
- A call is an expression, `pkg.proc(…)` from another package.
- A proc is also a value of its signature's type, `proc(dir: string) -> bool`, which goes
  wherever a type goes: pass it, return it, keep it in a local, a struct field, a list or
  a map, and call it as `step(dir)`. Only the parameter types count, and arguments through
  a value are positional. A proc with a named-only parameter is not a value, nor are `sh`,
  std functions, plugin actions and slots; proc values never compare or interpolate, and
  a `proc(…)?` is checked against `nil` before it is called.
- Recursion, direct or through other procs, is an error — the call graph is acyclic,
  which keeps every run bounded.
- A proc has no context of its own. It runs in whatever its caller set up: the service's
  `work_dir`, `env` and `sandbox`, plus any enclosing `with`.
- A proc sees no run unless it is passed one: a proc that reads run data takes an
  `core.Run`, and calling one from `on_start()` or `on_stop()`, which have no run, is an
  error.
- Every proc call is a node in the run tree, named `package.proc`, with its duration and
  outcome.

**`self`** is the service whose slot is running, a `core.Service`, and `self.name` its
qualified identity. It is lexical — valid only inside a service's own slots — so a proc
that needs the service takes it as a parameter; `self` in a proc, a constant or a setting
is an error.

---

## Agents

An **agent** is a named, pre-tuned worker with a deadline. Its kind is fixed in the header
and every setting sits flat in its block. Code sends it a prompt with `<-`.

<!-- validate: decl -->
```conf
builder :: agent(claude) {
  timeout         4h
  model           "opus"
  effort          high
  permission_mode bypass_permissions
  skills          "code/review"
  tools           "Bash", "Edit", "Read", "Write"
}

reviewer :: agent(codex) {
  timeout 20m
  model   "gpt-5.1-codex"
  effort  high
}
```

Three keys are afkd's and every kind has them; the rest belong to the kind:

| Key               | Kinds          | Type                                                  | Default                 |
|-------------------|----------------|-------------------------------------------------------|-------------------------|
| `timeout`         | all            | `duration`                                            | `1h`                    |
| `skills`          | all            | `list[string]`, resolved as [Skills](#skills) says    | `[ ]`                   |
| `session`         | all            | `none`, `per_claim` or `shared` ([Sessions](#sessions)) | `none`                |
| `model`           | claude, codex  | `string`, forwarded verbatim                          | the vendor's            |
| `effort`          | claude         | `low`, `medium`, `high`, `xhigh`, `max`               | the vendor's            |
| `effort`          | codex          | `minimal`, `low`, `medium`, `high`, `xhigh`           | the vendor's            |
| `permission_mode` | claude         | `accept_edits`, `auto`, `bypass_permissions`, `dont_ask`, `manual`, `plan` | none emitted |
| `tools`           | claude         | `list[string]`: the tool universe the agent loads     | none emitted            |
| `allow`           | claude         | `list[string]`: permission rules that enable a tool   | none emitted            |
| `deny`            | claude         | `list[string]`: permission rules that block a tool    | none emitted            |

A key not valid for the agent's kind is an error with a did-you-mean. `claude` and `codex`
are compiled in, each imported from its vendor package, `import "vendor:claude"` and
`import "vendor:codex"`; a plugin providing a worker kind makes it available in the files
that import it, as `agent(leaf)` for the plugin's main kind or `agent(leaf.kind)` for
another, with the keys its manifest declares beside afkd's three.

### `agent(claude)`

`claude` runs the Claude Code CLI. `permission_mode` is written in snake case, and afkd
passes claude its own spelling. `model` is free text — an unrecognized model earns a
warning and is forwarded verbatim, so a brand-new model works before afkd learns its name.

`tools`, `allow` and `deny` carry Claude permission rules such as `"Bash(git *)"`; afkd
forwards them verbatim and never parses the rule grammar, and a deny wins over an allow.
They **scope** what a tool may do; they are **not** the security boundary. OS confinement
([Sandboxes](#sandboxes)) is the boundary, and `bypass_permissions` widens nothing about a
sandbox: permissions shape what the agent intends, the sandbox bounds what it can reach.

**Unset means afkd emits nothing, and that is deliberate.** With none of the three keys and
no `permission_mode`, afkd passes no permission flag at all, so the vendor CLI's own
default stands. afkd states no floor of its own and will not invent one: a rule afkd
authored would look like a boundary while not being one. The agent's authority is yours to
set, and the sandbox is what holds against it
([ADR-0081](adr/0081-untrusted-work-item-text.md) §3).

afkd starts claude with its **background tasks off** and its Bash command ceiling at **one
hour**, set in the child's environment rather than as flags. A headless run cannot be woken
once it writes its final result, and claude kills whatever it left running in the
background at that moment, so a run that backgrounds its build and ends its turn would
otherwise read as finished with the work undone. A service `env` naming
`CLAUDE_CODE_DISABLE_BACKGROUND_TASKS` or `BASH_MAX_TIMEOUT_MS` overrides afkd's value.
Whatever the setting, a send that still ends with background work pending fails.

<!-- validate: decl -->
```conf
GIT_WRITES :: [ "Bash(git commit *)", "Bash(git push *)", "Bash(git reset *)" ]

critic :: agent(claude) {
  model           "opus"
  effort          high
  permission_mode dont_ask
  allow           "Bash(cargo test *)", "Read"
  deny            [ "Edit", "Write" ] + GIT_WRITES
}
```

### `agent(codex)`

`codex` runs OpenAI's `codex` CLI non-interactively (`codex exec`). Its `effort` levels are
codex's own — `minimal` is legal, `max` is not — and it has no tool-permission keys at all:
codex has no per-tool rule grammar, so `tools`, `allow`, `deny` and `permission_mode` are
unknown settings on it. Codex's own sandbox and approval switches are not exposed either:
afkd fixes them open and lets OS confinement be the single boundary.

Skills reach a codex agent through a per-run config home: afkd stages the agent's resolved
skills under the run's scratch and points `CODEX_HOME` at that directory. So the
operator's own `~/.codex` configuration deliberately does **not** apply to afkd's agents,
and authentication has to reach the new home — an `OPENAI_API_KEY` (or `CODEX_API_KEY`) in
the daemon's environment is inherited and needs nothing further, while a saved CLI login is
symlinked in. The symlink puts a credential inside a directory the agent can read, so
prefer the environment key for a confined service. A service `env` naming `CODEX_HOME`
overrides afkd's choice.

### Sends and replies

`agent <- prompt` runs the agent once with the prompt, a `string`, and binds loosest of all,
so the right side is a whole expression. `fs.read_file(path)` reads a prompt file at run time,
handing back its text and an error; checking the error and calling `fail` stops the run on a
missing file.
A send never fails the run by itself: a failed or timed-out agent is a reply whose `.ok` is
`false`, so check it, `if !reply.ok { fail(reply.error) }`, or drop it with `_ =`. There are
no call-site overrides — a
different timeout or model for one send means declaring a second agent.

<!-- validate: steps -->
```conf
built := coder <- "Implement task.md in $AFKD_SCRATCH_DIR; try #{run.id}."
if !built.ok { fail("coder: #{built.error}") }
prompt, err := fs.read_file("docs/agents/40-commit.md")
if err != nil { fail("cannot read #{err.path}: #{err.message}") }
_ = builder <- prompt // a failed reply ignored on purpose
reply := critic <- `
  Is this diff safe to ship? Answer yes or no, then one line why.
  Quote nothing longer than a line — 引用は一行まで.
  `
if reply.ok && reply.text == "yes" {
  $ git push origin HEAD
}
```

The value is the kind's reply type:

| Field      | Kinds          | Type       | Meaning                                         |
|------------|----------------|------------|-------------------------------------------------|
| `ok`       | all            | `bool`     | finished without an error or a timeout          |
| `text`     | all            | `string`   | the agent's final message                       |
| `duration` | all            | `duration` | the wall time of the send                       |
| `error`    | all            | `string`   | why it failed; empty when it did not            |
| `cost`     | claude         | `float`    | the US dollars claude reported; `0.0` if none   |
| `turns`    | claude, codex  | `int`      | the agent's turns                               |
| `session`  | claude, codex  | `string`   | the conversation id, empty on a cold start      |

A send returns its agent's kind's reply: `claude.Reply` to a claude agent, `codex.Reply`
to a codex one, and a plugin worker kind's own `<leaf>.Reply`. The type is known at load,
and reading a field it does not have is an error. A parameter that takes an agent names
its kind, so a send through it has that kind's reply, and passing an agent of another kind
is an error naming both; there is no type for any agent:

<!-- validate: decl -->
```conf
ask :: proc(a: claude.Agent, prompt: string) -> string {
  reply: claude.Reply = a <- prompt
  return "#{reply.text} (#{reply.cost})"
}
```

### Sessions

`session none`, the default, makes every send a cold start. `session per_claim` gives each
claimed card, issue or merge request its own conversation, resumed whenever that item comes
back — valid only under a claim-bearing trigger, so an agent with it used by a service
whose trigger claims nothing is an error. `session shared` keeps one conversation for this
agent in this service. Conversations are always scoped by service and agent. A claude
session is scoped to its working directory too, so a service that sends from a fresh
`git.worktree` every run resumes within a run, never across runs.

Underneath, claude is told an id afkd derives, while codex mints its own, so afkd remembers
each codex conversation id in `~/.local/state/afkd/codex-sessions.json`. A conversation the
CLI has since pruned is not a fault: that send starts cold and the new id replaces it.

The setting governs every plain send. Code that picks which sends share a conversation
opens one as a value, with the proc of the agent kind's package:

<!-- validate: decl -->
```conf
plan_and_build :: proc(coder: claude.Agent, key: string) {
  chat := claude.session_open(coder)        // a new conversation, for this run
  planned := chat <- "read task.md and plan the change"
  if !planned.ok { fail(planned.error) }
  built := chat <- "now implement the plan" // the same conversation
  if !built.ok { fail(built.error) }
  review(chat)

  notes := claude.session_open(coder, key) // resumed across runs under this key
  _ = notes <- "record what changed — 変更点"
}

review :: proc(chat: claude.Session) {
  r := chat <- "list the risks in what you just wrote"
  if !r.ok { fail(r.error) }
}
```

`claude.session_open(agent, key)` resumes the conversation kept under `key` for this
service and agent, or starts it: the same key space as the setting, so a key of `shared`
is the conversation `session shared` keeps, and an empty key fails the run. Its signature is
`claude.session_open(agent: claude.Agent, key: string? = nil) -> claude.Session`: without a
key, or with `nil`, the conversation is the run's own. A send on a session is a send to its agent — same
reply type, timeout and failure rules — that continues the conversation, whatever the
agent's setting. A `claude.Session` (or `codex.Session`) is a handle: copies are one
conversation, it can be passed, returned and stored, `==` is true for the same agent and
key, and it does not interpolate. Sends on one conversation take turns, so two `parallel`
branches may share a session. No plugin worker kind has sessions yet, so
`acme.session_open(…)` is a load error.

---

## Sandboxes

A **sandbox** is a named OS confinement policy, enforced by the platform backend —
Bubblewrap (`bwrap`) on Linux.

| Key          | Type                                   | Default                      |
|--------------|----------------------------------------|------------------------------|
| `network`    | `none`, `loopback` or `host`           | `none`                       |
| `read_only`  | `list[string]` of absolute paths       | nothing bound read-only      |
| `read_write` | `list[string]` of absolute paths       | nothing bound read-write     |

- A sandbox setting none of the three is an error, and every path must be absolute.
- **The run's scratch directory is always bound read-write**, in every sandbox; it is
  never listed.
- A `read_write` path at or under `/dev` is bound so the node still works as a **device**
  (`bwrap`'s `--dev-bind`), which is what lets a confined step open a GPU node; the same
  path under `read_only` is bound as a plain file. Every sandbox gets the backend's own
  minimal `/dev`, and no host device beyond it unless the policy names it.
- A service with a `sandbox` whose `work_dir` is not at or under a bound path is a
  validate warning: its commands would start somewhere that does not exist in the box.

**A sandbox confines processes, not just a filesystem.** Every confined step runs in its
own **pid namespace**, so when the step ends — normally, faulting, on its deadline or on a
forced quit — its whole process tree is torn down: nothing it backgrounded, daemonized or
`setsid`'d survives it. And while it runs it sees only its own processes: `ps` and `/proc`
list the sandbox's handful, never the host's. Pids and process groups inside a sandbox are
therefore namespace-local, and a pid recorded in one step means nothing in another.

A sandbox is applied two ways. The service setting `sandbox name` wraps every slot the
service has — `on_start`, `on_stop`, its run slots and a tracker's hooks (a plugin action a
hook calls still runs in the plugin's own process: the sandbox confines the slot's commands
and agents, not the plugin). `with sandbox(name) { … }` confines one block. Nested
sandboxes compose by **meet**: an inner scope can only tighten — the network takes the
narrower value and the paths intersect — and the confinement carries into every proc called
and every agent sent to inside.

```conf
import "core"
import "core:interval"
import "vendor:claude"

REPO :: "/path/to/repo"

// The run's scratch dir needs no entry: every sandbox binds it.
repo_only :: sandbox {
  network    none
  read_write REPO
  read_only  "/usr/", "/etc/ssl/"
}

fixer :: agent(claude) {
  model "sonnet"
}

fix_flaky :: service(interval) {
  every 2h

  work_dir REPO

  on_run(run: core.Run) {
    $ git fetch origin main
    with sandbox(repo_only) {
      reply := fixer <- "Fix the failing test; write what you changed to $AFKD_SCRATCH_DIR/fix.md."
      if !reply.ok { fail("fixer: #{reply.error}") }
    }
  }
}
```

---

## Queues

A **queue** is a named lane spanning services — the way to say "these share one expensive
thing". Declare it at the top level, and join it with the service setting of the same name:

```conf
import "core"
import "core:fswatch"
import "core:interval"

heavy :: queue

builder :: service(fswatch) {
  paths "src"

  work_dir "/path/to/repo"
  queue    heavy

  on_run(run: core.Run, changes: list[string]) {
    $ ./build.sh
  }
}

reindexer :: service(interval) {
  every 30m

  work_dir "/path/to/repo"
  queue    heavy

  on_run(run: core.Run) {
    $ ./reindex.sh
  }
}
```

`name :: queue` is a lane of **capacity** 1: at most one run holds it at a time, and it
covers **every run**. A run that comes due on a full lane **waits** and runs when a holder
finishes; nothing is ever dropped. When the shared thing takes more than one job at once — a
build host with cores to spare, an agent budget of three — say so on the declaration:

<!-- validate: decl -->
```conf
heavy :: queue { capacity 2 }
light :: queue // capacity 1
```

`capacity` is a whole number from 0 to 32. Changing it and reloading moves the live lane:
**widening** lets a waiting run straight in, and **narrowing** never cuts a running one —
the runs already in the lane run to their own end, and the lane admits nobody new until it
has drained to the new capacity.

A service joins **at most one** lane, and the name must be declared — an undeclared name is
an error with a did-you-mean, so a typo can never buy a service a private lane of one. The
name is reached like any other: bare in its own package, `shared.heavy` from another.
The lane covers the *runs*, not the brackets around them: a service's `on_start` and
`on_stop` never take it, so a service on a busy lane starts as fast as an unqueued one and a
restart (`r`) completes at once instead of sitting behind a lane-mate's build.

Three consequences to plan for:

- **A blocked run eats its own schedule.** `interval` re-anchors after the run, so its gap
  is measured from the late finish; `daily`, `hourly` and `monthly` are edge-triggered, so a
  wait spanning the next civil instant **skips** it (`catch_up` does not help: it makes up
  an instant missed while afkd was down or the host asleep, not one a queue wait ate). Do
  not put a `daily` service on a busy lane.
- **Setup and teardown are not protected.** A service's `on_start` and `on_stop` run the
  moment they come due, so they may run while a lane-mate is mid-run.
- **The lane is process-local**: an in-memory lock, so two daemons on one host share
  nothing.

### Pausing a lane

`capacity 0` is narrowing taken to its limit: the lane admits nothing, so it is **paused**.

<!-- validate: decl -->
```conf
heavy :: queue { capacity 0 }
```

Every member's run that comes due now waits, announced exactly as a wait on a full lane is —
the `▷ Queued` badge in `afkd top`, `queued (heavy)` in the daemon log. Nothing is lost and
nothing is cut: runs already holding the lane run to their own end, and putting the capacity
back to 1 or more releases the waiters at once, in priority-then-arrival order. Pausing is an
edit plus a reload, `afkd queue heavy 0` for a hold that lasts until the next reload, or
`daemon.set_capacity(heavy, 0)` from code. `afkd validate` warns naming a paused lane, so a hold
is never a silent one; the warning does not change the exit code. That is the move for the
hour the build host is down or the month the agent budget is spent: the work piles up
against the lane and goes when the lane comes back, without touching a single member.

**It does not bank a run per missed beat.** A service has a single coalescing pending run,
so it can have at most **one** run waiting on a lane: pausing six hours with an hourly
member queues one run, not six. Two consequences, both of which a pause wants: a
claim-bearing (tracker) trigger takes the lane *above* its poll, so a paused lane takes
**no claims** at all rather than claiming work it then stalls; and `on_start`/`on_stop` never
take the lane, so members still start, reload and restart normally — only their runs wait.

### Priority

By default every service on a lane is equal and the lane is granted in plain arrival order.
When a lane carries more than one kind of job, say which matters more with the service
setting `priority` — `high`, `normal` or `low`, default `normal`. `priority` without a
`queue` is an error.

```conf
import "core"
import "core:interval"
import "core:manual"

heavy :: queue

reindexer :: service(interval) {
  every 30m

  work_dir "/srv/search"
  queue    heavy
  priority low

  on_run(run: core.Run) {
    $ ./reindex.sh
  }
}

hotfix :: service(manual) {
  work_dir "/srv/app"
  queue    heavy
  priority high

  on_run(run: core.Run) {
    $ ./ship-hotfix.sh
  }
}
```

When the lane frees it goes to the waiting run with the **highest** level, ties broken by
**arrival order**:

```text
lane `heavy` is held by `builder`; three runs arrive while it is held

  arrival   service      priority
  1         reindexer    low
  2         hotfix       high
  3         docs         low

  builder finishes    ->  hotfix     (highest priority, however late it arrived)
  hotfix finishes     ->  reindexer  (both low; the earlier arrival wins)
  reindexer finishes  ->  docs
```

- **Nothing is preempted.** Priority decides who goes *next*, never who is interrupted.
- **A free lane is taken by whoever asks**, at any level.
- **Only lane-mates are compared**: a `high` on one lane means nothing on another.
- **Priority is strict, so a `low` service can wait indefinitely** behind a lane-mate that
  is always ready at a higher level — a busy board poller re-joins the line after every
  beat. There is no ageing rule that eventually lets a long wait win.

The level belongs to the member and the capacity to the lane, so no member can talk
the lane up. An `instances` copy inherits its base's lane and level. Changing a service's
lane or level marks the running service stale on reload, and the new one takes effect when
it restarts.

For a **claim-bearing** trigger the lane covers the **poll and the claim** as well as the
run. Such a trigger takes an item on the tracker's side (a comment, a list move, a member
added) before its run starts, so gating only the run would let a service claim work it then
waits minutes to start. Instead a beat that comes due on a held lane waits at its level and
touches the tracker **not at all**, and the lane is released between beats so waiters get
their turn. A stop during the wait ends the beat with nothing claimed.

While a service waits for the lane its `afkd top` row reads `▷ Queued <elapsed>` — its own
state, with a blank `Next Run` — and `afkd status` prints it as `queued` with a trailing
`[queue heavy]`; neither bills the wait as run time. A claim-bearing service that wins the
lane moves to `◎ Checking <elapsed>` (`checking` in `afkd status`) while it asks its board
for work, then to `▶ Busy` if it claimed something or back to `● Idle` if it did not. A
`Queued` service can be stopped (`x`), which abandons the wait; it cannot be run now (`t`),
since its turn is already pending. The info view (`i`) names the lane on a `Queue` row under
`Group`, reading `shared.heavy (high) · parallelism 2` — the resolved name, the level
(always shown, `normal` included) and the lane's **live** capacity, read off the
running daemon, which the dashboard still words as parallelism.

### Widening a lane from the dashboard

The capacity is also a **runtime** lever, for the 2am case where you want to let one
more through for the next hour while you watch. Every lane the board knows is listed in its
own small **queue table** one blank line under the last service row, a header row and then
one row per lane:

```text
Service       State                 Trigger

🔹 render     ▶ Busy 12s            Every 1h

Queue         Capacity           Parallelism   Held   Waiting
🧵 ops::gpu   ▮▮▯ ╎ ∙            3             2      1
🧵 ops::cpu   ▮▮ ╎ ∙∙∙∙∙         1             2      5
🧵 ops::io    ▮ ╎ ∙∙∙∙∙∙∙∙∙      1             1      9
🧵 ops::nfs   ╎ ∙∙∙∙∙            0             0      5
🧵 bulk       ▯▯▯▯ +28           32            0      0
```

Under `Capacity`, a tall solid cell is a run **holding** the lane and a tall hollow one free
capacity; past the `╎` fence — the lane's door, drawn only when somebody is standing at it —
each round `∙` is one service **waiting**. There is one solid cell per run holding the lane, so the bar can
run past the lane's own number while a narrowed lane drains — the second row above is of
capacity 1 and holding two — and the solid run always matches the `Held` count beside it. Both
runs are fitted to the column, and a run the field cannot hold whole ends in ` +N` naming
exactly how many it could not draw (the last row). The numbers to the right are never fitted
and always exact. A **paused** lane holding nothing, or one whose number the daemon has not
sent (`?`), draws no bar but still opens the field with its door and stacks its waiters
behind it, as the fourth row does; the field is blank only when there is no bar **and**
nobody waiting.

The table is laid out on its own: its `Capacity` column takes whatever the terminal's width
leaves past the other four, a lane name sizes only its first column, and nothing in it moves
a cell of the service list above. The section ignores the `/` filter and the busy lens, so a
lane stays reachable when its services are hidden, and a board with no lane draws none.

Put the cursor on a lane row and press `l` to widen it by one, `h` to narrow it (the arrow
keys work too); from a **service** row on the lane, `+` and `-` do the same. All four are
bounded by 32 above and 0 below, which pauses the lane, and rebindable — the lane row's under
`keys { queues { … } }`, the service row's under `keys { overview { … } }`. A press at a
bound changes nothing and flashes the number the lane already has.

The change takes effect at once — widening admits a waiting run immediately, and narrowing
never stops a running one — and lives **only in the daemon's memory**: nothing is written to
the config, to `status.json` or to any state file, and a restart or **any** reload puts the
declared number back and tells every attached dashboard. The number is the lane's, not the
card's, so every card on it reads the same on every attached dashboard. `afkd queue` is the
scripted twin, and `daemon.set_capacity(lane, n)` / `daemon.reset_capacity(lane)` the in-code one
(see [Standard library](#standard-library)).

---

## Services

A **service** is the unit of supervision: one trigger, named in its header, and up to three
code slots. Its trigger's settings and its own sit in one flat block — by convention the
trigger's first, a blank line, the service's, then the slots.

```conf
import "core"
import "core:daily"
import "core:env"
import "core:fs"

REPO :: "/home/user/Projects/widgets"

repo_jail :: sandbox {
  network    loopback
  read_write REPO
  read_only  "/usr/", "/etc/ssl/", "/etc/resolv.conf"
}

heavy :: queue { capacity 2 }

Target :: enum { staging, production }

ship :: proc(target: Target) {
  with env.vars({ DEPLOY_ENV: "#{target}" }) {
    r := sh("./deploy.sh", timeout=15m)
    if !r.ok { fail("deploy #{target}: #{r.error}") }
  }
}

nightly :: service(daily) {
  at       "02:30"
  days     mon, tue, wed, thu, fri
  timezone "Europe/Oslo"

  work_dir    REPO
  sandbox     repo_jail
  queue       heavy
  autostart   false
  keep_runs   on_fail
  description "Ships the widgets to production every weekday night"
  env         { LOG_LEVEL: "info", RUST_BACKTRACE: "1" }

  on_start() { fs.make_dir("cache/tmp", parents=true) }

  on_run(run: core.Run) { ship(.production) }

  on_stop() { fs.remove_dir("cache/tmp", recursive=true, force=true) }
}
```

These keys belong to every service, whatever its trigger; no trigger kind, compiled in or a
plugin's, may declare one:

| Key            | Type                                   | Default                  | Notes |
|----------------|----------------------------------------|--------------------------|-------|
| `on_run`       | slot                                   | required                 | once per run, passed what the kind passes |
| `on_start`     | slot                                   | empty                    | once when the service starts; no parameters |
| `on_stop`      | slot                                   | empty                    | once when it stops, always; no parameters |
| `work_dir`     | `string`, absolute                     | afkd's working directory | a relative one is an error, even `"."` |
| `sandbox`      | a sandbox's name                       | unconfined               | wraps every slot, hooks included ([Sandboxes](#sandboxes)) |
| `queue`        | a lane's name                          | no lane                  | [Queues](#queues) |
| `priority`     | `low`, `normal` or `high`              | `normal`                 | requires `queue` |
| `env`          | `map[string]`                          | empty                    | variable names `[A-Za-z_][A-Za-z0-9_]*`; reaches the commands and agents of every slot |
| `autostart`    | `bool`                                 | `true`                   | `false` keeps the service stopped at boot |
| `keep_runs`    | `always` or `on_fail`                  | `always`                 | where a run's directory lives ([below](#keep_runs)) |
| `stop_on_fail` | `bool`                                 | `false`                  | stop the service after its first faulted run |
| `instances`    | `int` 1 to 10, or `auto`               | `1`                      | copies of the service ([below](#instances)) |
| `icon`         | `string`                               | 🔹                       | at most 8 display cells |
| `description`  | `string`                               | none                     | 1 to 200 characters, no control characters |

Every other key belongs to the trigger kind in the header ([Triggers](#triggers)), and an
unknown key is an error with a did-you-mean over both sets. A service must name a kind and
must have `on_run`.

`autostart false` boots the service stopped: it exists, its trigger is not armed, and it
waits for `s`. It is boot-only — a service a reload adds is stopped regardless, and is
started with `s`.

`stop_on_fail true` stops the service on its **first** faulted run: that run finishes,
`on_stop` runs, and the service stops exactly as `daemon.stop(self)` would stop it — start
it again with `s`. It covers runs only: a faulted `on_start` already stops the service, and
a faulted `on_stop` is logged and ignored.

`icon` sets the service's `afkd top` icon, rendered `<icon> <name>`. Omitted, it is 🔹,
which shows as 🔸 while the service has had a failed run or crashed since it started, and
as ◾ while it is stopped; a custom icon is left alone. It is any string, measured with
`unicode-width`, and a value with a control character, measuring zero cells or wider than 8
is an error. A **VS16** glyph (`⚙️`) is pinned to its measured width; a terminal that
ignores VS16 paints one cell where afkd reserved two, and ink can linger in the second.

`description` says what the service is **for**, in one sentence. It is shown as the
full-width `About` band at the top of the service's info page in `afkd top` (`i` from the
list), wrapped to at most two rows. Like `icon` it is cosmetic: editing either and reloading
repaints the card with no restart asked for.

### Lifecycle

- `on_start()` runs once when the service starts (at boot, on `s`, on a restart). If it
  faults, no run happens and `on_stop()` still runs.
- `on_run(…)` runs once per run. Runs of one service never overlap: an event that arrives
  during a run coalesces into one pending run.
- `on_stop()` runs once when the service stops: after a clean stop, a faulted run or a
  faulted `on_start`. It does not run after each run, and it has to tolerate an `on_start`
  that never finished. A daemon quit stops the services in bands by their typical run time,
  slowest first, waiting for each band before the next, so a service in a later band keeps
  running until its band is reached; a service that keeps a detached process alive stops
  last, so a process `on_start` launched stays up until every other service has stopped.
- A bare `return` ends a slot early with success; `fail` ends it with a fault.

**A foreground command that never returns holds the graceful drain until its timeout**
(10m unless its `sh` call writes another), since afkd waits for the current step before
stopping. A long-running process starts in `on_start()` with
`sh(cmd, detached=true)`, which returns once the process is spawned, and is killed in
`on_stop()`. A detached command narrates one `[ BG ]` line and no completion — you read "did
it launch?", never "did it finish?" — has no timeout, and `detached=true` beside a `timeout`
is an error.

<!-- validate: decl -->
```conf
vite :: service(interval) {
  every 5m

  work_dir  "/srv/app"
  autostart false

  on_start() {
    server := sh("echo $$ > .vite.pid; exec vite --port 5173", detached=true)
    if !server.ok { fail("vite did not launch: #{server.error}") }
    time.sleep(2s)
  }

  on_run(run: core.Run) {
    if !sh("curl -fsS http://localhost:5173/", timeout=10s).ok {
      fail("vite stopped answering")
    }
  }

  on_stop() {
    $ kill -- -$(cat .vite.pid)
    _ = fs.remove_file(".vite.pid", force=true) // best effort: vite is gone
  }
}
```

`$$` is the `sh -c` leader's pid and afkd puts every child in its own process group, so that
pid **is** the group id; `exec vite …` replaces the shell in place, keeping both.
`kill -- -<pgid>` — a negative pid — signals the whole group. This is an **unsandboxed** pattern:
under a sandbox each step gets its own pid namespace, so the recorded pid means nothing to
the `on_stop` step that reads it back — but the teardown is not needed there either, since a
sandboxed detached child dies with its own step's sandbox.

### `keep_runs`

A run's directory — its `run.log`, `trace.jsonl` and scratch — lives under
`runs/<identity>/<run id>/`. `keep_runs on_fail` keeps only the runs worth reading:

|                  | `always` (the default)         | `on_fail`                                    |
|------------------|--------------------------------|----------------------------------------------|
| live scratch     | `runs/<identity>/<run id>/`    | `$TMPDIR/afkd/runs/<identity>/<run id>/`     |
| after a success  | kept                           | deleted                                      |
| after a fault or a park | kept                    | **moved** to `runs/<identity>/<run id>/`     |

So a high-frequency probe stops flooding the runs tree — `runs/<identity>/` is never even
created for it, and with `$TMPDIR` on a ramdisk its scratch rides RAM — while a failure is
still promoted onto disk where you look for it, transcripts included and symlinks kept as
symlinks. On a tracker trigger each attempt is its own run, so an item that fails once and
then succeeds keeps the failed attempt and drops the clean one.

### `instances`

`instances N`, with N from 2 to 10, creates `N` independent copies named `develop.0` to
`develop.<N-1>` — on disk `selfdev.develop.0` and so on — each with `AFKD_INSTANCE` (its
index) and `AFKD_INSTANCE_COUNT` in its environment. With `instances 1`, the default, the
service keeps its plain name, so raising a count from 1 to 2 renames it to `develop.0`.

`instances auto` runs an **elastic pool** of up to 10 copies, named `.N` from the start.
`develop.0` always exists and is never retired; afkd starts the next copy at the lowest free
index the moment no copy is idle, and stops and drops a copy that has been idle for **10
minutes** while another copy is idle, so a retired copy's index is reused and its history
spans several lifetimes. Stopping the base stops the pool: it starts nothing more, and every
copy retires on its own 10-minute clock. `auto` injects `AFKD_INSTANCE` only — a shard by
`AFKD_INSTANCE_COUNT` cannot be sound over a pool that resizes.

A pool only adds **capacity** behind a claim-bearing trigger, where an extra copy claims the
next item; on a clock, watch or webhook trigger each copy runs its own schedule, which is a
validate warning, as is `auto` on a lane of capacity 1 (the lane serializes the copies). A copy
waiting at a lane's door is never counted as capacity, so on a lane of capacity `N` a pool
settles at `N` running copies plus one waiting, and on a paused lane it grows nothing at all.

The plain name addresses every copy — `daemon.stop(develop)` stops them all, and
`afkd restart develop` restarts them all — while `develop.1` addresses one, and
`develop[i]` a computed one. The names `develop.0` to `develop.9` are reserved whenever
`instances` is `auto` or above 1.

### Slots and payloads

A service's slots have two owners. The base service owns `on_start()` and `on_stop()`,
identical in every service and passed nothing, since they are not part of any run. The
trigger kind owns everything about runs: which run slots exist (`on_run`, and for a tracker
its hooks) and what each is passed.

| Kind                                             | Slot                    | Parameters                                          |
|--------------------------------------------------|-------------------------|-----------------------------------------------------|
| every kind                                       | `on_start`, `on_stop`   | none                                                |
| the clock kinds and `manual`                     | `on_run`                | `run: core.Run`                                     |
| `fswatch`                                        | `on_run`                | `run: core.Run, changes: list[string]`              |
| `webhook`                                        | `on_run`                | `run: core.Run, request: webhook.Request`      |
| a tracker plugin                                 | `on_run`                | `run: core.Run, card: trello.Card` (the plugin's handle) |
| a tracker plugin                                 | `on_done`, `on_park`, `on_fail` | the same, then `outcome: core.Outcome`      |
| a tracker plugin                                 | `on_claim`              | `card: trello.Card` (no run: none exists yet)      |

- Every slot is written with parentheses — `on_start() { … }`, `on_run(run: core.Run) { … }` — and a
  slot without them is an error.
- A slot writes its whole signature, like a proc: every parameter the kind passes, in the
  kind's order, each with exactly the kind's type — `on_run(run: core.Run, card: trello.Card)`.
  Names are free, and a parameter the slot does not read is simply unused. A missing type,
  a missing or extra parameter, or another type is an error whose hint writes the signature
  to copy: `write on_run(run: core.Run, changes: list[string])`.
- Every run slot is passed the run first, a `core.Run`: `run.id` is the run's directory
  name under `runs/<identity>/` — what `afkd runs` lists — and `run.scratch_dir` its
  scratch directory. There is no ambient run: code that needs run data takes it from this
  parameter, and a proc that needs it is passed it.
- Slots return no value, are never called directly, and no proc is assigned to one.

Commands also find the scratch directory in `$AFKD_SCRATCH_DIR`, and a copy its index in
`$AFKD_INSTANCE` and `$AFKD_INSTANCE_COUNT`. Those are **environment** variables, expanded by
the shell or read by the agent, never by afkd: write `run.scratch_dir` in code and
`$AFKD_SCRATCH_DIR` in a command or a prompt.

<!-- validate: decl -->
```conf
design :: service(manual) {
  work_dir "/path/to/repo"

  on_run(run: core.Run) {
    reply := architect <- "Write your design to $AFKD_SCRATCH_DIR/design.md, in English or 日本語."
    if !reply.ok { fail("architect: #{reply.error}") }
    if !fs.is_file("#{run.scratch_dir}/design.md") {
      fail("the architect wrote no design in run #{run.id}")
    }
    $ cp #{run.scratch_dir}/design.md docs/
  }
}
```

### `env`

A service's `env` map reaches the commands and agents of every one of its slots, hooks
included. The environment a child sees is built in layers, later ones winning: the daemon's
own environment, the service's `env`, every enclosing `env.vars(…)` overlay innermost last,
then afkd's own `AFKD_SCRATCH_DIR`, `AFKD_INSTANCE` and `AFKD_INSTANCE_COUNT`. `env.get(…)` in
the language only ever reads the first layer.

<!-- validate: decl -->
```conf
deploy :: service(interval) {
  every 30m

  work_dir "/path/to/repo"
  env      { DEPLOY_ENV: "staging" }

  on_run(run: core.Run) {
    $ ./deploy.sh --check
    with env.vars({ DEPLOY_ENV: "production" }) {
      $ ./deploy.sh
    }
  }
}
```

---

## Triggers

The trigger kind is the argument of `service(…)`, and its settings sit flat in the service
block. Seven kinds are compiled in, each imported from its own std package: `interval`
from `import "core:interval"`, `hourly` from `import "core:hourly"`, `daily` from
`import "core:daily"`, `monthly` from `import "core:monthly"`, `manual` from
`import "core:manual"`, `fswatch` from `import "core:fswatch"` and `webhook` from
`import "core:webhook"`
([Std imports](#std-imports)). Issue trackers are **plugins** you install
([Issue trackers](#issue-trackers)). Each compiled-in kind and the gallery lesson to copy
from:

| Trigger    | Runs when…                                    | Copy from |
|------------|-----------------------------------------------|-----------|
| `interval` | a fixed period elapses (`every 1h`)           | [`02-interval-job`](../examples/gallery/02-interval-job/) |
| `hourly`   | a chosen minute of each hour arrives          | [`04-hourly-window`](../examples/gallery/04-hourly-window/) |
| `daily`    | a wall-clock time each day arrives            | [`03-daily-schedule`](../examples/gallery/03-daily-schedule/) |
| `monthly`  | a day of the month and a time arrive          | [`19-monthly-report`](../examples/gallery/19-monthly-report/) |
| `fswatch`  | watched paths change (debounced)              | [`05-watch-rebuild`](../examples/gallery/05-watch-rebuild/) |
| `webhook`  | an inbound HTTP request rings the doorbell    | [`21-webhook-doorbell`](../examples/gallery/21-webhook-doorbell/) |
| `manual`   | you ask for a run (on demand only)            | [`22-on-demand`](../examples/gallery/22-on-demand/) |

A kind nothing provides is an error with a did-you-mean. A setting that took one or more
values is a `list`, written as its items with commas between them: `at "09:00", "17:30"`.
One item needs nothing more (`at "09:00"`), a line ending in `,` carries the list onto the
next, and only the empty list keeps brackets: `[ ]`. Runs never overlap, and the
`r`-restart, stop and reload behaviour below holds for every kind.

### Durations and jitter

On the repeating waits — `interval`'s `every` and a tracker's `poll_interval` — a range
`lo~hi` (`every 2m~3m`) picks a fresh duration in it on **each** cycle, so several copies
of a service stop running in lockstep. `lo < hi` is required; an equal or inverted range
is an error naming the key, and so is a range where the key takes one duration
(`debounce`, an agent's `timeout`).

The two waits differ in when the first one happens. `poll_interval` is the gap **between**
checks: a poller checks the moment it starts — at boot, after a reload, on a hand start, or
when an `instances auto` pool starts a copy — and only then falls into its cadence. `every`
is the gap **before** every run, the first included: an `interval` service waits out its
period before it runs at all. The one exception is [`catch_up`](#catch-up).

### `interval`

Runs when a fixed duration elapses.

| Key        | Type                         | Default  | Notes |
|------------|------------------------------|----------|-------|
| `every`    | `duration` or a jitter range | required | the gap between runs |
| `catch_up` | `bool`                       | `false`  | see [Catch-up](#catch-up) |

`every` is the **gap between** runs, not a rate: the next wait begins when a run finishes,
so runs never overlap. The **first run is after one full period**, not at startup — running
at startup is `on_start()`'s job. A run asked for by hand counts: the `t` key, `afkd run` or
`daemon.run(…)` starts a fresh period (a fresh jitter draw for a range) from that run, so
running an `every 24h` service by hand postpones its next run by a whole new day.

<!-- validate: decl -->
```conf
heartbeat :: service(interval) {
  every 30m~40m

  on_run(run: core.Run) {
    $ echo still alive
  }
}
```

### `hourly`

Runs at minutes past the hour, optionally within a window, on chosen weekdays.

| Key        | Type                                             | Default      |
|------------|--------------------------------------------------|--------------|
| `at`       | `list[string]` of `":MM"`                        | required     |
| `between`  | `list[string]` of exactly two `"HH:MM"`, half-open | all day    |
| `days`     | `list` of `mon` `tue` `wed` `thu` `fri` `sat` `sun` | every day |
| `timezone` | `string`, an IANA zone name                      | system local |
| `catch_up` | `bool`                                           | `false`      |

<!-- validate: decl -->
```conf
sweep :: service(hourly) {
  at       ":15", ":45"
  between  "09:00", "17:00"
  days     mon, tue, wed, thu, fri
  timezone "Europe/Lisbon"

  on_run(run: core.Run) {
    $ ./sweep.sh
  }
}
```

### `daily`

Runs at wall-clock times, on chosen weekdays.

| Key        | Type                                             | Default      |
|------------|--------------------------------------------------|--------------|
| `at`       | `list[string]` of `"HH:MM"`, 24-hour             | required     |
| `days`     | `list` of `mon` `tue` `wed` `thu` `fri` `sat` `sun` | every day |
| `timezone` | `string`, an IANA zone name                      | system local |
| `catch_up` | `bool`                                           | `false`      |

`daily`, `hourly` and `monthly` are **edge-triggered**: a target that passed unrun is
skipped, not replayed — unless `catch_up` is set. Each target runs once on its first real
occurrence, so an instant a DST shift skips or repeats runs once, and a run asked for by
hand leaves the civil target untouched.

<!-- validate: decl -->
```conf
reports :: service(daily) {
  at       "09:00", "17:30"
  days     mon, tue, wed, thu, fri
  timezone "America/Chicago"

  work_dir "/srv/reports"

  on_run(run: core.Run) {
    $ ./digest.sh
  }
}
```

### `monthly`

Runs at wall-clock times on chosen days of the month.

| Key        | Type                                  | Default      |
|------------|---------------------------------------|--------------|
| `day`      | `list` of day tokens                  | required     |
| `at`       | `list[string]` of `"HH:MM"`           | required     |
| `timezone` | `string`, an IANA zone name           | system local |
| `catch_up` | `bool`                                | `false`      |

A day token is an int `1` to `31`, `last` — the month's real last day — or
`<ordinal>_<weekday>`: the ordinal one of `first`, `second`, `third`, `fourth`, `fifth` or
`last`, the weekday one of `mon` … `sun` or the class word `weekday`, meaning any of Mon–Fri.
So `first_mon` is the first Monday of each month, `last_fri` the last Friday, and
`first_weekday` the month's first business day — the 3rd in a month that opens on a
Saturday. `weekday` belongs to `day` only; `days` in `daily` and `hourly` wants
`[ mon, tue, wed, thu, fri ]`.

`day` is a **set**: the month's days are the union of every token, de-duplicated, so
`[ 1, first_mon, first_weekday ]` in a month whose 1st is a Monday runs once. `last`,
`last_fri` and `last_weekday` are three different tokens: May 2026 ends on a Sunday, so
`last` is the 31st and `last_weekday` the 29th; June 2026 ends on a Tuesday, so `last` and
`last_weekday` are both the 30th while `last_fri` is the 26th.

A numeric day above 28 runs only in the months that have it — no clamp, no shift — and
warns at load, as does a `fifth_<weekday>` over a named day; use `last` for "the last day of
every month". The first to fourth of a weekday always occur, `last_<weekday>` always
exists, and every class ordinal up to `fifth_weekday` occurs in every month (the shortest
month holds exactly 20 business days), so none of those ever warns.

<!-- validate: decl -->
```conf
reconcile :: service(monthly) {
  day      1, 15, last, first_mon, last_weekday
  at       "18:00"
  timezone "Asia/Kolkata"

  on_run(run: core.Run) {
    $ ./reconcile.sh
  }
}
```

### `fswatch`

Runs when files change under one or more paths.

| Key        | Type                                       | Default                 |
|------------|--------------------------------------------|-------------------------|
| `paths`    | `list[string]`                             | required                |
| `events`   | `list` of `create`, `modify`, `delete`     | all three               |
| `match`    | `list[string]` of globs                    | everything, any depth   |
| `ignore`   | `list[string]` of globs                    | nothing                 |
| `debounce` | `duration` (no jitter)                     | `500ms`                 |

A burst of changes is collapsed into **one run** once the tree has been quiet for
`debounce`. A relative `paths` entry resolves against `work_dir`, an absolute one is used as
written, and a leading `~` is an error — afkd expands no tilde, so name a home path
`"#{HOME}/…"`, with `HOME :: env.get("HOME") ?? "/root"`. Depth is the glob's job (`*.md` is
top level, `**/*.md` any depth); there is no `recursive` key.

An entry may name a single file: a `match` glob beside it matches that file's own name, and
afkd watches its containing directory under the hood, so an editor's save-and-rename does not
kill the watch. An entry naming a symlink watches the link itself. The paths are checked when
the service starts, not at load, and a path that cannot be watched then **crashes** that
service with the reason on its own card rather than leaving it idle forever; fix it and
restart it with `r`.

`on_run(run: core.Run, changes: list[string])` is passed the path of every event that passed `events`, `match` and
`ignore` in the window that started the run — relative to `work_dir` when under it, else
absolute, each once, sorted. A run asked for by hand gets an empty list.

<!-- validate: decl -->
```conf
rebuild_docs :: service(fswatch) {
  paths    "docs", "README.md"
  events   create, modify
  match    "**/*.md"
  ignore   "**/node_modules/**", "*.tmp"
  debounce 500ms

  work_dir "/path/to/repo"

  on_run(run: core.Run, changes: list[string]) {
    for path in changes {
      $ ./render.sh #{path}
    }
    r := sh("make docs", timeout=10m)
    if !r.ok { fail("make docs: #{r.error}") }
  }
}
```

### `webhook`

Runs when an authenticated inbound HTTP request arrives — the way to run a service from the
outside, on demand.

| Key      | Type                                | Default            |
|----------|-------------------------------------|--------------------|
| `secret` | `string`, embedded in the URL       | required           |
| `listen` | `string`, `host:port`               | `"127.0.0.1:8787"` |

**The secret is the authentication.** A request to `POST /hook/<secret>` (a `GET` works too)
whose secret matches runs the service; the secret is compared in constant time, and anything
else is a uniform `404` with no side effect. So it must be a long, unguessable random string —
a **capability URL**: a secret shorter than 32 characters loads but warns. Choose something
like `openssl rand -hex 32`, and keep it out of the config text with `env.get(…)`.

**Exposure and TLS.** The default bind is loopback, and `listen` binds the address you name
as written, so securing exposure is the operator's job. afkd speaks plain HTTP: put a reverse
proxy in front to terminate TLS, and configure it **not to log** the request path for the
hook location, since the secret travels in the URL. afkd itself logs no secret. Services
sharing a `listen` share one server, routed by secret. An address that cannot be bound parks
the services behind it crashed with the reason, and starting one again retries the bind; a
request that is never finished is dropped after a couple of seconds.

`on_run(run: core.Run, request: webhook.Request)` is passed the request that rang, as a `webhook.Request`: its
`method`; its `path` with the secret replaced (`/hook/***`, then `?` and the query string when
one was sent), so the secret never reaches a run; its `headers` by lower-cased name, a header
sent twice joined with `", "`; and its `body`, the `Content-Length` bytes as text. A body over
64 KiB is refused with `413` before anything runs, and a chunked body arrives empty. The body
is whatever the sender wrote: treat it as untrusted text. A request arriving during a run
replaces any still waiting, and a run asked for by hand gets an empty request.

<!-- validate: decl -->
```conf
DEPLOY_HOOK :: env.get("DEPLOY_HOOK_SECRET") ?? "3f7c9a1e5b2d8046af1c6e39d75b0a24c8e1"

deploy :: service(webhook) {
  secret DEPLOY_HOOK
  listen "127.0.0.1:8787"

  work_dir "/srv/app"

  on_run(run: core.Run, request: webhook.Request) {
    if request.method != "POST" {
      return
    }
    $ ./deploy.sh
  }
}
```

### `manual`

No keys. The service starts and runs only on demand: the dashboard's run-now key (`t`),
`afkd run`, or `daemon.run(…)` from another service. That is the way to say "only when I
ask".

<!-- validate: decl -->
```conf
release :: service(manual) {
  work_dir "/path/to/repo"

  on_run(run: core.Run) {
    $ ./release.sh
  }
}
```

The run-now key is not limited to `manual` services: it runs **any** started, idle service
now. The run is always *inserted* — no scheduled run is dropped — and what happens to the
schedule after it depends on the kind: `interval` and a tracker's poll start a fresh period
from it, while `daily`, `hourly` and `monthly` keep their civil target. The footer offers
`t run now` whenever the selected service is idle.

### Catch-up

The four clock kinds — `interval`, `hourly`, `daily` and `monthly` — each take a `catch_up`
`bool` beside their schedule. It is off unless written, and off changes nothing and writes
nothing to disk for that service.

<!-- validate: decl -->
```conf
housekeeping :: service(interval) {
  every    24h
  catch_up true

  on_run(run: core.Run) { }
}
nightly_report :: service(daily) {
  at       "02:00"
  catch_up true

  on_run(run: core.Run) { }
}
sweep :: service(hourly) {
  at       ":15"
  catch_up true

  on_run(run: core.Run) { }
}
invoices :: service(monthly) {
  day      1
  at       "06:00"
  catch_up true

  on_run(run: core.Run) { }
}
```

With it **on**, afkd remembers when the service is next due and restores that on the next
start, and a running wall-clock timer separately notices an instant its host slept across:

- **One missed run is made up** — at most one, whatever the gap. A `daily` service at
  `"02:00"` on a host asleep from midnight to 08:00 runs once at 08:00, then next at 02:00
  tomorrow, whether the host was off, afkd was stopped, or the laptop was merely suspended.
  Ten missed occurrences still produce one run; a backlog is a job queue's job, not a
  timer's.
- **A restart stops resetting an `interval` countdown.** `every 24h` on a daemon restarted
  more often than daily now reaches its run, waiting out the remainder.

A made-up run is an ordinary run, and several overdue services all run at startup with
nothing spreading them out. Only afkd *not running* — or *not awake* — earns a make-up: an
instant missed while afkd was awake (a lane wait, a run overrunning it) is not made up. A
service you stopped, one afkd stopped itself (`stop_on_fail`, a faulted `on_start`), one
booted stopped by `autostart false` and a retired `instances auto` copy each forget their
record; a restart with `r` and a reload keep it, and a faulted run still counts as "it ran".
The record lives in `~/.local/state/afkd/due.json`, per home.

### Issue trackers

Trello, Gitea, GitLab and GitHub triggers are plugins: install the one you use, import it in
the file that uses it, and its kinds become trigger kinds like any other.

```text
afkd install @afkd/trello     service(trello)
afkd install @afkd/gitea      service(gitea) for issues, service(gitea.pr) for pull requests
afkd install @afkd/gitlab     service(gitlab) for issues, service(gitlab.mr) for merge requests
afkd install @afkd/github     service(github) for issues, service(github.pr) for pull requests
```

Each plugin's README — `https://github.com/afkd-sh/afkd-plugins/tree/main/@afkd/<name>#readme`
— is that tracker's reference: its settings, its hooks and actions, and a worked example. Each
also ships its tracker's write-back skill under its own install name, such as
`@afkd/trello/trello` ([Skills](#skills)).

afkd itself reads two settings from any claim-bearing kind (`poll_interval` takes a range, as
[Durations and jitter](#durations-and-jitter) says); the plugin's manifest declares the rest,
its hooks and the parameters of each:

| Key             | Type                         | Default | Notes |
|-----------------|------------------------------|---------|-------|
| `poll_interval` | `duration` or a jitter range | `30s`   | the gap between checks |
| `max_attempts`  | `int`                        | `1`     | the attempts one item gets |

A claimed item's new comments are always read back into its run, when the tracker's plugin
supports it: every 25-35 s while the run lasts, a fresh draw in that range for each read, and
once more after its last agent stops. There is no setting for it.

A tracker's hooks are code slots. Each runs its statements in order, like any slot, and each
action it calls under the name the file imported the plugin as (`trello.move_to(…)`) is one
request to the plugin, run with the plugin's API and credentials. afkd never retries a hook
action — retrying belongs to the plugin — and the claim itself stays the plugin's: taking the
lock, releasing it and `max_attempts` are not configurable. A failing `on_claim` releases the
claim and fails the run, so `on_run` does not start; a failing `on_done`, `on_park` or
`on_fail` is logged and never changes the run's outcome. `on_park` runs when a run ends
parked, waiting for a human's reply.

```conf
import "core"
import "vendor:claude"
import "@afkd/trello"

TRELLO_BOARD :: "https://trello.com/b/BOARDID/widgets"

coder :: agent(claude) {
  timeout 2h
  model   "opus"
  session per_claim
}

task :: proc(run: core.Run, card: trello.Card) {
  reply := coder <- "Implement the card in $AFKD_SCRATCH_DIR/task.md: #{card.title}."
  if !reply.ok { fail("coder: #{reply.error}") }
  $ cargo test
}

develop :: service(trello) {
  board         TRELLO_BOARD
  api_key       "REPLACE_ME"
  token         "REPLACE_ME"
  pick_from     "Up for Grabs"
  poll_interval 1m~3m
  max_attempts  2

  work_dir "/path/to/widgets"

  on_claim(card: trello.Card) {
    added := trello.add_member(card)
    if added != nil { fail("trello.add_member: #{added.message}") }
    moved := trello.move_to(card, "In Progress", at=.top)
    if moved != nil { fail("trello.move_to: #{moved.message}") }
  }

  on_run(run: core.Run, card: trello.Card) { task(run, card) }

  on_done(run: core.Run, card: trello.Card, outcome: core.Outcome) {
    moved := trello.move_to(card, "Review", at=.top)
    if moved != nil { fail("trello.move_to: #{moved.message}") }
    _ = trello.comment(card, "landed in #{outcome.duration}")
  }

  on_fail(run: core.Run, card: trello.Card, outcome: core.Outcome) {
    _ = trello.move_to(card, "Backlog", at=.bottom)
    _ = trello.comment(card, "failed: #{outcome.error}")
  }
}
```

The item a claiming kind passes is its handle. `on_done`, `on_park` and `on_fail` run in the
finished run's directory, so their `run` is that run, and they are passed its `core.Outcome`
last: `ok` (true in `on_done` and `on_park`), `duration` and `error`. `on_claim` runs before
the run exists, so it is passed only the card; calling a proc that takes a `core.Run` from it
is an error, as from `on_start`. Cost and turns belong to each agent send's reply, not to the
outcome.

A board or forge poller claims nothing while the filesystem holding its runs tree has less
than 2 GiB free: the beat passes without touching the tracker, and the service log says so
once, then again once there is room. So a disk that cannot hold a brief spends no item's
attempts. Clock, watch and webhook triggers are never held back.

**A tracker's text is untrusted input.** A compiled-in trigger carries no content — a clock
ticks, a file changes, a doorbell rings. A tracker fetches an item somebody else wrote and
writes it into the run's scratch directory as `task.md`, which a send normally hands an agent
as its prompt, so anyone who can file or comment on an item afkd polls is writing into that
prompt. afkd writes `task.md` under a header naming the item's source and marking everything
below its `---` rule as data rather than instruction. **That is legibility, not a defence**:
a model can still be talked around it, and afkd neither filters nor refuses hostile text.
What bounds the blast radius is what you scope the run with — a sandbox for OS confinement,
and the `tools`, `allow` and `deny` the agent's job needs. afkd sets no floor of its own
under either ([ADR-0081](adr/0081-untrusted-work-item-text.md)).

#### A kind can come from a plugin

The seven trigger kinds above and the two worker kinds are compiled into the binary. A kind
can also come from a **plugin** installed under the config directory's `plugins/`, one
directory per plugin, each holding a manifest:

```text
~/.config/afkd/plugins/
└── @acme/linear/
    ├── afkd-plugin.toml     the manifest: who it is, and what it provides
    └── afkd-linear          the executable the manifest names
```

The manifest declares, with types, every kind's settings (which are required, which take a
jitter range, their defaults), which settings are code slots and what each is passed, the
plugin's actions and handle types, and what the kind needs on the host. afkd reads
all of that as data, so a plugin kind's block is checked exactly as a compiled-in one is — a
misspelled setting gets the same did-you-mean, a missing required one points at the block,
an action called with the wrong handle is a load error, and `afkd doctor` probes the tools
the manifest names. afkd **reads** a manifest and never runs a plugin to ask, so
`afkd validate` and `afkd doctor` stay offline and spawn nothing. `afkd plugins` lists what is
installed ([CLI](cli.md#afkd-plugins--what-is-installed)); writing one is
[Writing an afkd plugin](plugins.md).

---

## Standard library

The prelude is unqualified and needs no import; everything else lives in a std package —
`fs`, `daemon`, `git`, `env`, `time` and `strconv` — that a file imports where it uses it,
`import "core:fs"` ([Std imports](#std-imports)). Paths are relative to the current
directory: the service's `work_dir`, or the worktree inside `with git.worktree(…)`. In the
signatures below, `~` marks a named-only parameter; an optional parameter shows its default.

### The prelude

| Signature | Notes |
|-----------|-------|
| `sh(cmd, ~timeout: duration = 10m, ~detached: bool = false, ~capture: bool = true, ~cwd: string = ".", ~env: map[string] = { }) -> core.Process_Result` | runs `cmd` with `/bin/sh` in its own process group. `cmd` is a `string`, run by `/bin/sh -c` as written, its `#{}` ordinary interpolation and **not** quoted; or a `list[string]`, a program and its arguments, each item passed as exactly one argument (`"$@"`) with nothing in it read as shell syntax, and shown in the run tree and log shell-quoted: `docker stop 'my box'`. `sh([ ])` is an error. A program that does not exist gives `ok=false`, `code=127` and the shell's `not found` in `stderr`. `timeout` defaults to 10m and there is no "no limit"; on expiry the group gets SIGTERM, then SIGKILL after 10s, and the result is `ok=false`, `code=-1`, `error` `timed out after 10m`. `detached=true` returns once spawned and has no timeout; with a `timeout` it is an error. `capture=false` streams output to the run log only and leaves `stdout`/`stderr` empty; otherwise all output is captured. `cwd` resolves against the current directory, and `env` overlays the variables in effect. |
| `sandbox(s: core.Sandbox) -> core.Scope` | the withable that confines a block ([Sandboxes](#sandboxes)) |
| `len(x) -> int` | the items in a list, entries in a map, or characters in a string |
| `delete_key(m, key: string)` | removes a key from a local map; a missing key is a no-op. A statement only. |
| `has_key(m, key: string) -> bool` | whether map `m` holds `key`, a string or an enum value |
| `contains(xs: list[T], x: T) -> bool` | whether an item of the list equals `x` by `==`; there is no `in` operator, and `!contains(xs, x)` negates it |
| `float(x: int) -> float` | the nearest double to `x`, which is `x` exactly up to 2^53 |
| `int(x: float) -> int` | drops the fraction, rounding toward zero; outside the 64-bit integer range it fails the run |
| `fail(reason: string = "failed") -> never` | ends the run with a fault carrying the reason. It never returns, so it also stands where a value is expected, as in `x ?? fail("…")`; `x := fail()` alone binds nothing and is an error |

Validate warns when an `sh` command duplicates a std function: a string with no shell
features (`$`, `*`, `?`, `|`, `&&`, `||`, `;`, `<`, `>`, backticks) that starts with a
command `git.fetch`, `git.is_merged` or an `fs` action covers —
`sh("git fetch origin master")` warns, a command with a glob does not.

### `fs`

| Signature | Notes |
|-----------|-------|
| `fs.read_file(path: string) -> (string, fs.Error?)` | reads a text file at run time; the second value is `nil`, or an `fs.Error` whose `message` is why it could not be read (`no such file`, `permission denied`, …) with the text `""`. It always returns two values: destructure it, or drop the error with `_` |
| `fs.write_file(path: string, text: string) -> fs.Error?` | writes `text` to `path`, creating the file or replacing its whole content through a temporary file renamed over it, so a reader never sees half a file and a failed write keeps the old content. A missing parent is never created: the error's `message` is `no such directory` |
| `fs.is_file(path: string) -> bool` | a regular file exists |
| `fs.is_dir(path: string) -> bool` | a directory exists |
| `fs.exists(path: string) -> bool` | anything exists at the path |
| `fs.make_dir(path: string, ~parents: bool = false) -> fs.Error?` | `parents=true` is `mkdir -p` |
| `fs.remove_file(path: string, ~force: bool = false) -> fs.Error?` | a missing file fails unless `force` |
| `fs.remove_dir(path: string, ~recursive: bool = false, ~force: bool = false) -> fs.Error?` | plain `rmdir` by default; `recursive=true` removes a tree |

The three predicates return `bool`, not an error: they cannot fail, only answer, so one alone
as a statement is the unused-value warning. `fs.write_file`, `fs.make_dir`, `fs.remove_file` and
`fs.remove_dir` return `nil` when they worked, else an `fs.Error`.

### `daemon`

`daemon` holds everything that acts on the running daemon: its services, itself, and its
lanes.

| Signature | Completes when |
|-----------|----------------|
| `daemon.start(s: core.Service, ~wait: bool? = nil, ~timeout: duration = 10m) -> daemon.Error?` | the service is started — before its `on_start()` has finished |
| `daemon.stop(s: core.Service, ~wait: bool? = nil, ~timeout: duration = 10m) -> daemon.Error?` | it is stopped: drained and `on_stop()` done |
| `daemon.restart(s: core.Service, ~wait: bool? = nil, ~timeout: duration = 10m) -> daemon.Error?` | it is started again |
| `daemon.run(s: core.Service, ~wait: bool? = nil, ~timeout: duration = 10m) -> daemon.Error?` | the run is delivered, not finished |
| `daemon.reload() -> daemon.Error?` | the reload is queued: config is re-read and reconciled in place, between runs; during a quit nothing is queued and it returns a `daemon.Error` (the daemon is shutting down) |
| `daemon.quit() -> daemon.Error?` | the daemon quits, stopping its services slowest first, and exits 0 for its process manager to relaunch it; during a quit it changes nothing |
| `daemon.set_capacity(q: core.Queue, capacity: int) -> daemon.Error?` | the lane admits `capacity` (0 to 32) at once, in memory only |
| `daemon.reset_capacity(q: core.Queue) -> daemon.Error?` | the lane is back at its declared capacity |

- `s` is a service's name or `self`. A name addresses the service
  **and every live copy of it**; `self` never fans out.
- `wait` is `nil` unless written, and `nil`, written or left out, waits on another service
  but not on `self`, the running service named explicitly, or the base of the family the
  running copy belongs to — a wait there could only ever block on itself, so `wait=true` on
  the running service is an error. `wait=true` and `wait=false` say so outright.
- `timeout` bounds the wait and nothing else, 10m unless written: the action is sent first,
  and only the waiting gives up. On expiry the call returns a `daemon.Error` whose `service`
  is `s` and whose `message` is `timed out after 10m` (or the written bound); the action still
  goes ahead. A call that does not wait never uses it, and a written `timeout` on one is an
  error. There is no wait without a limit: a stop that waits on a long agent run writes its
  bound, `daemon.stop(develop, timeout=2h)`. A wait never blocks the daemon, only the waiting
  service. During a quit, starting, running or restarting a service the quit has already
  stopped, or is stopping, returns a `daemon.Error` the same way, with the message "the
  daemon is shutting down".
- An action on `self` is **deferred** until the current slot returns: `daemon.stop(self)`
  finishes the run, `on_stop()` included, and then stops the service, which stays stopped
  across a reload until it is started. `daemon.start(self)` is an error.
- `daemon.reload()` keeps the process and every other service's run alive; the run in
  flight finishes against the config it started with. Reach for it after a run edits its own
  config, and for `daemon.quit()` only when the binary itself changed.
- `daemon.set_capacity` is exactly the change `afkd top`'s `+`/`-` makes, and a restart or any
  reload puts the declared capacity back. There is no scope guard: a slot that narrows a lane
  and then fails leaves it narrow until the next reload.

<!-- validate: decl -->
```conf
web :: service(interval) {
  every 1h

  work_dir "/srv/web"

  on_run(run: core.Run) {
    $ ./serve-check.sh
  }
}

watchdog :: service(interval) {
  every 10m

  on_run(run: core.Run) {
    if !sh("curl -fsS http://localhost:8080/health", timeout=10s).ok {
      _ = daemon.restart(web, timeout=5m)
    }
  }
}

self_update :: service(monthly) {
  day last
  at  "03:00"

  work_dir "/srv/afkd"

  on_run(run: core.Run) {
    if sh("cargo install --path crates/cli").ok {
      err := daemon.quit()
      if err != nil { fail("daemon.quit: #{err.message}") }
    }
  }
}

release :: service(manual) {
  on_run(run: core.Run) {
    err := daemon.set_capacity(build, 1) // hold the lane down for the swap
    if err != nil { fail("daemon.set_capacity: #{err.message}") }
    $ ./scripts/swap-release.sh
    _ = daemon.reset_capacity(build)     // and put it back
  }
}
```

### `git`

| Signature | Notes |
|-----------|-------|
| `git.fetch(remote: string, ref: string) -> core.Process_Result` | `git fetch <remote> <ref>` |
| `git.is_merged(commit: string, ~into: string) -> (bool, git.Error?)` | whether `commit` is reachable from `into`, beside `nil`; when git cannot answer (not a repo, an unknown ref, git missing), `false` beside a `git.Error` whose `message` is the exit status and git's stderr |
| `git.worktree(rev: string) -> core.Scope` | the withable that cuts a throwaway worktree from `rev`, moves the current directory into it, and removes it and its branch `afkd/run/<identity>/<token>` afterwards |

Everything else stays `sh("git …")` or a `$` line.

<!-- validate: steps -->
```conf
fetched := git.fetch("origin", "master")
if !fetched.ok { fail("git fetch: #{fetched.error}") }
with git.worktree("origin/master") {
  reply := coder <- "Make `cargo test` pass. Keep changes minimal."
  if !reply.ok { fail("coder: #{reply.error}") }
  $ git commit -am 'automated change'
  $ git push origin HEAD:afkd/fix
}
merged, err := git.is_merged("HEAD", into="origin/master")
if err != nil {
  fail("cannot tell whether HEAD reached origin/master: #{err.message}")
} else if !merged {
  $ echo "not merged yet — まだ"
}
```

### `env`

| Function | Type | Resolved |
|----------|------|----------|
| `env.get(name: string) -> string?` | `string?` | when evaluated: in a constant, a setting or a parameter default at load, in code when the line runs; unset is `nil`, empty is `""` |
| `env.vars(vars: map[string]) -> core.Scope` | withable | overlays variables for the commands and agents in its block |

A variable is never required at load: a config that needs one gives it a default with
`??`, or checks it for `nil` in code (`hook := env.get("HOOK_#{repo}")`, then
`if hook == nil { return }`).

`env.get` reads the **daemon's** environment only. It never sees a service's
`env` map or an `env.vars` overlay, which exist for child processes, which read them as
`$NAME`. A `$VAR` in a string is never touched by afkd: `work_dir "$HOME/repo"` keeps the
dollar sign, while `work_dir "#{HOME}/repo"`, with `HOME :: env.get("HOME") ?? "/root"`, is
the path you meant.

`env.NAME` and `env[name]` are the old spellings, and both are errors whose hint writes
the `env.get(…)` they are now.

### `time`

| Signature | Notes |
|-----------|-------|
| `time.sleep(d: duration)` | waits; a statement only. Stopping the service or draining the daemon wakes it at once, and that is not a fault. |

There is no prelude `sleep(…)`: a bare `sleep(30s)` is an error whose hint writes
`time.sleep(30s)` and the `import "core:time"` the file lacks.

<!-- validate: steps -->
```conf
for _ in 0..<10 {
  if fs.is_file("#{run.scratch_dir}/準備完了 — ready") { break }
  time.sleep(30s)
}
```

### `strconv`

| Signature | Notes |
|-----------|-------|
| `strconv.parse_int(s: string) -> (int, strconv.Error?)` | `s` as an `int` and `nil`, or `0` and why it is not one |
| `strconv.parse_float(s: string) -> (float, strconv.Error?)` | `s` as a `float` and `nil`, or `0.0` and why it is not one |

They turn text — a file, a reply, a `$` command's output — into a number, and hand a
failure back as a `strconv.Error` beside it, as `fs.read_file` does. Leading and trailing
whitespace is trimmed first, so a trailing newline is fine; after that the whole string
must be the number, so `"42abc"` is not one. Digits are decimal, with an optional `+` or
`-` and `_` between two digits, as in a literal. `strconv.parse_float` also reads `.5`,
`1.` and an exponent such as `1e3` or `2.5e-3`, never `"nan"` or `"inf"`; a value too small
to hold is `0.0`. The error's `message` is `not a number`, or `out of range` for an int
outside 64 bits or a float too large for a double.

A parse is destructured: there is no one-value form and no `??` fallback, so write the
fallback after checking the error.

<!-- validate: steps -->
```conf
ratio, err := strconv.parse_float(" 0.75\n")
if err != nil { ratio = 0.5 }
text, _ := fs.read_file("count.txt")
count, _ := strconv.parse_int(text) // 0 when it does not parse
$ echo "#{count + 1} #{ratio}"
```

---

## Plugins

A plugin is installed under the config directory's `plugins/` by its scoped name —
`@afkd/trello`, `@examples/web_ui`, and `@local/inbox` for an unscoped install — and imported
**per file** by that name. A file uses it under its **leaf**, the name's last segment, or
under the name it imports it `as`:

- `import "@scope/name"` makes the plugin's kinds, actions and withables available in that
  file, under its leaf name. Using a plugin a file does not import is an error with an
  import hint; importing one that is not installed is an error with an install hint.
- A leaf is an identifier and never a reserved word (`afkd install` refuses otherwise).
  Several installed plugins may share a leaf; a file importing two of them renames all but one
  with `as` — `import "@acme/trello" as acme_trello`. `as` renames any plugin import, clash
  or not: beside `import "@afkd/trello" as board` the file writes `service(board)` and
  `board.move_to(…)`, and the leaf names nothing there.
- In one file, a plugin's name may not equal an imported package's or a std import's.
  Rename either import with `as`: `import "core:git" as std_git` or
  `import "@acme/git" as acme_git`.

| A plugin provides                 | Written as                           | Example                                |
|-----------------------------------|--------------------------------------|----------------------------------------|
| its main kind, if it marks one    | `service(leaf)`, `agent(leaf)`       | `service(gitea)`                       |
| any other kind                    | `service(leaf.kind)`, `agent(leaf.kind)` | `service(gitea.pr)`, `agent(acme.fast)` |
| actions, each a `leaf.Error?`     | `leaf.action(args)`                  | `trello.move_to(card, "Review", at=.top)` |
| withables                         | `with leaf.name(args) { … }`         |                                        |
| handle types                      | `leaf.Type`                          | `trello.Card`                          |
| hooks, which are code slots       | settings of a service of its kind    | `on_claim`, `on_done`                  |
| skills                            | a name under its install name        | `@afkd/trello/trello`                  |

A manifest marks at most one kind main; every other kind is `leaf.kind`, with no platform
prefix because the leaf supplies it. Kinds, actions, withables and handle types share the
plugin's namespace. A manifest declaring a key every service owns ([Services](#services)) is
refused at install.

A plugin exposes no values: `leaf.name` read as a value is a load error. For "myself" a
plugin gives an action parameter a default, as `trello.add_member(card)` defaults the
member to `"me"`, the token's own, or offers an action that takes no argument;
anything else, such as a bot's login, the config writes as a constant of its own or reads
with `env.get`.
The manifest side is [Writing an afkd plugin](plugins.md).

### Companions: plugin config files

A **companion** is a plugin afkd runs alongside itself for as long as it runs — a web UI on
a port, a notifier — which code never calls and a file never imports. Installing one is its
opt-in: every installed companion runs at startup and on reload, and uninstalling it is how to
stop it. Its settings, if it takes any, live in one file named by its install name, beside its
directory — `plugins/@examples/web_ui.afkd` next to `plugins/@examples/web_ui/`, never inside
it, since `afkd update` replaces the directory:

<!-- validate: companion -->
```conf
// ~/.config/afkd/plugins/@examples/web_ui.afkd
port      8770
log_lines 500
```

The two keys are the ones the repo's example companion declares, in
[`examples/plugins/@examples/web_ui/afkd-plugin.toml`](../examples/plugins/@examples/web_ui/afkd-plugin.toml).

- It holds settings only: no `package` line and no code. `env.get(…)` works.
- afkd validates it against the manifest's config schema and hands the plugin the result at
  start and on every reload. An unknown key gets the same did-you-mean a service's typo gets.
- No file means the manifest's defaults; a missing required key — in the file, or with no
  file at all — is an error.
- A file for a plugin that is not installed, or one with no config schema, is a validate
  warning and is ignored. A reload picks up an install, an uninstall or a changed file.

### Conf packs

A **conf pack** is a plugin with no executable and no protocol, only config — a working
service recipe, a sandbox policy, a set of named agents — and optionally skills
([CLI](cli.md#afkd-install-source--fetch-a-plugin-and-place-it)). Imported like any plugin,
it makes available a **package**: the pack's definitions.

```text
~/.config/afkd/plugins/@local/notes/
  afkd-plugin.toml    shape = "conf-pack"   the manifest — read, never run
  agents.afkd         a file of the pack's package, named notes
  services.afkd       another
```

```text
import "@local/notes"
```

- A pack's package is the `.afkd` files directly in its install directory, and its name is
  the pack's leaf, as a tree package's is its directory's; a pack's subdirectories are not
  read.
- Only the plugin import reads a pack's directory; a package path never names `plugins/`.
  Importing a pack loads it,
  services included, and its definitions are reached as `notes.triage` and have the identity
  `notes.triage`, whatever name the file imports it under.
- A pack's package name joins the one-name rule across the loaded tree packages and every
  imported pack: a clash is an error at the later import, naming both directories.
- A pack runs nothing and has no config file.

**afkd never writes that line for you.** The entry file is yours, and a verb that edited it
would be rewriting a file afkd does not own: installing a pack places it and stops there, and
the `import` is yours to add. Packaging one of your own is
[Writing an afkd plugin](plugins.md#the-three-shapes).

---

## Skills

An agent's `skills` list names reusable capabilities. Each name is resolved before the send
and the resolved directory is **copied** under the run's own scratch, which the agent can
already reach — so a skill needs no grant of its own, and a skill a run mutates dies with
that run rather than poisoning its source.

<!-- validate: decl -->
```conf
helper :: agent(claude) {
  model  "sonnet"
  skills "telegram", "code/review", "@afkd/trello/trello"
}
```

**Where a name is looked up.** A name is a **relative path**, resolved against four tiers in
order, first hit wins:

| # | Tier                             | Looked for                                                   |
|---|----------------------------------|--------------------------------------------------------------|
| 1 | the service's own project root   | `<work_dir>/.afkd/skills/<name>/SKILL.md`                    |
| 2 | your afkd config directory       | `~/.config/afkd/skills/<name>/SKILL.md`                      |
| 3 | an installed plugin, by its name | `~/.config/afkd/plugins/<install name>/skills/<skill>/SKILL.md` |
| 4 | the skills bundled into the binary | a bundled skill named exactly `<name>`                     |

So a project or home copy always **shadows** a plugin's or a bundled skill of the same name.
Tier 3 is reached only by a name whose first segments are an installed plugin's install name:
a plugin installed as `@local/inbox` shipping `skills/triage/` is `@local/inbox/triage`, and
`@afkd/trello/trello` is the tracker's write-back skill. So two plugins can never collide,
and a plugin can never shadow a bundled name. Nothing auto-attaches: a plugin being in use
hands its skill to no agent — the `skills` list does
([Shipping a skill](plugins.md#shipping-a-skill)).

The one skill bundled into the binary is `telegram` — send a message or a file, read what the
bot received. afkd never creates or writes the `~/.config/afkd/skills` tier;
`afkd unpack-skills` writes the whole bundled set into it on demand, to read or to override.

**A namespaced name is a path, not a sub-skill.** `telegram/commenting` does not name part of
`telegram`; it resolves only if some tier holds `telegram/commenting/SKILL.md`. (Once
resolved it is staged under the flattened segment `telegram-commenting`, which is internal —
the config spelling never changes.)

**A name that resolves nowhere is dropped silently at run time**, and the agent runs without
it. Both checking commands catch it first, and disagree deliberately: `afkd validate`
**warns** — it never touches the filesystem, so it can prove a name is bundled or provided by
an installed plugin but never that it is absent — while `afkd doctor` **fails** it (exit 3),
since checking the config against *this* host is its job, naming each place it looked. So a
skill you keep in `~/.config/afkd/skills` is warned about by `validate` and passed by
`doctor`: that pair is intended.

---

## Keybindings: the `keys` block

The client file `top.afkd`'s `keys` block rebinds the `afkd top` dashboard's keys. It is a
**patch** on the stock defaults: it lists only what it changes, and an action it does not
mention keeps its stock chords. So a real `keys` block is usually a few lines:

<!-- validate: top -->
```conf
keys {
  global { quit "Q" } // `q` no longer quits by accident
  overview { service_stop "d" } // stop is `d`, not `x`
}
```

Bindings are grouped by **scope** — the view a key is live in — and naming a scope afkd does
not know is an error:

| Scope          | Live in                                                       |
|----------------|---------------------------------------------------------------|
| `global`       | every view                                                    |
| `overview`     | the service list                                              |
| `queues`       | the service list's lane rows, while the cursor is on one      |
| `output`       | the run view's frame, whichever pane is shown                 |
| `output.tree`  | the run view's tree pane, while it is shown                   |
| `output.log`   | the run view's log pane, while it is shown                    |
| `info`         | the service info view                                         |
| `confirm`      | the yes/no modal                                              |

`output.tree` and `output.log` are written as `tree { … }` and `log { … }` blocks inside
`output { … }`; no other scope has sub-blocks. `queues` is a scope of its own: a lane row
lives in the service list, so both scopes are live at once, but `queues` is consulted
**first** and `overview` only on a miss, so a `queues` binding **shadows** the `overview` one
on the same key — which is how the stock `h` narrows a lane on a lane row and folds a group
everywhere else.

Each scope binds a closed set of actions, and an action outside its scope's set is an error.
The full table, with the chords each action ships with:

| Scope | Action | Stock chords | Does |
|-------|--------|--------------|------|
| `global` | `quit` | `[ "q", "ctrl-c" ]` | detach from the daemon and quit `afkd top` |
| `global` | `reload` | `[ "ctrl-r" ]` | reload the config in place |
| `global` | `help` | `[ "?" ]` | toggle the help overlay |
| `overview` | `service_start` | `[ "s" ]` | start the stopped service at the cursor |
| `overview` | `service_stop` | `[ "x" ]` | stop it (a second stop force-stops a wedged one) |
| `overview` | `service_run` | `[ "t" ]` | run it now |
| `overview` | `service_restart` | `[ "r" ]` | stop it, then start it |
| `overview` | `service_peek` | `[ "enter", "space" ]` | on a group, fold it; on a service, peek its recent activity |
| `overview` | `show_output` | `[ "o" ]` | open the run view on the log |
| `overview` | `show_info` | `[ "i" ]` | open the service info view |
| `overview` | `group_collapse` | `[ "h", "left" ]` | collapse the group at the cursor |
| `overview` | `group_expand` | `[ "l", "right" ]` | expand it |
| `overview` | `group_collapse_all` | `[ "H" ]` | collapse every group |
| `overview` | `group_expand_all` | `[ "L" ]` | expand every group |
| `overview` | `view` | `[ "v" ]` | switch between the grouped tree and the flat list |
| `overview` | `up` / `down` | `[ "k", "up" ]` / `[ "j", "down" ]` | move the cursor |
| `overview` | `first` / `last` | `[ "g" ]` / `[ "G" ]` | jump to the first / last row |
| `overview` | `filter` | `[ "/" ]` | start filtering the list |
| `overview` | `filter_clear` | `[ "esc" ]` | clear the filter |
| `overview` | `filter_busy` | `[ "b" ]` | show only the services that are busy or crashed |
| `overview` | `queue_widen` | `[ "+" ]` | let the selected service's lane admit one more run at once |
| `overview` | `queue_narrow` | `[ "-" ]` | let it admit one fewer |
| `queues` | `narrow` | `[ "h", "left" ]` | let the lane at the cursor admit one fewer run at once |
| `queues` | `widen` | `[ "l", "right" ]` | let it admit one more |
| `output` | `focus_next` | `[ "tab" ]` | switch the run view between the log and the tree |
| `output` | `scope` | `[ "s" ]` | scope the log to the tree cursor's node and show it |
| `output` | `back` | `[ "o", "esc" ]` | return to the overview |
| `output.tree` | `up` / `down` | `[ "k", "up" ]` / `[ "j", "down" ]` | move the tree cursor |
| `output.tree` | `toggle` | `[ "enter", "space" ]` | fold or unfold the node |
| `output.tree` | `collapse` / `expand` | `[ "h", "left" ]` / `[ "l", "right" ]` | fold it or step to its parent / unfold it or step to its child |
| `output.tree` | `first` | `[ "g" ]` | jump to the first node |
| `output.tree` | `follow` | `[ "f" ]` | toggle follow mode |
| `output.tree` | `follow_frontier` | `[ "G" ]` | jump to the frontier and follow |
| `output.tree` | `expand_all` / `collapse_all` | `[ "L" ]` / `[ "H" ]` | unfold / fold the whole tree |
| `output.log` | `up` / `down` | `[ "k", "up" ]` / `[ "j", "down" ]` | scroll a line |
| `output.log` | `half_up` / `half_down` | `[ "ctrl-u" ]` / `[ "ctrl-d" ]` | scroll half a page |
| `output.log` | `page_up` / `page_down` | `[ "pageup" ]` / `[ "pagedown" ]` | scroll a page |
| `output.log` | `top` | `[ "g" ]` | jump to the top |
| `output.log` | `bottom` | `[ "G" ]` | jump to the bottom and follow |
| `output.log` | `follow` | `[ "f" ]` | toggle follow mode |
| `info` | `back` | `[ "i", "esc" ]` | return to the overview |
| `confirm` | `accept` | `[ "y" ]` | confirm the action |
| `confirm` | `cancel` | `[ "n", "esc" ]` | dismiss the modal |

Each action takes a `list[string]` of **alternative** chords, and either fires it:

- A chord is one key press: a printable ASCII character, which is case-sensitive (`"G"` and
  `"g"` are different keys), or a named key from the closed set `up`, `down`, `left`,
  `right`, `enter`, `space`, `esc`, `tab`, `pageup`, `pagedown` and `backspace`.
- `ctrl-` is the only modifier prefix (`"ctrl-u"`), and its key is written lowercase:
  `"ctrl-U"` is an error, because a terminal sends Ctrl+Shift+U as the very byte it sends for
  Ctrl+U. There is no `shift-`: `"H"` and `"L"` are plain uppercase characters.
- One key or one chord per string: a sequence like `"g g"` is an error.
- `[ ]` unbinds an action; the footer and the `?` overlay then show it unbound rather than
  inventing a glyph.

Two actions bound to one key in one context is an error. The grain is the dispatch context,
so an `output` frame key collides with both `tree` and `log`, while `tree` and `log` never
collide with each other — which is why the stock chords can bind `k` under both. Taking a
chord the stock keymap gave another action is legal and merely warns: that is the ordinary
shape of a rebind.

<!-- validate: top -->
```conf
keys {
  global { quit "ctrl-q" }
  overview {
    filter        "s"      // takes `s` from service_start: a warned steal
    service_start "ctrl-s"
    service_run   "F", "t" // two alternatives; either runs the service
    show_info     [ ]      // unbound: `i` now opens nothing
  }
  output {
    focus_next "w"
    tree { follow_frontier "ctrl-g" }
    log {
      half_up   "ctrl-b"
      half_down "ctrl-f"
    }
  }
}
```

---

## Daemon and client

Settings are split by who reads them: the daemon's in the `daemon` block of `package main`,
the dashboard client's in `top.afkd`. See [ADR-0060](adr/0060-client-server-split-and-afkd-top.md)
for the transport itself.

```conf
import "core:env"

daemon {
  runs_dir "/srv/afkd/runs"
  listen   "0.0.0.0:8788"
  password env.get("AFKD_PASSWORD") ?? "REPLACE_ME"
}
```

| Key        | Type                                  | Default                   |
|------------|---------------------------------------|---------------------------|
| `runs_dir` | `string`, absolute                    | the state directory's `runs/` |
| `listen`   | `string`, a numeric `host[:port]`     | no TCP endpoint           |
| `password` | a non-empty `string`, or `nil`        | required with `listen`    |

- At most one `daemon` block, and only in `package main`.
- `runs_dir` is the root every service's run tree lives under,
  `<runs_dir>/<identity>/<run id>/`, so run traces collect in one place. Moving it and
  reloading drifts every service: a stopped one writes its next run under the new root, and a
  running one is marked stale and adopts it when you restart it.
- `listen` without `password` is an error. The one way out is `password nil`, the literal
  `nil` written as the value, which binds deliberately unauthenticated and warns on every
  load — anyone who can reach the address can attach, and afkd speaks plaintext either way.
  Nothing computed opens the endpoint: a password that is `nil` at load (an unset variable,
  a constant) is an error naming the variable, and so is a `nil` written into the value, as
  in `env.get("AFKD_PASSWORD") ?? nil`, whatever the environment holds.
- An empty password is an error, written, held by a constant or read from a variable that is
  set but empty. `password none` is an error whose hint writes `password nil`, and a quoted
  `password "none"` is an ordinary four-letter password.
- The port defaults to 8788 on both ends, and an IPv6 literal takes brackets for an explicit
  one (`[::1]:9000`). `listen` wants a numeric address, since it binds one rather than
  resolving a name.
- The daemon binds its endpoint **once, at startup**. A reload notices a changed `listen` or
  `password` and says so, but only restarting afkd binds the new address.

The client reads `top.afkd` from the config directory of the machine it runs on; it holds
settings only, it is not a file of `main`, and neither the daemon nor `afkd validate`
reads it:

<!-- validate: top -->
```conf
// ~/.config/afkd/top.afkd
endpoint "orion:8788"
password env.get("AFKD_PASSWORD") ?? "REPLACE_ME"
color    truecolor
```

| Key        | Type                                  | Default                           |
|------------|---------------------------------------|-----------------------------------|
| `endpoint` | `string`, `host[:port]`               | the local socket                  |
| `password` | a non-empty `string`                  | prompted for                      |
| `color`    | `ansi`, `truecolor` or `auto`         | `ansi`                            |
| `keys`     | the keymap patch                      | the stock keymap ([Keybindings](#keybindings-the-keys-block)) |

`endpoint` and `password` point `afkd top` at a remote daemon; `afkd @198.51.100.39 top` does
the same from the command line and wins over a configured `endpoint`. A client address may be
a DNS name, and its port defaults too: `afkd @orion top` dials `orion:8788`. A local
`afkd top` attaches over the per-home socket and needs neither key. `keys` may appear once.
Leave `password` out to be prompted for it: `password nil`, `password none` and an empty
password are errors. `afkd top` prints each fault in `top.afkd` as one
`…/top.afkd:<line>:<col>: error: …` line on stderr, prefixed `afkd top: `, before the
dashboard starts; a fault anywhere but `color` drops the file, and `afkd top` runs on its
defaults.

### The dashboard's colour depth

By default `afkd top` paints from the 16-colour ANSI palette, so every hue it shows is one
your terminal theme defines. `color truecolor` switches it to a 24-bit palette that spells
afkd's own colours instead — the `▶ Busy` accent becomes the terminal blue `#2eb8f8`, the
blue the 🔹/🔷 row icons already carry:

<!-- validate: top -->
```conf
endpoint "198.51.100.39"
color    truecolor
```

Three values. `ansi` is the default. `truecolor` is the 24-bit palette. `auto` picks
`truecolor` when `COLORTERM` says `truecolor` or `24bit`, and `ansi` otherwise. Nothing moves
but the hues — the same glyphs, weights and widths — so the switch cannot move your layout.
The 24-bit palette is tuned for a **dark** background, which is why it is opt-in: a light
theme remaps a named ANSI colour to something legible, but it cannot remap an RGB triple.

The switch is **client-local**: `afkd top` reads it on the machine you are sitting at, so a
session attached over TCP takes its colours from there. Precedence runs `NO_COLOR` →
`color` → `ansi`: a present, non-empty `NO_COLOR` still means no colour at all. A value that is
not one of the three is **not** fatal: `afkd top` prints one `top.afkd:<line>: …` line on
stderr, before the dashboard takes the screen, and runs on at `ansi`.

---

## Validation

`afkd validate`, the daemon at startup and every reload check everything below before
anything runs; a reload that fails leaves the running config in place. The `top.afkd` entry
in the daemon and plugins row is the exception: `afkd top` checks it, `afkd validate` never
does. `afkd doctor` adds the host probes on top: every executable a definition needs (the
agent runtime, a skill's tools) must resolve on `PATH` and run, and every sandbox must be
enforceable by the platform backend. Neither checks that a `work_dir` exists or that a
prompt file is there — that surfaces at run time.

Each diagnostic is `file:line:col: error|warning: message`, the source line, a caret span,
then optional `hint:` and `note:` lines. All of them are reported in one pass, errors in one
package never hide errors in another, and `--log-format json` emits one object per
diagnostic with the same fields. They print sorted by file, then position; past 200 errors in
one file, the rest collapse into one `... and N more in <file>` line, which the JSON form
never does.

```text
selfdev/selfdev.afkd:112:5: error: unknown name "buidler"
    buidler <- prompt(build)
    ^^^^^^^
  hint: did you mean "builder" (selfdev/selfdev.afkd:41)?
```

| Area | Errors |
|------|--------|
| lexical | unknown escapes, unterminated strings, a backtick string on one line, a line indented less than its closing fence, invalid numbers and durations, a missing `;` between same-line statements, missing commas, a trailing comma missing on a multi-line list or present on a single-line one |
| packages | a malformed import path (absolute, `..`, `.` or empty segments, a trailing `/`, empty, or into `plugins/`), an import of a directory that does not exist or holds no `.afkd` file, a package directory whose name is not a `lower_snake` identifier or is a reserved word, two loaded packages with one name, an import cycle, an import of `main` |
| names | an undefined name, duplicates across a package's files, case-only duplicates, a name not in its case, a reserved word used as a name, two imports of a file binding one name, shadowing, assigning a constant, a definition or a loop variable |
| types | every expression, argument, return and setting value; a member outside its enum, a `.member` with no enum expected, a string where an enum is expected; a condition that is not a `bool`; a `T?` used as a `T` before a `nil` check, `nil` where no `T?` is wanted, `x := nil`; `??` on a left side that is never `nil`, and `??` or `== nil` on a call that hands its failure back as a value; mixed lists and maps; untyped empty literals; interpolating what cannot be; a map key read or written with a dot in code; a struct literal missing or inventing a field |
| constants | a non-load-time expression, a cycle, a missing literal key of a constant map, in a constant or in code |
| procs | a path missing its `return`, a value returned without `-> T`, a parameter with no type and no default, a required parameter after an optional one, recursion, an expression statement that is not a call or a send |
| settings | unknown and duplicate keys, a missing required key, an unknown enum value, a single value where a list is wanted, a relative path, a jitter range where none is allowed or inverted |
| services | a missing kind or `on_run`, an unknown kind, `priority` without `queue`, `instances` out of range, `description` and `icon` limits, a slot without parentheses or with more parameters than its kind passes, `self` outside a service's slots |
| agents | a key invalid for the kind, `session per_claim` under a trigger that claims nothing, a reply field the kind lacks |
| calls | unknown functions and named arguments, missing or repeated arguments, a named-only parameter passed positionally, `sh` with `detached=true` and a `timeout`, `daemon.start(self)`, `wait=true` on the running service, a `timeout` with nothing to wait on, a handle of the wrong type, a proc taking a `core.Run` called from `on_start()` or `on_stop()` |
| scopes | a non-scope after `with`, a scope value anywhere else, assigning an outer local in a `parallel` branch, `return` or `break` in a branch, every slot of a service wrapped in the same sandbox or `env.vars` |
| daemon and plugins | `daemon` outside `main` or repeated, `listen` without `password`, `password none`, an empty password, a password that is `nil` at load or falls back to `nil`, a `nil`, `none` or empty password in `top.afkd` (`afkd top`'s check, not `afkd validate`'s), a missing required plugin config key, an uninstalled or unimported plugin |

Warnings never change the exit code: a paused lane, a short webhook `secret`,
`instances auto` behind a trigger that claims nothing or on a lane of capacity 1, a `monthly` day
above 28 or a `fifth_<weekday>`, an unresolved skill, `password nil`, a sandboxed service whose
`work_dir` is not bound, a config file for a plugin that is not
installed or takes no config, an `sh` command a std function covers, code after
`return`, `break` or `fail(…)` that never runs, a call or send whose value is never used, and
an `as` that renames nothing.

---

## See also

- [Concepts](concepts.md) — the words the language is built out of, and how they fit.
- [CLI reference](cli.md) — every command, flag and exit code.
- [Writing an afkd plugin](plugins.md) — the manifest, the protocols and the control wire.
- [`examples/gallery/`](../examples/gallery/) — twenty-five focused,
  single-feature lessons, one per trigger and construct.
- [Architecture Decision Records](adr/README.md) — the design rationale behind
  each construct.

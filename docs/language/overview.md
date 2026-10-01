# Language overview

afkd is one language for work you run now, services the daemon runs on a schedule, agents you send prompts to, and the shell lines in between.

This page tours the language by example, a feature per section. Every example is a complete config file that `afkd validate` accepts as it stands, so any of them can be copied into `~/.config/afkd/daemon.afkd` and run. Each section ends by naming the sections of the [language spec](../lang-v2.md) that hold its full rules.

## Contents

1. **The basics**
   - [A first program](#a-first-program)
   - [Files, packages and imports](#files-packages-and-imports)
   - [Comments](#comments)
   - [Literals](#literals): [strings and interpolation](#strings-and-interpolation), [backtick strings](#backtick-strings), [integers and durations](#integers-and-durations), [booleans](#booleans), [lists and maps](#lists-and-maps)
   - [Locals and constants](#locals-and-constants): [inference and annotation](#inference-and-annotation), [value semantics](#value-semantics)
   - [Types](#types): [built-in types](#built-in-types), [choice types](#choice-types), [structs](#structs), [absent values](#absent-values), [handle types](#handle-types), [the afkd types](#the-afkd-types)
2. **Control flow and procs**
   - [Control flow](#control-flow): [`if`](#if), [`for`](#for), [`break`](#break), [`return`](#return)
   - [Procs](#procs): [parameters](#parameters), [named arguments](#named-arguments), [return values](#return-values), [missing values](#missing-values)
   - [Failures](#failures): [`fail`](#fail), [used and unused failures](#used-and-unused-failures), [reading a file](#reading-a-file)
3. **Shell, agents and scopes**
   - [Shell](#shell): [shell lines](#shell-lines), [quoted interpolation](#quoted-interpolation), [`sh`](#sh), [command results](#command-results)
   - [Agents](#agents): [declaring an agent](#declaring-an-agent), [sending a prompt](#sending-a-prompt), [replies](#replies), [sessions](#sessions)
   - [Sandboxes and scopes](#sandboxes-and-scopes): [sandboxes](#sandboxes), [`with`](#with), [worktrees](#worktrees), [env overlays](#env-overlays), [teardown](#teardown)
   - [Parallel](#parallel): [branches](#branches), [`max`](#max), [fail-fast](#fail-fast)
4. **Services and the daemon**: services and triggers, slots, queues, the daemon, plugins

## A first program

A program is a service: a name, the kind of trigger that runs it, and an `on_run` slot holding what to do. A `$` line hands the rest of the line to the shell. This one runs only when you ask for it:

```afkd
hello :: service(manual) {
  on_run() {
    $ echo "hello, world"
  }
}
```

Save it as `~/.config/afkd/daemon.afkd`, start the daemon with a bare `afkd`, and run it from another terminal:

```sh
afkd run hello
```

The smallest scheduled service is the same shape with a different trigger. The daemon runs it every 30 minutes, with nobody asking:

```afkd
heartbeat :: service(interval) {
  every 30m

  on_run() {
    $ echo "still alive at $(date +%H:%M)"
  }
}
```

Full rules: [services](../lang-v2.md#12-services), [the `manual` trigger](../lang-v2.md#137-manual), [the `interval` trigger](../lang-v2.md#131-interval).

## Files, packages and imports

A config is a tree of `.afkd` files. The entry file is `daemon.afkd`; its directory is the config root, and every `.afkd` file directly in it belongs to package `main`. Any other directory is a package of its own, named after the directory, and no file names its package.

```text
~/.config/afkd/
  daemon.afkd           package main
  shared/lanes.afkd     package shared
```

`import "shared"` loads the package in `shared/`, by its path from the config root, and its names are then read as `shared.name`. Every top-level name in a package is visible to all of its files and to every file that imports it. `import "@scope/name"` imports an installed plugin instead.

<!-- validate: file daemon.afkd -->
```afkd
// daemon.afkd
import "shared"

nightly :: service(daily) {
  at [ "02:30" ]

  work_dir shared.REPO
  queue    shared.heavy

  on_run() {
    $ cargo test --release
  }
}
```

<!-- validate: file shared/lanes.afkd -->
```afkd
// shared/lanes.afkd
REPO :: "/srv/app"

heavy :: queue { slots 1 }
```

Full rules: [packages](../lang-v2.md#31-packages), [`import`](../lang-v2.md#34-import).

## Comments

`//` runs to the end of the line. `/* ... */` spans lines and nests, so commenting out a block that already holds one still works. `#` is not a comment: it only opens `#{...}` interpolation. On a `$` line everything after the `$` belongs to the shell, the shell's own `#` comments included.

```afkd
// The nightly build. A line comment runs to the end of the line.

/* A block comment spans lines,
   /* nests, */
   and ends here. */

BUILD :: 42
TAG   :: "build #{BUILD}"   // `#` opens interpolation and nothing else

nightly :: service(daily) {
  at [ "02:30" ]

  on_run() {
    $ echo #{TAG}   # the shell's comment, not afkd's
  }
}
```

Full rules: [comments](../lang-v2.md#22-comments).

## Literals

### Strings and interpolation

A string is `"..."` on one line, with the escapes `\"`, `\\`, `\n` and `\t`. `#{expr}` inserts the value of a string, int, duration or bool expression, and `##{` writes a literal `#{`. `$NAME` is never touched: it reaches the shell or the agent as written.

```afkd
CITY     :: "Zürich"
TRIES    :: 3
GREETING :: "Grüezi from #{CITY}\n"
QUOTED   :: "say \"done\" when done\tthen stop"
PROGRESS :: "try #{TRIES - 1} of #{TRIES}, every #{90s}"
TEMPLATE :: "write ##{CITY} to get #{CITY}"
SCRATCH  :: "ls -la $AFKD_SCRATCH_DIR"

hello :: service(manual) {
  on_run() {
    $ printf %s #{GREETING}
    $ echo #{QUOTED} #{PROGRESS} #{TEMPLATE}
    sh(SCRATCH)
  }
}
```

On a `$` line, `#{x}` is shell-quoted into exactly one argument, so the value can hold spaces, quotes and `;` safely. Everywhere else it is inserted as is.

Full rules: [literals](../lang-v2.md#26-literals).

### Backtick strings

A run of backticks on its own line opens a multi-line string, and the same run on its own line closes it. The closer's indentation is stripped from every line, so the text can sit indented in the code. Interpolation works as in `"..."`. Text that holds single backticks uses a double fence.

```afkd
TRIES :: 3

TASK :: `
  Implement task.md, try #{TRIES}.
  Keep the change small, and run the tests before you stop.
  `

REVIEW :: ``
  Read the diff and say "looks good" when it is.
  Start the reply with `## Verdict`, then one line on why.
  ``

coder :: agent(claude) {
  timeout 1h
}

develop :: service(manual) {
  on_run() {
    coder <- TASK
    coder <- REVIEW
  }
}
```

Full rules: [literals](../lang-v2.md#26-literals).

### Integers and durations

Integers are decimal, with `_` allowed between digits; negative ones use `-`. A duration is an integer and one unit, `ms`, `s`, `m` or `h`. There is no day unit and no compound form: write `90m`, not `1h30m`. Where a schedule allows it, `lo to hi` is a jitter range, and each wait is picked at random inside it.

```afkd
MAX_LINES :: 1_000
OFFSET    :: -5
GRACE     :: 500ms
BUDGET    :: 90m

poller :: service(interval) {
  every 1m to 3m

  on_run() {
    $ ./poll --max #{MAX_LINES} --offset #{OFFSET} --grace #{GRACE} --budget #{BUDGET}
  }
}
```

Full rules: [literals](../lang-v2.md#26-literals).

### Booleans

`true` and `false`, and nothing else is a bool: conditions take only bools, so an empty string or a zero is never false. `&&`, `||` and `!` combine them.

```afkd
VERBOSE :: true
DRY_RUN :: false

ship :: service(manual) {
  autostart false

  on_run() {
    if VERBOSE && !DRY_RUN {
      $ echo "shipping for real"
    }
  }
}
```

Full rules: [literals](../lang-v2.md#26-literals).

### Lists and maps

A list is `[ a, b, c ]` and a map is `{ key: value }`, with commas between items. On one line there is no trailing comma; spread over lines, every item ends with one, the last included. Items share one type, and map keys are strings: a bare key is its own spelling, and a key that is not an identifier is quoted.

```afkd
CHECKS :: [ "cargo fmt --check", "cargo clippy", "cargo test" ]

SITES :: {
  blog:     "/srv/blog",
  shop:     "/srv/shop",
  "web-ui": "/srv/web-ui",
}

ci :: service(manual) {
  on_run() {
    for check in CHECKS {
      sh(check, timeout=10m)
    }
    $ ls #{SITES.blog} #{SITES["web-ui"]}
  }
}
```

Full rules: [literals](../lang-v2.md#26-literals).

## Locals and constants

A top-level `NAME :: value` is a constant: worked out once, at load, and never changed. Constants may use each other in any order. Inside a slot or a proc, `name := value` declares a local, `=` assigns it again, and `+=` and `-=` update it in place. A local may not reuse a name already in scope, so nothing is ever shadowed.

```afkd
REPO   :: "/srv/app"
TARGET :: "staging"
TRIES  :: 3

deploy :: service(manual) {
  work_dir REPO

  on_run() {
    attempt := 1
    target := TARGET
    for _ in 0..<TRIES {
      if sh("./deploy #{target}").ok {
        return
      }
      attempt += 1
      target = "#{TARGET}-#{attempt}"
    }
    fail "no target took the deploy"
  }
}
```

Full rules: [constants](../lang-v2.md#41-constants), [locals](../lang-v2.md#72-declaring-locals-).

### Inference and annotation

Constants and locals take their type from the value and are never annotated. Parameters are: each one has a type (`cmd: string`), a default (`tries := RETRIES`) or both (`~pause: duration = 5s`), and a proc that returns a value says so with `-> T`. A `~` makes a parameter named-only, so a caller writes `pause=30s`.

```afkd
RETRIES :: 3

retry :: proc(cmd: string, tries := RETRIES, ~pause: duration = 5s) -> bool {
  for _ in 0..<tries {
    if sh(cmd).ok {
      return true
    }
    sleep(pause)
  }
  return false
}

tests :: service(manual) {
  on_run() {
    passed := retry("cargo test", pause=30s)
    if !passed {
      fail "cargo test failed #{RETRIES} times"
    }
  }
}
```

Full rules: [inference and annotation](../lang-v2.md#53-inference-and-annotation).

### Value semantics

Every value is copied when it is assigned and when it is passed, so nothing is shared between two names and a proc can never change its caller's variables. A collection is changed through the name that holds it: `m.key =` for a literal key, `m[name] =` for a computed one, `delete_key` to remove one, `xs += [ ... ]` to append and `xs[i] =` to replace.

```afkd
note :: proc(steps: list[string]) {
  steps += [ "bench" ]
  $ echo #{len(steps)} steps in the copy
}

tidy :: service(manual) {
  on_run() {
    a := [ "fmt", "clippy" ]
    b := a
    b += [ "test" ]
    b[0] = "fmt --check"
    note(b)

    dirs := { blog: "/srv/blog", shop: "/srv/shop" }
    name := "docs"
    dirs.blog = "/srv/blog-v2"
    dirs[name] = "/srv/docs"
    delete_key(dirs, "shop")

    $ echo #{len(a)} #{len(b)} #{len(dirs)} #{dirs.blog}
  }
}
```

This prints `4 steps in the copy`, then `2 3 2 /srv/blog-v2`: `a` kept its two items, and `note` grew only its own copy of `b`.

Full rules: [value semantics](../lang-v2.md#56-value-semantics).

## Types

### Built-in types

Every expression has a type, known at load. Six are built in:

| Type | Values | Written |
| --- | --- | --- |
| `int` | whole numbers | `3`, `-1`, `1_000` |
| `bool` | truth values | `true`, `false` |
| `string` | text | `"..."`, or a backtick string |
| `duration` | lengths of time | `500ms`, `30s`, `4h` |
| `list[T]` | ordered items of one type | `[ "a", "b" ]` |
| `map[T]` | string keys to values of one type | `{ blog: "/srv/blog" }` |

```afkd
OWNERS :: { blog: "ada", shop: "grace" }

announce :: proc(
  title: string,
  attempt: int,
  took: duration,
  passed: bool,
  tags: list[string],
  owners: map[string],
) {
  $ echo #{title} #{attempt} #{took} #{passed} #{len(tags)} #{owners.blog}
}

release :: service(manual) {
  on_run() {
    announce("v1.4", 2, 90s, true, [ "release", "web" ], OWNERS)
  }
}
```

Full rules: [types](../lang-v2.md#51-types).

### Choice types

A choice type is a set of strings, written in a signature as `"a" | "b"`. A choice value is a string, but only the listed ones fit: passing, returning or comparing a literal outside the set is a load error, so a typo such as `ship("prodution")` never reaches a run.

```afkd
ship :: proc(target: "staging" | "production") {
  $ ./deploy #{target}
}

verdict :: proc(passed: bool) -> "approved" | "rejected" {
  if passed {
    return "approved"
  }
  return "rejected"
}

release :: service(manual) {
  on_run() {
    ship("staging")
    if verdict(sh("cargo test").ok) == "approved" {
      ship("production")
    }
  }
}
```

Full rules: [choice types](../lang-v2.md#52-choice-types-and-schema-enums).

### Structs

A struct is a named record, declared with `Name :: struct { ... }`. A literal names every field, since fields have no defaults, and `.` reads one. A struct is a value like any other: assigning it copies it.

```afkd
Repo :: struct {
  path:   string,
  branch: string,
  checks: list[string],
}

APP :: Repo{ path: "/srv/app", branch: "main", checks: [ "cargo test" ] }

verify :: proc(repo: Repo) {
  $ git -C #{repo.path} checkout #{repo.branch}
  for check in repo.checks {
    sh(check, timeout=30m)
  }
}

nightly :: service(daily) {
  at [ "02:30" ]

  on_run() {
    release := APP
    release.branch = "release"
    verify(release)
  }
}
```

`APP` still reads `main` afterwards: `release` is a copy.

Full rules: [structs](../lang-v2.md#58-structs).

### Absent values

There is no null. A value can be absent in exactly two places: an environment variable that is unset or empty, and a map key that is missing. Reading either needs `??`, which gives the value to use instead; reading `env.NAME` without it is a load error.

```afkd
HOOK  :: env.HOOK_URL ?? "http://localhost:8788"
PORTS :: { web: 8080, api: 9090 }

probe :: service(manual) {
  on_run() {
    ports := PORTS
    name := "metrics"
    port := ports[name] ?? 9100
    $ echo #{HOOK} #{port}
  }
}
```

Full rules: [absence](../lang-v2.md#57-absence).

### Handle types

A handle is an item a plugin hands you, such as a card from a tracker. Its type is declared by the plugin and named under the plugin's leaf, here `kanban.Card`. A handle has read-only fields, it can be passed and returned like any value, and it never comes from a literal: it arrives as a slot parameter or from an action.

```afkd
import "@acme/kanban"

triage :: service(kanban) {
  board   "Engineering"
  api_key "REPLACE_ME"
  token   "REPLACE_ME"

  on_run(run, card) {
    note(card)
  }
}

note :: proc(card: kanban.Card) {
  kanban.comment(card, "Picked up #{card.title}")
}
```

Full rules: [handle types](../lang-v2.md#59-handle-types).

### The afkd types

Everything afkd itself hands you has a type in the reserved `afkd` namespace:

| Type | Fields | Comes from |
| --- | --- | --- |
| `afkd.Run` | `id`, `scratch_dir` | the first parameter of every run slot |
| `afkd.Outcome` | `ok`, `duration`, `error` | the finishing slots of tracker kinds |
| `afkd.Process_Result` | `ok`, `code`, `stdout`, `stderr`, `error`, `duration` | `sh`, `git.fetch` |
| `afkd.Result` | `ok`, `error`, `duration` | `fs`, `daemon` and plugin actions |
| `afkd.Reply` | `ok`, `text`, `duration`, `error` | a send through a parameter typed `afkd.Agent` |
| `afkd.Claude_Reply` | `ok`, `text`, `duration`, `error`, `cost`, `turns`, `session` | a send to a claude agent |
| `afkd.Codex_Reply` | `ok`, `text`, `duration`, `error`, `turns`, `session` | a send to a codex agent |
| `afkd.Scope` | none | the calls `with` enters |
| `afkd.Webhook_Request` | `method`, `path`, `body`, `headers` | a webhook's `on_run` |
| `afkd.Service` | `name` | `self`, and a service's name |
| `afkd.Agent` | none | an agent's name |
| `afkd.Sandbox` | none | a sandbox's name |
| `afkd.Queue` | none | a queue's name |

`afkd.Result`, `afkd.Process_Result`, the three reply types and `afkd.Scope` live only in locals: no parameter or return type may name them. The rest go anywhere a type goes.

```afkd
reviewer :: agent(claude) {
  timeout 20m
  model   "opus"
}

ask :: proc(who: afkd.Agent, question: string) -> string {
  reply := who <- question
  return reply.text
}

record :: proc(svc: afkd.Service, run: afkd.Run, answer: string) {
  $ echo #{svc.name} #{run.id} #{answer} >> #{run.scratch_dir}/review.log
}

review :: service(manual) {
  on_run(run) {
    answer := ask(reviewer, "Is the diff in #{run.scratch_dir} safe to ship?")
    record(self, run, answer)
  }
}
```

Full rules: [the afkd types](../lang-v2.md#510-built-in-types).

## Control flow

Statements run in order, top to bottom, and every condition is a `bool`.

### `if`

Braces are required and parentheses are not. `else` and `else if` go on the same line as the closing `}`.

```afkd
TARGET :: "staging"

deploy :: service(manual) {
  on_run() {
    if TARGET == "production" && fs.is_file("/srv/app/FREEZE") {
      fail "production is frozen"
    } else if TARGET == "staging" {
      $ ./deploy --fast #{TARGET}
    } else {
      $ ./deploy #{TARGET}
    }
  }
}
```

Full rules: [`if`](../lang-v2.md#74-if), [conditions](../lang-v2.md#55-conditions).

### `for`

`for` walks a list, a map or a range. One name binds the item, or a map's value; a second name in front binds the index or the key, and `_` stands in for a name you do not need. Maps run in key order. `a..<b` counts from `a` up to `b - 1`, and it is the only range. There is no `while`, so every loop is bounded.

```afkd
CHECKS :: [ "build", "clippy", "test" ]
SITES  :: { blog: "/srv/blog", shop: "/srv/shop" }

nightly :: service(daily) {
  at [ "02:30" ]

  on_run() {
    for check in CHECKS {
      $ cargo #{check}
    }
    for i, check in CHECKS {
      $ echo step #{i + 1} of #{len(CHECKS)}: #{check}
    }
    for path in SITES {
      $ du -sh #{path}
    }
    for name, path in SITES {
      $ tar -czf /backup/#{name}.tar.gz -C #{path} .
    }
    for name, _ in SITES {
      $ echo #{name}
    }
    for n in 1..<4 {
      $ echo pass #{n}
    }
    for _ in 0..<3 {
      sleep(1s)
    }
  }
}
```

Each `#{...}` on a `$` line becomes exactly one shell argument, so a list item such as `"fmt --check"` would reach cargo as a single word. A command built from data goes through `sh` instead, which inserts values as they are ([`$` commands](../lang-v2.md#711--commands)).

Full rules: [`for`](../lang-v2.md#75-for).

### `break`

`break` leaves the innermost `for` at once.

```afkd
MIRRORS :: [ "https://a.example", "https://b.example", "https://c.example" ]

fetch :: service(manual) {
  on_run() {
    got := false
    for mirror in MIRRORS {
      if sh("curl -fsSO #{mirror}/release.tar.gz").ok {
        got = true
        break
      }
    }
    if !got {
      fail "no mirror had the release"
    }
    $ tar -xzf release.tar.gz
  }
}
```

Full rules: [`for`](../lang-v2.md#75-for).

### `return`

A bare `return` ends a slot early, and the run succeeds. In a proc that returns nothing, it ends the proc and the caller carries on.

```afkd
LOGS :: [ "/var/log/app/web.log", "/var/log/app/worker.log" ]

rotate :: proc(path: string) {
  if !fs.is_file(path) {
    return
  }
  $ mv #{path} #{path}.1
}

rotate_logs :: service(daily) {
  at [ "04:00" ]

  on_run() {
    if fs.is_file("/srv/app/MAINTENANCE") {
      return
    }
    for path in LOGS {
      rotate(path)
    }
  }
}
```

Full rules: [`return`](../lang-v2.md#76-return).

## Procs

A proc is a named, typed sequence of statements, declared as `name :: proc(params) -> T { ... }` and called like a function. A proc may not call itself, directly or through others, so every run stays bounded.

### Parameters

Every parameter has a type, a default, or both, and the ones with defaults come after the ones without. A parameter is the proc's own copy: changing it never changes the caller's value.

```afkd
notify :: proc(channel: string, text: string, urgent := false) {
  $ ./notify --urgent=#{urgent} #{channel} #{text}
}

backup :: service(manual) {
  on_run() {
    notify("ops", "backup started")
    if !sh("./backup").ok {
      notify("ops", "backup failed", true)
      fail "backup failed"
    }
  }
}
```

Full rules: [signature](../lang-v2.md#81-signature).

### Named arguments

A `~` before a parameter makes it named-only, so the caller writes `via="slack"`. A named-only parameter may be required, like `~via: string`, or have a default, like `~retries: int = 2`. The standard library works the same way: `sh("./smoke-test", timeout=10m)`.

```afkd
notify :: proc(channel: string, text: string, urgent := false, ~via: string, ~retries: int = 2) {
  $ ./notify --via #{via} --retries #{retries} --urgent=#{urgent} #{channel} #{text}
}

release :: service(manual) {
  on_run() {
    notify("ops", "release started", via="slack")
    if !sh("./smoke-test", timeout=10m).ok {
      notify("ops", "smoke test failed", true, via="pager", retries=5)
      fail "smoke test failed"
    }
  }
}
```

Full rules: [signature](../lang-v2.md#81-signature), [calls](../lang-v2.md#66-calls).

### Return values

`-> T` names the type a proc returns, and every path through it ends in `return` or `fail`. A choice type works as a return type too. A proc without `-> T` returns nothing, so it can only be called as a statement.

```afkd
CHECKS :: [ "cargo fmt --check", "cargo clippy", "cargo test" ]

count_failures :: proc(checks: list[string]) -> int {
  failed := 0
  for check in checks {
    if !sh(check, timeout=20m).ok {
      failed += 1
    }
  }
  return failed
}

verdict :: proc(failed: int) -> "ship" | "hold" {
  if failed == 0 {
    return "ship"
  }
  return "hold"
}

release :: service(manual) {
  on_run() {
    failed := count_failures(CHECKS)
    if verdict(failed) == "hold" {
      fail "#{failed} of #{len(CHECKS)} checks failed"
    }
    $ ./ship
  }
}
```

Full rules: [`return`](../lang-v2.md#76-return), [calling](../lang-v2.md#82-calling).

### Missing values

A proc always returns a value of its type. When the value it looks up may be missing, it gives a fallback with `??`, as in [absent values](#absent-values). `key in map` asks whether a key is there before you read it.

```afkd
OWNERS :: { blog: "ada", shop: "grace" }

owner_of :: proc(owners: map[string], site: string) -> string {
  return owners[site] ?? "ops"
}

page :: service(manual) {
  on_run() {
    for site in [ "blog", "docs" ] {
      if !(site in OWNERS) {
        $ echo #{site} has no owner, paging ops
      }
      $ ./page #{owner_of(OWNERS, site)} #{site}
    }
  }
}
```

Full rules: [`??`](../lang-v2.md#64-), [absence](../lang-v2.md#57-absence).

## Failures

A run that fails stops where it failed, and the run tree marks it failed.

### `fail`

`fail "reason"` ends the run with that reason, and a bare `fail` uses the reason `failed`. A failure inside a proc fails the caller's run too, and the caller cannot catch it.

```afkd
REPOS :: [ "/srv/web", "/srv/api" ]

pull :: proc(path: string) {
  if !fs.is_dir("#{path}/.git") {
    fail "#{path} is not a git checkout"
  }
  $ git -C #{path} pull --ff-only
}

update :: service(manual) {
  on_run() {
    for path in REPOS {
      pull(path)
    }
  }
}
```

Full rules: [`fail`](../lang-v2.md#710-fail), [failure semantics](../lang-v2.md#79-failure-semantics).

### Used and unused failures

A call that can fail returns a result: `sh`, `git.fetch`, the `fs` calls that change the disk, `daemon` calls, plugin actions and sends with `<-`. Whether its failure fails the run depends on whether you use its value. Left unused, as a statement on its own or a `$` line, a failed call fails the run. Read or assigned, it is yours to handle: `.ok` is `false`, `.error` says why, and the run carries on.

```afkd
publish :: service(manual) {
  on_run() {
    $ cargo build --release

    if !sh("docker stop old-web").ok {
      $ echo no old container to stop
    }

    r := sh("cargo test", timeout=20m)
    if !r.ok {
      fail "tests failed: #{r.error}"
    }

    sh("./upload target/release/app")
  }
}
```

`r.error` reads `exit status 101` for a failing test run, or `timed out after 20m`.

Full rules: [failure semantics](../lang-v2.md#79-failure-semantics), [results](../lang-v2.md#54-results).

### Reading a file

`fs.read` returns a file's text, and a missing or unreadable file fails the run. To handle a missing file yourself, check `fs.is_file` first.

```afkd
NOTES :: "/srv/app/RELEASE_NOTES.md"

publish :: service(manual) {
  on_run() {
    if !fs.is_file(NOTES) {
      $ ./release
      return
    }
    notes := fs.read(NOTES)
    if len(notes) == 0 {
      fail "#{NOTES} is empty"
    }
    $ ./release --notes #{notes}
  }
}
```

Full rules: [`fs`](../lang-v2.md#142-fs).

## Shell

There are two ways to run a command: a `$` line for the everyday case, and `sh` when you need a timeout, a result or a command built from data.

### Shell lines

A `$` line hands everything after `$ ` to `/bin/sh -c` as written, so `//`, `;`, `}` and `#` there belong to the shell. A `$` line is a statement only, and a non-zero exit fails the run. A line ending in `\` continues on the next one, and the whole thing is still one command in one shell: a `cd` holds for the continued lines, not for the next `$` line.

```afkd
REPO :: "/srv/app"

build_site :: service(manual) {
  work_dir REPO

  on_run() {
    $ git pull --ff-only
    $ git log --oneline -5 | tee $AFKD_SCRATCH_DIR/recent.txt
    $ cd web && \
      pnpm install --frozen-lockfile && \
      pnpm build
    $ ls web/dist
  }
}
```

The last line runs in `/srv/app` again, so it names `web/dist`.

Full rules: [`$` commands](../lang-v2.md#711--commands).

### Quoted interpolation

On a `$` line, `#{x}` is shell-quoted into exactly one argument, so the value may hold spaces, quotes, `;` or any other text. Shell syntax you want, such as globs, pipes and `$VAR`, goes in the literal text of the line. Everywhere else, `#{x}` works as in [strings and interpolation](#strings-and-interpolation).

```afkd
NOTES   :: "/srv/Release Notes/日本語.md"
MESSAGE :: "ship it; then rest"

publish :: service(manual) {
  on_run() {
    $ cp #{NOTES} #{NOTES}.bak
    $ cp #{NOTES} $AFKD_SCRATCH_DIR/
    $ wc -l $AFKD_SCRATCH_DIR/*.md
    $ echo #{MESSAGE} | tee $AFKD_SCRATCH_DIR/message.txt
  }
}
```

`cp` gets the path with its space as one argument, and `echo` prints `ship it; then rest` instead of running `then rest`. The shell still expands `$AFKD_SCRATCH_DIR` and `*.md`.

Full rules: [`$` commands](../lang-v2.md#711--commands).

### `sh`

`sh(cmd)` is a function, and it takes `timeout`, `cwd`, `env`, `detached` and `capture` as named arguments. It inserts `#{x}` as is, without quoting, so a command built from data, like a list item holding flags, goes through `sh`, and quoting it is up to you. `detached=true` returns as soon as the command has started, so it cannot take a `timeout`.

```afkd
CHECKS :: [ "cargo fmt --check", "cargo clippy -- -D warnings", "cargo test --workspace" ]

ci :: service(manual) {
  work_dir "/srv/app"

  on_run() {
    for check in CHECKS {
      sh(check, timeout=20m)
    }
    sh("pnpm build", cwd="web", env={ NODE_ENV: "production" }, timeout=10m)
    sh("./serve-preview --port 4321", detached=true)
  }
}
```

Full rules: [prelude](../lang-v2.md#141-prelude).

### Command results

`sh` returns an `afkd.Process_Result`: `ok`, `code`, `stdout`, `stderr`, `error` and `duration`. Using the result handles its failure, as in [used and unused failures](#used-and-unused-failures). `code` is `-1` when there is no exit status, as after a timeout, and `capture=false` leaves `stdout` and `stderr` empty.

```afkd
tidy_check :: service(manual) {
  work_dir "/srv/app"

  on_run() {
    r := sh("git status --porcelain", timeout=30s)
    if !r.ok {
      fail "git status exited #{r.code} after #{r.duration}: #{r.error}\n#{r.stderr}"
    }
    if len(r.stdout) == 0 {
      $ echo the tree is clean
      return
    }
    $ printf '%s' #{r.stdout} > $AFKD_SCRATCH_DIR/dirty.txt
    fail "uncommitted changes in /srv/app"
  }
}
```

Full rules: [results](../lang-v2.md#54-results), [prelude](../lang-v2.md#141-prelude).

## Agents

An agent is a named, pre-tuned worker with a deadline: a coding agent you send prompts to and that works in the run's current directory.

### Declaring an agent

`name :: agent(kind) { ... }` declares one. `claude` and `codex` are built in. Every setting sits flat in the block: `timeout` (an hour by default), `model`, `effort` and `skills` for both kinds, and `permission_mode`, `tools`, `allow` and `deny` for claude. A setting the kind does not take is a load error.

```afkd
builder :: agent(claude) {
  timeout         4h
  model           "opus"
  effort          high
  permission_mode bypass_permissions
  tools           [ "Bash", "Edit", "Read", "Write" ]
  allow           [ "Bash(cargo:*)" ]
}

reviewer :: agent(codex) {
  timeout 20m
  model   "gpt-5.1-codex"
  effort  high
}

develop :: service(manual) {
  work_dir "/srv/app"

  on_run() {
    builder <- "Implement the task in TODO.md and run the tests."
    reviewer <- "Review the last commit and list anything unsafe."
  }
}
```

Full rules: [agents](../lang-v2.md#9-agents), [settings](../lang-v2.md#91-settings).

### Sending a prompt

`agent <- prompt` runs the agent once on a string: an interpolated one, a backtick string, or a file read with `fs.read`. `<-` binds loosest, so the whole right side is the prompt. A send is a call that can fail, so as a statement a failed or timed-out send fails the run. A send takes no options: a different timeout or model means a second agent.

```afkd
PROMPTS :: "/srv/prompts"

coder :: agent(claude) {
  timeout 2h
}

develop :: service(manual) {
  work_dir "/srv/app"

  on_run() {
    for attempt in 1..<4 {
      if sh("cargo test", timeout=20m).ok {
        break
      }
      coder <- "The tests fail. Implement task.md, try #{attempt} of 3."
    }
    coder <- `
      Write a commit message for the staged diff.
      Keep the subject under 72 characters.
      `
    coder <- fs.read("#{PROMPTS}/review.md")
  }
}
```

Full rules: [sending a prompt](../lang-v2.md#93-sending-a-prompt--).

### Replies

An assigned send is a reply. Every kind has `ok`, `text`, `duration` and `error`; a claude reply adds `cost`, `turns` and `session`, and a codex reply adds `turns` and `session`. Reading a field the kind lacks is a load error. A send through a parameter typed `afkd.Agent` has the common four only, as in [the afkd types](#the-afkd-types).

```afkd
critic :: agent(claude) {
  timeout 15m
  model   "sonnet"
}

gate :: service(manual) {
  work_dir "/srv/app"

  on_run(run) {
    reply := critic <- `
      Is the diff in #{run.scratch_dir}/change.diff safe to ship?
      Answer with exactly yes or no.
      `
    if !reply.ok {
      fail "the critic did not answer: #{reply.error}"
    }
    $ echo #{reply.cost} #{reply.turns} #{reply.duration} >> #{run.scratch_dir}/critic.log
    if reply.text != "yes" {
      fail "the critic said: #{reply.text}"
    }
    $ ./ship
  }
}
```

Full rules: [sending a prompt](../lang-v2.md#93-sending-a-prompt--).

### Sessions

`session none`, the default, starts every send cold. `session shared` keeps one conversation for the agent in each service that uses it. `session per_claim` gives each claimed card its own conversation, resumed when the card comes back, and is valid only in a service whose trigger claims work. `reply.session` is the conversation's id, empty on a cold start.

```afkd
import "@acme/kanban"

worker :: agent(claude) {
  timeout 2h
  session per_claim
}

pairing :: agent(claude) {
  timeout 30m
  session shared
}

develop :: service(kanban) {
  board   "Engineering"
  api_key "REPLACE_ME"
  token   "REPLACE_ME"

  on_run(run, card) {
    worker <- "Work on the card \"#{card.title}\". Pick up where you left off."
  }
}

chat :: service(manual) {
  on_run() {
    reply := pairing <- "What did we decide about the cache last time?"
    $ echo session #{reply.session}: #{reply.text}
  }
}
```

Full rules: [sessions](../lang-v2.md#94-sessions).

## Sandboxes and scopes

A sandbox confines what commands and agents can reach. `with` runs a block inside a scope: a sandbox, a git worktree or an env overlay, set up before the block and torn down after it.

### Sandboxes

`name :: sandbox { ... }` declares one with `network`, `read_only` and `read_write`, at least one of them, and every path absolute. The operating system enforces it, with Bubblewrap on Linux, and the run's scratch directory is always writable. The service setting `sandbox name` confines every slot, agents and `<-` sends included. Keep the service's `work_dir` under a bound path, or validate warns.

```afkd
REPO :: "/srv/app"

repo_jail :: sandbox {
  network    loopback
  read_write [ REPO ]
  read_only  [ "/usr/", "/etc/ssl/", "/etc/resolv.conf" ]
}

fixer :: agent(claude) {
  timeout 1h
}

nightly :: service(daily) {
  at [ "02:30" ]

  work_dir REPO
  sandbox  repo_jail

  on_run() {
    r := sh("cargo test --offline", timeout=30m)
    if !r.ok {
      fixer <- "cargo test fails in #{REPO}. Fix it:\n#{r.stderr}"
    }
  }
}
```

Full rules: [sandboxes](../lang-v2.md#10-sandboxes), [settings](../lang-v2.md#101-settings), [applying a sandbox](../lang-v2.md#102-applying-a-sandbox).

### `with`

`with` takes exactly one `afkd.Scope`, `sandbox(s)`, `git.worktree(rev)` or `env.vars(map)`, and a block. A scope can't be stored in a local or called on its own. `with sandbox(s)` confines just its block; when the same scope would wrap every slot of a service, use the service's `sandbox` or `env` setting instead, since wrapping them all is a load error.

```afkd
offline :: sandbox {
  network    none
  read_write [ "/srv/app" ]
  read_only  [ "/usr/", "/opt/cargo/" ]
}

build :: service(manual) {
  work_dir "/srv/app"

  on_run() {
    $ git pull --ff-only
    with sandbox(offline) {
      $ cargo build --offline
      $ cargo test --offline
    }
  }
}
```

The `git pull` runs with the network; the build and the tests run without it.

Full rules: [`with`](../lang-v2.md#78-with), [`with` and withables](../lang-v2.md#15-with-and-withables), [rules](../lang-v2.md#151-rules).

### Worktrees

`with git.worktree(rev)` cuts a throwaway git worktree from `rev` and moves the current directory into it for the block, for `$` lines, `sh`, `fs`, `git` and agents alike. When the block ends, the worktree and its branch are removed.

```afkd
REPO :: "/srv/app"

reviewer :: agent(claude) {
  timeout 30m
}

review_master :: service(manual) {
  work_dir REPO

  on_run() {
    git.fetch("origin", "master")
    with git.worktree("origin/master") {
      $ cargo test
      reviewer <- "Review the newest commit in this checkout."
    }
    $ git status --short
  }
}
```

The `git status` runs back in `/srv/app`, which the block never touched.

Full rules: [`git`](../lang-v2.md#145-git), [withables](../lang-v2.md#152-withables).

### Env overlays

`with env.vars({ NAME: value })` sets variables for every command and agent in the block, and when overlays nest the inner value wins. The service's `env` setting does the same for every slot. Commands read the variables as `$NAME`, while `env.NAME` in the language still reads only the daemon's own environment.

```afkd
deploy :: service(manual) {
  work_dir "/srv/app"
  env      { LOG_LEVEL: "info", REGION: "eu-central" }

  on_run() {
    for target in [ "staging", "production" ] {
      with env.vars({ DEPLOY_ENV: target, LOG_LEVEL: "debug" }) {
        $ ./deploy.sh
        $ echo "deployed $DEPLOY_ENV in $REGION at $LOG_LEVEL"
      }
    }
    $ echo "back to $LOG_LEVEL"
  }
}
```

Inside the block `LOG_LEVEL` is `debug`; after it, `info` again.

Full rules: [`env`](../lang-v2.md#146-env), [child environment](../lang-v2.md#194-child-environment).

### Teardown

A scope's teardown runs whenever its block ends: on success, `return`, `break`, `fail`, a failed command, a timeout or a stop. Nested scopes unwind innermost first. An inner scope sees the outer ones: a nested sandbox can only tighten, and env overlays stack.

```afkd
REPO :: "/srv/app"

repo_jail :: sandbox {
  network    loopback
  read_write [ REPO ]
  read_only  [ "/usr/" ]
}

release_check :: service(manual) {
  work_dir REPO

  on_run() {
    git.fetch("origin", "release")
    with sandbox(repo_jail) {
      with env.vars({ RUST_BACKTRACE: "1" }) {
        with git.worktree("origin/release") {
          if fs.is_file("SKIP_CHECKS") {
            return
          }
          if !sh("cargo test --release", timeout=45m).ok {
            fail "the release branch fails its tests"
          }
          $ cargo bench --no-run
        }
      }
    }
  }
}
```

Whichever way the block ends, the early `return`, the `fail`, a failing `cargo bench` or a stop, the worktree is removed before the run finishes.

Full rules: [rules](../lang-v2.md#151-rules), [stops, timeouts and teardown](../lang-v2.md#197-stops-timeouts-and-teardown).

## Parallel

`parallel` runs branches at the same time and waits for all of them.

### Branches

In `parallel { ... }` each statement is a branch, and a bare `{ ... }` groups several statements into one. The statement finishes when every branch has. A branch reads outer locals as they were when it started, and its `:=` locals are its own. Assigning an outer local, or `break` or `return` in a branch, is a load error.

```afkd
ci :: service(manual) {
  work_dir "/srv/app"

  on_run(run) {
    log_file := "#{run.scratch_dir}/ci.log"
    parallel {
      $ cargo clippy --workspace -- -D warnings
      {
        $ pnpm --dir web install --frozen-lockfile
        $ pnpm --dir web build
      }
      {
        r := sh("cargo test --workspace", timeout=30m)
        $ echo tests took #{r.duration} >> #{log_file}
        if !r.ok {
          fail "cargo test: #{r.error}"
        }
      }
    }
    $ echo all three branches passed >> #{log_file}
  }
}
```

Full rules: [`parallel`](../lang-v2.md#77-parallel).

### `max`

`parallel for` makes each iteration a branch. `parallel(max=N)` runs at most `N` branches at once, starting them in written or iteration order, and works on a block as well as a `for`. Without `max` every branch starts at once. `N` is at least 1.

```afkd
SITES :: {
  blog:     "/srv/blog",
  shop:     "/srv/shop",
  "web-ui": "/srv/web-ui",
}

backup :: service(daily) {
  at [ "03:00" ]

  on_run() {
    parallel(max=2) for name, path in SITES {
      sh("rsync -a --delete #{path}/ backup.internal:/backups/#{name}/", timeout=1h)
    }
  }
}
```

Full rules: [`parallel`](../lang-v2.md#77-parallel).

### Fail-fast

The first branch that fails cancels the rest: no more branches start, running commands get SIGTERM and then SIGKILL after 10 seconds, agents are stopped, and the `parallel` fails the run with that branch's failure. A branch that must not stop the others handles its own failure by using the result.

```afkd
HOSTS :: [ "web-1", "web-2", "web-3", "web-4" ]

rollout :: service(manual) {
  work_dir "/srv/deploy"

  on_run() {
    parallel {
      $ ./smoke web
      $ ./smoke api
    }
    parallel(max=3) for host in HOSTS {
      if !sh("./deploy #{host}", timeout=15m).ok {
        $ ./page-ops #{host} "deploy failed, carrying on"
      }
    }
  }
}
```

If `./smoke web` fails, `./smoke api` is stopped and the rollout never starts. A host whose deploy fails pages ops, and the other hosts carry on.

Full rules: [`parallel`](../lang-v2.md#77-parallel), [failure semantics](../lang-v2.md#79-failure-semantics).

# Language overview

afk is one language for work you run now, services the daemon runs on a schedule, agents you call with a prompt, and the shell lines in between.

This page tours the language by example, a feature per section. Most examples are a complete config: copy one into `~/.config/afkd/daemon.afk`, check it with `afk validate`, put your own paths in place of those such as `/srv/app`, and run it. The exceptions: the example of [Files, packages and imports](#files-packages-and-imports) is two files; the second example of [Structs](#structs) and the second of [Making an agent](#making-an-agent) declare no service, so there is nothing to run; those that import the made-up plugin `@acme/kanban` load only where such a plugin is installed; and one whose settings read a secret, such as `PUSH_HOOK_SECRET`, loads only where that variable is set. Each section ends by naming the sections of the [language reference](reference.md) that hold its full rules.

## Contents

1. **The basics**
   - [A first program](#a-first-program)
   - [Files, packages and imports](#files-packages-and-imports)
   - [Comments](#comments)
   - [Literals](#literals): [strings and interpolation](#strings-and-interpolation), [backtick strings](#backtick-strings), [integers and durations](#integers-and-durations), [booleans](#booleans), [lists and maps](#lists-and-maps)
   - [Locals and constants](#locals-and-constants): [inference and annotation](#inference-and-annotation), [value semantics](#value-semantics)
   - [Types](#types): [built-in types](#built-in-types), [enums](#enums), [structs](#structs), [nil and optional types](#nil-and-optional-types), [handle types](#handle-types), [the runtime types](#the-runtime-types)
2. **Control flow and procs**
   - [Control flow](#control-flow): [`if`](#if), [`for`](#for), [`break`](#break), [`continue`](#continue), [`return`](#return), [`match`](#match)
   - [Procs](#procs): [parameters](#parameters), [named arguments](#named-arguments), [return values](#return-values), [missing values](#missing-values), [results](#results), [procs as values](#procs-as-values), [type aliases](#type-aliases)
   - [Failures](#failures): [`fail`](#fail), [checking a failure](#checking-a-failure), [reading a file](#reading-a-file)
3. **Shell, agents and scopes**
   - [Shell](#shell): [shell lines](#shell-lines), [quoted interpolation](#quoted-interpolation), [`sh`](#sh), [command results](#command-results)
   - [Agents](#agents): [making an agent](#making-an-agent), [calling an agent](#calling-an-agent), [results and spend](#results-and-spend), [sessions](#sessions), [procs as tools](#procs-as-tools)
   - [Jails and scopes](#jails-and-scopes): [jails](#jails), [`with`](#with), [worktrees](#worktrees), [env overlays](#env-overlays), [teardown](#teardown)
   - [Parallel](#parallel): [branches](#branches), [`max`](#max), [fail-fast](#fail-fast)
4. **Services and the daemon**
   - [Services](#services): [slots](#slots), [the run parameter](#the-run-parameter), [payloads](#payloads)
   - [Triggers](#triggers): [`interval`](#interval), [`daily`](#daily), [`hourly`](#hourly), [`monthly`](#monthly), [`fswatch`](#fswatch), [`webhook`](#webhook), [`manual`](#manual)
   - [Tracker plugins](#tracker-plugins): [importing a plugin](#importing-a-plugin), [claims](#claims), [hooks](#hooks), [actions](#actions)
   - [Queues](#queues): [lanes](#lanes), [priority and weight](#priority-and-weight)
   - [The daemon](#the-daemon): [controlling services](#controlling-services), [queue capacity at run time](#queue-capacity-at-run-time), [reload and quit](#reload-and-quit), [another daemon](#another-daemon)
   - [Where to go next](#where-to-go-next)

## A first program

A program is a service: a name, the kind of trigger that runs it, and an `on_run` slot holding what to do. A `$` line hands the rest of the line to the shell. This one runs only when you ask for it:

```afk
import "svc:manual"

hello :: service(manual) {
  on_run proc(_run) {
    $ echo "hello, world"
  }
}
```

Save it as `~/.config/afkd/daemon.afk`, start the daemon with a bare `afkd`, and run it from another terminal:

```sh
afk run hello
```

The smallest scheduled service is the same shape with a different trigger. The daemon runs it every 30 minutes, with nobody asking:

```afk
import "svc:interval"

heartbeat :: service(interval) {
  every 30m

  on_run proc(_run) {
    $ echo "still alive at $(date +%H:%M)"
  }
}
```

Most services mix shell lines, agents and code. This one runs the tests at 02:30 every night, hands a failure to an agent, and commits and pushes the agent's fix:

```afk
import "ai:claude"
import "svc:daily"

fixer :: agent(claude) { timeout 1h }

nightly :: service(daily) {
  at       "02:30"
  work_dir "/srv/app"

  // Run every slot on the host, with no jail.
  jail unconfined

  on_run proc(_run) {
    r := sh("cargo test", timeout=30m)
    match r {
      Ok(_) => return
      Err(t) => match ask fixer("Fix it: #{t.stderr}") {
        Ok(_) => {}
        Err(e) => fail(e.message)
      }
    }
    $ git commit -am "fix tests"
    $ git push
  }
}
```

Full rules: [services](reference.md#10-services), [the `manual` trigger](reference.md#118-manual), [the `interval` trigger](reference.md#112-interval), [the `daily` trigger](reference.md#113-daily), [agents and replies](reference.md#7-agents-and-replies).

## Files, packages and imports

A config is a tree of `.afk` files. The entry file is `daemon.afk`; its directory is the config root, and every `.afk` file directly in it belongs to package `main`. Any other directory is a package of its own, named by its path from the config root (`clients/acme`), and no file names its package. An import binds the last segment of that path.

```text
~/.config/afkd/
  daemon.afk           package main
  shared/lanes.afk     package shared
```

`import "shared"` loads the package in `shared/`, by its path from the config root, and its names are then read as `shared.name`. Every top-level name in a package is visible to all of its files and to every file that imports it. `import "@scope/name"` imports an installed plugin instead.

`import "std:fs"` imports a package of the library, afkd's `std` collection, and `import "afkd"` the runtime's own package. Nothing outside the keywords and the prelude (`sh`, `len`, …) is there without an import: `afkd` holds the runtime's types, such as `afkd.Run`, and the calls that steer the daemon, such as `afkd.start`; `std:fs`, `std:git`, `std:env`, `std:time`, `std:int`, `std:float`, `std:bool`, `std:duration`, `std:json`, `std:io`, `std:os`, `std:re`, `std:math`, `std:csv`, `std:net`, `std:path`, `std:str`, `std:rnd`, `std:fn`, `std:list`, `std:map`, `std:result` and `std:test` hold `fs.read_file`, `git.fetch`, `env.get`, `time.sleep`, `int.from_str`, `float.from_str`, `bool.from_str`, `duration.to_str`, `json.decode`, `io.read_line`, `os.which`, `re.match`, `math.round`, `csv.decode`, `net.http_get`, `path.join`, `str.split`, `rnd.uuid_v4`, `fn.partial`, `list.push`, `map.keys`, `result.is_ok` and `test.fake_sh`; and each service kind comes from its own package of the `svc` collection: `svc:interval`, `svc:daily`, `svc:hourly`, `svc:monthly`, `svc:manual`, `svc:fswatch` and `svc:webhook`. Each file imports what it uses, and `as` renames any import, a package's or a plugin's as well as a std one's, so a package of your own named `fs` sits beside `import "std:fs" as std_fs`. None of these names is reserved but `test`, the word of a test block, which `import "std:test"` binds as it is and no other import may. A std name used without its import is an error naming the import to add.

<!-- validate: file daemon.afk -->
```afk
// daemon.afk
import "svc:daily"

import "shared"

nightly :: service(daily) {
  at "02:30"

  work_dir shared.REPO
  queue    shared.heavy

  on_run proc(_run) {
    $ cargo test --release
  }
}
```

<!-- validate: file shared/lanes.afk -->
```afk
// shared/lanes.afk
REPO :: "/srv/app"

heavy :: queue { capacity 1 }
```

Full rules: [packages](reference.md#121-packages), [`import`](reference.md#124-import).

## Comments

`//` runs to the end of the line. `/* ... */` spans lines and nests, so commenting out a block that already holds one still works. `#` is not a comment: it only opens `#{...}` interpolation. On a `$` line everything after the `$` belongs to the shell, the shell's own `#` comments included.

```afk
// The nightly build. A line comment runs to the end of the line.

import "std:int"
import "svc:daily"

/* A block comment spans lines,
   /* nests, */
   and ends here. */

BUILD :: 42
TAG   :: "build #{int.to_str(BUILD)}" // `#` opens interpolation and nothing else

nightly :: service(daily) {
  at "02:30"

  on_run proc(_run) {
    $ echo #{TAG}   # the shell's comment, not afkd's
  }
}
```

Full rules: [comments](reference.md#12-comments).

## Literals

### Strings and interpolation

A string is `"..."` on one line, with the escapes `\"`, `\\`, `\n` and `\t`. `#{expr}` inserts a `str`, and `##{` writes a literal `#{`. An int, float, duration, bool, `time.Time` or enum becomes text through `int.to_str`, `float.to_str`, `duration.to_str`, `bool.to_str`, `time.to_str` or `str.from_enum`, as in `#{int.to_str(n)}`. `$NAME` is never touched: it reaches the shell or the agent as written.

`+` joins no strings: a string is built with `#{…}`, as in `"#{BASE}/api"`.

```afk
import "std:duration"
import "std:int"
import "svc:manual"

CITY     :: "Zürich"
TRIES    :: 3
GREETING :: "Grüezi from #{CITY}\n"
QUOTED   :: "say \"done\" when done\tthen stop"
PROGRESS :: "try #{int.to_str(TRIES - 1)} of #{int.to_str(TRIES)}, every #{duration.to_str(90s)}"
TEMPLATE :: "write ##{CITY} to get #{CITY}"
SCRATCH  :: "ls -la $AFKD_SCRATCH_DIR"

hello :: service(manual) {
  on_run proc(_run) {
    $ printf %s #{GREETING}
    $ echo #{QUOTED} #{PROGRESS} #{TEMPLATE}
    _ = sh(SCRATCH)
  }
}
```

On a `$` line, `#{x}` is shell-quoted into exactly one argument, or quoted as text of the `"…"` or `'…'` it is written in, so the value can hold spaces, quotes and `;` safely. Everywhere else it is inserted as is: a command built from data passes its values as the items of an `exec` list instead (see [`sh`](#sh)).

Full rules: [strings](reference.md#18-strings).

### Backtick strings

A run of backticks on its own line opens a multi-line string, and the same run on its own line closes it. The closer's indentation is stripped from every line, so the text can sit indented in the code. Interpolation works as in `"..."`. Text that holds single backticks uses a double fence.

```afk
import "ai:claude"
import "std:int"
import "svc:manual"

TRIES :: 3

TASK :: `
  Implement task/README.md, try #{int.to_str(TRIES)}.
  Keep the change small, and run the tests before you stop.
  `

REVIEW :: ``
  Read the diff and say "looks good" when it is.
  Start the reply with `## Verdict`, then one line on why.
  ``

coder :: agent(claude) { timeout 1h }

develop :: service(manual) {
  // Run every slot on the host, with no jail.
  jail unconfined

  on_run proc(_run) {
    match ask coder(TASK) {
      Ok(_) => {}
      Err(e) => fail("coder: #{e.message}")
    }
    match ask coder(REVIEW) {
      Ok(_) => {}
      Err(e) => fail("coder: #{e.message}")
    }
  }
}
```

Full rules: [strings](reference.md#18-strings).

### Integers and durations

Integers are decimal, with `_` allowed between digits; negative ones use `-`. A duration is one or more parts, each an integer and a unit, with nothing between them: the units are `d` (24 hours), `h`, `m`, `s` and `ms`, largest first and each once, as in `500ms`, `7d` or `1h30m`. A part may exceed the next unit up, so `90m` and `1h30m` are the same length. Out of order (`30m1h`), repeated (`1h2h`) or with a blank inside (`1h 30m`) is an error whose hint writes the right spelling. Where a schedule allows it, `lo~hi` is a jitter range, and each wait is picked at random inside it.

```afk
import "std:duration"
import "std:int"
import "svc:interval"

MAX_LINES :: 1_000
OFFSET    :: -5
GRACE     :: 500ms
BUDGET    :: 90m

poller :: service(interval) {
  every 1m~3m

  on_run proc(_run) {
    $ ./poll --max #{int.to_str(MAX_LINES)} --offset #{int.to_str(OFFSET)} --grace #{duration.to_str(GRACE)} --budget #{duration.to_str(BUDGET)}
  }
}
```

Full rules: [literals](reference.md#17-literals).

### Booleans

`true` and `false`, and nothing else is a bool: conditions take only bools, so an empty string or a zero is never false. `&&`, `||` and `!` combine them.

```afk
import "svc:manual"

VERBOSE :: true
DRY_RUN :: false

ship :: service(manual) {
  autostart false

  on_run proc(_run) {
    if VERBOSE && !DRY_RUN {
      $ echo "shipping for real"
    }
  }
}
```

Full rules: [literals](reference.md#17-literals).

### Lists and maps

A list is `[a, b, c]` and a map is `{ key: value }`, with commas between items. On one line there is no trailing comma; spread over lines, every item ends with one, the last included. Items share one type, and map keys are strings or an enum's members, as its type says: a bare key is its own spelling, and a key that is not an identifier is quoted.

```afk
import "svc:manual"

CHECKS :: ["cargo fmt --check", "cargo clippy", "cargo test"]

SITES :: { blog: "/srv/blog", shop: "/srv/shop", "web-ui": "/srv/web-ui" }

ci :: service(manual) {
  on_run proc(_run) {
    for check in CHECKS {
      match sh(check, timeout=10m) {
        Ok(_) => {}
        Err(r) => fail("#{check}: #{r.message}")
      }
    }
    $ ls #{SITES["blog"] ?? ""} #{SITES["web-ui"] ?? ""}
  }
}
```

Full rules: [literals](reference.md#17-literals), [lists and maps](reference.md#23-lists-and-maps).

## Locals and constants

A top-level `NAME :: value` is a constant: worked out once, at load, and never changed. Constants may use each other in any order. A constant may call a top-level proc or a std function that computes, which runs at load: `USER :: str.lower(env.get("USER") ?? "afkd")` ([calls at load](reference.md#52-constants)). Inside a slot or a proc, `name := value` declares a local. A name is immutable unless it is declared `mut`: `mut name := value` declares one that `=` assigns again, `attempt = attempt + 1`, and a change to a name without the `mut` is a load error, `` `name` is not mut ``. No name a program declares, a local, a parameter, a loop variable, a name a `match` arm binds, a local definition or a top-level declaration, may reuse a name already in scope, whether a local's, the package's, an import's or the prelude's, so nothing is ever shadowed.

```afk
import "std:int"
import "svc:manual"

REPO   :: "/srv/app"
TARGET :: "staging"
TRIES  :: 3

deploy :: service(manual) {
  work_dir REPO

  on_run proc(_run) {
    mut attempt := 1
    mut target := TARGET
    for _ in 0..<TRIES {
      match exec(["./deploy", target]) {
        Ok(_) => return
        Err(_) => {}
      }
      attempt = attempt + 1
      target = "#{TARGET}-#{int.to_str(attempt)}"
    }
    fail("no target took the deploy")
  }
}
```

Full rules: [constants](reference.md#52-constants), [locals](reference.md#43-locals).

### Inference and annotation

Constants take their type from the value and are never annotated. A local takes its type from its value too, or carries one, `reply: result[str, claude.Error] = ask coder(task)`, which its value must fit; `afk fmt` keeps that annotation. Parameters are: each one has a type (`cmd: str`), a default whose value gives the type (`tries := RETRIES`, `~pause := 5s`), or both where the value alone would not give it (`~labels: list[str] = [ ]`, since an empty list says nothing of its items), and a proc that returns a value says so with `-> T`. A `~` makes a parameter named-only, so a caller writes `pause=30s`.

```afk
import "std:int"
import "std:time"
import "svc:manual"

RETRIES :: 3

retry :: proc(cmd: str, tries := RETRIES, ~pause := 5s) -> bool {
  for _ in 0..<tries {
    match sh(cmd) {
      Ok(_) => return true
      Err(_) => {}
    }
    time.sleep(pause)
  }
  false
}

tests :: service(manual) {
  on_run proc(_run) {
    passed := retry("cargo test", pause=30s)
    if !passed {
      fail("cargo test failed #{int.to_str(RETRIES)} times")
    }
  }
}
```

Full rules: [inference and annotation](reference.md#211-inference-and-annotation).

### Value semantics

Every value is copied when it is assigned and when it is passed, so nothing is shared between two names. A proc changes its caller's variable only through a parameter declared `mut`, which the caller passes with `mut`, `note(mut steps)`: the call copies the variable in and, when it returns, copies the parameter's final value back out. A collection is changed through the `mut` name that holds it, and `mut` covers the whole value, its fields and items at any depth: `m["key"] =` for any key, `m[name] =` for a computed one, `map.delete(mut m, key)` to remove one, `list.push(mut xs, item)` to append and `xs[i] =` to replace.

```afk
import "std:int"
import "std:list"
import "std:map"
import "svc:manual"

note :: proc(mut steps: list[str]) {
  list.push(mut steps, "bench")
  $ echo #{int.to_str(len(steps))} steps in the caller's list
}

tidy :: service(manual) {
  on_run proc(_run) {
    a := ["fmt", "clippy"]
    mut b := a
    list.push(mut b, "test")
    b[0] = "fmt --check"
    note(mut b)

    mut dirs := { blog: "/srv/blog", shop: "/srv/shop" }
    name := "docs"
    dirs["blog"] = "/srv/blog-v2"
    dirs[name] = "/srv/docs"
    map.delete(mut dirs, "shop")

    $ echo #{int.to_str(len(a))} #{int.to_str(len(b))} #{int.to_str(len(dirs))} #{dirs["blog"] ?? "none"}
  }
}
```

This prints `4 steps in the caller's list`, then `2 4 2 /srv/blog-v2`: `a` kept its two items, and `note(mut b)` grew `b` itself, which holds four.

Full rules: [value semantics](reference.md#212-value-semantics).

## Types

### Built-in types

Every expression has a type, known at load. Eight are built in:

| Type | Values | Written |
| --- | --- | --- |
| `int` | whole numbers | `3`, `-1`, `1_000` |
| `float` | 64-bit doubles, never NaN or infinite | `0.92`, `-1.5` |
| `bool` | truth values | `true`, `false` |
| `str`    | text | `"..."`, or a backtick string |
| `duration` | lengths of time | `500ms`, `30s`, `4h` |
| `list[T]` | ordered items of one type | `[ "a", "b" ]` |
| `map[K, V]` | keys of type `K`, a `str` or an enum, to values of type `V` | `{ blog: "/srv/blog" }` |
| `result[T, E]` | a `T` that worked or an `E` that did not | `Ok(3)`, `Err("no lane")` |

```afk
import "std:bool"
import "std:duration"
import "std:int"
import "svc:manual"

OWNERS :: { blog: "ada", shop: "grace" }

announce :: proc(
  title: str,
  attempt: int,
  took: duration,
  ~passed: bool,
  ~tags: list[str],
  ~owners: map[str, str],
) {
  $ echo #{title} #{int.to_str(attempt)} #{duration.to_str(took)} #{bool.to_str(passed)} #{int.to_str(len(tags))} #{owners["blog"] ?? "nobody"}
}

release :: service(manual) {
  on_run proc(_run) {
    announce("v1.4", 2, 90s, passed=true, tags=["release", "web"], owners=OWNERS)
  }
}
```

The eight built-in types, `int`, `float`, `bool`, `str`, `duration`, `list`, `map` and `result`, are written in small letters. A config's own types and their enum members start with a capital and hold a small letter, `Ada_Case` as in `Http_Request` or not, `HttpRequest` and `HTTPRequest`; a name in capitals only, `HTTP_REQUEST`, is a constant's and an error.

Full rules: [the types](reference.md#21-the-types), [primitive types](reference.md#22-primitive-types), [lists and maps](reference.md#23-lists-and-maps).

### Enums

An enum is a closed set of names, declared with `Name :: enum { ... }`, its members cased as a type, `Ada_Case` by style. A value is `Member` wherever its type is known, as an argument, a return or one side of a comparison, and `Name.Member` anywhere else. An enum value is not a string: passing a string, or a member the enum does not have, is a load error, so a typo such as `ship(Prodution)` never reaches a run. `str.from_enum` gives a value's member's name.

```afk
import "std:str"
import "svc:manual"

Target :: enum { Staging, Production }
Verdict :: enum { Approved, Rejected }

ship :: proc(target: Target) {
  $ ./deploy #{str.from_enum(target)}
}

judge :: proc(passed: bool) -> Verdict {
  if passed {
    return Approved
  }
  Rejected
}

release :: service(manual) {
  on_run proc(_run) {
    ship(Staging)
    passed := match sh("cargo test") {
      Ok(_) => true
      Err(_) => false
    }
    if judge(passed) == Approved {
      ship(Target.Production)
    }
  }
}
```

afkd's and plugins' own sets are written the same way in code, `at=Top`, and in the call that makes an agent, `effort=High`, and in a setting as the bare word only, `keep_runs On_Fail`: a quoted `keep_runs "On_Fail"` is an error.

A member may carry values, each member its own: `Failed(str, int)` declares their types in order, `Failed("clippy is red", 101)` builds one, and a `match` reads them by position, `Failed(why, code)`. Members that carry nothing and members that carry values mix in one enum, so a build's state and why it failed are one value, not an enum beside a struct of optional fields. Two such values compare by member and values. `str.from_enum` gives the member's name alone, and what a member carries is read by matching it first.

Full rules: [enums](reference.md#24-enums).

### Structs

A struct is a named record, declared with `Name :: struct { ... }`. A literal names the fields it sets, and `.` reads one. A field may carry a default, `retries := 3` or `stage: Stage = Canary`, which a literal that leaves it out holds, and a `T?` field left out is `nil`; every other field is required. A proc field is a field like any other: `on_done: proc() = notify_done` holds a named proc by default, and `on_fail: proc()?` may be left out and called after a nil check. A struct is a value like any other: assigning it copies it.

```afk
import "svc:daily"

Repo :: struct {
  path: str,
  branch: str,
  checks: list[str],
}

APP :: Repo {
  path   "/srv/app"
  branch "main"
  checks "cargo test"
}

verify :: proc(repo: Repo) {
  $ git -C #{repo.path} checkout #{repo.branch}
  for check in repo.checks {
    match sh(check, timeout=30m) {
      Ok(_) => {}
      Err(r) => fail("#{check}: #{r.message}")
    }
  }
}

nightly_repo :: proc(path: str) -> Repo {
  branch := "nightly"
  Repo{ path, branch, checks: ["cargo test"] }
}

nightly :: service(daily) {
  at "02:30"

  on_run proc(_run) {
    mut release := APP
    release.branch = "release"
    verify(release)
  }
}
```

`APP` still reads `main` afterwards: `release` is a copy. A field filled from a local or parameter of its own name is written alone, as `nightly_repo` writes `Repo{ path, branch, checks: … }`.

A top-level constant of a struct is written as a settings body, the way an agent or a service is: the same constant, with the same value, read as `DEV_TEAM`, and `afk lint` asks for it where a literal stands (`afk fmt` writes it). A field left out holds its default or `nil`, a lone item is a list of one, and a proc field is written in place, as the proc `DEV_TEAM::on_done`.

<!-- validate: decl -->
```afk
Team :: struct {
  key: str,
  labels: list[str],
  tier := 2,
  note: str?,
  on_done: proc(),
}

DEV_TEAM :: Team {
  key    "DEV"
  labels "基盤"

  on_done proc() {
    $ echo "DEV is done — 完了"
  }
}
```

Full rules: [structs](reference.md#25-structs), [settings bodies](reference.md#53-settings-bodies).

### Nil and optional types

`nil` means "nothing here", and only a type that says so can hold it: `str?` is a string or `nil`, `Problem?` a `Problem` or `nil`. A plain `str` is never `nil`, so it needs no check. A `T?` is checked before it is used as a `T`: inside `if x != nil { ... }`, and after `if x == nil { return }`, `x` is a `T`. `??` gives the value to use when the left side is `nil`. `nil` only ever means absence, never a failure: a call that can fail reports it as an error value, below.

Reading a map key gives a `T?`, since the key may be missing, a constant's map too, and so does `env.get("NAME")`, since the variable may be unset. A key written out on a constant, `PORTS["web"]`, is also checked at load, so one the constant does not have is a load error. A map is read with brackets, whatever the key. An empty variable is a value: `""`.

```afk
import "std:env"
import "std:int"
import "svc:manual"

HOOK  :: env.get("HOOK_URL") ?? "http://localhost:8788"
PORTS :: { web: 8080, api: 9090 }

Problem :: struct { reason: str }

check :: proc(port: int) -> Problem? {
  if port < 1024 {
    return Problem{ reason: "port #{int.to_str(port)} needs root" }
  }
  nil
}

probe :: service(manual) {
  on_run proc(_run) {
    ports := PORTS
    name := "metrics"
    port := ports[name] ?? 9100
    problem := check(port)
    if problem != nil {
      fail(problem.reason)
    }
    $ echo #{HOOK} #{int.to_str(port)} #{int.to_str(PORTS["web"] ?? 80)}
  }
}
```

Full rules: [optional types and nil](reference.md#26-optional-types-and-nil).

### Handle types

A handle is an item a plugin hands you, such as a card from a tracker. Its type is declared by the plugin and named under the plugin's leaf, here `kanban.Card`. A handle has read-only fields, it can be passed and returned like any value, and it never comes from a literal: it arrives as a slot parameter or from an action.

```afk
import "@acme/kanban"

triage :: service(kanban) {
  board     "Engineering"
  api_key   "REPLACE_ME"
  token     "REPLACE_ME"
  pick_from "Inbox"

  on_run proc(_run, card) {
    note(card)
  }
}

note :: proc(card: kanban.Card) {
  match kanban.comment(card, "On it: #{card.key}") {
    Ok() => {}
    Err(err) => fail(err.message)
  }
}
```

Full rules: [plugin handle types](reference.md#210-plugin-handle-types).

### The runtime types

What the runtime itself hands you has a type in `import "afkd"`, a webhook's request in `import "svc:webhook"`, and each agent kind's types in its `ai` package, `import "ai:claude"` and `import "ai:codex"`:

| Type | Fields | Comes from |
| --- | --- | --- |
| `afkd.Run` | `id`, `scratch_dir`, `machine`, `service`, `instance` | the first parameter of every run slot; a script's `main` takes none |
| `afkd.Outcome` | `duration`, `error` | every service's `on_fail`, and the finishing slots of tracker kinds |
| `afkd.Scope` | `cleanup` | the calls `with` enters, and what a config's own withable proc gives |
| `webhook.Request` | `method`, `path`, `body`, `headers` | a webhook's `on_run` |
| `afkd.Service` | `name` | `self`, and a service's name |
| `claude.Agent`, `claude.Session` | `cost`, `turns`, `duration` | a claude agent's name, and `claude.session` |
| `codex.Agent`, `codex.Session` | `turns`, `duration` | a codex agent's name, and `codex.session` |
| `afkd.Jail` | none | a jail's name |
| `afkd.Queue` | none | a queue's name |

What a call returns is a type of its own: every call that can fail returns a `result[T, E]`, `Ok` of the value or `Err` of its package's error, a `result[nil, E]` when it gives nothing, and `sh` a `result[afkd.Process_Result, afkd.Process_Error]`:

| Type | Fields | Comes from |
| --- | --- | --- |
| `afkd.Process_Result` | `stdout`, `stderr`, `duration` | the `Ok` of `sh`, `exec`, `git.fetch` and a `$` command used as a value |
| `afkd.Process_Error` | `message`, `code`, `stdout`, `stderr`, `duration` | their `Err` |
| `fs.Error` | `message`, `path` | the `Err` of `fs.read_file`, `fs.list_dir`, `fs.glob`, `fs.stat` and `fs.sha256`, and of `fs.make_dir`, `fs.write_file`, `fs.remove_file`, `fs.remove_dir`, `fs.copy`, `fs.move`, `fs.append_file` and `fs.symlink` |
| `afkd.Daemon_Error` | `message`, `service` | the `Err` of every `afkd` call to the daemon |
| `git.Error` | `message` | the `Err` of `git.is_merged`, `git.rev_parse`, `git.current_branch`, `git.is_clean` and `git.changed_files`, and of the `git` writes |
| `time.Error` | `message` | `time.parse`'s `Err` |
| `int.Error` | `message` | `int.from_str`'s `Err` |
| `float.Error` | `message` | `float.from_str`'s `Err` |
| `bool.Error` | `message` | `bool.from_str`'s `Err` |
| `json.Error` | `message`, `path` | the `Err` of `json.decode` |
| `re.Error` | `message` | the `Err` of `re.match`, `re.find_all` and `re.replace` |
| `csv.Error` | `message`, `line`, `column` | the `Err` of `csv.decode` and `csv.decode_rows` |
| `net.Http_Error` | `message` | the `Err` of `net.http_get`, `net.http_post` and `net.http_request` |
| `claude.Error`, `codex.Error` | `message` | the `Err` of a call to an agent of that kind |
| `afkd.Error` | `message` | an `afkd.Outcome`'s `error`, which is an `afkd.Error?` |
| `kanban.Error` | `message` | the `Err` of every action of a plugin, here `kanban`'s |

`afkd.Scope` is the one exception: it is valid only directly after `with`, so no parameter or field type may name it, and the only return type that may is a declared proc's one, which makes that proc a withable ([`with`](#with)). The rest, results and errors included, go anywhere a type goes. No type fits every agent: a parameter that takes one names its kind, so `consult` below takes only a claude agent, and a codex one passed to it is a load error naming both kinds.

```afk
import "afkd"
import "ai:claude"
import "svc:manual"

reviewer :: agent(claude) {
  timeout 20m
  model   "opus"
}

consult :: proc(who: claude.Agent, question: str) -> str {
  ok(ask who(question)) ?? ""
}

record :: proc(svc: afkd.Service, run: afkd.Run, answer: str) {
  $ echo #{svc.name} #{run.id} #{answer} >> #{run.scratch_dir}/review.log
}

review :: service(manual) {
  // Run every slot on the host, with no jail.
  jail unconfined

  on_run proc(run) {
    answer := consult(reviewer, "Is the diff in #{run.scratch_dir} safe to ship?")
    record(self, run, answer)
  }
}
```

Full rules: [runtime and agent types](reference.md#28-runtime-and-agent-types), [error types](reference.md#29-error-types), [std imports](reference.md#125-std-imports).

## Control flow

Statements run in order, top to bottom, and every condition is a `bool`. `if … else`, `match` and `with` also give a value where one stands: the last line of the block that runs.

### `if`

Braces are required and parentheses are not. `else` and `else if` go on the same line as the closing `}`. An `if` with an `else` is also a value, the last line of the branch that runs, as `where` below, and every branch gives one type. Without `else` it gives nothing, so used as a value it is a load error. A branch that ends in `return`, `break`, `continue` or `fail` gives no value and fits beside any other.

```afk
import "std:fs"
import "svc:manual"

TARGET :: "staging"

deploy :: service(manual) {
  on_run proc(_run) {
    if TARGET == "production" && fs.is_file("/srv/app/FREEZE") {
      fail("production is frozen")
    } else if TARGET == "staging" {
      $ ./deploy --fast #{TARGET}
    } else {
      $ ./deploy #{TARGET}
    }
    where := if TARGET == "production" { "live — 本番" } else { "a rehearsal" }
    $ echo deployed #{TARGET}, #{where}
  }
}
```

Full rules: [`if`](reference.md#45-if), [conditions and logical operators](reference.md#34-conditions-and-logical-operators).

### `for`

`for` walks a list, a map or a range. One name binds the item, or a map's value; a second name in front binds the index or the key, and `_` stands in for a name you do not need. Maps run in key order. `a..<b` counts from `a` up to `b - 1`, and it is the only range. There is no `while`, so every loop is bounded.

```afk
import "std:int"
import "std:time"
import "svc:daily"

CHECKS :: ["build", "clippy", "test"]
SITES  :: { blog: "/srv/blog", shop: "/srv/shop" }

nightly :: service(daily) {
  at "02:30"

  on_run proc(_run) {
    for check in CHECKS {
      $ cargo #{check}
    }
    for i, check in CHECKS {
      $ echo step #{int.to_str(i + 1)} of #{int.to_str(len(CHECKS))}: #{check}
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
      $ echo pass #{int.to_str(n)}
    }
    for _ in 0..<3 {
      time.sleep(1s)
    }
  }
}
```

Each `#{...}` on a `$` line becomes exactly one shell argument, so a list item such as `"fmt --check"` would reach cargo as a single word. A command built from data goes through `sh` instead, which inserts values as they are ([shell lines](reference.md#410-shell-lines)).

Full rules: [`for`](reference.md#46-for).

### `break`

`break` leaves the innermost `for` at once.

```afk
import "svc:manual"

MIRRORS :: ["https://a.example", "https://b.example", "https://c.example"]

fetch :: service(manual) {
  on_run proc(_run) {
    mut got := false
    for mirror in MIRRORS {
      match exec(["curl", "-fsSO", "#{mirror}/release.tar.gz"]) {
        Ok(_) => {
          got = true
          break
        }
        Err(_) => {}
      }
    }
    if !got {
      fail("no mirror had the release")
    }
    $ tar -xzf release.tar.gz
  }
}
```

Full rules: [`break` and `continue`](reference.md#47-break-and-continue).

### `continue`

`continue` ends the innermost `for`'s iteration at once and goes on with the next, so a check that rules an item out needs no `if` around the rest of the body. After `if x == nil { continue }`, the rest of the body sees `x` as a value, as after `return`.

```afk
import "std:str"
import "svc:manual"

REPOS :: ["api", "", "# web — retired", "日本語-docs"]

pull :: service(manual) {
  on_run proc(_run) {
    for repo in REPOS {
      if repo == "" || repo |> str.starts_with("#") {
        continue
      }
      $ git -C /srv/#{repo} pull --ff-only
    }
  }
}
```

Like `break`, it never leaves a `parallel` branch. Full rules: [`break` and `continue`](reference.md#47-break-and-continue).

### `return`

A bare `return` ends a slot early, and the run succeeds. In a proc that returns nothing, it ends the proc and the caller carries on. In a proc that returns a value, `return value` leaves early with it, and the value the body ends on needs no `return` ([return values](#return-values)).

```afk
import "std:fs"
import "svc:daily"

LOGS :: ["/var/log/app/web.log", "/var/log/app/worker.log"]

rotate :: proc(path: str) {
  if !fs.is_file(path) {
    return
  }
  $ mv #{path} #{path}.1
}

rotate_logs :: service(daily) {
  at "04:00"

  on_run proc(_run) {
    if fs.is_file("/srv/app/MAINTENANCE") {
      return
    }
    for path in LOGS {
      rotate(path)
    }
  }
}
```

Full rules: [`return`](reference.md#48-return).

### `match`

`match` runs the one arm whose pattern takes its value: an enum's member, or a result's `Ok` or `Err` ([results](#results)). A member that carries values names a place for each, `Failed(why, _)`, binding what it carries; `_` binds nothing. Every case needs an arm, or a last `_` arm takes the rest, and a case left out is a load error. A `match` each of whose arms returns or fails ends the path, as `return` does. A `match` is also a value, the value of the arm that runs, as in `owner` below: every arm gives one type, and an arm that returns or fails fits beside any.

```afk
import "svc:manual"

Level :: enum { Low, Medium, High }

notify :: proc(level: Level, site: str) {
  match level {
    Low => $ echo #{site} is calm
    Medium => $ ./notify --channel ops #{site}
    _ => {
      $ ./page --owner #{site}
      $ echo paged about #{site} — 呼び出し
    }
  }
}

owner :: proc(level: Level) -> str {
  match level {
    High => "on-call — 当番"
    _ => "ops"
  }
}

alert :: service(manual) {
  on_run proc(_run) {
    notify(High, "blog")
    $ echo told #{owner(High)}
  }
}
```

Full rules: [`match`](reference.md#414-match).

## Procs

A proc is a named, typed sequence of statements, declared as `name :: proc(params) -> T { ... }` and called like a function. A proc may call itself, directly or through others, with at most 256 proc calls open at once, and a call past that fails the run.

### Parameters

Every parameter has a type, a default, or both, and the ones with defaults come after the ones without. A parameter is the proc's own copy: changing it never changes the caller's value, unless it is declared `mut`, which makes it the variable the caller passes with `mut` (see [value semantics](#value-semantics)).

```afk
import "std:bool"
import "svc:manual"

notify :: proc(channel: str, text: str, urgent := false) {
  $ ./notify --urgent=#{bool.to_str(urgent)} #{channel} #{text}
}

backup :: service(manual) {
  on_run proc(_run) {
    notify("ops", "backup started")
    match sh("./backup") {
      Ok(_) => {}
      Err(_) => {
        notify("ops", "backup failed", true)
        fail("backup failed")
      }
    }
  }
}
```

Full rules: [parameters](reference.md#62-parameters).

### Named arguments

A `~` before a parameter makes it named-only, so the caller names it, `via="slack"`. A named-only parameter may be required, like `~via: str`, or have a default, like `~retries := 2`. The standard library works the same way: `sh("./smoke-test", timeout=10m)`.

```afk
import "std:bool"
import "std:int"
import "svc:manual"

notify :: proc(channel: str, text: str, urgent := false, ~via: str, ~retries := 2) {
  $ ./notify --via #{via} --retries #{int.to_str(retries)} --urgent=#{bool.to_str(urgent)} #{channel} #{text}
}

release :: service(manual) {
  on_run proc(_run) {
    notify("ops", "release started", via="slack")
    match sh("./smoke-test", timeout=10m) {
      Ok(_) => {}
      Err(_) => {
        notify("ops", "smoke test failed", true, via="pager", retries=5)
        fail("smoke test failed")
      }
    }
  }
}
```

Full rules: [parameters](reference.md#62-parameters), [calls](reference.md#37-calls).

### Return values

`-> T` names the type a proc returns, and the body's last line is the value it returns, as `failed` below. `return value` leaves early with one, and every path ends on its value, a `return` or a `fail`. A last line that gives nothing, such as a `$` line, is a load error, and `afk fmt` drops a `return` that ends the body. An enum works as a return type too. A proc without `-> T` returns nothing, so it can only be called as a statement.

```afk
import "std:int"
import "svc:manual"

CHECKS :: ["cargo fmt --check", "cargo clippy", "cargo test"]

count_failures :: proc(checks: list[str]) -> int {
  mut failed := 0
  for check in checks {
    match sh(check, timeout=20m) {
      Ok(_) => {}
      Err(_) => failed = failed + 1
    }
  }
  failed
}

Decision :: enum { Ship, Hold }

verdict :: proc(failed: int) -> Decision {
  if failed == 0 {
    return Ship
  }
  Hold
}

release :: service(manual) {
  on_run proc(_run) {
    failed := count_failures(CHECKS)
    if verdict(failed) == Hold {
      fail("#{int.to_str(failed)} of #{int.to_str(len(CHECKS))} checks failed")
    }
    $ ./ship
  }
}
```

Full rules: [`return`](reference.md#48-return), [calling a proc](reference.md#63-calling-a-proc).

### Missing values

A proc that may find nothing returns a `T?` and lets its caller check it. One that always has an answer gives a fallback with `??` instead, as in [nil and optional types](#nil-and-optional-types). `map.has_key(m, key)` asks whether a key is there before you read it, and `list.contains(xs, item)` whether a list holds an item. A missing value is not a failure: a map key that is not there and a list index past the end, `xs[5]`, or below `0`, are `nil` as well, read with `??` or a check against `nil`. Only a write to an index the list lacks, `xs[5] = v`, fails the run.

```afk
import "std:map"
import "svc:manual"

OWNERS :: { blog: "ada", shop: "grace" }

owner_of :: proc(owners: map[str, str], site: str) -> str {
  owners[site] ?? "ops"
}

page :: service(manual) {
  on_run proc(_run) {
    for site in ["blog", "docs"] {
      if !(OWNERS |> map.has_key(site)) {
        $ echo #{site} has no owner, paging ops
      }
      $ ./page #{owner_of(OWNERS, site)} #{site}
    }
  }
}
```

Full rules: [fallback](reference.md#35-fallback), [optional types and nil](reference.md#26-optional-types-and-nil).

### Results

A proc whose work can fail returns a `result[T, E]`: `Ok(value)` when it worked and `Err(error)` when it did not, where `E` is any type, a `str` here. The caller reads it with `match`, one arm for each case, or with `ok(…) ??`, where `ok` gives the `Ok` value, or `nil` on an `Err`, and `??` a fallback for that `nil`, so the error is dropped where it shows. A result has no fields and never compares, and `??` takes no result on its left, so those two are how it is read.

```afk
import "std:int"
import "svc:manual"

PORTS :: { blog: 8789, shop: 8790 }

port_of :: proc(site: str) -> result[int, str] {
  port := PORTS[site] ?? 0
  if port == 0 {
    return Err("no port for #{site}")
  }
  Ok(port)
}

serve :: service(manual) {
  on_run proc(_run) {
    match port_of("blog") {
      Ok(port) => $ ./serve --port #{int.to_str(port)}
      Err(e) => fail(e)
    }
    fallback := port_of("ドキュメント") |> ok ?? 9100
    $ echo docs on #{int.to_str(fallback)}
  }
}
```

Full rules: [results](reference.md#213-results), [`match`](reference.md#414-match).

### Procs as values

A proc's name is also a value, of a type written like its signature: `proc(dir: str) -> bool`. Pass one to another proc, keep it in a struct field or a list, and call it exactly as you call the proc it holds, `~` arguments and defaults included. A positional parameter's name does not count, so `lint` fits wherever a `proc(dir: str) -> bool` goes, whatever the names. A default is written `= _` in the type, `proc(cmd: str, tries: int = _, ~pause: duration = _) -> bool`, and a call through the value may leave that argument out: the proc it holds fills in its own default. An optional `proc(name: str)?` is `nil` until you pass one, and is checked before it is called.

```afk
import "svc:manual"

Check :: struct {
  name: str,
  run: proc(dir: str) -> bool,
}

CHECKS :: [Check{ name: "lint", run: lint }, Check{ name: "test", run: run_tests }]

lint :: proc(dir: str) -> bool {
  match exec(["cargo", "clippy", "--manifest-path", "#{dir}/Cargo.toml"]) {
    Ok(_) => true
    Err(_) => false
  }
}

run_tests :: proc(dir: str) -> bool {
  match exec(["cargo", "test", "--manifest-path", "#{dir}/Cargo.toml"], timeout=20m) {
    Ok(_) => true
    Err(_) => false
  }
}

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

page :: proc(name: str) {
  $ ./page ops "#{name} stayed red"
}

release :: service(manual) {
  on_run proc(_run) {
    run_all("/srv/app", page)
    $ ./ship
  }
}
```

`sh`, the standard library, plugin actions and agents are not proc values: call those. Proc values never compare or interpolate. In the run tree, a call through a value shows the proc it ran.

`fn.partial`, from `import "std:fn"`, sets some of a proc's parameters and gives a proc value of the rest, so a proc that needs more than a type passes still goes where a value of that type does: with `report :: proc(run: afkd.Run, name: str)`, `run_all("/srv/app", fn.partial(report, run=run))` passes a `proc(name: str)`. The values are copied when `fn.partial` runs, never the variables.

Full rules: [proc types](reference.md#27-proc-types), [procs as values](reference.md#64-procs-as-values), [`fn.partial`](reference.md#66-fnpartial).

### Type aliases

A type written out in full, such as a proc type, gets a second name with `Name :: type`: a name cased as a type and a type after `::`, at the top level or in a block. The alias is the type it names, not a new one, so `retry` fits `Step` as it fits the type written out, and a `list[str]` fits `Paths`. An alias of a struct or an enum builds and names it as the type does, and another package reaches one as `shared.Step`. A mismatch, a struct literal or an enum member names the alias as the code wrote it, with a note that writes out what it stands for.

```afk
import "std:time"
import "svc:manual"

/// One step of a check: a command, tried until it passes.
Step  :: proc(cmd: str, tries: int = _, ~pause: duration = _) -> bool
Paths :: list[str]

retry :: proc(cmd: str, tries := 3, ~pause := 5s) -> bool {
  for _ in 0..<tries {
    match sh(cmd, timeout=20m) {
      Ok(_) => return true
      Err(_) => {}
    }
    time.sleep(pause)
  }
  false
}

make_all :: proc(step: Step, dirs: Paths) {
  for dir in dirs {
    if !step("make -C #{dir}") { fail("make failed in #{dir}") }
  }
}

build :: service(manual) {
  on_run proc(_run) {
    make_all(retry, ["/srv/blog", "/srv/ドキュメント"])
  }
}
```

Full rules: [aliases](reference.md#214-aliases).

## Failures

A run that fails stops where it failed, and the run tree marks it failed.

### `fail`

`fail(reason)` ends the run with that reason, any `str` expression, and `fail()` uses the reason `failed`. It is a prelude call that never returns: like `return`, it ends a path through a proc that returns a value, and the rest of a block after `if x == nil { fail(…) }` sees `x` as set. Its type is `!`: it never gives a value, so it also stands where one is expected, and `m[k] ?? fail("…")` is a plain value, with the `fail` run only when the key is missing. A proc of your own that never returns declares `-> !`, as `die :: proc(msg: str) -> ! { fail("died: #{msg}") }`, and a call of it stands and ends a path as `fail(…)` does. A failure inside a proc fails the caller's run too, and the caller cannot catch it.

```afk
import "std:fs"
import "svc:manual"

REPOS    :: ["/srv/web", "/srv/api"]
BRANCHES :: { "/srv/web": "main", "/srv/api": "release" }

pull :: proc(path: str) {
  if !fs.is_dir("#{path}/.git") {
    fail("#{path} is not a git checkout")
  }
  branch := BRANCHES[path] ?? fail("no branch for #{path}")
  $ git -C #{path} pull --ff-only origin #{branch}
}

update :: service(manual) {
  on_run proc(_run) {
    for path in REPOS {
      pull(path)
    }
  }
}
```

Full rules: [`fail`](reference.md#49-fail), [failure rules](reference.md#413-failure-rules).

### Checking a failure

No call fails the run by itself. A call that can fail returns a `result[T, E]`: `sh`, `exec` and `git.fetch` return a `result[afkd.Process_Result, afkd.Process_Error]`; an agent call, `fs.read_file`, `afkd.get_capacity`, `git.is_merged`, `git.rev_parse`, `git.current_branch`, `git.is_clean`, `git.changed_files`, `time.parse`, `int.from_str`, `float.from_str`, `bool.from_str`, `json.decode`, `fs.sha256`, the `re` calls, the `csv` decoders and the `net` calls return a `result[T, E]`; and the `fs` calls that change the disk, the `git` writes, the `afkd` calls that act on the daemon and plugin actions a `result[nil, E]`, `Ok()` when they worked. Wherever the call stands, the run carries on, and the failure is yours to handle: a failed call's result is an `Err`, read with `match` or given a fallback with `ok(…) ??`, and its error's `message` says why. To stop the run on one, match it and call `fail`. To ignore one on purpose, drop the value with `_ =`.

A call whose `result` is never used, standing alone as a statement, is a load error, with a hint that writes the `match` and the `_ =`; any other value never used is a warning, which `afk lint` reports. Only a `$` line on its own fails the run when its command fails, besides `fail` itself, a proc that failed, and run-time faults such as a write to an index out of range.

```afk
import "afkd"
import "std:fs"
import "std:git"
import "svc:manual"

check :: proc(r: result[afkd.Process_Result, afkd.Process_Error]) -> bool {
  match r {
    Ok(_) => true
    Err(e) => {
      $ notify "tests failed: #{e.message}"
      false
    }
  }
}

publish :: service(manual) {
  on_run proc(_run) {
    $ cargo build --release

    match git.fetch("origin", "main") {
      Ok(_) => {}
      Err(fetched) => fail("git fetch: #{fetched.message}")
    }

    match sh("docker stop old-web") {
      Ok(_) => {}
      Err(_) => $ echo no old container to stop
    }

    match fs.remove_dir("dist/old — 古い", recursive=true) {
      Ok() => {}
      Err(err) => $ echo kept #{err.path}: #{err.message}
    }

    if !check(sh("cargo test", timeout=20m)) {
      fail("tests failed")
    }

    // Remove the upload log if there is one: `_ =` drops a failure on purpose.
    _ = $ rm -f target/upload.log
    $ ./upload target/release/app
  }
}
```

`e.message` reads `exit status 101` for a failing test run, or `timed out after 20m`.

Full rules: [failure rules](reference.md#413-failure-rules), [results](reference.md#213-results), [error types](reference.md#29-error-types).

### Reading a file

`fs.read_file` returns a result: `Ok` of the file's text, or `Err` of why it could not be read, a reason such as `no such file`. A missing file never fails the run by itself: `match` the result to run one arm or the other, as below, or give a fallback with `ok(…) ??`, as in `ok(fs.read_file(NOTES)) ?? ""`, which is the text or an empty one.

```afk
import "std:fs"
import "svc:manual"

NOTES :: "/srv/app/RELEASE_NOTES.md"

publish :: service(manual) {
  on_run proc(_run) {
    match fs.read_file(NOTES) {
      Ok(notes) => {
        if len(notes) == 0 {
          fail("#{NOTES} is empty")
        }
        $ ./release --notes #{notes}
      }
      Err(_) => $ ./release
    }
  }
}
```

Full rules: [`fs`](reference.md#143-fs).

## Shell

There are two ways to run a command: a `$` line for the everyday case, and `sh` for a command that needs options, is held in a string or is built from data.

### Shell lines

A `$` line hands everything after `$ ` to `/bin/sh -c` as written, so `//`, `;`, `}` and `#` there belong to the shell. On its own line a `$` command is a statement, and a non-zero exit fails the run: the one statement that does, where an `sh(…)` call on its own does not. As the right side of `:=`, `=` or `return`, as in `status := $ git status --porcelain`, its value is the command's `result[afkd.Process_Result, afkd.Process_Error]`, read with `match` or `ok(…) ??` as [command results](#command-results) show, and a failure is yours to handle. A line ending in `\` continues on the next one, and the whole thing is still one command in one shell: a `cd` holds for the continued lines, not for the next `$` line. A `$` line takes no options and runs with `sh`'s defaults; a command that needs them is an `sh(…)` or `exec(…)` call, below. A `(` right after the `$` is the command's text, so `$(cd web && make)` is the same subshell as `$ (cd web && make)`.

```afk
import "svc:manual"

REPO :: "/srv/app"

build_site :: service(manual) {
  work_dir REPO

  on_run proc(_run) {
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

Full rules: [shell lines](reference.md#410-shell-lines).

### Quoted interpolation

On a `$` line, `#{x}` is shell-quoted into exactly one argument, so the value may hold spaces, quotes, `;` or any other text. Written inside the line's own `"…"` or `'…'`, it is part of that quoted word and is still only data: afkd escapes the value for that quote, so a `$(…)`, a backtick or a `'` in it stays text. A `#{…}` where the shell could still run its value is a load error with a hint that moves it out: inside `$(…)`, `${…}`, `$[…]`, backticks, `$'…'` or `$"…"`, right after an escaping `\`, a `$` or a `$name` inside `"…"`, after a shell comment's `#`, or in or after a here-document. Shell syntax you want, such as globs, pipes and `$VAR`, goes in the literal text of the line. Everywhere else, `#{x}` works as in [strings and interpolation](#strings-and-interpolation).

```afk
import "svc:manual"

NOTES   :: "/srv/Release Notes/日本語.md"
MESSAGE :: "ship it; then rest"

publish :: service(manual) {
  on_run proc(_run) {
    $ cp #{NOTES} #{NOTES}.bak
    $ cp #{NOTES} $AFKD_SCRATCH_DIR/
    $ wc -l $AFKD_SCRATCH_DIR/*.md
    $ echo #{MESSAGE} | tee $AFKD_SCRATCH_DIR/message.txt
    $ echo "shipped: #{MESSAGE}"
  }
}
```

`cp` gets the path with its space as one argument, `echo` prints `ship it; then rest` instead of running `then rest`, and the last `echo` gets `shipped: ship it; then rest` as one argument. The shell still expands `$AFKD_SCRATCH_DIR` and `*.md`.

Full rules: [shell lines](reference.md#410-shell-lines).

### `sh`

`sh(cmd)` is a function, and it takes `timeout`, `cwd`, `env`, `detached` and `capture` as named arguments. Its `cmd` is a string, which goes to `/bin/sh -c` as written, pipes, globs and `$VARS` included, and `#{x}` in it is inserted as is, without quoting: it is for shell syntax, like the whole commands in `CHECKS` below, and `afk lint` warns at a `#{x}` in it, with the safe form to write instead. `exec(argv)` takes the same named arguments and a list instead, a program and its arguments, `exec([ "docker", "stop", name ])`: no shell reads any item, and each one reaches the program as exactly one argument, so a value holding a space, a `;` or a `$` stays data. The run tree and run log show it as its command line, `docker stop 'my box'`. Every call is stopped after 10m unless it writes another `timeout`, and a `$` line, which takes none, always is; there is no "no limit", so a long command writes its bound in an `sh` or `exec` call. `detached=true` returns as soon as the command has started, has no timeout, and cannot take one.

```afk
import "svc:manual"

CHECKS :: ["cargo fmt --check", "cargo clippy -- -D warnings", "cargo test --workspace"]

ci :: service(manual) {
  work_dir "/srv/app"

  on_run proc(_run) {
    for check in CHECKS {
      match sh(check, timeout=20m) {
        Ok(_) => {}
        Err(r) => fail("#{check}: #{r.message}")
      }
    }
    if Err(e) := sh(
      "pnpm build",
      cwd="web",
      env={ NODE_ENV: "production" },
      timeout=10m,
      capture=false,
    ) {
      fail("command failed: pnpm build (#{e.message})")
    }
    _ = sh("./serve-preview --port 4321", detached=true)
    for name in ["preview old", "cache;stale"] {
      _ = exec(["docker", "rm", "-f", name], timeout=1m)
    }
  }
}
```

Full rules: [prelude](reference.md#142-prelude).

### Command results

`sh` returns a result: `Ok` of an `afkd.Process_Result`, its `stdout`, `stderr` and `duration`, when the program exited 0, and `Err` of an `afkd.Process_Error`, which has those three and a `message` and a `code` too, when it did not. It never fails the run by itself: match the result, as in [checking a failure](#checking-a-failure). `code` is `-1` when there is no exit status, as after a timeout (`message` is `timed out after 10m`), `127` when the program does not exist, and `capture=false` leaves `stdout` and `stderr` empty.

```afk
import "std:duration"
import "std:int"
import "svc:manual"

tidy_check :: service(manual) {
  work_dir "/srv/app"

  on_run proc(_run) {
    status := sh("git status --porcelain", timeout=30s)
    r := match status {
      Ok(p) => p
      Err(e) => fail(
        "git status exited #{int.to_str(e.code)} after #{duration.to_str(e.duration)}: #{e.message}\n#{e.stderr}",
      )
    }
    if len(r.stdout) == 0 {
      $ echo the tree is clean
      return
    }
    $ printf '%s' #{r.stdout} > $AFKD_SCRATCH_DIR/dirty.txt
    fail("uncommitted changes in /srv/app")
  }
}
```

Full rules: [results](reference.md#213-results), [error types](reference.md#29-error-types), [prelude](reference.md#142-prelude).

## Agents

An agent is a named, pre-tuned worker with a deadline: a coding agent you ask with a prompt and that works in the run's current directory.

### Making an agent

`name :: agent(claude) { ... }` declares one, at the top level and in a proc's block alike, its settings the block's lines; a local, `name := claude.agent(...)`, is made by a call. `claude` and `codex` are built in, each imported from its agent package like any other name: `import "ai:claude"` gives `agent(claude)` and `claude.agent(...)`, its types `claude.Agent`, `claude.Session`, `claude.Error` and `claude.Effort`, and `claude.session`. Every setting is a line of the block, or a named argument of the call: `timeout` (an hour by default), `model`, `effort` and `skills` for both kinds, and `permission_mode`, `allow` and `deny` for claude. A call writes a word as an enum's member, `effort=High`, and a list as a list, `allow=[ "Bash", "Read" ]`; a block writes `effort High` and `allow "Bash", "Read"`. An agent's own tools are what `allow` gives and `deny` takes away, each item a tool's name, `"Edit"`, or a rule, `"Bash(git push *)"`, that gives or takes the part of a tool it matches. With no `allow` the agent has every tool. `allow` bounds MCP tools too: an item names one by its full name or all of a server's by `"mcp__<server>__*"`, a full name bounds one tool only under a mode that refuses and is an error under `Bypass_Permissions`, a server no item names is never started, and `deny=[ "mcp__*" ]` takes them all away. An argument the kind does not take is a load error.

```afk
import "ai:claude"
import "ai:codex"
import "svc:manual"

builder :: agent(claude) {
  timeout         4h
  model           "opus"
  effort          High
  permission_mode Bypass_Permissions
  allow           "Bash", "Edit", "Read", "Write"
  deny            "Bash(git push *)"
}

reviewer :: agent(codex) {
  timeout 20m
  model   "gpt-5.1-codex"
  effort  High
}

develop :: service(manual) {
  work_dir "/srv/app"

  // Run every slot on the host, with no jail.
  jail unconfined

  on_run proc(_run) {
    match ask builder("Implement the task in TODO.md and run the tests.") {
      Ok(_) => {}
      Err(e) => fail("builder: #{e.message}")
    }
    match ask reviewer("Review the last commit and list anything unsafe.") {
      Ok(_) => {}
      Err(e) => fail("reviewer: #{e.message}")
    }
  }
}
```

Declared with `:=` instead, an agent is a local, made each time its code runs with the values it is given, so its model can be one the code picked. A local keeps no conversation of its own: its `session` stays `Fresh`, and a session made on it takes no key.

```afk
import "ai:claude"

pick :: proc(model: str) -> str {
  writer := claude.agent(model=model)

  ok(ask writer("write one line about #{model}")) ?? fail("no line")
}
```

Full rules: [making an agent](reference.md#71-making-an-agent), [agent settings](reference.md#72-agent-settings).

### Calling an agent

`ask coder(prompt)` runs the agent once on a string: an interpolated one, a backtick string, or a file read with `fs.read_file`. The prompt is the one argument, and a backtick prompt sits inside the parentheses, with the `)` on the line after its closing backtick. A call returns a `result[str, claude.Error]` and never fails the run by itself: a failed or timed-out call is an `Err`, so read it with `match ask coder(prompt) { Ok(said) => …; Err(e) => fail(e.message) }`, take the answer with a fallback, `ok(ask coder(prompt)) ?? ""`, or drop it with `_ =`. A call may pass `timeout`, `model` and `effort` for itself, `ask coder(prompt, model="opus", effort=High)`, and the next call uses the agent's own again. A different permission set or skills means a second agent, which a local can make with a value the code picked.

```afk
import "ai:claude"
import "std:fs"
import "std:int"
import "svc:manual"

PROMPTS :: "/srv/prompts"

coder :: agent(claude) { timeout 2h }

develop :: service(manual) {
  work_dir "/srv/app"

  // Run every slot on the host, with no jail.
  jail unconfined

  on_run proc(_run) {
    for attempt in 1..<4 {
      match sh("cargo test", timeout=20m) {
        Ok(_) => break
        Err(_) => {}
      }
      _ = ask coder("The tests fail. Implement task/README.md, try #{int.to_str(attempt)} of 3.")
    }
    match ask coder(`
      Write a commit message for the staged diff.
      Keep the subject under 72 characters.
      `
    ) {
      Ok(_) => {}
      Err(e) => fail("coder: #{e.message}")
    }
    mut review := ""
    match fs.read_file("#{PROMPTS}/review.md") {
      Ok(text) => review = text
      Err(err) => fail("cannot read #{err.path}: #{err.message}")
    }
    match ask coder(review) {
      Ok(_) => {}
      Err(e) => fail("coder: #{e.message}")
    }
  }
}
```

Full rules: [calling an agent](reference.md#73-calling-an-agent).

### Results and spend

A call's `Ok` holds the agent's final message, and its `Err` why it did not finish: `timed out after 15m`, or `no reply` when it ended with neither. What the agent has spent is read off the agent: `critic.cost`, `critic.turns` and `critic.duration` sum every call to it in the run, and start at `0.0`, `0` and `0s`. A codex agent has `turns` and `duration`, and a plugin's agent `duration`. Reading a field the kind lacks is a load error. A call through a parameter returns its kind's result too, since a parameter that takes an agent names its kind, `claude.Agent`, as in [the runtime types](#the-runtime-types).

```afk
import "ai:claude"
import "std:duration"
import "std:float"
import "std:int"
import "svc:manual"

critic :: agent(claude) {
  timeout 15m
  model   "sonnet"
}

review :: service(manual) {
  work_dir "/srv/app"

  // Run every slot on the host, with no jail.
  jail unconfined

  on_run proc(run) {
    match ask critic(`
      Is #{run.scratch_dir}/change.diff safe to ship?
      Answer with exactly yes or no.
      `
    ) {
      Ok(said) => {
        $ echo #{float.to_str(critic.cost)} #{int.to_str(critic.turns)} \
          #{duration.to_str(critic.duration)} \
          >> #{run.scratch_dir}/critic.log
        if said != "yes" { fail("it said: #{said}") }
      }
      Err(e) => fail("no answer: #{e.message}")
    }
    $ ./ship
  }
}
```

A call may name the type of its answer in brackets after the agent's name, `ask auditor[T](...)`, where `T` is JSON data (an agent takes no reply type of its own): a struct, an enum, a list, a map, an optional or a primitive. An enum whose members carry values is an `anyOf` of its members, and a reply decodes into the member it names, `{"Failed": {"0": "red", "1": 101}}` into `Failed("red", 101)`. afkd hands the agent's CLI a JSON schema of `T`, with the text of the `///` lines above a struct, an enum, a field or a member as its description, and a call's `Ok` holds a `T`: `ok(ask auditor[list[Finding]](prompt)) ?? [ ]` gives a fallback. A reply that is not JSON or does not fit `T` is an `Err` whose `message` says where, as in `the reply does not fit list[Finding]: value[0].line is "12", not an int`. The same JSON data is what `json.decode[T](text)` reads out of a text, its type in brackets as a call's is or the typed local's it goes to through `ok(…) ??`, `rows: list[Row] = ok(json.decode(text)) ?? [ ]`, and `json.encode(value)` writes as one, so a job posts a struct to an API as `json.encode(row)`.

```afk
import "ai:claude"
import "std:int"
import "svc:manual"

/// How much the finding matters: high for a crash waiting to happen.
Severity :: enum { Low, High }

/// One unchecked unwrap.
Finding :: struct {
  /// The file's path, from the repo root.
  file: str,
  /// The 1-based line of the unwrap.
  line: int,
  severity: Severity,
  /// Why it can panic, in one sentence.
  why: str,
}

auditor :: agent(claude) {
  timeout 15m
  model   "sonnet"
}

audit :: service(manual) {
  work_dir "/srv/app"

  // Run every slot on the host, with no jail.
  jail unconfined

  on_run proc(run) {
    mut findings: list[Finding] = []
    match ask auditor[list[Finding]]("List every unchecked unwrap in src/, one finding each.") {
      Ok(found) => findings = found
      Err(e) => fail("the auditor did not answer: #{e.message}")
    }
    for finding in findings {
      if finding.severity == High {
        $ echo #{finding.file}:#{int.to_str(finding.line)} #{finding.why} >> #{run.scratch_dir}/findings.txt
      }
    }
  }
}
```

Full rules: [results and spend](reference.md#74-results-and-spend).

### Sessions

`session=Fresh`, the default, starts every call cold. `session=Shared` keeps one conversation for the agent in each service that uses it. `session=Per_Item` gives each claimed card its own conversation, resumed when the card comes back, and is valid only in a service whose trigger claims work.

```afk
import "ai:claude"
import "svc:manual"

import "@acme/kanban"

worker :: agent(claude) {
  timeout 2h
  session Per_Item
}

pairing :: agent(claude) {
  timeout 30m
  session Shared
}

develop :: service(kanban) {
  board     "Engineering"
  api_key   "REPLACE_ME"
  token     "REPLACE_ME"
  pick_from "Up for Grabs"

  // Run every slot on the host, with no jail.
  jail unconfined

  on_run proc(_run, card) {
    match ask worker("Work on the card \"#{card.title}\". Pick up where you left off.") {
      Ok(_) => {}
      Err(e) => fail("worker: #{e.message}")
    }
  }
}

chat :: service(manual) {
  // Run every slot on the host, with no jail.
  jail unconfined

  on_run proc(_run) {
    said := ok(ask pairing("What did we decide about the cache last time?")) ?? ""
    $ echo #{said}
  }
}
```

The setting governs every call to the agent. Code that picks which calls share a conversation makes one as a value: `claude.session(agent)`, with no key or a `nil` one, starts a conversation that lasts the run, and `claude.session(agent, key=key)` resumes the one kept under `key` for this service and agent, across runs. Asking it, `ask chat(prompt)`, continues the conversation, with the same result as a call to the agent, and `chat.cost`, `chat.turns` and `chat.duration` sum the calls on it. A `claude.Session` is a handle: pass it to a proc, store it, compare it with `==`. Calls on one conversation take turns, even from two `parallel` branches.

```afk
import "ai:claude"
import "std:int"
import "svc:manual"

pairing :: agent(claude) { timeout 30m }

review :: proc(chat: claude.Session) {
  match ask chat("List the risks in what you just wrote.") {
    Ok(_) => {}
    Err(e) => fail(e.message)
  }
}

change :: service(manual) {
  // Run every slot on the host, with no jail.
  jail unconfined

  on_run proc(_run) {
    chat := claude.session(pairing)
    match ask chat("Read task/README.md and plan the change.") {
      Ok(_) => {}
      Err(e) => fail(e.message)
    }
    match ask chat("Now implement the plan.") {
      Ok(_) => {}
      Err(e) => fail(e.message)
    }
    review(chat)

    notes := claude.session(pairing, key="release-notes")
    _ = ask notes("Add today's change to the notes — 変更点.")
    $ echo "the change took #{int.to_str(chat.turns)} turns, #{int.to_str(pairing.turns)} in all"
  }
}
```

Full rules: [sessions](reference.md#75-sessions).

### Procs as tools

`tools` hands a claude or codex agent procs it may call. The agent picks when, and with what arguments, and reads what the proc returns, while the proc runs as the config's own code, in the work dir, environment and jail of the code that called the agent. A proc's `///` lines are the tool's description: a summary, then a `Parameters:` block with an item `name : text` for each parameter, then a last paragraph that starts with `Returns` and describes the value. Its parameters and return are JSON data. `fn.partial` sets a parameter the agent should not see.

```afk
import "ai:claude"
import "std:fn"
import "std:io"
import "svc:manual"

/// Runs one make target and says whether it passed.
///
/// Parameters:
///   target : The make target, such as lint or test.
///
/// Returns whether it passed.
make :: proc(target: str) -> bool {
  match exec(["make", target], timeout=10m) {
    Ok(_) => true
    Err(_) => false
  }
}

/// Notes a finding in the run's report.
///
/// Parameters:
///   report : The report file.
///   text   : The finding, in a sentence.
note :: proc(report: str, text: str) {
  $ printf '%s\n' #{text} >> #{report}
}

fix :: service(manual) {
  // Run every slot on the host, with no jail.
  jail unconfined

  on_run proc(run) {
    fixer := claude.agent(
      allow=["Read", "Edit"],
      tools=[make, fn.partial(note, report="#{run.scratch_dir}/report.md")],
    )
    match ask fixer("Make lint and test pass; note anything you could not fix.") {
      Ok(summary) => io.println(summary)
      Err(e) => fail("fixer: #{e.message}")
    }
  }
}
```

afkd serves the tools from the process that runs the agent, the daemon or a script, one server per call, so two agents at once never reach each other's. A proc that fails answers the agent with its message, and the agent goes on.

Full rules: [procs as tools](reference.md#76-procs-as-tools) and [`fn.partial`](reference.md#66-fnpartial).

## Jails and scopes

A jail confines what commands and agents can reach. `with` runs a block inside a scope: a jail, a place on a queue lane, a git worktree or an env overlay, set up before the block and torn down after it.

### Jails

`name :: jail { ... }` declares one with `network`, `read_only` and `read_write`, at least one of them, and every path absolute. The operating system enforces it, with Bubblewrap on Linux, and the run's scratch directory is always writable. `env` names the daemon's environment variables its commands and agents get, and they get no others, beside what the config sets for the run. The service setting `jail name` confines every slot, agent calls included. Keep the service's `work_dir` under a bound path, or `afk lint` reports it.

```afk
import "ai:claude"
import "svc:daily"

REPO :: "/srv/app"

repo_jail :: jail {
  network    "localhost:*"
  read_write REPO
  read_only  "/usr/", "/etc/ssl/", "/etc/resolv.conf"
  env        "HOME", "PATH"
}

fixer :: agent(claude) { timeout 1h }

nightly :: service(daily) {
  at "02:30"

  work_dir REPO
  jail     repo_jail

  on_run proc(_run) {
    r := sh("cargo test --offline", timeout=30m)
    match r {
      Ok(_) => {}
      Err(t) => match ask fixer("Fix the failing tests:\n#{t.stderr}") {
        Ok(_) => {}
        Err(e) => fail("fixer: #{e.message}")
      }
    }
  }
}
```

Full rules: [declaring a jail](reference.md#81-declaring-a-jail), [applying a jail](reference.md#82-applying-a-jail).

### `with`

`with` takes exactly one `afkd.Scope`, `queue(q)`, `git.worktree(rev)`, `env.vars(map)` or a call of a proc of your own that returns `afkd.Scope`, and a block. A scope can't be stored in a local or called on its own. A `with` is also a value, its block's last line, given once the scope's teardown has run: `version := with git.worktree("origin/main") { ok(fs.read_file("VERSION")) ?? "" }`. `with queue(q)` runs just its block on one place of lane `q`. A jail has its own keyword: `jailed j { … }` confines just its block, and where a value stands it gives the block's last line, `report := jailed j { … }`; the block reads the locals around it as copies and changes none, and no `return`, `break` or `continue` leaves it. When the same scope would wrap every slot of a service, use the service's `jail` or `env` setting instead, since wrapping them all is a load error; a whole `on_run` in one `queue(…)` is the service's `queue` setting, and an error too.

```afk
import "svc:manual"

offline :: jail {
  network    []
  read_write "/srv/app"
  read_only  "/usr/", "/opt/cargo/"
  env        "CARGO_HOME", "PATH"
}

build :: service(manual) {
  work_dir "/srv/app"

  on_run proc(_run) {
    $ git pull --ff-only
    jailed offline {
      $ cargo build --offline
      $ cargo test --offline
    }
  }
}
```

The `git pull` runs with the network; the build and the tests run without it.

A scope of your own is a proc that returns `afkd.Scope`. Its body is the setup, and the `cleanup` proc of the `afkd.Scope { … }` it gives runs after the block, however the block ends, innermost first when scopes nest. The cleanup is an inline proc, so it copies the locals it reads. When only the cleanup fails, the run fails with its fault, so one that must not fail the run reads its result, `_ = $ docker stop #{name}`; when the block failed too, the block's fault stands and the cleanup's goes to the run's log. A setup that fails runs no block and no cleanup. Such a proc is called only directly after `with`: `f := mongo` and `s := mongo(27017)` are load errors, as is an `afkd.Scope { … }` anywhere but as the value of such a proc.

```afk
import "afkd"
import "std:int"
import "svc:manual"

mongo :: proc(port: int) -> afkd.Scope {
  name := "mongo-#{int.to_str(port)}"
  $ docker run -d --rm --name #{name} -p #{int.to_str(port)}:27017 mongo:7
  afkd.Scope{
    cleanup: proc() {
      $ docker stop #{name}
    },
  }
}

test_db :: service(manual) {
  work_dir "/srv/app"

  on_run proc(_run) {
    with mongo(27_017) {
      $ yak test
    }
  }
}
```

The container stops after `yak test` whether it passed, failed or was stopped.

Full rules: [`with`](reference.md#412-with), [applying a jail](reference.md#82-applying-a-jail).

### Worktrees

`with git.worktree(rev)` cuts a throwaway git worktree from `rev` and moves the current directory into it for the block, for `$` lines, `sh`, `fs`, `git` and agents alike. When the block ends, the worktree and its branch are removed.

```afk
import "ai:claude"
import "std:git"
import "svc:manual"

REPO :: "/srv/app"

reviewer :: agent(claude) { timeout 30m }

review_master :: service(manual) {
  work_dir REPO

  // Run every slot on the host, with no jail.
  jail unconfined

  on_run proc(_run) {
    match git.fetch("origin", "master") {
      Ok(_) => {}
      Err(fetched) => fail("git fetch: #{fetched.message}")
    }
    with git.worktree("origin/master") {
      $ cargo test
      match ask reviewer("Review the newest commit in this checkout.") {
        Ok(_) => {}
        Err(e) => fail("reviewer: #{e.message}")
      }
    }
    $ git status --short
  }
}
```

The `git status` runs back in `/srv/app`, which the block never touched.

Full rules: [`git`](reference.md#144-git), [`with`](reference.md#412-with).

### Env overlays

`with env.vars({ NAME: value })` sets variables for every command and agent in the block, and when overlays nest the inner value wins. The service's `env` setting does the same for every slot. Commands read the variables as `$NAME`, while `env.get(…)` in the language still reads only the daemon's own environment.

```afk
import "std:env"
import "svc:manual"

deploy :: service(manual) {
  work_dir "/srv/app"
  env      { LOG_LEVEL: "info", REGION: "eu-central" }

  on_run proc(_run) {
    for target in ["staging", "production"] {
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

Full rules: [`env`](reference.md#145-env), [the child environment](reference.md#174-the-child-environment).

### Teardown

A scope's teardown runs whenever its block ends: on success, `return`, `break`, `continue`, `fail`, a failed command, a timeout or a stop. Nested scopes unwind innermost first, a scope of your own's `cleanup` among them. An inner scope sees the outer ones: a nested jail can only tighten, and env overlays stack.

```afk
import "std:env"
import "std:fs"
import "std:git"
import "svc:manual"

REPO :: "/srv/app"

repo_jail :: jail {
  network    "localhost:*"
  read_write REPO
  read_only  "/usr/"
  env        "HOME", "PATH"
}

release_check :: service(manual) {
  work_dir REPO

  on_run proc(_run) {
    match git.fetch("origin", "release") {
      Ok(_) => {}
      Err(fetched) => fail("git fetch: #{fetched.message}")
    }
    with env.vars({ RUST_BACKTRACE: "1" }) {
      with git.worktree("origin/release") {
        if fs.is_file("SKIP_CHECKS") {
          return
        }
        jailed repo_jail {
          match sh("cargo test --release", timeout=45m) {
            Ok(_) => {}
            Err(_) => fail("the release branch fails its tests")
          }
          $ cargo bench --no-run
        }
      }
    }
  }
}
```

Whichever way the block ends, the early `return`, the `fail`, a failing `cargo bench` or a stop, the worktree is removed before the run finishes.

Full rules: [`with`](reference.md#412-with), [stops, timeouts and teardown](reference.md#176-stops-timeouts-and-teardown).

## Parallel

`parallel` runs branches at the same time and waits for all of them.

### Branches

In `parallel { ... }` each statement is a branch, and a bare `{ ... }` groups several statements into one. The statement finishes when every branch has. A branch reads outer locals as they were when it started, and its `:=` locals are its own. Assigning an outer local, or `break`, `continue` or `return` in a branch, is a load error.

```afk
import "std:duration"
import "svc:manual"

ci :: service(manual) {
  work_dir "/srv/app"

  on_run proc(run) {
    log_file := "#{run.scratch_dir}/ci.log"
    parallel {
      $ cargo clippy --workspace -- -D warnings
      {
        $ pnpm --dir web install --frozen-lockfile
        $ pnpm --dir web build
      }
      {
        r := sh("cargo test --workspace", timeout=30m)
        match r {
          Ok(done) => $ echo tests took #{duration.to_str(done.duration)} >> #{log_file}
          Err(e) => fail("cargo test: #{e.message}")
        }
      }
    }
    $ echo all three branches passed >> #{log_file}
  }
}
```

Full rules: [`parallel`](reference.md#411-parallel).

### `max`

`parallel for` makes each iteration a branch. `parallel(max=N)` runs at most `N` branches at once, starting them in written or iteration order, and works on a block as well as a `for`. Without `max` every branch starts at once. `N` is at least 1.

```afk
import "svc:daily"

SITES :: { blog: "/srv/blog", shop: "/srv/shop", "web-ui": "/srv/web-ui" }

backup :: service(daily) {
  at "03:00"

  on_run proc(_run) {
    parallel(max=2) for name, path in SITES {
      r := exec(
        ["rsync", "-a", "--delete", "#{path}/", "backup.internal:/backups/#{name}/"],
        timeout=1h,
      )
      match r {
        Ok(_) => {}
        Err(e) => fail("backup #{name}: #{e.message}")
      }
    }
  }
}
```

Full rules: [`parallel`](reference.md#411-parallel).

### Fail-fast

A branch fails only when something in it fails the run: a `$` line, `fail`, a proc that failed, or a run-time fault. A call's failed result does not, unless the branch checks it and calls `fail`. The first branch that fails cancels the rest: no more branches start, running commands get SIGTERM and then SIGKILL after 10 seconds, agents are stopped, and the `parallel` fails the run with that branch's failure.

```afk
import "svc:manual"

HOSTS :: ["web-1", "web-2", "web-3", "web-4"]

rollout :: service(manual) {
  work_dir "/srv/deploy"

  on_run proc(_run) {
    parallel {
      $ ./smoke web
      $ ./smoke api
    }
    parallel(max=3) for host in HOSTS {
      match exec(["./deploy", host], timeout=15m) {
        Ok(_) => {}
        Err(_) => $ ./page-ops #{host} "deploy failed, carrying on"
      }
    }
  }
}
```

If `./smoke web` fails, `./smoke api` is stopped and the rollout never starts. A host whose deploy fails pages ops, and the other hosts carry on.

Full rules: [`parallel`](reference.md#411-parallel), [failure rules](reference.md#413-failure-rules).

## Services

A service is a supervised unit: one trigger, named in its header, and its slots of code: every service may write `on_start`, `on_stop` and `on_fail`, and its trigger kind gives it the run slots, `on_run` always and a tracker's hooks. The trigger's settings and the service's own share one flat block, the trigger's first by convention. The service settings, `work_dir`, `jail`, `queue`, `env`, `autostart`, `stop_on_fail` and the rest, are listed in the [configuration manual](../configuration.md).

### Slots

`on_start proc()` runs once when the service starts, `on_run` once per run, and `on_stop proc()` once when the service stops, whatever stops it: a stop, a restart, a quit, `stop_on_fail` after a faulted run, or a faulted `on_start`, so it must tolerate an `on_start` that never finished. Runs never overlap, and a trigger event during a run coalesces into one pending run. A foreground command that never returns would hold the stop until its timeout, so a long-running helper starts in `on_start` with `sh(…, detached=true)` and is killed in `on_stop`. Every slot is a setting whose value is a proc, `on_start proc() { … }`, its parentheses written even when it takes nothing. A slot may name a proc of its type instead, `on_run build` with `build :: proc(run: afkd.Run) { … }`, so two services that run the same steps share one proc, each running it in its own `work_dir` and jail.

```afk
import "std:fs"
import "svc:interval"

CACHE :: "/srv/app/.cache/preview"

preview :: service(interval) {
  every 10m

  work_dir     "/srv/app"
  stop_on_fail true

  on_start proc() {
    match fs.make_dir(CACHE, parents=true) {
      Ok() => {}
      Err(err) => fail("cannot make #{CACHE}: #{err.message}")
    }
    match exec(["./serve-preview", "--port", "4321", "--root", CACHE], detached=true) {
      Ok(_) => {}
      Err(server) => fail("preview server: #{server.message}")
    }
  }

  on_run proc(_run) {
    $ ./build-preview --out #{CACHE}
  }

  on_stop proc() {
    $ pkill -f 'serve-preview --port 4321' || true
    _ = fs.remove_dir(CACHE, recursive=true, force=true)
  }
}
```

Full rules: [lifecycle](reference.md#104-lifecycle), [slots](reference.md#103-slots).

### The run parameter

`on_run` and the hooks run after it receive the run first, as an `afkd.Run`: `run.id`, the run's directory name, and `run.scratch_dir`, a directory of its own; `run.machine`, the machine's name in its organization or its hostname; and `run.service` and `run.instance`, the service as `afk trace` takes it and the copy's string, a `str`: its string under `each(LIST)`, its index under `n(N)`, `"0"` for a service that is not copied. There is no ambient run, so a proc that needs run data takes it as an argument. `on_start`, `on_stop` and `on_claim`, which runs before the run exists, belong to no run, so they cannot call such a proc. Commands still find the scratch directory in `$AFKD_SCRATCH_DIR`.

```afk
import "afkd"
import "svc:daily"

collect :: proc(run: afkd.Run, title: str) {
  $ ./collect-metrics --title #{title} > #{run.scratch_dir}/metrics.txt
  $ echo run #{run.id} >> #{run.scratch_dir}/metrics.txt
}

metrics :: service(daily) {
  at "07:00"

  work_dir "/srv/app"

  on_run proc(run) {
    collect(run, "Morning metrics: p99 latency, error budget")
    $ gzip -k $AFKD_SCRATCH_DIR/metrics.txt
  }
}
```

Full rules: [slots](reference.md#103-slots), [run data](reference.md#172-run-data).

### Payloads

The trigger kind supplies the parameters after `run`: an `fswatch` run gets `changes`, a `webhook` run gets `request`, and a tracker run gets its item. Every parameter is named, in the kind's order, and the kind gives each its type: `on_run proc(run, changes)` is checked as `run: afkd.Run, changes: list[str]` written out would be. Names are free, and a parameter the slot does not read is written `_name`, as `_changes` below, or `_`: a plain name it never reads is the `unused-parameter` warning. A type may be written, and must then be the kind's. A missing or extra parameter, or another type, is a load error whose hint writes the head.

```afk
import "std:env"
import "svc:fswatch"
import "svc:webhook"

push_hook :: service(webhook) {
  secret env.get("PUSH_HOOK_SECRET") ?? fail("PUSH_HOOK_SECRET is unset")

  work_dir "/srv/app"

  on_run proc(run, request) {
    $ printf '%s' #{request.body} > #{run.scratch_dir}/payload.json
    event := request.headers["x-event"] ?? "push"
    if event == "push" {
      $ ./deploy --payload #{run.scratch_dir}/payload.json
    }
  }
}

docs_watch :: service(fswatch) {
  paths "docs"

  work_dir "/srv/app"

  on_run proc(run, _changes) {
    $ ./build-docs --out #{run.scratch_dir}/site
  }
}
```

Full rules: [slots](reference.md#103-slots).

## Triggers

The trigger kind is the argument of `service(...)`, and its settings sit flat in the service block. Seven kinds are compiled in, and plugins add more. A key that takes several values is a list, written as its items with commas between them: `at "09:00", "17:30"`. One item needs nothing more (`at "09:00"`), a line ending in `,` carries the list onto the next, and only the empty list keeps brackets: `[]`.

### `interval`

`every` is the gap between runs: a duration, or a jitter range `a~b` that picks a fresh gap each time. The first run comes one period after the service starts. `run_missed true`, which every clock kind takes, remembers when the next run is due across restarts and sleep, and makes up at most one missed run.

```afk
import "std:git"
import "svc:interval"

mirror :: service(interval) {
  every      4m~6m
  run_missed true

  work_dir "/srv/mirror"

  on_run proc(_run) {
    match git.fetch("origin", "master") {
      Ok(_) => {}
      Err(fetched) => fail("git fetch: #{fetched.message}")
    }
    $ git reset --hard origin/master
  }
}
```

Full rules: [`interval`](reference.md#112-interval).

### `daily`

`at` lists wall-clock times, `day` limits them to days of the week, `time.Weekday`'s `Mon` to `Sun`, the enum `time.weekday` reads in code, and `timezone` takes an IANA zone name, the system's own by default. A time that passed while nothing ran is skipped, not replayed, unless `run_missed` is set.

```afk
import "svc:daily"

standup :: service(daily) {
  at       "09:00", "16:30"
  day      Mon, Tue, Wed, Thu, Fri
  timezone "Europe/Oslo"

  work_dir "/srv/app"

  on_run proc(run) {
    $ ./summarize-pull-requests > #{run.scratch_dir}/summary.md
    $ ./post-to-chat #{run.scratch_dir}/summary.md
  }
}
```

Full rules: [`daily`](reference.md#113-daily).

### `hourly`

`at` lists minutes past the hour as `":MM"`. `between` takes two times and is half-open, so `[ "08:00", "18:00" ]` runs from 08:00 up to 17:59. `day` and `timezone` work as in `daily`.

```afk
import "svc:hourly"

sweep :: service(hourly) {
  at      ":15", ":45"
  between "08:00", "18:00"
  day     Mon, Tue, Wed, Thu, Fri

  work_dir "/srv/uploads"

  on_run proc(_run) {
    $ ./sweep-tmp --older-than 1h
  }
}
```

The last run of the day is at 17:45.

Full rules: [`hourly`](reference.md#114-hourly).

### `monthly`

`day` lists day tokens: an int from 1 to 31, `Last` for the month's last day, or an ordinal and a weekday such as `First_Mon`, `Last_Fri` or `Last_Weekday`, the last business day. `at` and `timezone` work as in `daily`. A numeric day above 28 runs only in the months that have it, and `afk lint` reports it.

```afk
import "svc:monthly"

invoices :: service(monthly) {
  day        1, 15, Last_Weekday
  at         "06:00"
  timezone   "UTC"
  run_missed true

  work_dir "/srv/billing"

  on_run proc(run) {
    $ ./issue-invoices --out #{run.scratch_dir}/invoices.csv
  }
}
```

Full rules: [`monthly`](reference.md#115-monthly).

### `fswatch`

`paths` are watched, relative to `work_dir`, and `events`, `match` and `ignore` filter what counts. A burst of changes becomes one run once the tree has been quiet for `debounce`. `changes` holds every path that passed in that window, each once and sorted, and is empty on a run started by hand.

```afk
import "svc:fswatch"

render :: service(fswatch) {
  paths    "src", "docs"
  events   Create, Modify
  match    "**/*.rs", "**/*.md"
  ignore   "**/target/**"
  debounce 2s

  work_dir "/srv/app"

  on_run proc(run, changes) {
    if len(changes) == 0 {
      $ ./render --all
      return
    }
    for path in changes {
      $ ./render #{path} >> #{run.scratch_dir}/rendered.txt
    }
  }
}
```

Full rules: [`fswatch`](reference.md#116-fswatch).

### `webhook`

A request to `/hook/<secret>` on the `listen` address, `127.0.0.1:8787` by default, runs the service. The secret is the authentication, so make it long and random; `afk lint` reports a short one. Services sharing a `listen` share one server, routed by secret. `request.path` shows the secret as `***`, and `request.body` is untrusted text of at most 64 KiB.

```afk
import "std:env"
import "svc:webhook"

HOOKS :: "127.0.0.1:9000"

deploy :: service(webhook) {
  secret env.get("DEPLOY_HOOK_SECRET") ?? fail("DEPLOY_HOOK_SECRET is unset")
  listen HOOKS

  work_dir "/srv/app"

  on_run proc(run, request) {
    $ echo #{request.method} #{request.path} >> #{run.scratch_dir}/requests.log
    if request.method != "POST" {
      return
    }
    $ ./deploy.sh
  }
}

rebuild :: service(webhook) {
  secret env.get("REBUILD_HOOK_SECRET") ?? fail("REBUILD_HOOK_SECRET is unset")
  listen HOOKS

  work_dir "/srv/app"

  on_run proc(_run, _request) {
    $ cargo build --release
  }
}
```

Full rules: [`webhook`](reference.md#117-webhook).

### `manual`

`manual` has no keys. The service runs only when asked: the dashboard's run-now key, `afk run NAME`, or `afkd.run(...)` from another service.

```afk
import "svc:manual"

release :: service(manual) {
  work_dir "/srv/app"

  on_run proc(run) {
    $ ./release production 2>&1 | tee #{run.scratch_dir}/release.log
  }
}
```

```sh
afk run release
```

Full rules: [`manual`](reference.md#118-manual).

## Tracker plugins

A tracker's trigger kinds come from a plugin, not from the binary: the plugin polls the tracker, claims an item and hands it to the run. The examples use a made-up plugin, `@acme/kanban`, whose items are cards.

### Importing a plugin

`import "@scope/name"` makes a plugin's kinds and actions available in that file, under its leaf, here `kanban`. Imports are per file, and using a plugin the file does not import is a load error with an import hint. `service(kanban)` is the plugin's main kind, and its settings sit flat beside the service's.

```afk
import "std:env"

import "@acme/kanban"

triage :: service(kanban) {
  board     "Engineering"
  api_key   env.get("KANBAN_API_KEY") ?? fail("KANBAN_API_KEY is unset")
  token     env.get("KANBAN_TOKEN") ?? fail("KANBAN_TOKEN is unset")
  pick_from "Inbox"

  work_dir "/srv/app"

  on_run proc(run, card) {
    $ ./triage --card #{card.key} --out #{run.scratch_dir}/triage.md
  }
}
```

Full rules: [importing a plugin](reference.md#131-importing-a-plugin), [what a plugin provides](reference.md#133-what-a-plugin-provides).

### Claims

The plugin checks the tracker when the service starts and then once per `every`, which takes a jitter range. It claims one item, writes its brief to the folder `task/` in the run's scratch directory and starts the run: the item's text in `task/README.md`, under a header marking it as data rather than instruction, and the files it links, an attachment or an image, beside it. The claim belongs to the plugin and is not configurable. `max_attempts` is how many attempts one item gets. The item's new comments are always read back into its run, every 25-35 s while it lasts, with no setting for it. The item's handle reads `card.id`, the plugin's own id for it, and `card.key`, the key afkd holds the claim under.

```afk
import "afkd"
import "ai:claude"
import "std:fs"

import "@acme/kanban"

coder :: agent(claude) {
  timeout 2h
  session Per_Item
}

work :: proc(run: afkd.Run, card: kanban.Card) {
  mut task := ""
  match fs.read_file("#{run.scratch_dir}/task/README.md") {
    Ok(text) => task = text
    Err(err) => fail("cannot read #{err.path}: #{err.message}")
  }
  match ask coder(task) {
    Ok(_) => {}
    Err(e) => fail("coder: #{e.message}")
  }
  $ cargo test --workspace
  $ echo #{card.id} #{card.key} >> #{run.scratch_dir}/claimed.txt
}

develop :: service(kanban) {
  board        "Engineering"
  api_key      "REPLACE_ME"
  token        "REPLACE_ME"
  pick_from    "Up for Grabs"
  every        1m~3m
  max_attempts 3

  work_dir "/srv/app"

  // Run every slot on the host, with no jail.
  jail unconfined

  on_run proc(run, card) {
    work(run, card)
  }
}
```

The text in `task/README.md` and the files beside it are written by whoever filed the card: treat it as untrusted input, and scope the run with a jail and the agent's tools.

Full rules: [plugin trigger kinds](reference.md#119-plugin-trigger-kinds).

### Hooks

A tracker kind adds code slots around the run. `on_claim proc(card)` runs before it and is passed the card alone; if it fails, the claim is released and the run fails without starting. `on_done`, `on_park` and `on_fail` run after it and get its `outcome` last: `duration`, and `error`, an `afkd.Error` in `on_fail` and `nil` in the other two. `on_park` is a run that ended waiting on a human's reply. A failing `on_done`, `on_park` or `on_fail` is logged and never changes the outcome.

```afk
import "std:duration"

import "@acme/kanban"

develop :: service(kanban) {
  board     "Engineering"
  api_key   "REPLACE_ME"
  token     "REPLACE_ME"
  pick_from "Up for Grabs"

  work_dir "/srv/app"

  on_claim proc(card) {
    match kanban.add_member(card) {
      Ok() => {}
      Err(added) => fail("kanban.add_member: #{added.message}")
    }
    match kanban.move_to(card, "In Progress", at=Top) {
      Ok() => {}
      Err(moved) => fail("kanban.move_to: #{moved.message}")
    }
  }

  on_run proc(_run, card) {
    $ ./work-on #{card.key}
  }

  on_done proc(run, card, outcome) {
    match kanban.move_to(card, "Review", at=Top) {
      Ok() => {}
      Err(moved) => fail("kanban.move_to: #{moved.message}")
    }
    _ = kanban.comment(card, "Done in #{duration.to_str(outcome.duration)}, run #{run.id}.")
  }

  on_park proc(_run, card, _outcome) {
    _ = kanban.add_label(card, "waiting on you")
  }

  on_fail proc(_run, card, outcome) {
    _ = kanban.move_to(card, "Backlog", at=Bottom)
    if outcome.error != nil {
      took := outcome.duration |> duration.to_str
      _ = kanban.comment(card, "Failed after #{took}:\n#{outcome.error.message}")
    }
  }
}
```

Full rules: [plugin trigger kinds](reference.md#119-plugin-trigger-kinds), [slots](reference.md#103-slots).

### Actions

`kanban.action(card, ...)` sends one request to the plugin and returns a `result[nil, kanban.Error]`: `Ok()` when the plugin did it, else `Err` of the error, whose `message` is the plugin's reason. An action takes the handles it acts on as arguments, in any parameter. It never fails the slot by itself: match it, `Err(e) => fail(e.message)`, to stop on it, or drop it with `_ =`. Actions can be called from any slot or proc of a file that imports the plugin. A plugin exposes no values: "myself" is a parameter's default, as `kanban.add_member(card)` adds the token's own member, or an action that takes no argument, and anything else the config writes as a constant of its own or reads with `env.get`.

```afk
import "@acme/kanban"

report :: proc(card: kanban.Card, summary: str) -> result[nil, kanban.Error] {
  kanban.comment(card, summary)
}

develop :: service(kanban) {
  board     "Engineering"
  api_key   "REPLACE_ME"
  token     "REPLACE_ME"
  pick_from "Up for Grabs"

  work_dir "/srv/app"

  on_run proc(run, card) {
    tests := sh("cargo test --workspace", timeout=30m)
    match tests {
      Ok(_) => {}
      Err(failed) => {
        match kanban.add_label(card, "needs-help") {
          Ok() => {}
          Err(r) => {
            $ echo could not label #{card.key}: #{r.message} >> #{run.scratch_dir}/notes.txt
          }
        }
        fail("the tests fail: #{failed.message}")
      }
    }
    _ = report(card, "Tests pass for #{card.key}, run #{run.id}.")
    match kanban.move_to(card, "Review", at=Bottom) {
      Ok() => {}
      Err(err) => fail("cannot move #{card.key}: #{err.message}")
    }
  }
}
```

Full rules: [actions](reference.md#135-actions).

## Queues

A queue is a named lane that services take turns on, so heavy work never runs more copies at once than the machine can hold.

### Lanes

`name :: queue` declares a lane of capacity 1, and `name :: queue { capacity N }` one of capacity `N`, from 0 to 32. A service joins one lane with the setting `queue name`. Every run counts against the lane's capacity while it runs; `on_start` and `on_stop` never do. A service has at most one pending run, however many beats it misses while it waits.

```afk
import "svc:fswatch"
import "svc:interval"

heavy :: queue { capacity 2 }
light :: queue

build_api :: service(fswatch) {
  paths "api/src"

  work_dir "/srv/app"
  queue    heavy

  on_run proc(_run, _changes) {
    $ cargo build --release -p api
  }
}

build_web :: service(fswatch) {
  paths "web/src"

  work_dir "/srv/app"
  queue    heavy

  on_run proc(_run, _changes) {
    $ pnpm --dir web build
  }
}

lint :: service(interval) {
  every 10m

  work_dir "/srv/app"
  queue    light

  on_run proc(_run) {
    $ cargo clippy --workspace -- -D warnings
  }
}
```

Full rules: [declaring a queue](reference.md#91-declaring-a-queue), [joining a queue](reference.md#92-joining-a-queue).

### Priority and weight

A service's `queue` may call the lane with the place it takes on it, `queue deploys(priority=High, weight=3)`. `priority=` is `Low`, `Normal` or `High`, `Normal` by default: when a run leaves the lane, the waiting run with the highest level goes next. Nothing is preempted, so a `Low` service can wait as long as higher ones keep coming. `weight=` is 1 to 1000, 1 by default, and shares the lane within a level: two services that both keep waiting, one at weight 3 and one at 1, get it three turns to one, ties by arrival. A service back after time away banks no turns, and a tracker's poll that claims nothing gives its turn back. A bare `queue deploys` is `Normal` at weight 1, and `with queue(deploys, priority=High) { … }` takes a place the same way for one block.

```afk
import "svc:daily"
import "svc:manual"

deploys :: queue

release :: service(manual) {
  work_dir "/srv/app"
  queue    deploys(priority=High)

  on_run proc(_run) {
    $ ./deploy production
  }
}

nightly :: service(daily) {
  at "01:00"

  work_dir "/srv/app"
  queue    deploys(priority=Low)

  on_run proc(_run) {
    $ ./deploy staging --rebuild-all
  }
}
```

Full rules: [joining a queue](reference.md#92-joining-a-queue).

## The daemon

`afkd.*` calls act on the running daemon from any slot or script, or on another daemon named by `daemon`: its services, its config and its queue lanes. The calls that act (`start`, `stop`, `restart`, `run`, `reload`, `quit`, `set_capacity` and `reset_capacity`) return a `result[nil, afkd.Daemon_Error]`, `Ok()` when it worked, and `afkd.get_capacity` a `result[int, afkd.Daemon_Error]`; none fails the slot by itself: match it to stop on a failure. `afkd.is_stopping` gives a `bool` and `afkd.connect` an `afkd.Daemon`, and neither fails. The error's `service` names the service the call acted on, and is empty for the calls that name none.

### Controlling services

`afkd.start`, `afkd.stop`, `afkd.restart` and `afkd.run` take a service's name as a string, `"web"`, or `self`, and the named arguments `wait` and `timeout`. A name written in a daemon config's code is checked when the config loads, so a misspelt one fails the load with the name it meant. `wait` is `false` unless written: the call sends the action and returns. `wait=true` waits for it, bounded by `timeout`, 10m unless written; on expiry the call returns `Err` of an `afkd.Daemon_Error` and the action still goes ahead. `afkd.run` completes when the run is delivered, not when it finishes. An action on `self` is deferred until the slot returns.

```afk
import "afkd"
import "std:fs"
import "svc:interval"
import "svc:manual"

web :: service(manual) {
  work_dir "/srv/app"

  on_start proc() {
    if Err(e) := sh("./serve --port 8080", detached=true, capture=false) {
      fail("command failed: ./serve --port 8080 (#{e.message})")
    }
  }

  on_run proc(_run) {
    $ curl -fsS http://127.0.0.1:8080/health
  }

  on_stop proc() {
    $ pkill -f 'serve --port 8080' || true
  }
}

warm_cache :: service(manual) {
  work_dir "/srv/app"

  on_run proc(_run) {
    $ ./warm-cache
  }
}

maintenance :: service(manual) {
  work_dir "/srv/app"

  on_run proc(_run) {
    match afkd.stop("web", wait=true, timeout=2m) {
      Ok() => {}
      Err(err) => fail("afkd.stop: #{err.message}")
    }
    $ ./migrate --apply
    match afkd.start("web", wait=true) {
      Ok() => {}
      Err(err) => fail("afkd.start: #{err.message}")
    }
    _ = afkd.run("warm_cache", wait=true)
  }
}

watchdog :: service(interval) {
  every 5m

  work_dir "/srv/app"

  on_run proc(_run) {
    if fs.is_file("RETIRED") {
      _ = afkd.stop(self)
      return
    }
    match sh("curl -fsS http://127.0.0.1:8080/health", timeout=10s) {
      Ok(_) => {}
      Err(_) => _ = afkd.restart("web", wait=true)
    }
  }
}
```

Full rules: [`afkd`: services](reference.md#146-afkd-services), [`self` and service values](reference.md#107-self-and-service-values).

### Queue capacity at run time

`afkd.set_capacity(lane, n)` changes a lane's capacity, the lane named as a string, `"heavy"`. The change is in memory only, so a reload or a restart restores the declared capacity. Raising the capacity admits a waiter at once, and lowering it never interrupts a run in progress.

```afk
import "afkd"
import "svc:daily"
import "svc:interval"

heavy :: queue { capacity 4 }

builds :: service(interval) {
  every 15m

  work_dir "/srv/app"
  queue    heavy

  on_run proc(_run) {
    $ cargo build --release
  }
}

business_hours :: service(daily) {
  at  "08:00"
  day Mon, Tue, Wed, Thu, Fri

  on_run proc(_run) {
    _ = afkd.set_capacity("heavy", 1)
  }
}

after_hours :: service(daily) {
  at  "18:00"
  day Mon, Tue, Wed, Thu, Fri

  on_run proc(_run) {
    _ = afkd.set_capacity("heavy", 4)
  }
}
```

Full rules: [capacity at run time](reference.md#93-capacity-at-run-time), [`afkd`: reload, quit and capacity](reference.md#147-afkd-reload-quit-and-capacity).

### Reload and quit

`afkd.reload()` re-reads the config and reconciles it in place, applied between runs. `afkd.quit()` drains the daemon and exits 0, for a process manager to start it again.

```afk
import "afkd"
import "std:env"
import "std:int"
import "svc:fswatch"
import "svc:manual"

HOME :: env.get("HOME") ?? "/root"

config_watch :: service(fswatch) {
  paths    "#{HOME}/.config/afkd"
  match    "**/*.afk"
  debounce 2s

  on_run proc(_run, changes) {
    check := sh("afk validate", timeout=1m)
    match check {
      Ok(_) => {}
      Err(e) => {
        count := len(changes) |> int.to_str
        fail("#{count} changed file(s), and the config does not load:\n#{e.stdout}")
      }
    }
    match afkd.reload() {
      Ok() => {}
      Err(err) => fail("reload: #{err.message}")
    }
  }
}

upgrade :: service(manual) {
  on_run proc(_run) {
    $ /usr/local/bin/install-afkd-release
    match afkd.quit() {
      Ok() => {}
      Err(err) => fail("afkd.quit: #{err.message}")
    }
  }
}
```

Full rules: [`afkd`: reload, quit and capacity](reference.md#147-afkd-reload-quit-and-capacity).

### Another daemon

`afkd.connect("orion")` names the daemon on another machine as `afk @orion stop` does: a host and a port, 8788 unless written. Every daemon call takes it last, as `daemon`, and sends what the CLI sends over TCP. The password is the one the call writes, and a call that writes none dials with none. A daemon that is down or refuses the password is the call's error, naming the endpoint, and a call never prompts.

```afk
import "afkd"
import "std:env"
import "svc:manual"

release :: service(manual) {
  on_run proc(_run) {
    orion := afkd.connect("orion", password=env.get("ORION_PASSWORD"))
    lab := afkd.connect("lab.internal:9000", password=env.get("LAB_PASSWORD"))
    for host in [orion, lab] {
      match afkd.stop("lunchbox.develop", wait=true, daemon=host, timeout=30m) {
        Ok() => {}
        Err(err) => fail("stop: #{err.message}")
      }
    }
    $ ./publish-release
    _ = afkd.start("lunchbox.develop", wait=true, daemon=orion)
    _ = afkd.start("lunchbox.develop", wait=true, daemon=lab)
  }
}
```

Full rules: [`afkd`: services](reference.md#146-afkd-services), [`afkd`: reload, quit and capacity](reference.md#147-afkd-reload-quit-and-capacity).

## Where to go next

The [language guide](guide.md) teaches the language task by task: chapters 1 to 13 each end in a complete config, and chapter 14 is about scripts. The [language reference](reference.md) holds every rule this page skips. The [configuration manual](../configuration.md) lists every setting, the `daemon` block included, and the [plugin guide](../plugins.md) shows how to write a plugin of your own. The [CLI reference](../cli.md) covers `afk run`, `afk validate` and the other commands.

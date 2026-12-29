# Configuration reference

afkd is programmed in the afk language, a hybrid scripting language: one language for
scripts you run now, services the daemon runs on a schedule, agents you call with a prompt,
and the shell lines between them. This page is the reference for afkd's own features —
every key, kind, trigger, jail axis and skill, and the daemon — and the language itself
is taught by the [language guide](language/guide.md) and specified by the
[language reference](language/reference.md).

Your config is rooted at one entry file, `~/.config/afkd/daemon.afk` by default, and
holds the packages it imports; any entry file can be passed positionally to the bare
invocation, `validate`, or `doctor`. Every file ends in `.afk`. How packages and imports
work is the reference's [chapter 12](language/reference.md#12-packages-and-imports).

afkd keeps its files in two XDG base directories (ADR-0075): the **config** directory
(`$XDG_CONFIG_HOME/afkd`, else `~/.config/afkd`) holds `daemon.afk`, the packages it
imports, your `skills/` and the installed `plugins/`; the **state** directory
(`$XDG_STATE_HOME/afkd`, else `~/.local/state/afkd`) holds the run lock, the control socket,
`status.json`, `claims.json`, `due.json`, `tally.json`, `codex-sessions.json`,
`codex-rollouts/`, the daemon log, each installed plugin's own directory in `plugin-state/`
and the run corpus in `runs/` — a transcript history, which is what the XDG spec files
under state. The `daemon` block's `runs_dir` puts the corpus somewhere else on its own.
Setting `$AFKD_HOME` to an absolute path collapses both into that one directory, used
verbatim — it names afkd's own directory, not a `$HOME` stand-in — and wins over both
`$XDG_*` and `$HOME`. A relative or blank value of any of them counts as unset.

A file may begin with a `#!/usr/bin/env afk` line, which the language ignores on
a file's very first line. A script is run by the afk command, so with the executable bit set
(`chmod +x do_something.afk`) it runs directly (`./do_something.afk`), and editors can
detect the filetype by content rather than name. The daemon is started as `afkd`, with the
config path if it is not the default.

> **Verify before you depend on it.** `afk validate` loads and checks the whole tree
> offline; `afk doctor` adds a host-readiness probe. Unknown keys and names are
> rejected with a "did you mean …?" hint, never silently ignored.

---

## The language

This page documents afkd's features. The language they are written in has pages of its own:

- The [language guide](language/guide.md) teaches it task by task, each chapter but
  the last ending in a complete config: services and triggers, `$` lines, agents, procs and
  structs, jails, scopes, parallel work, failures, packages, plugins and a tracker
  pipeline, the conventions, and last, scripts.
- The [language reference](language/reference.md) describes every construct and quotes every
  error message. By topic:
  - [lexical structure](language/reference.md#1-lexical-structure): comments, names and
    their case, reserved words, literals and strings;
  - [types](language/reference.md#2-types), structs, enums and optional values included;
  - [expressions](language/reference.md#3-expressions);
  - [statements](language/reference.md#4-statements), with `$` lines and the
    [failure rules](language/reference.md#413-failure-rules);
  - [declarations and constants](language/reference.md#5-declarations-and-constants),
    settings bodies included;
  - [procs](language/reference.md#6-procs);
  - [packages and imports](language/reference.md#12-packages-and-imports), with
    [std imports](language/reference.md#125-std-imports) and qualified identity;
  - the [standard library](language/reference.md#14-standard-library) and its prelude;
  - [scripts](language/reference.md#18-scripts);
  - [tests](language/reference.md#19-tests).
- The [language overview](language/overview.md) tours it one feature at a time.

---

## Agents

An **agent** is a named, pre-tuned worker with a deadline, declared as a block that names
its kind, `agent(claude) { … }`, whose lines are its settings, at the top level and in a
proc's block alike; a local is made by a call, `writer := claude.agent(…)`. Code asks it
with a prompt, `ask critic(prompt)`: `ask` stands in front of every call to an agent or a
session, so a call that runs an agent for minutes at a cost reads differently from a proc
call.

<!-- validate: decl -->
```conf
builder :: agent(claude) {
  timeout         4h
  model           "opus"
  effort          High
  permission_mode Bypass_Permissions
  skills          "code/review"
  allow           "Bash", "Edit", "Read", "Write"
}

reviewer :: agent(codex) {
  timeout 20m
  model   "gpt-5.1-codex"
  effort  High
}
```

Three settings are afkd's and every kind has them; the rest belong to the kind:

| Argument          | Kinds          | Type                                                  | Default                 |
|-------------------|----------------|-------------------------------------------------------|-------------------------|
| `timeout`         | all            | `duration`                                            | `1h`                    |
| `skills`          | all            | `list[str]`, resolved as [Skills](#skills) says       | `[ ]`                   |
| `session`         | all            | `Fresh`, `Per_Item` or `Shared` ([Sessions](#sessions)) | `Fresh`           |
| `model`           | claude, codex  | `str`, forwarded verbatim                             | the vendor's            |
| `effort`          | claude         | `claude.Effort`: `Low`, `Medium`, `High`, `Xhigh`, `Max` | the vendor's    |
| `effort`          | codex          | `codex.Effort`: `Minimal`, `Low`, `Medium`, `High`, `Xhigh` | the vendor's |
| `permission_mode` | claude         | `Accept_Edits`, `Auto`, `Bypass_Permissions`, `Dont_Ask`, `Manual`, `Plan` | none emitted |
| `allow`           | claude         | `list[str]`: built-in and MCP tools and rules it has and may use | every tool |
| `deny`            | claude         | `list[str]`: tool names and rules it may never use    | none emitted            |
| `tools`           | claude, codex  | any expression of a list of procs: the agent's tools  | none                    |

Every setting is passed by name. A word is written as an enum's member, `effort=High`, and
a list as a list. `tools` hands the agent procs it may call, each a described proc of JSON
data whose `///` lines say what it does and what its parameters are (see [procs as
tools](language/reference.md#76-procs-as-tools)). An argument not valid for the agent's kind
is an error with a did-you-mean. `claude` and `codex` are compiled in, each imported from
its agent package, `import "ai:claude"` and `import "ai:codex"`; a plugin providing a
worker kind makes agents of it in the files that import it, as `leaf.agent(…)` for the
plugin's main kind or `leaf.kind_agent(…)` for another, with the settings its manifest
declares beside afkd's three.

### `claude.agent(…)`

`claude` runs the Claude Code CLI. `permission_mode` is written in Ada_Case, and afkd
passes claude its own spelling, `bypassPermissions` for `Bypass_Permissions`. `model` is free text — an unrecognized model is an
`afk lint` finding and is forwarded verbatim, so a brand-new model works before afkd learns
its name.

An agent's own tools are what `allow` gives and `deny` takes away. Each item is a tool's
name, `"Edit"`, or a Claude permission rule such as `"Bash(git *)"`, whose tool is the text
before its `(`; afkd never parses the rest of the rule grammar. afkd splits `allow` into
claude's two flags: each built-in item's tool goes to `--tools`, once however many rules
name it, so a built-in tool no item names is never loaded, and every item as written goes to
`--allowed-tools`, so `[ "Read", "Bash(make *)" ]` gives a Bash that runs make and nothing
else. `allow` bounds MCP tools too: an item names one by its full name,
`"mcp__github__create_pull_request"`, or all of a server's by `"mcp__<server>__*"`, and only
the servers the items name are started (`--strict-mcp-config`), in every mode,
`Bypass_Permissions` included, taken from the MCP configurations claude would otherwise
read (a `.mcp.json` in the work dir and the user's `.claude.json`). A full name bounds that
one tool only under a mode that refuses; under `Bypass_Permissions`, which ignores `allow`,
it would give its server's every tool, so it is a load error there
(`under Bypass_Permissions the MCP tool "…" gives every tool of its server`), and
`"mcp__<server>__*"` is written instead. An item that names a
server no configuration sets up stops the agent from starting, naming it. The procs of
`tools=` are never bounded by `allow`. `deny` goes to `--disallowed-tools` as written, and
wins over `allow` in every mode, `Bypass_Permissions` included:
`allow=[ "Bash" ], deny=[ "Bash(glab *)" ]` runs every command but glab, and
`deny=[ "mcp__*" ]` takes every MCP tool away. With no `allow` the agent has every tool and
every MCP server; `allow=[ ]` gives it no built-in tool and no MCP server.

An agent runs with nobody to answer a prompt, so a call no `allow` item gives is refused in
every mode but `Bypass_Permissions`, which runs anything. A rule in `allow` beside
`Bypass_Permissions` would bound nothing, so the pair is a load error; so is a bare name in
`deny` whose tool `allow` gives. They **scope** what a tool may do; they are **not** the
security boundary. OS confinement ([Jails](#jails)) is the boundary, and
`Bypass_Permissions` widens nothing about a jail: permissions shape what the agent
intends, the jail bounds what it can reach.

**Unset means afkd emits nothing, and that is deliberate.** With neither list and
no `permission_mode`, afkd passes no permission flag at all, so the vendor CLI's own
default stands. afkd states no floor of its own and will not invent one: a rule afkd
authored would look like a boundary while not being one. The agent's authority is yours to
set, and the jail is what holds against it
([ADR-0081](adr/0081-untrusted-work-item-text.md) §3).

afkd starts claude with its **background tasks off** and its Bash command ceiling at **one
hour**, set in the child's environment rather than as flags. A headless run cannot be woken
once it writes its final result, and claude kills whatever it left running in the
background at that moment, so a run that backgrounds its build and ends its turn would
otherwise read as finished with the work undone. A service `env` naming
`CLAUDE_CODE_DISABLE_BACKGROUND_TASKS` or `BASH_MAX_TIMEOUT_MS` overrides afkd's value.
Whatever the setting, a call that still ends with background work pending fails.

<!-- validate: decl -->
```conf
GIT_WRITES :: ["Bash(git commit *)", "Bash(git push *)", "Bash(git reset *)"]

critic :: agent(claude) {
  model           "opus"
  effort          High
  permission_mode Dont_Ask
  allow           "Read", "Grep", "Bash"
  deny            GIT_WRITES
}
```

### `codex.agent(…)`

`codex` runs OpenAI's `codex` CLI non-interactively (`codex exec`). Its `effort` levels are
codex's own, `codex.Effort` — `Minimal` is legal, `Max` is not — and it has no
tool-permission settings at all: codex has no per-tool rule grammar, so `allow`, `deny` and
`permission_mode` are unknown arguments on it. Codex's own sandbox and approval switches are not exposed either:
afkd fixes them open and lets OS confinement be the single boundary.

Skills reach a codex agent through a per-run config home: afkd stages the agent's resolved
skills under the run's scratch and points `CODEX_HOME` at that directory, or, for a call
that keeps a conversation, at a home of that conversation's own inside it, which links
the same skills. So the operator's own `~/.codex` configuration deliberately does **not**
apply to afkd's agents, and authentication has to reach the new home — an `OPENAI_API_KEY`
(or `CODEX_API_KEY`) in the daemon's environment is inherited and needs nothing further,
inside a jail once its `env` lists the name, while a saved CLI login is symlinked in. The
symlink puts a credential inside a directory the agent can read, so prefer the environment
key for a confined service. A service `env` naming `CODEX_HOME` overrides afkd's choice.

### Calls, results and spend

`ask critic(prompt)` runs the agent once with the prompt, a `str`, its first argument. A prompt
over several lines is a backtick string inside the parentheses, with the `)` on the line
after its closing backtick. `fs.read_file(path)` reads a prompt file at run time and
returns a result, its text or an error; `ok(…) ?? fail(…)` around it, or a `match` whose `Err` arm
calls `fail`, stops the run on a missing file.
An ask returns a result and never fails the run by itself: a failed or timed-out agent is
an `Err`, so `match` it, `match ask critic(p) { Ok(said) => …; Err(e) => fail(e.message) }`, give
it a fallback, `ok(ask critic(p)) ?? ""`, or drop it with `_ =`. A call may pass `timeout`, `model` and `effort` for itself, as in
`ask critic(prompt, model="opus")`; the next call uses the agent's own again. The call
without its `ask`, `critic(prompt)`, is a load error that says so and writes the call with it.

<!-- validate: steps -->
```conf
match ask coder("Implement task/README.md in $AFKD_SCRATCH_DIR; try #{run.id}.") {
  Ok(_) => {}
  Err(e) => fail("coder: #{e.message}")
}
prompt := fs.read_file("docs/agents/40-commit.md") |> ok ?? fail("cannot read 40-commit.md")
_ = ask builder(prompt) // a failed call ignored on purpose
reply := ok(ask critic(`
  Is this diff safe to ship? Answer yes or no, then one line why.
  Quote nothing longer than a line — 引用は一行まで.
  `
)) ?? ""
if reply == "yes" {
  $ git push origin HEAD
}
```

A call returns a result of its agent's kind: `result[str, claude.Error]` from a claude
agent, `result[str, codex.Error]` from a codex one, and from a plugin worker kind
`result[<leaf>.Reply, <leaf>.Error]`, its reply holding `value` and the fields its manifest
declares, or `result[str, <leaf>.Error]` when it declares none. `Ok` holds the reply, and
`Err` an error whose `message` says why, such as `timed out after 20m`, or `no reply`.

What the agent has spent this run is read off the agent, and off a session:

| Field      | Kinds          | Type       | Meaning                                              |
|------------|----------------|------------|------------------------------------------------------|
| `cost`     | claude         | `float`    | the US dollars claude reported; `0.0` if none        |
| `turns`    | claude, codex  | `int`      | the agent's turns                                    |
| `duration` | all            | `duration` | the wall time of the calls                           |

An agent sums every call made under its name in the run, those on its sessions included,
and a session sums the calls on its conversation; each reads `0` before the first call.
The type is known at load, and reading a field the kind does not have is an error. A
parameter that takes an agent names its kind, so an ask through it has that kind's result,
and passing an agent of another kind is an error naming both; there is no type for any
agent:

<!-- validate: decl -->
```conf
consult :: proc(a: claude.Agent, prompt: str) -> str {
  reply: result[str, claude.Error] = ask a(prompt)
  "#{ok(reply) ?? ""} ($#{float.to_str(a.cost)})"
}
```

`Ok` holds the agent's final message, a `str`, unless the call names the type of its
reply in brackets after the agent's name, `ask finder[T](…)`: an agent takes no reply type, each
call writes its own. afkd then hands the agent's CLI a JSON schema of the type, and
`Ok` holds that type. A reply that does not fit is an `Err` that says where: `the reply
does not fit list[Bad_File]: value[1].path is a number, not a string`:

<!-- validate: decl -->
```conf
Bad_File :: struct { path: str, reason: str }

finder :: agent(claude) { model "sonnet" }

audit :: proc() -> int {
  match ask finder[list[Bad_File]]("Find every invalid file in the dir.") {
    Ok(files) => {
      for bad in files {
        $ echo #{bad.path}: #{bad.reason}
      }
      len(files)
    }
    Err(_) => 0
  }
}
```

### Sessions

`session=Fresh`, the default, makes every call a cold start. `session=Per_Item` gives each
claimed card, issue or merge request its own conversation, resumed whenever that item comes
back — valid only under a claim-bearing trigger, so an agent with it used by a service
whose trigger claims nothing is an error. `session=Shared` keeps one conversation for this
agent in this service. Conversations are always scoped by service and agent. A claude
conversation follows its item across working directories: claude keeps it under the
directory it ran in, and afkd moves it to the call's directory before resuming, so a
service that calls from a fresh `git.worktree` every run resumes across runs.

Underneath, claude is told an id afkd derives, while codex mints its own, so afkd remembers
each codex conversation id in `~/.local/state/afkd/codex-sessions.json`. A conversation the
CLI has since pruned is not a fault: that call starts cold and the new id replaces it.
Each codex conversation keeps its rollouts in its own `codex-rollouts/<digest>`, beside
`codex-sessions.json`, and only that conversation's spawn is granted it, so a call keeps
its conversation under any `jail` without the jail binding the state directory. When afkd
cannot make that directory, the call starts cold and the remembered id is left for the next.

The setting governs every call to the agent. Code that picks which calls share a conversation
makes one as a value, with a call of the agent kind's package:

<!-- validate: decl -->
```conf
plan_and_build :: proc(coder: claude.Agent, key: str) {
  chat := claude.session(coder) // a new conversation, for this run
  match ask chat("read task/README.md and plan the change") {
    Ok(_) => {}
    Err(e) => fail(e.message)
  }
  // Ask again in the same conversation.
  match ask chat("now implement the plan") {
    Ok(_) => {}
    Err(e) => fail(e.message)
  }
  review(chat)

  notes := claude.session(coder, key=key) // resumed across runs under this key
  _ = ask notes("record what changed — 変更点")
}

review :: proc(chat: claude.Session) {
  match ask chat("list the risks in what you just wrote") {
    Ok(_) => {}
    Err(e) => fail(e.message)
  }
}
```

`claude.session(agent, key=key)` resumes the conversation kept under `key` for this
service and agent, or starts it: the same key space as the setting, so a key of `shared`
is the conversation `session=Shared` keeps, and an empty key fails the run. Its signature is
`claude.session(agent: claude.Agent, ~key: str? = nil) -> claude.Session`, the key
named-only: without a key, or with `nil`, the conversation is the run's own. An ask of a session, `ask chat(prompt)`, is an ask of its agent — same
result type, timeout and failure rules, each turn naming its own reply type, `ask chat[T](prompt)` — that continues the conversation, whatever the
agent's setting, and `chat.cost`, `chat.turns` and `chat.duration` sum its calls. A `claude.Session` (or `codex.Session`) is a handle: copies are one
conversation, it can be passed, returned and stored, `==` is true for the same agent and
key, and it does not interpolate. Calls on one conversation take turns, so two `parallel`
branches may share a session. No plugin worker kind has sessions yet, so
`acme.session(…)` is a load error.

---

## Jails

A **jail** is a named OS confinement policy, enforced by the platform backend —
Bubblewrap (`bwrap`) on Linux.

| Key          | Type                                   | Default                      |
|--------------|----------------------------------------|------------------------------|
| `network`    | `name:port` entries                    | nothing                      |
| `read_only`  | `list[str]` of absolute paths          | nothing bound read-only      |
| `read_write` | `list[str]` of absolute paths          | nothing bound read-write     |
| `env`        | `list[str]` of variable names          | none of the daemon's variables |
| `memory`     | a size string, such as `"8G"`          | 80 % of afkd's own memory limit, or of the machine's RAM |
| `swap`       | a size string, such as `"1G"`          | 80 % of afkd's own swap limit, or of the machine's swap  |

- A jail setting none of `network`, `read_only` and `read_write` is an error, and every
  path must be absolute.
- **`network` lists what the jail reaches**, as `name:port` entries: `"github.com:443"`,
  `"*.crates.io:443"`, `"192.0.2.10:22"`, or `"localhost:5432"` for a service on the
  machine itself (`"localhost:*"` for every port). Nothing else is reached, and `network []`
  reaches nothing. Names go through a proxy afkd starts, named in the `*_PROXY` variables, and
  no UDP leaves. See [the reference](language/reference.md#81-declaring-a-jail).
- **`env` names the daemon's environment variables a confined step gets**, each with the
  daemon's value: `env "HOME", "PATH"`. It gets no others, so a jail with no `env` passes
  none, not even `HOME` or `PATH`, and a listed name the daemon lacks stays unset. What the
  config sets for the run reaches it whatever the list names: the service's `env {}`, a map
  that sets values where a jail's `env` lists names, `env.vars(…)`, an `sh` call's `env`,
  afkd's `AFKD_*` variables and the proxy variables `network` adds. An agent's CLI needs
  `PATH`, since afkd starts it by name, `HOME` for its own files, and the variable its
  credential is in, such as `ANTHROPIC_API_KEY`. An entry that is not a variable's name is
  an error. A plugin the daemon starts for a `jailed` block gets an `env.vars(…)` set inside
  the block only for a name the list holds or the config sets around the block too
  ([the reference](language/reference.md#82-applying-a-jail) says why).
- **`memory` and `swap` are ceilings on each command and agent**, counted in 1024s
  (`"512M"`, `"8G"`; `swap "0"` allows none). Each runs in a systemd scope of its own, and one
  over its ceiling has its largest process OOM-killed, and only that one, never the daemon or
  another run: its step ends with `out of memory` in its `run.log`.
  A step outside any jail gets the default. Where afkd cannot make scopes, a jail
  that sets a ceiling refuses its steps and the rest run uncapped; see [Running under a
  service manager](cli.md#running-under-a-service-manager).
- **The run's scratch directory is always bound read-write**, in every jail; it is
  never listed.
- **The daemon starts a plugin's children for a jailed body, and binds the plugin's state
  directory and executable for them**: a child for one action call, a scope's child and a
  plugin worker, each under the calling step's jail. The state directory, read-write, is
  [the plugin's own directory](plugins.md#a-directory-that-outlives-the-call); the
  executable is read-only, so a jail need not name afkd's plugin folder, and nothing else of
  that folder is bound ([the reference](language/reference.md#82-applying-a-jail) has what
  such a child gets). The jail's own process sees neither. Nothing else of afkd's state is
  added.
- A `read_write` path at or under `/dev` is bound so the node still works as a **device**
  (`bwrap`'s `--dev-bind`), which is what lets a confined step open a GPU node; the same
  path under `read_only` is bound as a plain file. Every jail gets the backend's own
  minimal `/dev`, and no host device beyond it unless the policy names it.
- A service with a `jail` whose `work_dir` is not at or under a bound path is an
  `afk lint` finding: its commands would start in a directory that shows them only the
  paths the jail grants under it, and refuses their writes.

**A jail confines processes, not just a filesystem.** Every confined step runs in its
own **pid namespace**, so when the step ends — normally, faulting, on its deadline or on a
forced quit — its whole process tree is torn down: nothing it backgrounded, daemonized or
`setsid`'d survives it. And while it runs it sees only its own processes: `ps` and `/proc`
list the jail's handful, never the host's. Pids and process groups inside a jail are
therefore namespace-local, and a pid recorded in one step means nothing in another. A
confined step also has its own hostname, `afkd-jail`: the hostname command and `uname -n` print
that, not the host's name, and the step cannot change the host's. `os.hostname()` in a jailed
block gives `afkd-jail` too, because the block runs in the jail.

**A jail confines everything in its block, not only the processes it starts.** The body of a
`jailed` block, and each slot of a service with a `jail` setting, runs in a process of its
own under the jail's confinement, so the kernel confines its `fs`, `net`, `os`, `path`, `env`
and `time` calls as it confines a command: a write outside what the jail binds fails, and
`env.get` reads only the variables the jail's `env` lists. A host that cannot confine fails
the whole block before its first statement runs.

A jail is applied two ways. The service setting `jail name` wraps every slot the
service has — `on_start`, `on_stop`, its run slots and a tracker's hooks (a plugin action a
hook calls runs in the plugin's own process, which the daemon starts under the slot's
jail). `jailed name { … }` confines one block, and gives its
last line as its value where a value stands. Nested
jails compose by **meet**: an inner scope can only tighten — the network takes the
narrower value, the paths intersect and only the names every `env` lists pass — and the
confinement carries into every proc called and every agent called inside.

```conf
import "ai:claude"
import "svc:interval"

REPO :: "/path/to/repo"

// The run's scratch dir needs no entry: every jail binds it.
repo_only :: jail {
  network    "api.anthropic.com:443"
  read_write REPO
  read_only  "/usr/", "/etc/ssl/"
  env        "HOME", "PATH", "ANTHROPIC_API_KEY"
}

fixer :: agent(claude) { model "sonnet" }

fix_flaky :: service(interval) {
  every 2h

  work_dir REPO

  on_run proc(_run) {
    $ git fetch origin main
    jailed repo_only {
      match ask fixer("Fix the failing test; write what you changed to $AFKD_SCRATCH_DIR/fix.md.") {
        Ok(_) => {}
        Err(e) => fail("fixer: #{e.message}")
      }
    }
  }
}
```

---

## Queues

A **queue** is a named lane spanning services — the way to say "these share one expensive
thing". Declare it at the top level, and join it with the service setting of the same name:

```conf
import "svc:fswatch"
import "svc:interval"

heavy :: queue

builder :: service(fswatch) {
  paths "src"

  work_dir "/path/to/repo"
  queue    heavy

  on_run proc(_run, _changes) {
    $ ./build.sh
  }
}

reindexer :: service(interval) {
  every 30m

  work_dir "/path/to/repo"
  queue    heavy

  on_run proc(_run) {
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
  wait spanning the next civil instant **skips** it (`run_missed` does not help: it makes up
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
the `▷ Queued` badge in `afk top`, `queued (heavy)` in the daemon log. Nothing is lost and
nothing is cut: runs already holding the lane run to their own end, and putting the capacity
back to 1 or more releases the waiters at once, by level, then share, then arrival. Pausing is an
edit plus a reload, `afk queue heavy 0` for a hold that lasts until the next reload, or
`afkd.set_capacity("heavy", 0)` from code. `afk lint` names a lane declared paused, so a hold
is never a silent one, and `afk validate` passes it. That is the move for the
hour the build host is down or the month the agent budget is spent: the work piles up
against the lane and goes when the lane comes back, without touching a single member.

**It does not bank a run per missed beat.** A service has a single coalescing pending run,
so it can have at most **one** run waiting on a lane: pausing six hours with an hourly
member queues one run, not six. Two consequences, both of which a pause wants: a
claim-bearing (tracker) trigger takes the lane *above* its poll, so a paused lane takes
**no claims** at all rather than claiming work it then stalls; and `on_start`/`on_stop` never
take the lane, so members still start, reload and restart normally — only their runs wait.

### Priority and weight

By default every service on a lane is equal and the lane is granted in plain arrival order.
A service says otherwise with the place it takes on the lane, two named arguments of the
queue:

- `priority=` — `High`, `Normal` or `Low`, default `Normal` — says which kind of job
  matters more: `queue heavy(priority=High)`.
- `weight=` — an integer from 1 to 1000, default 1 — says how much of the lane a service
  gets beside the others at its level: `queue heavy(weight=3)`.

`queue heavy(priority=High, weight=99)` writes both, and a bare `queue heavy` is
`Normal` at weight 1. Written as a service setting of its own, the level is an error whose
hint writes the queue call; a weight below 1 or above 1000 is an error too.

```conf
import "svc:interval"
import "svc:manual"

heavy :: queue

reindexer :: service(interval) {
  every 30m

  work_dir "/srv/search"
  queue    heavy(priority=Low)

  on_run proc(_run) {
    $ ./reindex.sh
  }
}

hotfix :: service(manual) {
  work_dir "/srv/app"
  queue    heavy(priority=High)

  on_run proc(_run) {
    $ ./ship-hotfix.sh
  }
}
```

When the lane frees it goes to the waiting run with the **highest** level; within a level,
to the one that has had least of the lane for its weight, ties broken by **arrival order**:

```text
lane `heavy` is held by `builder`; three runs arrive while it is held

  arrival   service      queue
  1         reindexer    heavy(priority=Low)
  2         hotfix       heavy(priority=High)
  3         docs         heavy(priority=Low)

  builder finishes    ->  hotfix     (highest level, however late it arrived)
  hotfix finishes     ->  reindexer  (both Low and new to the lane; the earlier arrival wins)
  reindexer finishes  ->  docs
```

- **Nothing is preempted.** Priority decides who goes *next*, never who is interrupted.
- **A free lane is taken by whoever asks**, at any level.
- **Only lane-mates are compared**: a `High` on one lane means nothing on another.
- **Priority is strict, so a `Low` service can wait indefinitely** behind a lane-mate that
  is always ready at a higher level — a busy board poller re-joins the line after every
  beat. There is no ageing rule that eventually lets a long wait win, and no weight lifts a
  waiter over a higher level.

**Weight shares the lane within a level.** Each service keeps a pass, how much of the lane it
has had: every turn adds one stride divided by its weight, and of the waiters at one level the
one with the lowest pass goes next. Two services that both keep waiting, one at
`weight=99` and one at the default, get the lane 99 times out of 100; at 3 and 1, three
turns to one.

- **Time away banks no turns.** A service that joins the line again is lifted to the pass
  its level last granted at, so a service that sat idle for an hour does not then take the
  lane for an hour.
- **Only work spends a turn.** A block on a lane its run already holds takes no turn, and a
  claim-bearing beat that wins the lane but claims nothing gives its turn back, so a tracker
  service that polls often spends its weight on work, not on empty checks.
- **A block takes its own place.** `with queue(heavy, priority=High, weight=4) { … }` waits
  at the place its call writes, `Normal` at weight 1 unless it says otherwise, whatever its
  service's runs take, and its turns count against its service's pass.

The place belongs to the member and the capacity to the lane, so no member can talk the
lane up. An `instances` copy inherits its base's lane and place, and the copies spend one
share between them. Changing a service's lane or place and reloading restarts the running
service on its new one as soon as it has no run in flight: at once when it is idle or still
waiting at the lane's door, having claimed nothing, and otherwise the moment its run ends,
which is never cut short.

For a **claim-bearing** trigger the lane covers the **poll and the claim** as well as the
run. Such a trigger takes an item on the tracker's side (a comment, a list move, a member
added) before its run starts, so gating only the run would let a service claim work it then
waits minutes to start. Instead a beat that comes due on a held lane waits at its level and
touches the tracker **not at all**, and the lane is released between beats so waiters get
their turn. A stop during the wait ends the beat with nothing claimed.

While a service waits for the lane its `afk top` row reads `▷ Queued <elapsed>` — its own
state, with a blank `Next Run` — and `afk status` prints it as `queued` with a trailing
`[queue heavy]`; neither bills the wait as run time. A claim-bearing service that wins the
lane moves to `◎ Checking <elapsed>` (`checking` in `afk status`) while it asks its board
for work, then to `▶ Busy` if it claimed something or back to `● Idle` if it did not. A
`Queued` service can be stopped (`x`), which abandons the wait; it cannot be run now (`t`),
since its turn is already pending. The info view (`i`) names the lane on a `Queue` row under
`Group`, reading `shared.heavy (High) · capacity 2` — the resolved name, the level
(always shown, `Normal` included) and the lane's **live** capacity, read off the
running daemon.

### Widening a lane from the dashboard

The capacity is also a **runtime** lever, for the 2am case where you want to let one
more through for the next hour while you watch. Every lane the daemon declares, whether a
service's `queue` names it or only a `with queue(…)` block reaches it, is listed in its
own small **queue table** one blank line under the last service row, a header row and then
one row per lane:

```text
Service       State                 Trigger

◆ render      ▶ Busy 12s            Every 1h

Queue       Usage              Capacity   Held   Waiting
≡ ops.gpu   ◆◆▯ ╎ ◇            3          2      1
≡ ops.cpu   ◆◆ ╎ ◇◇◇◇◇         1          2      5
≡ ops.io    ◆ ╎ ◇◇◇◇◇◇◇◇◇      1          1      9
≡ ops.nfs   ╎ ◇◇◇◇◇            0          0      5
≡ bulk      ▯▯▯▯ +28           32         0      0
```

Under `Usage`, a `◆`, the mark a running service wears, is a run or a `with queue(…)` block
**holding** a place on the lane, and a hollow `▯` is free capacity; past the `╎` fence — the
lane's door, drawn only when somebody is standing at it — each `◇`, the mark of a parked
service, is one run or block **waiting**. The counts are the daemon's own, sent when they
change and at most once a second, so the table can trail the service rows above it by up to a
second. There is one `◆` per place held, so the bar can run past the lane's own number while a
narrowed lane drains — the second row above is of capacity 1 and holding two — and the `◆` run
always matches the `Held` count beside it. Both runs are fitted to the column, and a run the
field cannot hold whole ends in ` +N` naming exactly how many it could not draw (the last row).
The numbers to the right are never fitted and always exact. A **paused** lane holding nothing
draws no bar but still opens the field with its door and stacks its waiters behind it, as the
fourth row does; the field is blank only when there is no bar **and** nobody waiting.

The table is laid out on its own: its `Usage` column takes whatever the terminal's width
leaves past the other four, a lane name sizes only its first column, and nothing in it moves
a cell of the service list above. The section ignores the `/` filter and the busy lens, so a
lane stays reachable when its services are hidden, and a board with no lane draws none.

Put the cursor on a lane row and press `l` to widen it by one, `h` to narrow it (the arrow
keys work too); from a **service** row on the lane, `+` and `-` do the same. All four are
bounded by 32 above and 0 below, which pauses the lane. A press at a bound changes nothing
and flashes the number the lane already has.

The change takes effect at once — widening admits a waiting run immediately, and narrowing
never stops a running one — and lives **only in the daemon's memory**: nothing is written to
the config, to `status.json` or to any state file, and a restart or **any** reload puts the
declared number back and tells every attached dashboard. The number is the lane's, not the
card's, so every card on it reads the same on every attached dashboard. `afk queue` is the
scripted twin, and `afkd.set_capacity(lane, n)` / `afkd.reset_capacity(lane)` the in-code one,
beside `afkd.get_capacity(lane)`, which reads the capacity as it is now (see [the standard
library](language/reference.md#14-standard-library)).

---

## Services

A **service** is the unit of supervision: one trigger, named in its header, and its code
slots: every service may write `on_start`, `on_stop` and `on_fail`, and its trigger kind
gives it the run slots. Its trigger's settings and its own sit in one flat block — by
convention the trigger's first, a blank line, the service's, then the slots.

```conf
import "std:env"
import "std:fs"
import "std:str"
import "svc:daily"

REPO :: "/home/user/Projects/widgets"

repo_jail :: jail {
  network    "localhost:*"
  read_write REPO
  read_only  "/usr/", "/etc/ssl/", "/etc/resolv.conf"
  env        "HOME", "PATH"
}

heavy :: queue { capacity 2 }

Target :: enum { Staging, Production }

ship :: proc(target: Target) {
  with env.vars({ DEPLOY_ENV: str.from_enum(target) }) {
    if Err(e) := sh("./deploy.sh", timeout=15m, capture=false) {
      fail("command failed: ./deploy.sh (#{e.message})")
    }
  }
}

nightly :: service(daily) {
  at       "02:30"
  day      Mon, Tue, Wed, Thu, Fri
  timezone "Europe/Oslo"

  work_dir    REPO
  jail        repo_jail
  queue       heavy
  autostart   false
  keep_runs   Always
  description "Ships the widgets to production every weekday night"
  env         { LOG_LEVEL: "info", RUST_BACKTRACE: "1" }

  on_start proc() { _ = fs.make_dir("cache/tmp", parents=true) }

  on_run proc(_run) { ship(Production) }

  on_stop proc() { _ = fs.remove_dir("cache/tmp", recursive=true, force=true) }
}
```

These keys belong to every service, whatever its trigger; no trigger kind, compiled in or a
plugin's, may declare one:

| Key            | Type                                     | Default                  | Notes |
|----------------|------------------------------------------|--------------------------|-------|
| `on_run`       | slot                                     | required                 | once per run, passed what the kind passes |
| `on_start`     | slot                                     | empty                    | once when the service starts; no parameters |
| `on_stop`      | slot                                     | empty                    | once when it stops, always; no parameters |
| `on_fail`      | slot                                     | empty                    | once after each run that faults; passed `run` and `outcome` |
| `work_dir`     | `str`, absolute                          | afkd's working directory | a relative one is an error, even `"."` |
| `jail`         | a jail's name                            | none: an agent needs one | wraps every slot, hooks included ([Jails](#jails)) |
| `queue`        | a lane, or `heavy(priority=…, weight=…)` | no lane                  | [Queues](#queues) |
| `env`          | `map[str, str]`                          | empty                    | variable names `[A-Za-z_][A-Za-z0-9_]*`; reaches the commands and agents of every slot |
| `autostart`    | `bool`                                   | `true`                   | `false` keeps the service stopped at boot |
| `keep_runs`    | `Always` or `On_Fail`                    | `On_Fail`                | where a run's directory lives ([below](#keep_runs)) |
| `stop_on_fail` | `bool`                                   | `false`                  | stop the service after its first faulted run |
| `instances`    | `n(N)`, `each(LIST)` or `on({"<pattern>": n(N) or each(LIST), …})`, N and the list's length 1 to 10 | `n(1)` | a pool of up to N copies, or one copy per string of a list, in the configuration or on each machine a pattern matches ([below](#instances)) |
| `description`  | `str`                                    | none                     | 1 to 200 characters, no control characters |

Every other key belongs to the trigger kind in the header ([Triggers](#triggers)), and an
unknown key is an error with a did-you-mean over both sets. A service must name a kind and
must have `on_run`.

`autostart false` boots the service stopped: it exists, its trigger is not armed, and it
waits for `s`. A reload reads it the same way for a service it adds: one that `autostart`s
starts as the reload adds it, and one written `autostart false` stays stopped. Changing
`autostart` on a service already there starts or stops nothing; it applies at the next boot.

`stop_on_fail true` stops the service on its **first** faulted run: that run finishes, its
`on_fail` runs, then `on_stop` runs, and the service stops exactly as `afkd.stop(self)` would stop it — start
it again with `s`. It covers runs only: a faulted `on_start` already stops the service, and
a faulted `on_stop` is logged and ignored.

`description` says what the service is **for**, in one sentence. It is shown as the
full-width `About` band at the top of the service's info page in `afk top` (`i` from the
list), wrapped to at most two rows. It is cosmetic: editing it and reloading repaints the
card with no restart asked for.

### Lifecycle

- `on_start proc()` runs once when the service starts (at boot, on `s`, on a restart). If it
  faults, no run happens and `on_stop proc()` still runs.
- `on_run proc(…)` runs once per run. Runs of one service never overlap: an event that arrives
  during a run coalesces into one pending run.
- `on_fail proc(run, outcome)` runs once after each run that faults, whatever the fault: a
  `fail(…)`, a runtime error or a `$` line's 10-minute bound. It runs in the failed run's own
  directory, so `run.id` is that run's, with `outcome.error.message` its fault and
  `outcome.duration` its span, and before `on_stop` when `stop_on_fail` stops the service. It
  never runs after a run that ends well or parks, nor after a faulted `on_start`. A fault in
  it is logged once and does not run it again. A tracker kind's own `on_fail` takes the item
  too and replaces it.
- `on_stop proc()` runs once when the service stops, whatever stops it: a stop, a restart, a
  quit, `stop_on_fail` after a faulted run, or a faulted `on_start`. It does not run after
  each run, and it has to tolerate an `on_start` that never finished. A daemon quit stops
  the services in bands by their typical run time, slowest first, waiting for each band
  before the next, so a service in a later band keeps running until its band is reached; a
  service that keeps a detached process alive stops last, so a process `on_start` launched
  stays up until every other service has stopped.
- A bare `return` ends a slot early with success; `fail` ends it with a fault.

**A foreground command that never returns holds the graceful drain until its timeout**
(10m unless its `sh` or `exec` call writes another), since afkd waits for the current step
before stopping. A long-running process starts in `on_start proc()` with
`sh(…, detached=true)`, which returns once the process is spawned, and is killed in
`on_stop proc()`. A detached command is one step line and no completion — you read "did
it launch?", never "did it finish?" — has no timeout, and `detached=true` beside a `timeout`
is an error.

What a command starts belongs to the command: when it ends, times out or is cancelled, all
of it is stopped, and more output is waited for up to 2 seconds after its own process ends.
`detached=true` is how something is left running. In a script, or under a daemon that cannot
make systemd scopes ([cli.md](cli.md#running-under-a-service-manager)), only the command's
process group is stopped, so a process that moved to a group or session of its own lives on.

<!-- validate: decl -->
```conf
vite :: service(interval) {
  every 5m

  work_dir  "/srv/app"
  autostart false

  on_start proc() {
    serve := "echo $$ > .vite.pid; exec vite --port 5173"
    if Err(e) := sh(serve, detached=true, capture=false) {
      fail("command failed: #{serve} (#{e.message})")
    }
    time.sleep(2s)
  }

  on_run proc(_run) {
    match sh("curl -fsS http://localhost:5173/", timeout=10s) {
      Ok(_) => {}
      Err(_) => fail("vite stopped answering")
    }
  }

  on_stop proc() {
    $ kill -- -$(cat .vite.pid)
    _ = fs.remove_file(".vite.pid", force=true) // best effort: vite is gone
  }
}
```

`$$` is the `sh -c` leader's pid and afkd puts every child in its own process group, so that
pid **is** the group id; `exec vite …` replaces the shell in place, keeping both.
`kill -- -<pgid>` — a negative pid — signals the whole group. This is an **unconfined** pattern:
under a jail each step gets its own pid namespace, so the recorded pid means nothing to
the `on_stop` step that reads it back — but the teardown is not needed there either, since a
jailed detached child dies with its own step's jail.

### `keep_runs`

A run's directory — its `run.log`, `trace.jsonl` and scratch — lives under
`runs/<identity>/<run id>/`. By default only the runs worth reading are kept there, and
`keep_runs Always` keeps every run:

|                  | `Always`                       | `On_Fail` (the default)                      |
|------------------|--------------------------------|----------------------------------------------|
| live scratch     | `runs/<identity>/<run id>/`    | `$TMPDIR/afkd/runs/<identity>/<run id>/`     |
| after a success  | kept                           | deleted                                      |
| after a fault or a park | kept                    | **moved** to `runs/<identity>/<run id>/`     |

So a clean run leaves nothing on disk — `runs/<identity>/` is never even created for a
service that never fails, and with `$TMPDIR` on a ramdisk its scratch rides RAM — while a
failure is still promoted onto disk where you look for it, transcripts included and symlinks
kept as symlinks. On a tracker trigger each attempt is its own run, so an item that fails
once and then succeeds keeps the failed attempt and drops the clean one.

`afk runs`, `afk trace` and the run tree `afk top` fills in when it attaches read a run
in flight from `$TMPDIR/afkd/runs/` as well as the kept runs. A remote `afk runs` or
`afk top` reads the daemon's own `$TMPDIR`. A local one reads its own, so run it with the
daemon's.

A restarted daemon carries each service's `Runs`, `Failures`, `Avg run time` and
`Last activity` on `afk top`'s info page across the restart. Under `Always` they come from
its kept runs, which are every run it made. Under `On_Fail` the kept runs are only its
failures, so they come from the tally the daemon keeps in `tally.json` in the state
directory. A run still in `$TMPDIR/afkd/runs/` still dates the service's `Last activity`.

### `instances`

`instances` says how many copies of the service may run, and where. An `n(N)` count is the
ceiling of an **elastic pool**: the service starts with one copy, starts the next whenever no
copy is idle, and stops an idle copy after **10 minutes** while another is idle, never going
past its N. An `each(LIST)` is no pool: it runs one fixed copy per string of its list. It takes
one of three forms, each written bare, as `n(2)`:

| Form                           | Runs |
|--------------------------------|------|
| `n(N)`                         | a pool of up to N copies in the whole configuration |
| `each(LIST)`                   | one copy per string of `LIST`, a `list[str]`, in the whole configuration |
| `on({"<pattern>": n(N) or each(LIST), …})` | on each machine a pattern matches, a pool of up to N copies or every copy of the list, and none on a machine no pattern matches |

N runs from 1 to 10 and is any `int` known at load, a constant included. `LIST` is any
`list[str]` known at load, `map.keys(ACCOUNTS)` of a constant map included, of 1 to 10 strings: an
element may stand more than once, and each time it does is a copy of its own with the same
`run.instance`, so `each(["a", "a", "b"])` is two copies on `"a"` and one on `"b"`. `instances` gives
the strings no meaning of its own; the config reads them, such as to pick the account a copy
runs on. A service with no `instances` is `n(1)`. Any other value is an error, a bare count
too: `instances 3` is pointed at `n(3)`, an `each` of a map or of a `list[int]` is refused, and
so is an entry of `on` that is neither `n(N)` nor `each(LIST)`. An `on` may mix the two.

A pool's copies are named `develop.0` upwards, on disk `selfdev.develop.0` and so on, each with
`AFKD_INSTANCE`, its index, in its environment. The copies of an `each` are named `.0` upwards
by their place in the list, and each has the string of its place as `AFKD_INSTANCE`. A service
whose N is 1, or whose list holds one string, keeps its plain name, so raising a count from 1
to 2 renames the service to `develop.0`; an `on` service is named `develop.0` when the largest
of its counts, or of its lists' lengths, is above 1, whichever machine it lands on. There is no
count beside `AFKD_INSTANCE`: a pool resizes, so a shard by a count cannot be sound over it.

On a machine of its own, `n(N)` runs a pool of up to N copies there, `each(LIST)` runs every
copy of its list, and a service of `on` runs nowhere: it places copies by a machine's name in
its organization, which a machine of its own has none of, and `afk doctor` reports each such
service as not ready. On a machine joined to
a configuration with others ([Several machines in one
configuration](cli.md#afk-cloud--join-this-machine-to-an-organization)), `n(1)` is one copy on
one live machine, placed on the machine whose id gives the highest first 8 bytes, read
big-endian, of the SHA-256 of the service's name, a NUL byte and the id, and started there only
once no other machine runs it, so it runs on one machine only and a machine coming or going
moves only the services it wins or held. Each copy of an `each(LIST)` is placed so, as a single
copy is, by its own name. `n(N)` above 1 is one pool over the configuration's
machines: its `develop.0` is placed so, and every other copy starts and stops where the server
asks, on whichever machine it asks, at an index below N. A machine never grows or shrinks that
pool itself.

A service of `on` runs the machine's own copies there, up to the N of the pattern that matches
the machine's name as the server knows it, or every copy of the list when it matches an
`each`, and nothing of the service where no pattern
matches. A pattern is a machine's name in which `*` stands for any run of characters, and case
counts: `"alpha-7941"`, `"delta-*"`, `"*"`. Where several match, the one with the most
characters other than `*` wins, and the first written wins a tie. A pacer that every machine
runs, each on its own load:

```conf
import "svc:interval"

pacer :: service(interval) {
  every     5m
  instances on({ "*": n(1) })

  on_run proc(_run) {
    $ uptime >> pacer.log
  }
}
```

A build that runs on the machines you name is an `on` service with `autostart false`: those
machines load it stopped, and it runs only where it is started, with `afk start develop/build`
on that machine or `afk @orion start develop/build` from another. A machine no pattern matches
loads none of it.

```conf
import "svc:manual"

build :: service(manual) {
  instances on({ "alpha-*": n(1) })
  autostart false

  on_run proc(_run) {
    $ make release
  }
}
```

A service whose copies each run on their own account maps the account names to their Claude
login dirs, and runs one copy per name. `run.instance` is the copy's name, which the run looks
up, and `$AFKD_INSTANCE` holds the same string:

<!-- validate: decl -->
```conf
ACCOUNTS :: { a: "/srv/claude/a", b: "/srv/claude/b" }

bosse :: service(manual) {
  instances each(ACCOUNTS |> map.keys)

  // Run every slot on the host, with no jail.
  jail unconfined

  on_run proc(run) {
    dir := ACCOUNTS[run.instance] ?? fail("no account #{run.instance}")
    with env.vars({ CLAUDE_CONFIG_DIR: dir }) {
      match ask builder("Take the next task in the queue, in English or 日本語.") {
        Ok(_) => {}
        Err(e) => fail("builder: #{e.message}")
      }
    }
  }
}
```

A pool's copies are named `.N` from the start. `develop.0` always exists and is never retired;
afkd starts the next copy at the lowest free index the moment no copy is idle, and stops and
drops a copy that has been idle for **10 minutes** while another copy is idle or waiting at its
lane's door before it checks for work, so a retired copy's index is reused and its history
spans several lifetimes. Stopping the base stops the pool: it starts nothing more, and every
copy retires on its own 10-minute clock.

On a machine joined to a configuration with others, the server asks for each copy `develop.N`
of an `n(N)` pool where it wants it, and asks again to stop it, and the copy's run finishes
first. A machine that does not hold `develop.0` runs a copy it is asked for all the same, and a
machine forgets what it was asked when it restarts or leaves the configuration, which the
server asks again. Its instance rows tell the copies of the pool apart from other instances,
by marking each with the pool's N, so the server never asks past it.

A pool only adds **capacity** behind a claim-bearing trigger, where an extra copy claims the
next item; on a clock, watch or webhook trigger each copy runs its own schedule, which is an
`afk lint` finding, as is a pool on a lane of capacity 1 (the lane serializes the copies). A
copy waiting at a lane's door is never counted as capacity,
so on a lane of capacity `N` a pool settles at `N` running copies plus one waiting, and on a
paused lane it grows nothing at all.
A copy waiting there before it has claimed anything — every tracker trigger takes its lane
before it checks for work — is a spare like an idle one: waiting does not restart its
10-minute clock, and surplus waiters retire on it, the one idle longest first, while the base
stays. So a pool on a paused lane shrinks back to `develop.0`, waiting alone. A copy waiting
with a run already due is never retired for age, since stopping it would lose that run.

The plain name addresses every copy — `afkd.stop("develop", wait=true)` stops them all, and
`afk restart develop` restarts them all — while `develop.1` addresses one, and
`"develop.#{int.to_str(i)}"` a computed one in code. The names `develop.0` to `develop.9` are reserved
whenever a count is above 1. `afk top` shows the copies as one row, `develop ×3`, whose keys
reach every copy.

### Slots and payloads

A service's slots have two owners. The base service owns `on_start proc()` and `on_stop proc()`,
identical in every service and passed nothing, since they are not part of any run, and
`on_fail proc(run, outcome)`, run after each run that faults. The
trigger kind owns everything about runs: which run slots exist (`on_run`, and for a tracker
its hooks) and what each is passed.

| Kind                                             | Slot                    | Parameters                                          |
|--------------------------------------------------|-------------------------|-----------------------------------------------------|
| every kind                                       | `on_start`, `on_stop`   | none                                                |
| every kind                                       | `on_fail`               | `run: afkd.Run, outcome: afkd.Outcome`              |
| the clock kinds and `manual`                     | `on_run`                | `run: afkd.Run`                                     |
| `fswatch`                                        | `on_run`                | `run: afkd.Run, changes: list[str]`                 |
| `webhook`                                        | `on_run`                | `run: afkd.Run, request: webhook.Request`      |
| a tracker plugin                                 | `on_run`                | `run: afkd.Run, card: trello.Card` (the plugin's handle) |
| a tracker plugin                                 | `on_done`, `on_park`, `on_fail` | the same, then `outcome: afkd.Outcome`      |
| a tracker plugin                                 | `on_claim`              | `card: trello.Card` (no run: none exists yet)      |

- Every slot is a setting whose value is a proc — `on_start proc() { … }`, `on_run proc(run) { … }` — and a
  slot written without `proc`, `on_run(run) { … }`, or without its parentheses is an error.
- A slot names every parameter the kind passes, in the kind's order, and leaves their types
  to the kind — `on_run proc(run, card)` is checked as `run: afkd.Run, card: trello.Card`
  written out would be. Names are free, and a parameter the slot does not read is written
  `_name`, or `_` to skip it: a plain name it never reads is the `unused-parameter` warning.
  A type that is written must be the kind's. A missing or extra parameter, or another type,
  is an error whose hint writes the head: `write on_run proc(run, changes)`.
- Every run slot is passed the run first, an `afkd.Run`: `run.id` is the run's directory
  name under `runs/<identity>/` — what `afk runs` lists — and `run.scratch_dir` its
  scratch directory. `run.machine` is the machine's name in the organization it joined on
  app.afkd.sh, or its hostname while it has joined none; `run.service` is the `<identity>`,
  the service as `afk trace` takes it before the slash; and `run.instance` is the copy's
  string, a `str`, as `$AFKD_INSTANCE` holds it: the copy's string under `each(LIST)`, its
  index under `n(N)`, and `"0"` for a service that is not copied. So
  `afk trace <service>/<id>` finds the run. There is no ambient run: code that needs run
  data takes it from this parameter, and a proc that needs it is passed it.
- Slots return no value, are never called directly, and no proc is assigned to one.

Commands also find the scratch directory in `$AFKD_SCRATCH_DIR`, and a copy of a pool its index,
a copy of an `each` its string, in `$AFKD_INSTANCE`. Those are **environment** variables, expanded by
the shell or read by the agent, never by afkd: write `run.scratch_dir` in code and
`$AFKD_SCRATCH_DIR` in a command or a prompt.

<!-- validate: decl -->
```conf
design :: service(manual) {
  work_dir "/path/to/repo"

  // Run every slot on the host, with no jail.
  jail unconfined

  on_run proc(run) {
    match ask architect("Write your design to $AFKD_SCRATCH_DIR/design.md, in English or 日本語.") {
      Ok(_) => {}
      Err(e) => fail("architect: #{e.message}")
    }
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
then afkd's own `AFKD_SCRATCH_DIR` and `AFKD_INSTANCE`. `env.get(…)` in
the language only ever reads the first layer.

<!-- validate: decl -->
```conf
deploy :: service(interval) {
  every 30m

  work_dir "/path/to/repo"
  env      { DEPLOY_ENV: "staging" }

  on_run proc(_run) {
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
block. Seven kinds are compiled in, each imported from its own package of the `svc`
collection: `interval` from `import "svc:interval"`, `hourly` from
`import "svc:hourly"`, `daily` from `import "svc:daily"`, `monthly` from
`import "svc:monthly"`, `manual` from `import "svc:manual"`, `fswatch` from
`import "svc:fswatch"` and `webhook` from `import "svc:webhook"`
([Std imports](language/reference.md#125-std-imports)). Issue trackers are **plugins** you install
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
next, and only the empty list keeps brackets: `[]`. Runs never overlap, and the
`r`-restart, stop and reload behaviour below holds for every kind.

### Durations and jitter

On the repeating waits — `every` on `interval` and on a tracker — a range `lo~hi`
(`every 2m~3m`) picks a fresh duration in it on **each** cycle, so several copies of a
service stop running in lockstep. `lo < hi` is required; an equal or inverted range is an
error naming the key, and so is a range where the key takes one duration (`debounce`, an
agent's `timeout`).

The two waits differ in when the first one happens. A tracker's `every` is the gap
**between** checks: a poller checks the moment it starts — at boot, after a reload, on a
hand start, or when a pool starts a copy — and only then falls into its
cadence. `interval`'s `every` is the gap **before** every run, the first included: an
`interval` service waits out its period before it runs at all. The one exception is
[`run_missed`](#run-missed).

### `interval`

Runs when a fixed duration elapses.

| Key          | Type                         | Default  | Notes |
|--------------|------------------------------|----------|-------|
| `every`      | `duration` or a jitter range | required | the gap between runs |
| `run_missed` | `bool`                       | `false`  | see [Run missed](#run-missed) |

`every` is the **gap between** runs, not a rate: the next wait begins when a run finishes,
so runs never overlap. The **first run is after one full period**, not at startup — running
at startup is `on_start proc()`'s job. A run asked for by hand counts: the `t` key, `afk run` or
`afkd.run(…)` starts a fresh period (a fresh jitter draw for a range) from that run, so
running an `every 24h` service by hand postpones its next run by a whole new day.

<!-- validate: decl -->
```conf
heartbeat :: service(interval) {
  every 30m~40m

  on_run proc(_run) {
    $ echo still alive
  }
}
```

### `hourly`

Runs at minutes past the hour, optionally within a window, on chosen weekdays.

| Key          | Type                                             | Default      |
|--------------|--------------------------------------------------|--------------|
| `at`         | `list[str]` of `":MM"`                           | required     |
| `between`    | `list[str]` of exactly two `"HH:MM"`, half-open  | all day      |
| `day`        | `list[time.Weekday]`: `Mon` … `Sun`              | every day    |
| `timezone`   | `str`, an IANA zone name                         | system local |
| `run_missed` | `bool`                                           | `false`      |

<!-- validate: decl -->
```conf
sweep :: service(hourly) {
  at       ":15", ":45"
  between  "09:00", "17:00"
  day      Mon, Tue, Wed, Thu, Fri
  timezone "Europe/Lisbon"

  on_run proc(_run) {
    $ ./sweep.sh
  }
}
```

### `daily`

Runs at wall-clock times, on chosen weekdays.

| Key          | Type                                             | Default      |
|--------------|--------------------------------------------------|--------------|
| `at`         | `list[str]` of `"HH:MM"`, 24-hour                | required     |
| `day`        | `list[time.Weekday]`: `Mon` … `Sun`              | every day    |
| `timezone`   | `str`, an IANA zone name                         | system local |
| `run_missed` | `bool`                                           | `false`      |

`daily`, `hourly` and `monthly` are **edge-triggered**: a target that passed unrun is
skipped, not replayed — unless `run_missed` is set. Each target runs once on its first real
occurrence, so an instant a DST shift skips or repeats runs once, and a run asked for by
hand leaves the civil target untouched.

<!-- validate: decl -->
```conf
reports :: service(daily) {
  at       "09:00", "17:30"
  day      Mon, Tue, Wed, Thu, Fri
  timezone "America/Chicago"

  work_dir "/srv/reports"

  on_run proc(_run) {
    $ ./digest.sh
  }
}
```

### `monthly`

Runs at wall-clock times on chosen days of the month.

| Key          | Type                                  | Default      |
|--------------|---------------------------------------|--------------|
| `day`        | `list` of day tokens                  | required     |
| `at`         | `list[str]` of `"HH:MM"`              | required     |
| `timezone`   | `str`, an IANA zone name              | system local |
| `run_missed` | `bool`                                | `false`      |

A day token is an int `1` to `31`, `Last` — the month's real last day — or
`<Ordinal>_<Weekday>`: the ordinal one of `First`, `Second`, `Third`, `Fourth`, `Fifth` or
`Last`, the weekday one of `Mon` … `Sun` or the class word `Weekday`, meaning any of Mon–Fri.
So `First_Mon` is the first Monday of each month, `Last_Fri` the last Friday, and
`First_Weekday` the month's first business day — the 3rd in a month that opens on a
Saturday. `Weekday` belongs to `monthly`'s `day` only; `daily` and `hourly` want
`day Mon, Tue, Wed, Thu, Fri`.

`day` is a **set**: the month's days are the union of every token, de-duplicated, so
`[ 1, First_Mon, First_Weekday ]` in a month whose 1st is a Monday runs once. `Last`,
`Last_Fri` and `Last_Weekday` are three different tokens: May 2026 ends on a Sunday, so
`Last` is the 31st and `Last_Weekday` the 29th; June 2026 ends on a Tuesday, so `Last` and
`Last_Weekday` are both the 30th while `Last_Fri` is the 26th.

A numeric day above 28 runs only in the months that have it — no clamp, no shift — and
`afk lint` reports it, as it does a `Fifth_<Weekday>` over a named day; use `Last` for "the
last day of every month". The first to fourth of a weekday always occur, `Last_<Weekday>` always
exists, and every class ordinal up to `Fifth_Weekday` occurs in every month (the shortest
month holds exactly 20 business days), so `afk lint` reports none of those.

<!-- validate: decl -->
```conf
reconcile :: service(monthly) {
  day      1, 15, Last, First_Mon, Last_Weekday
  at       "18:00"
  timezone "Asia/Kolkata"

  on_run proc(_run) {
    $ ./reconcile.sh
  }
}
```

### `fswatch`

Runs when files change under one or more paths.

| Key        | Type                                       | Default                 |
|------------|--------------------------------------------|-------------------------|
| `paths`    | `list[str]`                                | required                |
| `events`   | `list` of `Create`, `Modify`, `Delete`     | all three               |
| `match`    | `list[str]` of globs                       | everything, any depth   |
| `ignore`   | `list[str]` of globs                       | nothing                 |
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

`on_run proc(run, changes)` is passed the path of every event that passed `events`, `match` and
`ignore` in the window that started the run — relative to `work_dir` when under it, else
absolute, each once, sorted. A run asked for by hand gets an empty list.

<!-- validate: decl -->
```conf
rebuild_docs :: service(fswatch) {
  paths    "docs", "README.md"
  events   Create, Modify
  match    "**/*.md"
  ignore   "**/node_modules/**", "*.tmp"
  debounce 500ms

  work_dir "/path/to/repo"

  on_run proc(_run, changes) {
    for path in changes {
      $ ./render.sh #{path}
    }
    if Err(e) := sh("make docs", timeout=10m, capture=false) {
      fail("command failed: make docs (#{e.message})")
    }
  }
}
```

### `webhook`

Runs when an authenticated inbound HTTP request arrives — the way to run a service from the
outside, on demand.

| Key      | Type                                | Default            |
|----------|-------------------------------------|--------------------|
| `secret` | `str`, embedded in the URL          | required           |
| `listen` | `str`, `host:port`                  | `"127.0.0.1:8787"` |

**The secret is the authentication.** A request to `POST /hook/<secret>` (a `GET` works too)
whose secret matches runs the service; the secret is compared in constant time, and anything
else is a uniform `404` with no side effect. So it must be a long, unguessable random string —
a **capability URL**: a secret shorter than 32 characters loads, and `afk lint` reports it.
Choose something like `openssl rand -hex 32`, and keep it out of the config text: read it with
`env.get(…) ?? fail(…)`, so an unset variable fails the load rather than loading a fallback.

**Exposure and TLS.** The default bind is loopback, and `listen` binds the address you name
as written, so securing exposure is the operator's job. afkd speaks plain HTTP: put a reverse
proxy in front to terminate TLS, and configure it **not to log** the request path for the
hook location, since the secret travels in the URL. afkd itself logs no secret. Services
sharing a `listen` share one server, routed by secret. An address that cannot be bound parks
the services behind it crashed with the reason, and starting one again retries the bind; a
request that is never finished is dropped after a couple of seconds.

`on_run proc(run, request)` is passed the request that rang, as a `webhook.Request`: its
`method`; its `path` with the secret replaced (`/hook/***`, then `?` and the query string when
one was sent), so the secret never reaches a run; its `headers` by lower-cased name, a header
sent twice joined with `", "`; and its `body`, the `Content-Length` bytes as text. A body over
64 KiB is refused with `413` before anything runs, and a chunked body arrives empty. The body
is whatever the sender wrote: treat it as untrusted text. A request arriving during a run
replaces any still waiting, and a run asked for by hand gets an empty request.

<!-- validate: decl -->
```conf
DEPLOY_HOOK :: env.get("DEPLOY_HOOK_SECRET") ?? fail("DEPLOY_HOOK_SECRET is unset")

deploy :: service(webhook) {
  secret DEPLOY_HOOK
  listen "127.0.0.1:8787"

  work_dir "/srv/app"

  on_run proc(_run, request) {
    if request.method != "POST" {
      return
    }
    $ ./deploy.sh
  }
}
```

### `manual`

No keys. The service starts and runs only on demand: the dashboard's run-now key (`t`),
`afk run`, or `afkd.run(…)` from another service. That is the way to say "only when I
ask".

<!-- validate: decl -->
```conf
release :: service(manual) {
  work_dir "/path/to/repo"

  on_run proc(_run) {
    $ ./release.sh
  }
}
```

The run-now key is not limited to `manual` services: it runs **any** started, idle service
now. The run is always *inserted* — no scheduled run is dropped — and what happens to the
schedule after it depends on the kind: `interval` and a tracker's poll start a fresh period
from it, while `daily`, `hourly` and `monthly` keep their civil target. The footer offers
`t run now` whenever the selected service is idle.

### Run missed

The four clock kinds — `interval`, `hourly`, `daily` and `monthly` — each take a `run_missed`
`bool` beside their schedule. It is off unless written, and off changes nothing and writes
nothing to disk for that service.

<!-- validate: decl -->
```conf
housekeeping :: service(interval) {
  every      24h
  run_missed true

  on_run proc(_run) {}
}
nightly_report :: service(daily) {
  at         "02:00"
  run_missed true

  on_run proc(_run) {}
}
sweep :: service(hourly) {
  at         ":15"
  run_missed true

  on_run proc(_run) {}
}
invoices :: service(monthly) {
  day        1
  at         "06:00"
  run_missed true

  on_run proc(_run) {}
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
booted stopped by `autostart false` and a retired pool copy each forget their
record; a restart with `r` and a reload keep it, and a faulted run still counts as "it ran".
The record lives in `~/.local/state/afkd/due.json`, per home.

### Issue trackers

Trello, Gitea, GitLab and GitHub triggers are plugins: install the one you use, import it in
the file that uses it, and its kinds become trigger kinds like any other.

```text
afk install @afkd/trello      service(trello)
afk install @afkd/gitea       service(gitea) for issues, service(gitea.pr) for pull requests
afk install @afkd/gitlab      service(gitlab) for issues, service(gitlab.mr) for merge requests
afk install @afkd/github      service(github) for issues, service(github.pr) for pull requests
```

Each plugin's README — `https://github.com/afkd-sh/afkd-plugins/tree/main/@afkd/<name>#readme`
— is that tracker's reference: its settings, its hooks and actions, and a worked example. Each
also ships its tracker's write-back skill under its own install name, such as
`@afkd/trello/trello` ([Skills](#skills)).

afkd itself reads two settings from any claim-bearing kind (`every` takes a range, as
[Durations and jitter](#durations-and-jitter) says); the plugin's manifest declares the rest,
its hooks and the parameters of each:

| Key            | Type                         | Default | Notes |
|----------------|------------------------------|---------|-------|
| `every`        | `duration` or a jitter range | `30s`   | the gap between checks |
| `max_attempts` | `int`                        | `1`     | the attempts one item gets |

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
import "afkd"
import "ai:claude"
import "std:duration"

import "@afkd/trello"

TRELLO_BOARD :: "https://trello.com/b/BOARDID/widgets"

coder :: agent(claude) {
  timeout 2h
  model   "opus"
  session Per_Item
}

task :: proc(_run: afkd.Run, card: trello.Card) {
  match ask coder("Implement the card in $AFKD_SCRATCH_DIR/task/README.md: #{card.title}.") {
    Ok(_) => {}
    Err(e) => fail("coder: #{e.message}")
  }
  $ cargo test
}

develop :: service(trello) {
  board        TRELLO_BOARD
  api_key      "REPLACE_ME"
  token        "REPLACE_ME"
  pick_from    "Up for Grabs"
  every        1m~3m
  max_attempts 2

  work_dir "/path/to/widgets"

  // Run every slot on the host, with no jail.
  jail unconfined

  on_claim proc(card) {
    match trello.add_member(card) {
      Ok() => {}
      Err(added) => fail("trello.add_member: #{added.message}")
    }
    match trello.move_to(card, "In Progress", at=Top) {
      Ok() => {}
      Err(moved) => fail("trello.move_to: #{moved.message}")
    }
  }

  on_run proc(run, card) { task(run, card) }

  on_done proc(_run, card, outcome) {
    match trello.move_to(card, "Review", at=Top) {
      Ok() => {}
      Err(moved) => fail("trello.move_to: #{moved.message}")
    }
    _ = trello.comment(card, "landed in #{duration.to_str(outcome.duration)}")
  }

  on_fail proc(_run, card, outcome) {
    _ = trello.move_to(card, "Backlog", at=Bottom)
    if outcome.error != nil {
      _ = trello.comment(card, "failed: #{outcome.error.message}")
    }
  }
}
```

The item a claiming kind passes is its handle. `on_done`, `on_park` and `on_fail` run in the
finished run's directory, so their `run` is that run, and they are passed its `afkd.Outcome`
last: `duration`, and `error` (`nil` in `on_done` and `on_park`, the fault in `on_fail`). `on_claim` runs before
the run exists, so it is passed only the card; calling a proc that takes an `afkd.Run` from it
is an error, as from `on_start`. Cost and turns belong to each agent call's reply, not to the
outcome.

A board or forge poller claims nothing while the filesystem holding its runs tree has less
than 2 GiB free: the beat passes without touching the tracker, and the service log says so
once, then again once there is room. So a disk that cannot hold a brief spends no item's
attempts. Clock, watch and webhook triggers are never held back.

**A tracker's text is untrusted input.** A compiled-in trigger carries no content — a clock
ticks, a file changes, a doorbell rings. A tracker fetches an item somebody else wrote and
writes it into the run's scratch directory as the folder `task/`. Its `README.md` is the
item's text, which an agent call normally hands the agent as its prompt, so anyone who can
file or comment on an item afkd polls is writing into that prompt; the files it links, an
attachment or an image, are written beside it byte for byte. afkd writes `task/README.md`
under a header naming the item's source and marking everything below its `---` rule as data
rather than instruction. **That is legibility, not a defence**:
a model can still be talked around it, and afkd neither filters nor refuses hostile text.
What bounds the blast radius is what you scope the run with — a jail for OS confinement,
and the `allow` and `deny` the agent's job needs. afkd sets no floor of its own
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
an action called with the wrong handle is a load error, and `afk doctor` probes the tools
the manifest names. afkd **reads** a manifest and never runs a plugin to ask, so
`afk validate` and `afk doctor` stay offline and spawn nothing. `afk plugins` lists what is
installed ([CLI](cli.md#afk-plugins--what-is-installed)); writing one is
[Writing an afkd plugin](plugins.md).

---

## Plugins

A plugin is installed under the config directory's `plugins/` by its scoped name —
`@afkd/trello`, `@examples/web_ui`, and `@local/inbox` for an unscoped install — and imported
**per file** by that name. A file uses it under its **leaf**, the name's last segment, or
under the name it imports it `as`:

- `import "@scope/name"` makes the plugin's kinds, actions and withables available in that
  file, under its leaf name. Using a plugin a file does not import is an error with an
  import hint; importing one that is not installed is an error with an install hint.
- A leaf is an identifier and never a reserved word (`afk install` refuses otherwise).
  Several installed plugins may share a leaf; a file importing two of them renames all but one
  with `as` — `import "@acme/trello" as acme_trello`. `as` renames any plugin import, clash
  or not: beside `import "@afkd/trello" as board` the file writes `service(board)` and
  `board.move_to(…)`, and the leaf names nothing there.
- In one file, a plugin's name may not equal an imported package's or a std import's.
  Rename either import with `as`: `import "std:git" as std_git` or
  `import "@acme/git" as acme_git`.

| A plugin provides              | Written as                                 | Example                                   |
|--------------------------------|--------------------------------------------|-------------------------------------------|
| its main kind, if it marks one | `service(leaf)`, `leaf.agent(…)`           | `service(gitea)`                          |
| any other kind                 | `service(leaf.kind)`, `leaf.kind_agent(…)` | `service(gitea.pr)`, `acme.fast_agent(…)` |
| actions, each a `result[nil, leaf.Error]` | `leaf.action(args)`                        | `trello.move_to(card, "Review", at=Top)` |
| withables                      | `with leaf.name(args) { … }`               |                                           |
| handle types                   | `leaf.Type`                                | `trello.Card`                             |
| hooks, which are code slots    | settings of a service of its kind          | `on_claim`, `on_done`                     |
| skills                         | a name under its install name              | `@afkd/trello/trello`                     |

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

A **companion** is a plugin afkd starts alongside itself for as long as it runs — a web UI on
a port, a notifier — which code never calls and a file never imports. Installing one is its
opt-in: every installed companion runs at startup and on reload, and uninstalling it is how to
stop it. Its settings, if it takes any, live in one file named by its install name, beside its
directory — `plugins/@examples/web_ui.afk` next to `plugins/@examples/web_ui/`, never inside
it, since `afk update` replaces the directory:

<!-- validate: companion -->
```conf
// ~/.config/afkd/plugins/@examples/web_ui.afk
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
- A file for a plugin that is not installed, or one with no config schema, is an
  `afk lint` finding and is ignored. A reload picks up an install, an uninstall or a changed
  file.

A **provider** may declare a config schema too. Its file is checked the same way, and its
settings reach each child afkd starts for one of its actions
([plugins.md](plugins.md#a-child-for-one-call)), so a tracker's token can live there rather
than in the `env` of every service that calls it.

### Conf packs

A **conf pack** is a plugin with no executable and no protocol, only config — a working
service recipe, a jail policy, a set of named agents — and optionally skills
([CLI](cli.md#afk-install-source--fetch-a-plugin-and-place-it)). Imported like any plugin,
it makes available a **package**: the pack's definitions.

```text
~/.config/afkd/plugins/@local/notes/
  afkd-plugin.toml    shape = "conf-pack"   the manifest — read, never run
  agents.afk          a file of the pack's package, named notes
  services.afk        another
```

```text
import "@local/notes"
```

- A pack's package is the `.afk` files directly in its install directory, and its name is
  the pack's leaf, where a tree package's is its whole path; a pack's subdirectories are
  not read.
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

An agent's `skills` list names reusable capabilities. Each name is resolved before the call
and the resolved directory is **copied** under the run's own scratch, which the agent can
already reach — so a skill needs no grant of its own, and a skill a run mutates dies with
that run rather than poisoning its source.

<!-- validate: decl -->
```conf
helper :: agent(claude) {
  model  "sonnet"
  skills "@afkd/telegram/telegram", "code/review", "@afkd/trello/trello"
}
```

**Where a name is looked up.** A name is a **relative path**, resolved against three tiers in
order, first hit wins:

| # | Tier                             | Looked for                                                   |
|---|----------------------------------|--------------------------------------------------------------|
| 1 | the service's own project root   | `<work_dir>/.afkd/skills/<name>/SKILL.md`                    |
| 2 | your afkd config directory       | `~/.config/afkd/skills/<name>/SKILL.md`                      |
| 3 | an installed plugin, by its name | `~/.config/afkd/plugins/<install name>/skills/<skill>/SKILL.md` |

So a project or home copy always **shadows** a plugin's skill of the same name.
Tier 3 is reached only by a name whose first segments are an installed plugin's install name:
a plugin installed as `@local/inbox` shipping `skills/triage/` is `@local/inbox/triage`, and
`@afkd/trello/trello` is the tracker's write-back skill. So two plugins can never collide,
and a plugin can never shadow another's. Nothing auto-attaches: a plugin being in use
hands its skill to no agent — the `skills` list does
([Shipping a skill](plugins.md#shipping-a-skill)).

afkd never creates or writes the `~/.config/afkd/skills` tier: it is yours. The Telegram
plugin's skill is `@afkd/telegram/telegram` — reply to the run's message, react to it, send or
edit a text or a file, fetch a file, and call any other Bot API method.

**A namespaced name is a path, not a sub-skill.** `kanban/commenting` names no part of
another skill; it resolves only if some tier holds `kanban/commenting/SKILL.md`. (Once resolved
it is staged under the flattened segment `kanban-commenting`, which is internal — the config
spelling never changes.)

**A name that resolves nowhere is skipped at run time**, and the agent runs without it; the
run log gets a line naming the skill and each place afkd looked. A name that is not a plain
relative path (one with `..`, a leading `/`, or an empty or `.` segment) looks in no place at
all and is skipped the same way. A send inside a `jailed` block or a jailed service has its
skills resolved and staged by the daemon, under the run's scratch, so a jail sees a skill that
lives in your config directory though it cannot read that directory itself. Two commands catch
a missing name first, and disagree deliberately: `afk lint` **reports** it — it
never touches the filesystem, so it can prove a name is provided by an installed plugin but
never that it is absent — while `afk doctor` **fails** it (exit 3), since checking
the config against *this* host is its job, naming each place it looked. So a skill you keep in
`~/.config/afkd/skills` is reported by `lint` and passed by `doctor`: that pair is intended.

---

## Daemon

The daemon's settings are in the `daemon` block of `package main`. See [ADR-0060](adr/0060-client-server-split-and-afkd-top.md)
for the transport itself.

```conf
import "std:env"

daemon {
  runs_dir "/srv/afkd/runs"
  listen   "0.0.0.0:8788"
  password env.get("AFKD_PASSWORD")
}
```

| Key        | Type                                  | Default                   |
|------------|---------------------------------------|---------------------------|
| `runs_dir` | `str`, absolute                       | the state directory's `runs/` |
| `listen`   | `str`, a numeric `host[:port]`        | no TCP endpoint           |
| `password` | a non-empty `str`, or `nil`           | required with `listen`    |

- At most one `daemon` block, and only in `package main`.
- `runs_dir` is the root every service's run tree lives under,
  `<runs_dir>/<identity>/<run id>/`, so run traces collect in one place. Moving it and
  reloading drifts every service: a stopped one writes its next run under the new root once
  it is started, and a running one restarts on it as soon as it has no run in flight, a run
  in flight finishing under the old root.
- `listen` without `password` is an error. The one way out is `password nil`, the literal
  `nil` written as the value, which binds deliberately unauthenticated, and `afk lint`
  reports it — anyone who can reach the address can attach, and afkd speaks plaintext either way.
  Nothing computed opens the endpoint: a password that is `nil` at load (an unset variable,
  a constant) is an error, naming the variable when the password reads one, and so is a
  `nil` written into the value, as in `env.get("AFKD_PASSWORD") ?? nil`, whatever the
  environment holds.
- An empty password is an error, written, held by a constant or read from a variable that is
  set but empty. `password none` is an error whose hint writes `password nil`, and a quoted
  `password "none"` is an ordinary four-letter password.
- The port defaults to 8788 on both ends, and an IPv6 literal takes brackets for an explicit
  one (`[::1]:9000`). `listen` wants a numeric address, since it binds one rather than
  resolving a name.
- The daemon binds its endpoint **once, at startup**. A reload notices a changed `listen` or
  `password` and says so, but only restarting afkd binds the new address.

`afk top` reads no file of its own: it attaches over the local socket, or to the daemon an
`@host[:port]` target names, and asks for the password when that daemon wants one. Its keys
and colours are in [The afk top dashboard](cli.md#the-afk-top-dashboard).

---

## Validation

`afk validate`, the daemon at startup and every reload check everything below before
anything runs; a reload that fails leaves the running config in place. `afk doctor` adds the host probes on top: every executable a definition needs (the
agent runtime, a skill's tools) must resolve on `PATH` and run, and every jail must be
enforceable by the platform backend. Neither checks that a `work_dir` exists or that a
prompt file is there — that surfaces at run time.

Each diagnostic is `file:line:col: error: message`, the source line, a caret span,
then optional `hint:` and `note:` lines. All of them are reported in one pass, errors in one
package never hide errors in another, and `--log-format json` emits one object per
diagnostic with the same fields. They print sorted by file, then position; past 200 errors in
one file, the rest collapse into one `... and N more in <file>` line, which the JSON form
never does.

```text
selfdev/selfdev.afk:112:5: error: unknown name "buidler"
    buidler(prompt(build))
    ^^^^^^^
  hint: did you mean "builder" (selfdev/selfdev.afk:41)?
```

| Area | Errors |
|------|--------|
| lexical | unknown escapes, unterminated strings, a backtick string on one line, a line indented less than its closing fence, invalid numbers and durations, a missing `;` between same-line statements, missing commas, a trailing comma missing on a multi-line list or present on a single-line one |
| packages | a malformed import path (absolute, `..`, `.` or empty segments, a trailing `/`, empty, or into `plugins/`), an import of a directory that does not exist or holds no `.afk` file, a package directory with a path segment that is not a `lower_snake` identifier or is a reserved word (every segment of the path is checked, not only the leaf), a conf pack and a directory at the config root with one name, two conf packs with one name, a service of `main` named like the first segment of a loaded package's path (the two would share `runs/<name>/`), an import cycle, an import of `main` |
| names | an undefined name, duplicates across a package's files, case-only duplicates, a name not in its case, a reserved word used as a name, two imports of a file binding one name, shadowing, assigning a constant, a definition or a loop variable, a struct, enum or type alias named `list`, `map` or `result`, or `List`, `Map` or `Result` |
| types | every expression, argument, return and setting value; a member outside its enum, a member's name with no enum expected, a string where an enum is expected; a condition that is not a `bool`; a `T?` used as a `T` before a `nil` check, `nil` where no `T?` is wanted, `x := nil`; `??` on a left side that is never `nil` or on a result, and `== nil` on a call that hands its failure back as a value; mixed lists and maps; untyped empty literals; `List`, `Map` or `Result` written with a capital, which no global type is; an `if` used as a value without `else`, branches of a value of two types, or one that gives nothing; interpolating what cannot be; a map key read or written with a dot; a struct literal missing or inventing a field |
| constants | a non-load-time expression, a cycle, a missing literal key of a constant map, in a constant or in code |
| procs | a path that ends neither on its value nor on `return`, a last line that gives nothing in a proc with `-> T`, a value returned without `-> T`, a parameter with no type and no default, a required parameter after an optional one, an expression statement that is not a call |
| settings | unknown and duplicate keys, a missing required key, an unknown enum value, a single value where a list is wanted, a relative path, a jitter range where none is allowed or inverted |
| services | a missing kind or `on_run`, an unknown kind, `priority=` written as a service setting, a queue weight outside 1 to 1000, `instances` out of range, `description` limits, a slot without `proc` or its parentheses or with more parameters than its kind passes, `self` outside a service's slots |
| agents | an agent declared by its call, `critic :: claude.agent(…)`, a local written as a block, `x := agent(claude) { … }`, an argument invalid for the kind, `session=Per_Item` under a trigger that claims nothing, a field the kind's agent lacks, a field read off a call's result |
| calls | unknown functions and named arguments, missing or repeated arguments, a named-only parameter passed positionally, `sh` with `detached=true` and a `timeout`, `afkd.start(self)`, `wait=true` on the running service, a `timeout` with nothing to wait on, a declared service or lane written by its name where a daemon call takes it as a string, a literal service or lane name the config does not declare, `self` with a `daemon`, a literal `afkd.connect` endpoint that is not a `host[:port]`, a handle of the wrong type, a proc taking an `afkd.Run` called from `on_start proc()` or `on_stop proc()` |
| scopes | a non-scope after `with`, a scope value anywhere else, assigning an outer local in a `parallel` branch, `return`, `break` or `continue` in a branch, every slot of a service wrapped in the same jail or `env.vars` |
| daemon and plugins | `daemon` outside `main` or repeated, `listen` without `password`, `password none`, an empty password, a password that is `nil` at load or falls back to `nil`, a missing required plugin config key, an uninstalled or unimported plugin |

`afk validate` reports errors only. What loads and runs but may be a mistake is an
`afk lint` finding, `file:line:col: warning: <rule>: message`, and the
[rule list](cli.md#afk-lint-path--hold-a-config-to-its-lint-rules) names each: a paused lane,
a short webhook `secret`, an `instances` pool above one copy behind a trigger
that claims nothing or on a lane of capacity 1, a `monthly` day above 28 or a
`fifth_<weekday>`, an unresolved skill, an unknown
claude model, `password nil`, a jailed service whose `work_dir` is not bound, a jail that
lists the scratch dir, a config file for a plugin that is not installed or takes no config, an
`sh` command a std function covers, code after `return`, `break`, `continue` or `fail(…)` that never runs,
a call's value, other than a result, that is never used, an `as` that renames nothing, and a service a script skips.

---

## See also

- [Language guide](language/guide.md) — the language, taught task by task.
- [Language reference](language/reference.md) — every construct and error message of the
  language.
- [Concepts](concepts.md) — the words the language is built out of, and how they fit.
- [CLI reference](cli.md) — every command, flag and exit code.
- [Writing an afkd plugin](plugins.md) — the manifest, the protocols and the control wire.
- [`examples/gallery/`](../examples/gallery/) — twenty-six focused,
  single-feature lessons, one per trigger and construct.
- [Architecture Decision Records](adr/README.md) — the design rationale behind
  each construct.

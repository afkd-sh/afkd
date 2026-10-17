# Language guide

This guide teaches the afkd language task by task. Each chapter builds one config a step at a time and ends with the whole file, which you can save as `~/.config/afkd/daemon.afkd` and run as it stands.

The guide shows how to do things and leaves the full rules out. Each section ends with a `Full rules:` line that links the [language reference](reference.md), the normative description of every construct. The [language overview](overview.md) tours the same language one feature at a time, and the [CLI reference](../cli.md) documents the commands. To install afkd first, see [Getting started](../getting-started.md).

## Contents

**Part 1: Getting started**

1. [A first service](#1-a-first-service): [the config file](#11-the-config-file), [checking it](#12-check-it-with-afkd-validate), [starting the daemon](#13-start-the-daemon-and-run-it), [where it runs, and its slots](#14-where-it-runs-and-its-slots), [the whole config](#15-the-whole-config)
2. [Triggers](#2-triggers): [`interval`](#21-on-a-timer-interval), [`daily`](#22-at-a-time-of-day-daily), [`fswatch`](#23-when-files-change-fswatch), [`webhook`](#24-when-a-request-arrives-webhook), [`manual`](#25-when-you-ask-manual), [the whole config](#26-the-whole-config)
3. [Running commands](#3-running-commands): [`$` lines](#31--lines), [values in a command](#32-putting-values-in-a-command), [keeping the result](#33-keeping-the-result), [`sh(…)`](#34-sh-for-options), [reading a result](#35-reading-a-result), [the whole config](#36-the-whole-config)
4. [A first agent](#4-a-first-agent): [declaring an agent](#41-declaring-an-agent), [sending a prompt](#42-sending-a-prompt), [reading the reply](#43-reading-the-reply), [the whole config](#44-the-whole-config)

**Part 2: Structuring the work**

5. [Procs](#5-procs): [declaring a proc](#51-declaring-a-proc), [parameters](#52-parameters), [returning several values](#53-returning-several-values), [a proc and its run](#54-a-proc-and-its-run), [the whole config](#55-the-whole-config)
6. [Structs](#6-structs): [declaring a struct](#61-declaring-a-struct), [building and reading one](#62-building-and-reading-one), [optional fields](#63-optional-fields), [a list of structs](#64-a-list-of-structs), [the whole config](#65-the-whole-config)
7. [Sandboxes](#7-sandboxes): [declaring a sandbox](#71-declaring-a-sandbox), [what it protects](#72-what-it-protects), [confining a service](#73-confining-a-service), [confining a block](#74-confining-a-block), [the whole config](#75-the-whole-config)
8. [Scopes with `with`](#8-scopes-with-with): [`git.worktree`](#81-a-throwaway-worktree-gitworktree), [`env.vars`](#82-environment-variables-envvars), [nesting and teardown](#83-nesting-and-when-teardown-runs), [the whole config](#84-the-whole-config)
9. [Parallel](#9-parallel): [`parallel`](#91-branches-parallel), [`parallel for`](#92-one-branch-per-item-parallel-for), [`max`](#93-bounding-it-max), [when a branch fails](#94-when-a-branch-fails), [the whole config](#95-the-whole-config)
10. [Failures](#10-failures): [what fails the run](#101-what-fails-the-run), [inspecting a result](#102-inspecting-a-result-instead), [calls that return an error](#103-calls-that-return-an-error), [a missing value](#104-when-a-value-is-missing), [the whole config](#105-the-whole-config)

**Part 3: Growing a config** (not yet written; until then, the reference holds the rules)

11. Packages: [packages and imports](reference.md#12-packages-and-imports)
12. Plugins and a tracker pipeline: [plugins](reference.md#13-plugins), [plugin trigger kinds](reference.md#119-plugin-trigger-kinds)
13. Conventions and style: [naming conventions](reference.md#15-naming-conventions)

## 1. A first service

A service is the unit afkd supervises: a name, the trigger that starts its runs, and the code each run executes. This chapter writes one, checks it, and runs it.

### 1.1 The config file

afkd reads its config from one entry file, `~/.config/afkd/daemon.afkd`. If afkd has already seeded a `welcome` service there on its first run, replace the file. Save this as the whole file:

```afkd
import "core"
import "core:manual"

hello :: service(manual) {
  on_run(run: core.Run) {
    $ echo hello from afkd
  }
}
```

Line by line:

- `import "core:manual"` brings in the `manual` trigger kind, and `import "core"` the runtime's types, such as `core.Run`. Nothing outside the keywords is available without an import, and each file imports what it uses.
- `hello :: service(manual) { … }` declares a service named `hello`. The word in the parentheses is its trigger kind. A `manual` service runs only when you ask it to.
- `on_run(run: core.Run) { … }` is a slot: the code that runs once per run. A slot writes its whole parameter list, here the run itself.
- `$ echo hello from afkd` is a shell line. The rest of the line goes to the shell, and a failing command fails the run.

Full rules: [declaring a service](reference.md#101-declaring-a-service), [slots](reference.md#103-slots), [std imports](reference.md#125-std-imports).

### 1.2 Check it with `afkd validate`

Before you start anything, check the file:

```sh
afkd validate
```

```text
✓ /home/you/.config/afkd/daemon.afkd: valid
```

With no path, `afkd validate` checks the entry file. It loads the config the way the daemon would and runs nothing.

Now make a mistake. Say you add the directory the service should run in (section 1.4), and spell its key `workdir` instead of `work_dir`. The check refuses the file:

```text
daemon.afkd:5:3: error: unknown setting "workdir" for service(manual)
  workdir "/tmp"
  ^^^^^^^
  hint: did you mean "work_dir"?
✗ /home/you/.config/afkd/daemon.afkd: invalid — 1 error, 0 warnings
```

Each fault names the file, line and column, marks the code at fault, and usually carries a `hint:` that writes the fix. Every fault in the file is reported in one pass, and the command exits `1`, so a script or a commit hook can run it. The daemon refuses a config with an error in the same way, so a mistake never reaches a run.

`afkd fmt` rewrites a file in the language's one layout, aligning settings and spacing slots, and `afkd fmt --check` only lists what it would change. Every example in this guide is in that layout.

Full rules: [`afkd validate`](../cli.md#afkd-validate-path--check-a-config-offline), [`afkd fmt`](../cli.md#afkd-fmt-path--format-config-files), [the diagnostic shape](reference.md#162-the-diagnostic-shape).

### 1.3 Start the daemon and run it

A bare `afkd` is the daemon. It loads the entry file, prints one plan line per service, arms every trigger, and stays in the foreground narrating what happens:

```sh
afkd
```

```text
hello - none trigger, in .
261017 08:10:27.429 socket bound: path=/home/you/.local/state/afkd/sock
afkd: supervising 1 service(s) - Ctrl-C to stop
261017 08:10:27.429 started: version=0.2.339 pid=242 config=/home/you/.config/afkd/daemon.afkd
261017 08:10:27.429 loaded: armed=hello parked=(none)
261017 08:10:27.430 service hello: armed
```

The first line is the plan: the service, its trigger and the directory its runs start in. For now, the plan line names the `manual` trigger `none`. The `.` is afkd's own working directory, since `hello` sets none.

From a second terminal, ask for a run:

```sh
afkd run hello
```

```text
hello: run started
```

The daemon narrates each `$` line as a `run_cmd:` step, abridged here to the run's two lines:

```text
261017 08:10:29.434 [hello] [RUN] run_cmd: echo hello from afkd
261017 08:10:29.434 [hello] [OK] run_cmd: echo hello from afkd (exit 0, 0ms)
```

What the command printed goes to the run's log, `run.log`, in a directory of its own under `~/.local/state/afkd/runs/hello/`:

```text
261017 08:10:29.434 [hello] [RUN] run_cmd: echo hello from afkd
261017 08:10:29.434 [hello] [echo] hello from afkd
261017 08:10:29.434 [hello] [OK] run_cmd: echo hello from afkd (exit 0, 0ms)
```

`afkd top` opens the live dashboard on the same daemon: it lists `hello`, and `t` runs the selected service. Ctrl-C in the daemon's terminal stops it gracefully, letting a run in flight finish first.

Full rules: [`afkd`](../cli.md#afkd-path--supervise), [`afkd run`](../cli.md#afkd-run-service--run-it-now), [`afkd top`](../cli.md#afkd-top--the-live-dashboard).

### 1.4 Where it runs, and its slots

A service's body holds its settings and its slots, flat in one block. `work_dir` sets the directory each run starts in, an absolute path. `on_start()` is a second slot: it runs once when the service starts, before any run, and is passed nothing. `on_stop()` is its counterpart.

<!-- validate: decl -->
```afkd
hello :: service(manual) {
  work_dir "/tmp"

  on_start() {
    $ echo hello is armed
  }

  on_run(run: core.Run) {
    $ echo hello from afkd
  }
}
```

The run parameter carries the run's own data. `run.id` names the run's directory, and `run.scratch_dir` is that directory, a place for the run's files. Commands find it in `$AFKD_SCRATCH_DIR` too.

<!-- validate: steps -->
```afkd
$ echo hello from run #{run.id}
$ date > #{run.scratch_dir}/when.txt
```

`#{…}` puts a value into the line. On a `$` line the value is already shell-quoted as one argument, so write it bare. Wrapped in quotes of your own, as in `"hello from run #{run.id}"`, the quotes afkd added reach the command:

```text
261017 08:16:33.906 [hello] [RUN] run_cmd: echo "hello from run '261017-081633-m'"
261017 08:16:33.907 [hello] [echo] hello from run '261017-081633-m'
```

Full rules: [service settings](reference.md#102-service-settings), [lifecycle](reference.md#104-lifecycle), [run data](reference.md#172-run-data).

### 1.5 The whole config

```afkd
import "core"
import "core:manual"

hello :: service(manual) {
  work_dir "/tmp"

  on_start() {
    $ echo hello is armed
  }

  on_run(run: core.Run) {
    $ echo hello from run #{run.id}
    $ date > #{run.scratch_dir}/when.txt
  }
}
```

Run `afkd validate`, restart the daemon, and `afkd run hello` again. The startup narration now shows `on_start()` running, and the run's directory holds `when.txt`.

## 2. Triggers

A service's trigger kind decides when it runs. The kind is the argument of `service(…)`, its settings sit flat in the body beside the service's own, and each kind is imported from its own package: `service(daily)` needs `import "core:daily"`.

afkd has seven trigger kinds built in: `interval`, `daily`, `hourly`, `monthly`, `fswatch`, `webhook` and `manual`. This chapter uses five of them on one task, a folder of notes kept in git at `/home/you/notes`. `hourly` and `monthly` work like `daily`, and the reference covers them.

Full rules: [trigger kinds](reference.md#111-trigger-kinds), [`hourly`](reference.md#114-hourly), [`monthly`](reference.md#115-monthly).

### 2.1 On a timer: `interval`

To commit the notes every hour or so, use `interval`:

<!-- validate: decl -->
```afkd
backup :: service(interval) {
  every    50m~70m
  catch_up true

  work_dir "/home/you/notes"

  on_run(run: core.Run) {
    message := "backup #{run.id}"
    $ git add -A
    $ git diff --cached --quiet || git commit --quiet -m #{message}
  }
}
```

`every` is the gap between one run's end and the next run's start, and `50m~70m` draws a fresh gap in that range each time. The first run starts one gap after the service starts, not at once. `catch_up true` keeps the countdown across a restart of afkd, and runs once on its return if a gap ended while it was down.

The commit line shows a pattern you will use often: build the text in a local, then pass the local to the command.

Full rules: [`interval`](reference.md#112-interval).

### 2.2 At a time of day: `daily`

To write a digest of yesterday's changes every weekday morning, use `daily`:

<!-- validate: decl -->
```afkd
digest :: service(daily) {
  at       "08:30"
  days     mon, tue, wed, thu, fri
  timezone "Europe/Oslo"

  work_dir "/home/you/notes"

  on_run(run: core.Run) {
    $ git log --since=yesterday --oneline > #{run.scratch_dir}/digest.txt
  }
}
```

`at` takes 24-hour times, and several are written with commas between them, `at "08:30", "17:00"`. `days` limits the days, and `timezone` names the zone the times are read in, the system's own if you leave it out. A time that passes while afkd is down is skipped, unless the service sets `catch_up true`.

Full rules: [`daily`](reference.md#113-daily).

### 2.3 When files change: `fswatch`

To render each note to HTML as soon as you save it, use `fswatch`:

<!-- validate: decl -->
```afkd
render :: service(fswatch) {
  paths    "."
  events   create, modify
  match    "**/*.md"
  ignore   "site/**"
  debounce 2s

  work_dir "/home/you/notes"

  on_run(run: core.Run, changes: list[string]) {
    for path in changes {
      $ pandoc #{path} -o site/#{path}.html
    }
  }
}
```

`paths` are the files and directories watched, read against `work_dir`. `events`, `match` and `ignore` narrow which changes count, and `debounce` waits for 2 seconds of quiet, so a burst of saves is one run.

This kind passes `on_run` a second parameter, `changes`: every path that changed, relative to `work_dir`, each once. A run you start by hand is passed an empty list, so the loop does nothing.

Full rules: [`fswatch`](reference.md#116-fswatch).

### 2.4 When a request arrives: `webhook`

To publish the rendered site when another machine asks, use `webhook`:

<!-- validate: decl -->
```afkd
publish :: service(webhook) {
  secret env.get("PUBLISH_SECRET") ?? "c41f0e9b27d85a63f1e0b4c79d2a68e5"

  work_dir "/home/you/notes"

  on_run(run: core.Run, request: webhook.Request) {
    if request.method != "POST" {
      return
    }
    $ rsync -a site/ web:/srv/notes/
  }
}
```

The hook listens on `127.0.0.1:8787` unless the service sets `listen`, and the secret is the last segment of its URL:

```sh
curl -X POST http://127.0.0.1:8787/hook/c41f0e9b27d85a63f1e0b4c79d2a68e5
```

A request to any other path gets a `404`, so the secret is the hook's only credential. Keep a long random one in the daemon's environment: `env.get` reads `PUBLISH_SECRET` when the config loads, and `??` falls back to the literal when it is unset. Replace the literal with your own, made with a command such as this one:

```sh
openssl rand -hex 16
```

`on_run` is passed the `request` that rang: its `method`, `path`, `headers` and `body`. A run you start by hand gets an empty one, so the `if` ends that run at once with `return`.

Full rules: [`webhook`](reference.md#117-webhook), [`env`](reference.md#145-env).

### 2.5 When you ask: `manual`

To tidy the repository only when you decide to, use `manual`. It takes no settings:

<!-- validate: decl -->
```afkd
tidy :: service(manual) {
  work_dir "/home/you/notes"

  on_run(run: core.Run) {
    $ git gc --quiet
  }
}
```

Run it with `afkd run tidy`, or with `t` in `afkd top`. Either one runs a service of any kind, not only a `manual` one.

Full rules: [`manual`](reference.md#118-manual).

### 2.6 The whole config

The five services in one file. A constant, `NOTES`, holds the path they share. A constant is named in `UPPER_SNAKE` and fixed when the config loads.

```afkd
import "core"
import "core:daily"
import "core:env"
import "core:fswatch"
import "core:interval"
import "core:manual"
import "core:webhook"

NOTES :: "/home/you/notes"

backup :: service(interval) {
  every    50m~70m
  catch_up true

  work_dir NOTES

  on_run(run: core.Run) {
    message := "backup #{run.id}"
    $ git add -A
    $ git diff --cached --quiet || git commit --quiet -m #{message}
  }
}

digest :: service(daily) {
  at       "08:30"
  days     mon, tue, wed, thu, fri
  timezone "Europe/Oslo"

  work_dir NOTES

  on_run(run: core.Run) {
    $ git log --since=yesterday --oneline > #{run.scratch_dir}/digest.txt
  }
}

render :: service(fswatch) {
  paths    "."
  events   create, modify
  match    "**/*.md"
  ignore   "site/**"
  debounce 2s

  work_dir NOTES

  on_run(run: core.Run, changes: list[string]) {
    for path in changes {
      $ pandoc #{path} -o site/#{path}.html
    }
  }
}

publish :: service(webhook) {
  secret env.get("PUBLISH_SECRET") ?? "c41f0e9b27d85a63f1e0b4c79d2a68e5"

  work_dir NOTES

  on_run(run: core.Run, request: webhook.Request) {
    if request.method != "POST" {
      return
    }
    $ rsync -a site/ web:/srv/notes/
  }
}

tidy :: service(manual) {
  work_dir NOTES

  on_run(run: core.Run) {
    $ git gc --quiet
  }
}
```

Full rules: [constants](reference.md#52-constants).

## 3. Running commands

Most of a run's work is commands. afkd has two ways to run one: a `$` line for the everyday case, and the `sh(…)` function when you need an option. This chapter builds a nightly build of a project at `/home/you/src/app`.

### 3.1 `$` lines

A line that starts with `$` hands the rest of the line to the shell, `/bin/sh`, as written:

<!-- validate: steps -->
```afkd
$ git pull --ff-only
$ cargo build --release --locked
$ git log --oneline -5 | tee #{run.scratch_dir}/recent.txt
$ cd web && \
  pnpm install --frozen-lockfile && \
  pnpm build
$ ls target/release
```

- Pipes, `&&`, redirects, globs and `$VARS` are the shell's, and so is everything after the `$`, comments included. A pipeline's exit status is its last command's, as in any shell script.
- Each `$` line starts in the service's `work_dir`. A line that ends in `\` continues on the next one, and is still one command in one shell, so the `cd web` holds for the two lines after it but not for the last line.
- A command that exits non-zero fails the run, and nothing after it runs.

Here `git pull` failed, because `work_dir` was not a repository yet. The run's log holds what the command wrote to stderr:

```text
261017 08:14:46.644 [nightly] [RUN] run_cmd: git pull --ff-only
261017 08:14:46.646 [nightly] [git:err] fatal: not a git repository (or any of the parent directories): .git
261017 08:14:46.646 [nightly] [ERR] run_cmd: git pull --ff-only (exit 128, 1ms)
```

`afkd runs` lists a service's runs and how each ended:

```sh
afkd runs nightly
```

```text
SERVICE  RUN            WHEN    TOOK  OUTCOME
nightly  261017-081446  2s ago  1ms   failed
```

Full rules: [shell lines](reference.md#410-shell-lines), [the current directory](reference.md#173-the-current-directory).

### 3.2 Putting values in a command

`#{x}` on a `$` line puts a value into the command as exactly one argument, quoted for the shell. A value holding spaces, a `;`, quotes or any other text stays data:

<!-- validate: steps -->
```afkd
note := "nightly; built by afkd — 夜間"
$ echo #{note} > #{run.scratch_dir}/note.txt
$ git tag --force --annotate nightly --message #{note}
$ rm -f $AFKD_SCRATCH_DIR/*.tmp
```

`echo` writes `nightly; built by afkd — 夜間`, and the shell never runs `built by afkd` as a command. Shell syntax you do want, such as the glob and the variable on the last line, goes in the line's own text. As in section 1.4, do not wrap `#{…}` in quotes of your own.

Full rules: [shell lines](reference.md#410-shell-lines), [strings](reference.md#18-strings).

### 3.3 Keeping the result

A `$` command can be the right side of `:=`. Then it no longer fails the run: its value is the command's result, a `core.Process_Result`, and checking it is up to you:

<!-- validate: steps -->
```afkd
status := $ git status --porcelain
if !status.ok {
  fail("git status: #{status.error}")
}
if status.stdout != "" {
  fail("the build dirtied the tree:\n#{status.stdout}")
}
```

`fail(…)` ends the run there with a fault, and its message is the reason.

Full rules: [shell lines](reference.md#410-shell-lines), [`fail`](reference.md#49-fail), [failure rules](reference.md#413-failure-rules).

### 3.4 `sh(…)` for options

`sh(cmd)` runs a command as a function call, and takes options as named arguments: `timeout`, `cwd`, `env`, `capture` and `detached`. A `$` line is stopped after 10 minutes, and so is an `sh(…)` call unless it sets another `timeout`, so a long command goes through `sh` and writes its bound:

<!-- validate: steps -->
```afkd
tests := sh("cargo test --workspace", timeout=30m)
if !tests.ok {
  fail("cargo test: #{tests.error}")
}
site := sh("pnpm build", cwd="web", env={ NODE_ENV: "production" }, timeout=15m)
if !site.ok {
  fail("pnpm build: #{site.error}")
}
archive := "/home/you/builds/app #{run.id}"
copied := sh([ "cp", "target/release/app", archive ], timeout=1m)
if !copied.ok {
  fail("cp: #{copied.stderr}")
}
```

- **A string** goes to the shell as written. Unlike a `$` line, `#{x}` in it is not quoted: it inserts shell text.
- **A list** is a program and its arguments, `sh([ "cp", from, to ])`. Each item reaches the program as exactly one argument, so it is the form to use for a command built from data, like the archive path with its space above.
- **`sh` never fails the run by itself**, even as a statement on its own. Read its result, or drop it on purpose with `_ = sh(…)`.

Full rules: [prelude](reference.md#142-prelude).

### 3.5 Reading a result

A `core.Process_Result` has six fields: `ok`, `code`, `stdout`, `stderr`, `error` and `duration`.

<!-- validate: steps -->
```afkd
tests := sh("cargo test --workspace", timeout=30m)
$ echo tests took #{tests.duration} >> #{run.scratch_dir}/timings.txt
if !tests.ok {
  fail("cargo test exited #{tests.code}: #{tests.error}\n#{tests.stderr}")
}
```

`ok` is `true` for a zero exit. `code` is the exit status: `127` when the program does not exist, and `-1` when there is none, as after a timeout. `error` says why in words, such as `exit status 101` or `timed out after 30m`, and is empty when `ok`. `stdout` and `stderr` hold the output, which reaches the run's log as well.

Full rules: [core and agent types](reference.md#28-core-and-agent-types), [prelude](reference.md#142-prelude).

### 3.6 The whole config

```afkd
import "core"
import "core:daily"

REPO :: "/home/you/src/app"

nightly :: service(daily) {
  at "02:00"

  work_dir REPO

  on_run(run: core.Run) {
    $ git pull --ff-only
    $ cargo build --release --locked
    status := $ git status --porcelain
    if !status.ok {
      fail("git status: #{status.error}")
    }
    if status.stdout != "" {
      fail("the build dirtied the tree:\n#{status.stdout}")
    }
    tests := sh("cargo test --workspace", timeout=30m)
    $ echo tests took #{tests.duration} >> #{run.scratch_dir}/timings.txt
    if !tests.ok {
      fail("cargo test exited #{tests.code}: #{tests.error}\n#{tests.stderr}")
    }
    $ cd web && \
      pnpm install --frozen-lockfile && \
      pnpm build
    archive := "/home/you/builds/app #{run.id}"
    copied := sh([ "cp", "target/release/app", archive ], timeout=1m)
    if !copied.ok {
      fail("cp: #{copied.stderr}")
    }
  }
}
```

## 4. A first agent

An agent is a coding agent you send prompts to, such as Claude Code, declared once with its settings and a deadline. This chapter gives the nightly build a `fixer` that repairs failing tests.

### 4.1 Declaring an agent

<!-- validate: decl -->
```afkd
fixer :: agent(claude) {
  timeout         1h
  model           "sonnet"
  permission_mode accept_edits
  tools           "Bash", "Edit", "Read"
}
```

`name :: agent(kind)` declares one, and the kind comes from an import, `import "vendor:claude"`. `codex` works the same way, from `vendor:codex`. Every setting sits flat in the body: `timeout` is the deadline of one send, an hour unless written, and `model`, `permission_mode` and `tools` are passed to claude. A setting the kind does not take is a load error.

The agent runs the vendor's command-line tool, which has to be installed. `afkd doctor` checks the host for everything a config needs:

```sh
afkd doctor
```

```text
✓ claude  2.1.296 (Claude Code)

✓ ready — 1 of 1 checks passed
```

Full rules: [declaring an agent](reference.md#71-declaring-an-agent), [agent settings](reference.md#72-agent-settings), [`afkd doctor`](../cli.md#afkd-doctor-path--check-the-host).

### 4.2 Sending a prompt

`agent <- prompt` sends the agent a prompt, runs it once, and gives its reply:

<!-- validate: steps -->
```afkd
reply := fixer <- "Make cargo test pass, then stop — テストを直して"
if !reply.ok {
  fail("fixer: #{reply.error}")
}
```

- **A send never fails the run by itself.** A failed or timed-out send is a reply whose `ok` is `false`: check it, as above, or drop it on purpose with `_ =`.
- **The agent works where the run is.** It starts in the current directory, the service's `work_dir`, with the same environment as the run's commands.
- **`<-` binds loosest**, so everything to its right is the prompt.

A longer prompt is a backtick string. It spans lines, its indentation up to the closing backtick is stripped, and `#{…}` interpolates:

<!-- validate: steps -->
```afkd
tests := sh("cargo test --workspace", timeout=30m)
reply := fixer <- `
  The workspace tests fail. Their output:

  #{tests.stdout}

  Fix the code, not the tests, and run them again before you stop.
  `
if !reply.ok {
  fail("fixer: #{reply.error}")
}
```

Full rules: [sending](reference.md#73-sending), [strings](reference.md#18-strings).

### 4.3 Reading the reply

A reply has `ok`, `text`, `duration` and `error` for every kind of agent, and a claude reply adds `cost`, `turns` and `session`:

<!-- validate: steps -->
```afkd
reply := fixer <- "Summarise the last commit in one line."
if !reply.ok {
  fail("fixer: #{reply.error} after #{reply.duration}")
}
$ echo #{reply.text} >> #{run.scratch_dir}/summary.txt
$ echo #{reply.turns} turns, #{reply.cost} USD >> #{run.scratch_dir}/fixer.log
```

`text` is the agent's final message. Reading a field the kind does not have, such as `cost` on a codex reply, is a load error. Each send starts a fresh conversation unless the agent sets `session`, which the reference covers.

Full rules: [replies](reference.md#74-replies), [sessions](reference.md#75-sessions).

### 4.4 The whole config

The nightly build from chapter 3, cut down to its tests. When they fail, `fixer` gets their output, and the run checks its reply, logs what it cost, and runs the tests again, failing the run if they still fail.

```afkd
import "core"
import "core:daily"
import "vendor:claude"

REPO :: "/home/you/src/app"

fixer :: agent(claude) {
  timeout         1h
  model           "sonnet"
  permission_mode accept_edits
  tools           "Bash", "Edit", "Read"
}

nightly :: service(daily) {
  at "02:00"

  work_dir REPO

  on_run(run: core.Run) {
    tests := sh("cargo test --workspace", timeout=30m)
    if tests.ok {
      return
    }
    reply := fixer <- `
      The workspace tests fail. Their output:

      #{tests.stdout}

      Fix the code, not the tests, and run them again before you stop.
      `
    if !reply.ok {
      fail("fixer: #{reply.error}")
    }
    $ echo fixer took #{reply.turns} turns and cost #{reply.cost} USD >> #{run.scratch_dir}/fixer.log
    again := sh("cargo test --workspace", timeout=30m)
    if !again.ok {
      fail("the tests still fail after the fixer: #{again.error}")
    }
  }
}
```

## 5. Procs

Chapter 4's nightly run does one thing twice: it runs the tests, then decides what their result means. A proc names a piece of code once, so a run, or several services, can call it. This chapter moves the nightly build's steps into procs.

### 5.1 Declaring a proc

<!-- validate: decl -->
```afkd
run_tests :: proc(dir: string) -> bool {
  tests := sh("cargo test --workspace", cwd=dir, timeout=30m)
  return tests.ok
}

note :: proc(text: string) {
  $ echo #{text} >> $AFKD_SCRATCH_DIR/notes.txt
}

nightly :: service(daily) {
  at "02:00"

  on_run(run: core.Run) {
    if !run_tests("/home/you/src/app") {
      note("the tests fail — テストが失敗")
      fail("the tests fail")
    }
    note("the tests pass")
  }
}
```

- `name :: proc(parameters) -> T { … }` declares a proc at the top level of the file. Its name is `lower_snake`, as a service's is.
- `-> bool` is the type it returns, and `return` gives the value back. A proc that returns nothing, such as `note`, leaves the arrow out.
- A call is the name and its arguments. A call that returns a value goes wherever the value does, here a condition, and one that returns nothing is a statement of its own.
- A proc never calls itself, directly or through other procs, so every run is bounded.

A proc that declares `-> T` ends every path in a `return` or a `fail(…)`. Say `run_tests` ended in `if tests.ok { return true }`, with nothing after it. The load refuses it:

```text
daemon.afkd:9:1: error: proc "run_tests" can reach its end without returning bool
}
^
  hint: end every path with return or fail(…)
```

Full rules: [declaring a proc](reference.md#61-declaring-a-proc), [`return`](reference.md#48-return), [calling a proc](reference.md#63-calling-a-proc).

### 5.2 Parameters

Some tests fail now and then for reasons of their own. A proc that runs a command until it passes takes the command, a number of tries and a pause:

<!-- validate: decl -->
```afkd
retry :: proc(cmd: string, tries := 3, ~pause := 30s) -> bool {
  for _ in 0..<tries {
    r := sh(cmd, timeout=30m)
    if r.ok {
      return true
    }
    time.sleep(pause)
  }
  return false
}

nightly :: service(daily) {
  at "02:00"

  work_dir "/home/you/src/app"

  on_run(run: core.Run) {
    if !retry("cargo test --workspace") {
      fail("the tests failed three times")
    }
    if !retry("pnpm --dir web test", 5, pause=2m) {
      fail("the web tests failed five times")
    }
  }
}
```

- A parameter is written `name: T`; `name := default`, which takes its type from the default; or `name: T = default`.
- Arguments are passed by position. A parameter with a default may be left out, so those come after the ones without. The first call makes three tries, and the second five.
- A `~` before the name makes a parameter named-only: a call passes it as `pause=2m`, never by position. The `~` is written in the declaration only.
- A default is fixed when the config loads: a literal, a constant or `env.get(…)`, never another call or a local.
- A parameter is a local of the proc's body. The proc may assign it, and only its own copy changes.

`0..<tries` counts from `0` up to `tries`, not including it, and `time.sleep` waits, from `import "core:time"`.

Full rules: [parameters](reference.md#62-parameters), [`for`](reference.md#46-for), [`time`](reference.md#148-time).

### 5.3 Returning several values

<!-- validate: decl -->
```afkd
COMMANDS :: [ "cargo clippy --workspace", "cargo test --workspace", "pnpm --dir web test" ]

count_failures :: proc(cmds: list[string]) -> (int, string) {
  failed := 0
  first := ""
  for cmd in cmds {
    r := sh(cmd, timeout=30m)
    if !r.ok {
      failed += 1
      if first == "" {
        first = cmd
      }
    }
  }
  return failed, first
}

nightly :: service(daily) {
  at "02:00"

  work_dir "/home/you/src/app"

  on_run(run: core.Run) {
    failed, first := count_failures(COMMANDS)
    if failed > 0 {
      fail("#{failed} of #{len(COMMANDS)} checks fail, the first: #{first}")
    }
  }
}
```

- `-> (int, string)` declares two return values, and `return failed, first` gives both, in order.
- The call stands on the right of a destructuring, one name per value. `_` drops a value you do not need, as in `failed, _ := count_failures(COMMANDS)`.
- A call that returns several values goes nowhere else: not in a condition, an argument or an interpolation.

Full rules: [`return`](reference.md#48-return), [calls](reference.md#37-calls).

### 5.4 A proc and its run

<!-- validate: decl -->
```afkd
REPO :: "/home/you/src/app"

run_tests :: proc(run: core.Run) -> bool {
  tests := sh("cargo test --workspace", timeout=30m)
  if !tests.ok {
    err := fs.write_file("#{run.scratch_dir}/tests.log", tests.stdout + tests.stderr)
    if err != nil {
      fail("cannot keep the test output: #{err.message}")
    }
  }
  return tests.ok
}

nightly :: service(daily) {
  at "02:00"

  work_dir REPO

  on_run(run: core.Run) {
    if !run_tests(run) {
      fail("the tests fail; their output is in tests.log")
    }
  }
}
```

- **A proc runs where its caller is.** `run_tests` names no directory, yet its tests run in `REPO`, the calling service's `work_dir`. The service's environment, and every scope the call stands in (chapters 7 and 8), hold for the proc's commands and agent sends too.
- **A proc has no run of its own.** One that needs the run's data takes it as a parameter, `run: core.Run`, and the slot passes its own.
- **A proc's failure is its caller's.** A proc whose body fails, as at its `fail(…)`, fails its caller, which cannot catch it, and so the run. Chapter 10 covers what fails a run.

`fs.write_file(path, text)` writes a file, here the test output into the run's directory, from `import "core:fs"`. It returns `nil`, or an error that says why it could not write, which chapter 10 covers too.

A named proc is also a value, which can be passed to another proc or kept in a struct's field. The reference covers procs as values.

Full rules: [context and tracing](reference.md#65-context-and-tracing), [`fs`](reference.md#143-fs), [procs as values](reference.md#64-procs-as-values).

### 5.5 The whole config

Chapter 4's config with its steps in procs. A second service, `verify`, runs the same tests when you ask, and both services call `run_tests`.

```afkd
import "core"
import "core:daily"
import "core:fs"
import "core:manual"
import "vendor:claude"

REPO :: "/home/you/src/app"

fixer :: agent(claude) {
  timeout         1h
  model           "sonnet"
  permission_mode accept_edits
  tools           "Bash", "Edit", "Read"
}

run_tests :: proc(run: core.Run) -> bool {
  tests := sh("cargo test --workspace", timeout=30m)
  if !tests.ok {
    err := fs.write_file("#{run.scratch_dir}/tests.log", tests.stdout + tests.stderr)
    if err != nil {
      fail("cannot keep the test output: #{err.message}")
    }
  }
  return tests.ok
}

ask_fixer :: proc(run: core.Run) {
  reply := fixer <- `
    The workspace tests fail. Their output is in #{run.scratch_dir}/tests.log.

    Fix the code, not the tests, and run them again before you stop.
    `
  if !reply.ok {
    fail("fixer: #{reply.error}")
  }
}

nightly :: service(daily) {
  at "02:00"

  work_dir REPO

  on_run(run: core.Run) {
    if run_tests(run) {
      return
    }
    ask_fixer(run)
    if !run_tests(run) {
      fail("the tests still fail after the fixer")
    }
  }
}

verify :: service(manual) {
  work_dir REPO

  on_run(run: core.Run) {
    if !run_tests(run) {
      fail("the tests fail")
    }
  }
}
```

## 6. Structs

The nightly build grows from one test command to three checks: a linter, the tests and the web tests. Each check has a name, a command and a deadline of its own, and a struct keeps them together.

### 6.1 Declaring a struct

<!-- validate: decl -->
```afkd
Check :: struct {
  name: string,
  cmd: string,
  timeout: duration,
}
```

`Name :: struct { field: type, … }` declares a record type. Its name is `Ada_Case`, each word capitalised and joined by `_`, and its fields are `lower_snake`. A field list over several lines ends each field in a comma, the last one included.

Full rules: [structs](reference.md#25-structs), [naming conventions](reference.md#15-naming-conventions).

### 6.2 Building and reading one

<!-- validate: decl -->
```afkd
Check :: struct {
  name: string,
  cmd: string,
  timeout: duration,
}

TESTS :: Check{ name: "tests", cmd: "cargo test --workspace", timeout: 30m }

run_check :: proc(check: Check) -> bool {
  r := sh(check.cmd, timeout=check.timeout)
  return r.ok
}

with_more_time :: proc(check: Check, extra: duration) -> Check {
  longer := check
  longer.timeout = check.timeout + extra
  return longer
}

nightly :: service(daily) {
  at "02:00"

  work_dir "/home/you/src/app"

  on_run(run: core.Run) {
    if !run_check(TESTS) && !run_check(with_more_time(TESTS, 15m)) {
      fail("#{TESTS.name} fails, with #{TESTS.timeout} and with 15m more")
    }
  }
}
```

- `Check{ field: value, … }` builds one. Every field is set, since a struct field has no default: a value many literals share belongs in a constant.
- `check.cmd` reads a field.
- A struct is a type like any other: a parameter, a return value, a list item.
- Assigning a struct copies it. `with_more_time` changes its own copy, `longer`, and `TESTS` stays as it was. A constant never changes at all.

On a busy night the tests may need longer, so `nightly` gives them a second try with 15 more minutes. `&&` runs that try only if the first one failed.

Full rules: [structs](reference.md#25-structs), [value semantics](reference.md#212-value-semantics).

### 6.3 Optional fields

Only the tests come with advice for the fixer. A field that may hold nothing has an optional type, such as `string?`, and holds `nil` when it is empty:

<!-- validate: decl -->
```afkd
Check :: struct {
  name: string,
  cmd: string,
  timeout: duration,
  hint: string?,
}

LINT :: Check{
  name: "lint",
  cmd: "cargo clippy --workspace -- -D warnings",
  timeout: 20m,
  hint: nil,
}

advice :: proc(check: Check) -> string {
  hint := check.hint
  if hint == nil {
    return "No advice for #{check.name}."
  }
  return "#{check.name}: #{hint}"
}
```

- A literal still sets the field, `hint: nil`.
- A `string?` is not a `string`. Interpolating it, or passing it where a `string` goes, is a load error until it is checked. After `if hint == nil { return … }`, and inside `if hint != nil { … }`, `hint` is a plain `string`.
- Only a local or a parameter is narrowed by the check, not a field, so `advice` copies `check.hint` into a local first.
- `??` gives a fallback instead: `check.hint ?? ""` is the hint, or an empty string when there is none.

Full rules: [optional types and nil](reference.md#26-optional-types-and-nil), [fallback](reference.md#35-fallback).

### 6.4 A list of structs

<!-- validate: decl -->
```afkd
Check :: struct {
  name: string,
  cmd: string,
  timeout: duration,
  hint: string?,
}

CHECKS :: [
  Check{ name: "lint", cmd: "cargo clippy --workspace -- -D warnings", timeout: 20m, hint: nil },
  Check{
    name: "tests",
    cmd: "cargo test --workspace",
    timeout: 30m,
    hint: "Fix the code, not the tests — テストは直さない",
  },
  Check{ name: "web", cmd: "pnpm --dir web test", timeout: 15m, hint: nil },
]

count_failures :: proc() -> int {
  failed := 0
  for check in CHECKS {
    r := sh(check.cmd, timeout=check.timeout)
    if !r.ok {
      failed += 1
    }
  }
  return failed
}
```

- `CHECKS` is a `list[Check]`, and `for check in CHECKS` walks it in order.
- `afkd fmt` keeps a literal on one line while it fits, and writes one field per line when it does not, as for the tests.
- A struct holds data only. A named object with defaults, optional settings or code of its own is a schema, which the reference covers.

Full rules: [lists and maps](reference.md#23-lists-and-maps), [`for`](reference.md#46-for), [schemas](reference.md#54-schemas).

### 6.5 The whole config

`run_check` runs one check and keeps its output in the run's directory. `fix` hands a failing check to the fixer with its hint, and both services walk `CHECKS`.

```afkd
import "core"
import "core:daily"
import "core:fs"
import "core:manual"
import "vendor:claude"

REPO :: "/home/you/src/app"

Check :: struct {
  name: string,
  cmd: string,
  timeout: duration,
  hint: string?,
}

CHECKS :: [
  Check{ name: "lint", cmd: "cargo clippy --workspace -- -D warnings", timeout: 20m, hint: nil },
  Check{
    name: "tests",
    cmd: "cargo test --workspace",
    timeout: 30m,
    hint: "Fix the code, not the tests — テストは直さない",
  },
  Check{ name: "web", cmd: "pnpm --dir web test", timeout: 15m, hint: nil },
]

fixer :: agent(claude) {
  timeout         1h
  model           "sonnet"
  permission_mode accept_edits
  tools           "Bash", "Edit", "Read"
}

run_check :: proc(check: Check, run: core.Run) -> bool {
  r := sh(check.cmd, timeout=check.timeout)
  if !r.ok {
    err := fs.write_file("#{run.scratch_dir}/#{check.name}.log", r.stdout + r.stderr)
    if err != nil {
      fail("cannot keep the #{check.name} output: #{err.message}")
    }
  }
  return r.ok
}

fix :: proc(check: Check, run: core.Run) {
  reply := fixer <- `
    The #{check.name} check fails. Its output is in #{run.scratch_dir}/#{check.name}.log.

    #{check.hint ?? ""}
    `
  if !reply.ok {
    fail("fixer: #{reply.error}")
  }
}

nightly :: service(daily) {
  at "02:00"

  work_dir REPO

  on_run(run: core.Run) {
    for check in CHECKS {
      if !run_check(check, run) {
        fix(check, run)
        if !run_check(check, run) {
          fail("#{check.name} still fails after the fixer")
        }
      }
    }
  }
}

verify :: service(manual) {
  work_dir REPO

  on_run(run: core.Run) {
    for check in CHECKS {
      if !run_check(check, run) {
        fail("#{check.name} fails")
      }
    }
  }
}
```

## 7. Sandboxes

The checks run code from the repository: its build scripts, its tests and the packages it pulls in. A sandbox confines what that code can reach, and the operating system enforces it: on Linux, a confined command runs under Bubblewrap.

### 7.1 Declaring a sandbox

<!-- validate: decl -->
```afkd
REPO :: "/home/you/src/app"

build_jail :: sandbox {
  network    none
  read_write REPO, "/home/you/.cargo"
  read_only  "/usr/", "/etc/", "/home/you/.rustup"
}
```

- `network` is `none`, no network at all; `loopback`, a loopback of its own; or `host`, the host's network.
- `read_write` and `read_only` list what a confined command can see, each an absolute path. Here that is the repository and cargo's cache, read-write, and the system and the Rust toolchain, read-only.
- The run's directory, `run.scratch_dir`, is always bound read-write, so it is never listed.
- A sandbox's name is `lower_snake`.

Full rules: [declaring a sandbox](reference.md#81-declaring-a-sandbox).

### 7.2 What it protects

Inside `build_jail`, a command lists the SSH keys and another fetches a page. After the block, the same `ls` runs unconfined:

<!-- validate: steps -->
```afkd
with sandbox(build_jail) {
  keys := $ ls /home/you/.ssh
  page := $ curl -sS https://example.com
  $ echo ls exit #{keys.code}, curl exit #{page.code}
}
$ ls /home/you/.ssh
```

The run's log, from a `manual` service named `peek` whose `work_dir` is `REPO`:

```text
261017 10:14:08.806 [peek] [sbox] enter build_jail
261017 10:14:08.806 [peek] [RUN] sh: ls /home/you/.ssh
261017 10:14:08.815 [peek] [ls:err] ls: cannot access '/home/you/.ssh': No such file or directory
261017 10:14:08.816 [peek] [ERR] sh: ls /home/you/.ssh (exit 2, 9ms)
261017 10:14:08.816 [peek] [RUN] sh: curl -sS https://example.com
261017 10:14:08.829 [peek] [curl:err] curl: (6) Could not resolve host: example.com
261017 10:14:08.830 [peek] [ERR] sh: curl -sS https://example.com (exit 6, 14ms)
261017 10:14:08.831 [peek] [RUN] run_cmd: echo ls exit '2', curl exit '6'
261017 10:14:08.835 [peek] [echo] ls exit 2, curl exit 6
261017 10:14:08.836 [peek] [OK] run_cmd: echo ls exit '2', curl exit '6' (exit 0, 5ms)
261017 10:14:08.837 [peek] [sbox] leave build_jail
261017 10:14:08.837 [peek] [RUN] run_cmd: ls /home/you/.ssh
261017 10:14:08.838 [peek] [ls] id_ed25519.pub
261017 10:14:08.840 [peek] [OK] run_cmd: ls /home/you/.ssh (exit 0, 2ms)
```

- **Files.** A path outside the binds is not there at all, not merely read-only, so `ls` finds no `.ssh`. Nothing a confined command writes outside the binds reaches the host.
- **The network.** Under `network none` there is no network, not even a name server, so `curl` cannot resolve the host.
- **Processes.** Each confined command runs in a process namespace of its own, so nothing it starts outlives it.

`[sbox] enter` and `[sbox] leave` mark the block's edges. A command whose result is kept in a local is logged as `sh:` rather than `run_cmd:`, and its failure does not fail the run, which is why the `echo` runs.

Full rules: [declaring a sandbox](reference.md#81-declaring-a-sandbox), [applying a sandbox](reference.md#82-applying-a-sandbox).

### 7.3 Confining a service

The `sandbox` setting confines every slot of a service, with all its commands and agent sends. `verify` runs the checks and nothing else, so it takes the setting:

<!-- validate: decl -->
```afkd
REPO :: "/home/you/src/app"

build_jail :: sandbox {
  network    none
  read_write REPO, "/home/you/.cargo"
  read_only  "/usr/", "/etc/", "/home/you/.rustup"
}

verify :: service(manual) {
  work_dir REPO
  sandbox  build_jail

  on_run(run: core.Run) {
    $ cargo clippy --workspace -- -D warnings
    $ cargo test --workspace
  }
}
```

- `work_dir` belongs at or under a path the sandbox binds, or its commands would start in a directory they cannot see. The load warns when it is not.
- Wrapping every slot of a service in the same `with sandbox(…)` is a load error: the setting says it once.

Full rules: [applying a sandbox](reference.md#82-applying-a-sandbox), [service settings](reference.md#102-service-settings).

### 7.4 Confining a block

`with sandbox(name) { … }` confines one block. `nightly` needs it that way: `git pull` and the fixer need the network, and only the checks run the repository's code.

<!-- validate: steps -->
```afkd
$ git pull --ff-only
with sandbox(build_jail) {
  r := sh("cargo test --workspace", timeout=30m)
  if !r.ok {
    $ touch #{run.scratch_dir}/tests.failed
  }
}
if fs.is_file("#{run.scratch_dir}/tests.failed") {
  reply := fixer <- "The workspace tests fail. Fix the code, not the tests."
  if !reply.ok {
    fail("fixer: #{reply.error}")
  }
}
```

- **Everything called inside the block is confined:** its commands, the procs it calls and the agents it sends to. An agent's command-line tool reaches its vendor over the network, which `network none` takes away, so the send to `fixer` stays outside. That is also why `nightly` does not take the `sandbox` setting.
- **A file carries the outcome out.** The run's directory is bound in every sandbox, so a command inside can leave a file there, and `fs.is_file` reads it after the block.
- **Nesting tightens.** An inner `with sandbox(…)` meets the outer one: the narrower network, and only the paths both bind. It never widens it.

Full rules: [applying a sandbox](reference.md#82-applying-a-sandbox), [`with`](reference.md#412-with).

### 7.5 The whole config

`git pull` runs first, unconfined. The checks run inside `build_jail`, and each failure leaves a `.failed` file. Then, outside the sandbox, the fixer gets each check that failed. `verify` takes the setting.

```afkd
import "core"
import "core:daily"
import "core:fs"
import "core:manual"
import "vendor:claude"

REPO :: "/home/you/src/app"

Check :: struct {
  name: string,
  cmd: string,
  timeout: duration,
  hint: string?,
}

CHECKS :: [
  Check{ name: "lint", cmd: "cargo clippy --workspace -- -D warnings", timeout: 20m, hint: nil },
  Check{
    name: "tests",
    cmd: "cargo test --workspace",
    timeout: 30m,
    hint: "Fix the code, not the tests — テストは直さない",
  },
  Check{ name: "web", cmd: "pnpm --dir web test", timeout: 15m, hint: nil },
]

build_jail :: sandbox {
  network    none
  read_write REPO, "/home/you/.cargo"
  read_only  "/usr/", "/etc/", "/home/you/.rustup"
}

fixer :: agent(claude) {
  timeout         1h
  model           "sonnet"
  permission_mode accept_edits
  tools           "Bash", "Edit", "Read"
}

run_check :: proc(check: Check, run: core.Run) -> bool {
  r := sh(check.cmd, timeout=check.timeout)
  if !r.ok {
    err := fs.write_file("#{run.scratch_dir}/#{check.name}.log", r.stdout + r.stderr)
    if err != nil {
      fail("cannot keep the #{check.name} output: #{err.message}")
    }
  }
  return r.ok
}

fix :: proc(check: Check, run: core.Run) {
  reply := fixer <- `
    The #{check.name} check fails. Its output is in #{run.scratch_dir}/#{check.name}.log.

    #{check.hint ?? ""}
    `
  if !reply.ok {
    fail("fixer: #{reply.error}")
  }
}

nightly :: service(daily) {
  at "02:00"

  work_dir REPO

  on_run(run: core.Run) {
    $ git pull --ff-only
    with sandbox(build_jail) {
      for check in CHECKS {
        if !run_check(check, run) {
          $ touch #{run.scratch_dir}/#{check.name}.failed
        }
      }
    }
    for check in CHECKS {
      if fs.is_file("#{run.scratch_dir}/#{check.name}.failed") {
        fix(check, run)
      }
    }
  }
}

verify :: service(manual) {
  work_dir REPO
  sandbox  build_jail

  on_run(run: core.Run) {
    for check in CHECKS {
      if !run_check(check, run) {
        fail("#{check.name} fails")
      }
    }
  }
}
```

## 8. Scopes with `with`

`with` runs a block inside a scope: the scope's setup runs before the block, and its teardown after it, always. Chapter 7's `sandbox(…)` is one scope. This chapter adds the other two the language has built in, a throwaway git worktree and environment variables, so that the fixer works on a copy of the checkout.

### 8.1 A throwaway worktree: `git.worktree`

<!-- validate: steps -->
```afkd
with git.worktree("HEAD") {
  reply := fixer <- "The workspace tests fail. Fix the code, not the tests, and commit your fix."
  if !reply.ok {
    fail("fixer: #{reply.error}")
  }
  ref := "HEAD:refs/heads/fix/#{run.id}"
  $ git push origin #{ref}
}
```

- `git.worktree(rev)` checks `rev` out into a new worktree of the current directory's repository, under its `.afkd/worktrees/`, on a branch of its own. It moves the current directory there for the block, so the block's commands and agents start in the worktree. It comes from `import "core:git"`.
- The fixer edits a copy, and the checkout stays as it was. Its work leaves as a branch pushed to `origin`.
- At teardown the worktree is removed and its branch deleted, however the block ended. The pushed branch stays on `origin`.

A `with git.worktree` inside another one cannot cut its worktree, and fails the run. Each branch of a `parallel` (chapter 9) can cut one of its own.

Full rules: [`with`](reference.md#412-with), [`git`](reference.md#144-git).

### 8.2 Environment variables: `env.vars`

<!-- validate: steps -->
```afkd
$ cargo build --workspace
with env.vars({ CARGO_TERM_COLOR: "never", RUST_BACKTRACE: "1" }) {
  $ cargo test --workspace
}
```

- `env.vars(vars)` overlays `vars` on the environment of the block's commands and agents, which read them as `$NAME`. Leaving the block removes them. It comes from `import "core:env"`.
- Here the test output stays free of colour codes, and a panic prints its backtrace.
- A service's `env` setting sets variables for every slot. Wrapping every slot in the same `with env.vars(…)` is a load error, as for a sandbox.
- `env.get(name)` reads the daemon's own environment only, never an overlay.

Full rules: [`env`](reference.md#145-env), [the child environment](reference.md#174-the-child-environment).

### 8.3 Nesting, and when teardown runs

<!-- validate: steps -->
```afkd
with git.worktree("HEAD") {
  reply := fixer <- "The workspace tests fail. Fix the code, not the tests, and commit your fix."
  if !reply.ok {
    fail("fixer: #{reply.error}")
  }
  with env.vars({ CARGO_TARGET_DIR: "/home/you/src/app/target" }) {
    with sandbox(build_jail) {
      $ cargo test --workspace
    }
  }
  ref := "HEAD:refs/heads/fix/#{run.id}"
  $ git push origin #{ref}
}
```

- Scopes nest, and an inner one sees the outer ones: the tests run in the worktree, with the overlay, inside the sandbox.
- `CARGO_TARGET_DIR` points the worktree's build at the checkout's `target`, so it reuses what the checkout has built. That path is under `REPO`, which `build_jail` binds read-write.
- Teardown runs when its block ends, whatever ended it: success, `return`, `fail(…)`, a timeout or a stop. Nested scopes tear down innermost first. If the tests still fail, the run fails at that line, and the worktree is removed all the same.

Full rules: [`with`](reference.md#412-with), [stops, timeouts and teardown](reference.md#176-stops-timeouts-and-teardown).

### 8.4 The whole config

For each check that failed, the fixer now works in a worktree. The check runs again there, inside the sandbox, and the fix leaves as a `fix/<name>-<run id>` branch, one per run, so a branch left unmerged from an earlier night does not reject the push. A check that still fails fails the run.

```afkd
import "core"
import "core:daily"
import "core:env"
import "core:fs"
import "core:git"
import "core:manual"
import "vendor:claude"

REPO :: "/home/you/src/app"

Check :: struct {
  name: string,
  cmd: string,
  timeout: duration,
  hint: string?,
}

CHECKS :: [
  Check{ name: "lint", cmd: "cargo clippy --workspace -- -D warnings", timeout: 20m, hint: nil },
  Check{
    name: "tests",
    cmd: "cargo test --workspace",
    timeout: 30m,
    hint: "Fix the code, not the tests — テストは直さない",
  },
  Check{ name: "web", cmd: "pnpm --dir web test", timeout: 15m, hint: nil },
]

build_jail :: sandbox {
  network    none
  read_write REPO, "/home/you/.cargo"
  read_only  "/usr/", "/etc/", "/home/you/.rustup"
}

fixer :: agent(claude) {
  timeout         1h
  model           "sonnet"
  permission_mode accept_edits
  tools           "Bash", "Edit", "Read"
}

run_check :: proc(check: Check, run: core.Run) -> bool {
  r := sh(check.cmd, timeout=check.timeout)
  if !r.ok {
    err := fs.write_file("#{run.scratch_dir}/#{check.name}.log", r.stdout + r.stderr)
    if err != nil {
      fail("cannot keep the #{check.name} output: #{err.message}")
    }
  }
  return r.ok
}

fix :: proc(check: Check, run: core.Run) {
  reply := fixer <- `
    The #{check.name} check fails. Its output is in #{run.scratch_dir}/#{check.name}.log.

    #{check.hint ?? ""}
    Commit your fix.
    `
  if !reply.ok {
    fail("fixer: #{reply.error}")
  }
}

nightly :: service(daily) {
  at "02:00"

  work_dir REPO

  on_run(run: core.Run) {
    $ git pull --ff-only
    with sandbox(build_jail) {
      for check in CHECKS {
        if !run_check(check, run) {
          $ touch #{run.scratch_dir}/#{check.name}.failed
        }
      }
    }
    for check in CHECKS {
      if fs.is_file("#{run.scratch_dir}/#{check.name}.failed") {
        with git.worktree("HEAD") {
          fix(check, run)
          with env.vars({ CARGO_TARGET_DIR: "#{REPO}/target" }) {
            with sandbox(build_jail) {
              if !run_check(check, run) {
                fail("#{check.name} still fails after the fixer")
              }
            }
          }
          ref := "HEAD:refs/heads/fix/#{check.name}-#{run.id}"
          $ git push origin #{ref}
        }
      }
    }
  }
}

verify :: service(manual) {
  work_dir REPO
  sandbox  build_jail

  on_run(run: core.Run) {
    for check in CHECKS {
      if !run_check(check, run) {
        fail("#{check.name} fails")
      }
    }
  }
}
```

## 9. Parallel

The three checks do not depend on each other. `parallel` runs them at once.

### 9.1 Branches: `parallel`

<!-- validate: steps -->
```afkd
parallel {
  $ cargo clippy --workspace -- -D warnings
  {
    $ pnpm --dir web install --frozen-lockfile
    $ pnpm --dir web test
  }
}
$ echo every check passed
```

- Each statement directly in the block is a branch, and the branches start at once. A bare `{ … }` is one branch of several statements, run in order.
- The `parallel` statement ends when every branch has, so the `echo` runs after both.

Full rules: [`parallel`](reference.md#411-parallel).

### 9.2 One branch per item: `parallel for`

<!-- validate: decl -->
```afkd
Check :: struct {
  name: string,
  cmd: string,
  timeout: duration,
}

CHECKS :: [
  Check{ name: "lint", cmd: "cargo clippy --workspace -- -D warnings", timeout: 20m },
  Check{ name: "tests", cmd: "cargo test --workspace", timeout: 30m },
]

count_failures :: proc(run: core.Run) -> int {
  parallel for check in CHECKS {
    r := sh(check.cmd, timeout=check.timeout)
    if !r.ok {
      $ touch #{run.scratch_dir}/#{check.name}.failed
    }
  }
  failed := 0
  for check in CHECKS {
    if fs.is_file("#{run.scratch_dir}/#{check.name}.failed") {
      failed += 1
    }
  }
  return failed
}
```

- `parallel for` runs each item as a branch of its own.
- A branch reads the locals around it as they were when it started, and never assigns one. A local it declares with `:=` is its own, as `r` is.
- So a branch hands back what it found as a file in the run's directory, read after the `parallel`. Counting in an outer local instead, with `failed += 1` inside the branch, is refused:

```text
daemon.afkd:12:9: error: a parallel branch cannot assign failed, declared outside it
        failed += 1
        ^^^^^^
  note: failed is declared here (daemon.afkd:8)
  hint: declare a local in the branch with :=, or assign after the parallel
```

`return` and `break` never leave a branch either.

Full rules: [`parallel`](reference.md#411-parallel).

### 9.3 Bounding it: `max`

<!-- validate: steps -->
```afkd
parts := [ "api", "web", "docs — ドキュメント" ]
parallel(max=2) for part in parts {
  with git.worktree("HEAD") {
    r := sh([ "make", "-C", part, "test" ], timeout=20m)
    if !r.ok {
      fail("#{part}: #{r.error}")
    }
  }
}
```

- `parallel(max=2)` runs at most two branches at once, and starts them in order, so the third starts when one of the first two ends.
- Each branch cuts a worktree of its own, so the builds never share a directory.

Full rules: [`parallel`](reference.md#411-parallel), [`git`](reference.md#144-git).

### 9.4 When a branch fails

<!-- validate: steps -->
```afkd
parallel {
  $ cargo build --release
  $ ./scripts/check-licenses.sh
}
$ echo every check passed
```

The licence check fails while the build is still compiling. The run's log, from a `manual` service named `ci`:

```text
261017 10:14:13.900 [ci] [RUN] run_cmd: cargo build --release
261017 10:14:13.900 [ci] [RUN] run_cmd: ./scripts/check-licenses.sh
261017 10:14:13.902 [ci] [cargo:err]    Compiling app v0.4.1 (/home/you/src/app)
261017 10:14:13.902 [ci] [./scripts/check-licenses.sh:err] deny.toml: crate left-pad 1.3.0 has no allowed licence
261017 10:14:13.904 [ci] [ERR] run_cmd: ./scripts/check-licenses.sh (exit 1, 3ms)
261017 10:14:13.907 [ci] [SIG] run_cmd: cargo build --release (killed by SIGTERM)
```

- The first branch to fail cancels the others. Their running commands get SIGTERM, then SIGKILL 10 seconds later, their agents are stopped, and no further branch starts.
- The `parallel` statement then fails, and the run with it, so the `echo` never runs.
- A branch fails only on what fails a run: a `$` line on its own, a `fail(…)`, a failed proc. A branch that keeps a failed result in a local, as section 9.2's `r`, goes on.

Full rules: [`parallel`](reference.md#411-parallel), [failure rules](reference.md#413-failure-rules).

### 9.5 The whole config

The checks run two at a time inside `build_jail`, each with colour codes off. The fixer's loop after them is unchanged.

```afkd
import "core"
import "core:daily"
import "core:env"
import "core:fs"
import "core:git"
import "core:manual"
import "vendor:claude"

REPO :: "/home/you/src/app"

Check :: struct {
  name: string,
  cmd: string,
  timeout: duration,
  hint: string?,
}

CHECKS :: [
  Check{ name: "lint", cmd: "cargo clippy --workspace -- -D warnings", timeout: 20m, hint: nil },
  Check{
    name: "tests",
    cmd: "cargo test --workspace",
    timeout: 30m,
    hint: "Fix the code, not the tests — テストは直さない",
  },
  Check{ name: "web", cmd: "pnpm --dir web test", timeout: 15m, hint: nil },
]

build_jail :: sandbox {
  network    none
  read_write REPO, "/home/you/.cargo"
  read_only  "/usr/", "/etc/", "/home/you/.rustup"
}

fixer :: agent(claude) {
  timeout         1h
  model           "sonnet"
  permission_mode accept_edits
  tools           "Bash", "Edit", "Read"
}

run_check :: proc(check: Check, run: core.Run) -> bool {
  r := sh(check.cmd, timeout=check.timeout)
  if !r.ok {
    err := fs.write_file("#{run.scratch_dir}/#{check.name}.log", r.stdout + r.stderr)
    if err != nil {
      fail("cannot keep the #{check.name} output: #{err.message}")
    }
  }
  return r.ok
}

fix :: proc(check: Check, run: core.Run) {
  reply := fixer <- `
    The #{check.name} check fails. Its output is in #{run.scratch_dir}/#{check.name}.log.

    #{check.hint ?? ""}
    Commit your fix.
    `
  if !reply.ok {
    fail("fixer: #{reply.error}")
  }
}

nightly :: service(daily) {
  at "02:00"

  work_dir REPO

  on_run(run: core.Run) {
    $ git pull --ff-only
    with sandbox(build_jail) {
      parallel(max=2) for check in CHECKS {
        with env.vars({ CARGO_TERM_COLOR: "never" }) {
          if !run_check(check, run) {
            $ touch #{run.scratch_dir}/#{check.name}.failed
          }
        }
      }
    }
    for check in CHECKS {
      if fs.is_file("#{run.scratch_dir}/#{check.name}.failed") {
        with git.worktree("HEAD") {
          fix(check, run)
          with env.vars({ CARGO_TARGET_DIR: "#{REPO}/target" }) {
            with sandbox(build_jail) {
              if !run_check(check, run) {
                fail("#{check.name} still fails after the fixer")
              }
            }
          }
          ref := "HEAD:refs/heads/fix/#{check.name}-#{run.id}"
          $ git push origin #{ref}
        }
      }
    }
  }
}

verify :: service(manual) {
  work_dir REPO
  sandbox  build_jail

  on_run(run: core.Run) {
    for check in CHECKS {
      if !run_check(check, run) {
        fail("#{check.name} fails")
      }
    }
  }
}
```

## 10. Failures

A run ends well or fails. This chapter covers what fails it, and how to keep a failure as a value and decide for yourself. The rule underneath it all: **no call fails the run by itself**.

### 10.1 What fails the run

Four things do:

- a `$` line on its own, when its command exits non-zero, is killed, or times out;
- `fail(…)`;
- a proc whose body failed, since its caller cannot catch the failure;
- a fault at run time, such as an index out of range or a division by zero.

<!-- validate: decl -->
```afkd
REPO :: "/home/you/src/app"

build :: proc() {
  $ cargo build --release --locked
}

nightly :: service(daily) {
  at "02:00"

  work_dir REPO

  on_run(run: core.Run) {
    $ git pull --ff-only
    build()
    status := $ git status --porcelain
    if status.stdout != "" {
      fail("the build dirtied the tree:\n#{status.stdout}")
    }
  }
}
```

If `git pull` fails, nothing after it runs. If the build fails, `build` fails, and the run with it at the call. If the tree is dirty, `fail(…)` ends the run with that reason.

A failure runs the teardown of every scope around it, so a worktree is still removed, and it cancels the other branches of a `parallel`.

Full rules: [failure rules](reference.md#413-failure-rules), [`fail`](reference.md#49-fail).

### 10.2 Inspecting a result instead

Any other call hands its failure back as a value, and the run goes on. `sh`, `git.fetch` and a `$` command after `:=` give a `core.Process_Result`, and a send gives a reply:

<!-- validate: steps -->
```afkd
fetched := git.fetch("origin", "master")
if !fetched.ok {
  fail("git fetch: #{fetched.error}")
}
tests := $ cargo test --workspace
if !tests.ok {
  $ echo exit #{tests.code}: #{tests.error} >> #{run.scratch_dir}/flaky.txt
}
_ = $ cargo clean --doc
```

- On a line of its own, the tests' `$` line would fail the run. With `tests :=` in front, the run goes on, and reads `ok`, `code` and `error`.
- `_ =` drops a result on purpose: the docs are cleaned if they can be, and the run does not mind if not.
- A proc that returns a `core.Process_Result` or a reply is a call like any other: the failure is the caller's to read.

A call left on a line of its own drops its result too, but that is usually a mistake, so the load warns. The config is still valid:

```text
daemon.afkd:8:5: warning: the core.Process_Result that sh returns is never used
    sh("cargo clean --doc")
    ^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in r := sh(…) then if !r.ok { fail(r.error) }, or drop it with _ = sh(…)
✓ /home/you/.config/afkd/daemon.afkd: valid
```

Full rules: [failure rules](reference.md#413-failure-rules), [shell lines](reference.md#410-shell-lines), [expression statements](reference.md#42-expression-statements).

### 10.3 Calls that return an error

Some calls return an error value instead: the `fs` calls that can fail, `git.is_merged` and `strconv`'s parsers. It is `nil` when the call worked, and an error with a `message` when it did not.

<!-- validate: steps -->
```afkd
dir := "#{run.scratch_dir}/レポート"
made := fs.make_dir(dir, parents=true)
if made != nil {
  fail("cannot make #{made.path}: #{made.message}")
}
notes, err := fs.read_file("NOTES — メモ.md")
if err != nil {
  notes = "(no notes: #{err.message})"
}
written := fs.write_file("#{dir}/夜間.md", notes)
if written != nil {
  fail(written.message)
}
merged, git_err := git.is_merged("HEAD", into="origin/master")
if git_err != nil {
  fail("cannot tell: #{git_err.message}")
}
if !merged {
  $ echo HEAD is not on origin/master yet
}
```

- `fs.make_dir` and `fs.write_file` return an `fs.Error?`. Test it against `nil`, and once it is not `nil`, read its `message` and `path`.
- `fs.read_file` returns two values, the text and an `fs.Error?`, and `git.is_merged` its answer and a `git.Error?`. Destructure them, as section 5.3 did a proc's two values. `strconv.parse_int` works the same way.
- To go on after an error, assign a fallback, as `notes` does when the file is missing.

Full rules: [error types](reference.md#29-error-types), [failure rules](reference.md#413-failure-rules), [`fs`](reference.md#143-fs).

### 10.4 When a value is missing

A missing value is not a failure. Reading a key a map does not have, and `env.get` of a variable that is not set, give `nil`:

<!-- validate: steps -->
```afkd
owners := { api: "backend", web: "frontend — フロント" }
team := owners["docs"] ?? "everyone"
token := env.get("GH_TOKEN") ?? fail("GH_TOKEN is unset")
with env.vars({ GH_TOKEN: token }) {
  $ gh issue create --title "nightly failed" --label #{team} --body-file $AFKD_SCRATCH_DIR/report.md
}
```

- `??` gives a fallback for `nil`, so `team` is `everyone` when `owners` has no `docs`.
- `fail(…)` stands wherever a value does, so `?? fail(…)` turns a missing value into a failure where it is one: without `GH_TOKEN`, the run fails there.
- `??` reads a missing value, not a failure, so on a call that returns an error it is a load error. Destructure the call instead, as section 10.3 does:

```text
daemon.afkd:9:14: error: ?? cannot read the error fs.read_file returns
    notes := fs.read_file("NOTES.md") ?? ""
             ^^^^^^^^^^^^^^^^^^^^^^^^
  hint: destructure it and check the error: text, err := fs.read_file(…), then if err != nil { text = "" }
```

Full rules: [optional types and nil](reference.md#26-optional-types-and-nil), [fallback](reference.md#35-fallback), [`fail`](reference.md#49-fail).

### 10.5 The whole config

The finished nightly build. `fix` now quotes the failing check's output to the fixer, read back with `fs.read_file`. It puts the error's message in its place when no output was kept, and the log's path when the output runs past 20 000 characters, since a whole workspace's log is too big for a prompt.

```afkd
import "core"
import "core:daily"
import "core:env"
import "core:fs"
import "core:git"
import "core:manual"
import "vendor:claude"

REPO :: "/home/you/src/app"

Check :: struct {
  name: string,
  cmd: string,
  timeout: duration,
  hint: string?,
}

CHECKS :: [
  Check{ name: "lint", cmd: "cargo clippy --workspace -- -D warnings", timeout: 20m, hint: nil },
  Check{
    name: "tests",
    cmd: "cargo test --workspace",
    timeout: 30m,
    hint: "Fix the code, not the tests — テストは直さない",
  },
  Check{ name: "web", cmd: "pnpm --dir web test", timeout: 15m, hint: nil },
]

build_jail :: sandbox {
  network    none
  read_write REPO, "/home/you/.cargo"
  read_only  "/usr/", "/etc/", "/home/you/.rustup"
}

fixer :: agent(claude) {
  timeout         1h
  model           "sonnet"
  permission_mode accept_edits
  tools           "Bash", "Edit", "Read"
}

run_check :: proc(check: Check, run: core.Run) -> bool {
  r := sh(check.cmd, timeout=check.timeout)
  if !r.ok {
    err := fs.write_file("#{run.scratch_dir}/#{check.name}.log", r.stdout + r.stderr)
    if err != nil {
      fail("cannot keep the #{check.name} output: #{err.message}")
    }
  }
  return r.ok
}

fix :: proc(check: Check, run: core.Run) {
  log_path := "#{run.scratch_dir}/#{check.name}.log"
  output, err := fs.read_file(log_path)
  if err != nil {
    output = "(no output kept: #{err.message})"
  }
  if len(output) > 20000 {
    output = "(too long to quote: read #{log_path})"
  }
  reply := fixer <- `
    The #{check.name} check fails. Its output:

    #{output}

    #{check.hint ?? ""}
    Commit your fix.
    `
  if !reply.ok {
    fail("fixer: #{reply.error}")
  }
}

nightly :: service(daily) {
  at "02:00"

  work_dir REPO

  on_run(run: core.Run) {
    $ git pull --ff-only
    with sandbox(build_jail) {
      parallel(max=2) for check in CHECKS {
        with env.vars({ CARGO_TERM_COLOR: "never" }) {
          if !run_check(check, run) {
            $ touch #{run.scratch_dir}/#{check.name}.failed
          }
        }
      }
    }
    for check in CHECKS {
      if fs.is_file("#{run.scratch_dir}/#{check.name}.failed") {
        with git.worktree("HEAD") {
          fix(check, run)
          with env.vars({ CARGO_TARGET_DIR: "#{REPO}/target" }) {
            with sandbox(build_jail) {
              if !run_check(check, run) {
                fail("#{check.name} still fails after the fixer")
              }
            }
          }
          ref := "HEAD:refs/heads/fix/#{check.name}-#{run.id}"
          $ git push origin #{ref}
        }
      }
    }
  }
}

verify :: service(manual) {
  work_dir REPO
  sandbox  build_jail

  on_run(run: core.Run) {
    for check in CHECKS {
      if !run_check(check, run) {
        fail("#{check.name} fails")
      }
    }
  }
}
```

## Where next

Part 3 of this guide, not yet written, will grow a config past one file: packages, plugins and a tracker pipeline, and the language's conventions. Until then, the reference covers them: [packages and imports](reference.md#12-packages-and-imports), [plugins](reference.md#13-plugins) and [naming conventions](reference.md#15-naming-conventions). The [gallery](../../examples/gallery/) holds complete configs to copy, one lesson each.

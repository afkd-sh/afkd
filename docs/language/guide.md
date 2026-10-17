# Language guide

This guide teaches the afkd language task by task. Each chapter builds one config a step at a time and ends with the whole file, which you can save as `~/.config/afkd/daemon.afkd` and run as it stands.

The guide shows how to do things and leaves the full rules out. Each section ends with a `Full rules:` line that links the [language reference](reference.md), the normative description of every construct. The [language overview](overview.md) tours the same language one feature at a time, and the [CLI reference](../cli.md) documents the commands. To install afkd first, see [Getting started](../getting-started.md).

## Contents

**Part 1: Getting started**

1. [A first service](#1-a-first-service): [the config file](#11-the-config-file), [checking it](#12-check-it-with-afkd-validate), [starting the daemon](#13-start-the-daemon-and-run-it), [where it runs, and its slots](#14-where-it-runs-and-its-slots), [the whole config](#15-the-whole-config)
2. [Triggers](#2-triggers): [`interval`](#21-on-a-timer-interval), [`daily`](#22-at-a-time-of-day-daily), [`fswatch`](#23-when-files-change-fswatch), [`webhook`](#24-when-a-request-arrives-webhook), [`manual`](#25-when-you-ask-manual), [the whole config](#26-the-whole-config)
3. [Running commands](#3-running-commands): [`$` lines](#31--lines), [values in a command](#32-putting-values-in-a-command), [keeping the result](#33-keeping-the-result), [`sh(…)`](#34-sh-for-options), [reading a result](#35-reading-a-result), [the whole config](#36-the-whole-config)
4. [A first agent](#4-a-first-agent): [declaring an agent](#41-declaring-an-agent), [sending a prompt](#42-sending-a-prompt), [reading the reply](#43-reading-the-reply), [the whole config](#44-the-whole-config)

**Part 2: Structuring the work** (not yet written; until then, the reference holds the rules)

5. Procs: [procs](reference.md#6-procs)
6. Structs: [structs](reference.md#25-structs), [schemas](reference.md#54-schemas)
7. Sandboxes: [sandboxes](reference.md#8-sandboxes)
8. Scopes with `with`: [`with`](reference.md#412-with)
9. Parallel: [`parallel`](reference.md#411-parallel)
10. Failures: [`fail`](reference.md#49-fail), [failure rules](reference.md#413-failure-rules)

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

## Where next

Part 2 of this guide will structure bigger runs. Until it is written, the reference covers its subjects: [procs](reference.md#6-procs) to name and reuse code, [sandboxes](reference.md#8-sandboxes) to confine what a run and its agents can reach, [`with`](reference.md#412-with) for scopes such as a git worktree, [`parallel`](reference.md#411-parallel) for branches that run at once, and the [failure rules](reference.md#413-failure-rules). The [gallery](../../examples/gallery/) holds complete configs to copy, one lesson each.

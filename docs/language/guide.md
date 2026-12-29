# Language guide

This guide teaches the afk language task by task. Chapters 1 to 13 each end with a whole config, which all but chapter 13 build a step at a time, to save as `~/.config/afkd/daemon.afk` with your own paths in place of those under `/home/you`. Chapter 2's needs `PUBLISH_SECRET` set in the daemon's environment. Chapters 11 and 12 end in a tree of packages instead, saved under `~/.config/afkd/` file by file, and chapter 12's also needs `@afkd/trello` installed, your own board's address in `BOARD`, and `TRELLO_API_KEY` and `TRELLO_TOKEN` set. Chapter 14 is about scripts, which are kept anywhere, and ends in no config.

The guide shows how to do things and leaves the full rules out. Each section ends with a `Full rules:` line that links the [language reference](reference.md), the normative description of every construct. The [language overview](overview.md) tours the same language one feature at a time, and the [CLI reference](../cli.md) documents the commands. To install afkd first, see [Getting started](../getting-started.md).

## Contents

**Part 1: Getting started**

1. [A first service](#1-a-first-service): [the config file](#11-the-config-file), [checking it](#12-check-it-with-afk-validate), [starting the daemon](#13-start-the-daemon-and-run-it), [where it runs, and its slots](#14-where-it-runs-and-its-slots), [the whole config](#15-the-whole-config)
2. [Triggers](#2-triggers): [`interval`](#21-on-a-timer-interval), [`daily`](#22-at-a-time-of-day-daily), [`fswatch`](#23-when-files-change-fswatch), [`webhook`](#24-when-a-request-arrives-webhook), [`manual`](#25-when-you-ask-manual), [the whole config](#26-the-whole-config)
3. [Running commands](#3-running-commands): [`$` lines](#31--lines), [values in a command](#32-putting-values-in-a-command), [keeping the result](#33-keeping-the-result), [options](#34-options), [reading a result](#35-reading-a-result), [the whole config](#36-the-whole-config)
4. [A first agent](#4-a-first-agent): [making an agent](#41-making-an-agent), [calling an agent](#42-calling-an-agent), [reading the reply](#43-reading-the-reply), [the whole config](#44-the-whole-config)

**Part 2: Structuring the work**

5. [Procs](#5-procs): [declaring a proc](#51-declaring-a-proc), [parameters](#52-parameters), [returning several values](#53-returning-several-values), [a proc and its run](#54-a-proc-and-its-run), [setting some parameters](#55-setting-some-parameters-fnpartial), [procs as an agent's tools](#56-procs-as-an-agents-tools), [one proc over any type](#57-one-proc-over-any-type), [the whole config](#58-the-whole-config)
6. [Structs](#6-structs): [declaring a struct](#61-declaring-a-struct), [building and reading one](#62-building-and-reading-one), [optional fields](#63-optional-fields), [a list of structs](#64-a-list-of-structs), [the whole config](#65-the-whole-config)
7. [Jails](#7-jails): [declaring a jail](#71-declaring-a-jail), [what it protects](#72-what-it-protects), [confining a service](#73-confining-a-service), [confining a block](#74-confining-a-block), [the whole config](#75-the-whole-config)
8. [Scopes with `with`](#8-scopes-with-with): [`git.worktree`](#81-a-throwaway-worktree-gitworktree), [`env.vars`](#82-environment-variables-envvars), [nesting and teardown](#83-nesting-and-when-teardown-runs), [a scope of your own](#84-a-scope-of-your-own-a-proc-that-returns-afkdscope), [the whole config](#85-the-whole-config)
9. [Parallel](#9-parallel): [`parallel`](#91-branches-parallel), [`parallel for`](#92-one-branch-per-item-parallel-for), [`max`](#93-bounding-it-max), [when a branch fails](#94-when-a-branch-fails), [the whole config](#95-the-whole-config)
10. [Failures](#10-failures): [what fails the run](#101-what-fails-the-run), [inspecting a result](#102-inspecting-a-result-instead), [calls that return a result](#103-calls-that-return-a-result), [a missing value](#104-when-a-value-is-missing), [the whole config](#105-the-whole-config)

**Part 3: Growing a config**

11. [Packages](#11-packages): [more files, one package](#111-more-files-one-package), [a package of your own](#112-a-package-of-your-own), [what a package shares](#113-what-a-package-shares), [sharing between packages](#114-sharing-between-packages), [the whole config](#115-the-whole-config)
12. [Plugins and a tracker pipeline](#12-plugins-and-a-tracker-pipeline): [installing a plugin](#121-installing-a-plugin), [importing it](#122-importing-it), [a tracker service](#123-a-tracker-service), [hooks and actions](#124-hooks-and-actions), [the pipeline](#125-the-pipeline), [the whole config](#126-the-whole-config)
13. [Conventions and style](#13-conventions-and-style): [naming rules](#131-naming-rules-enforced), [naming procs and actions](#132-naming-procs-and-actions-style), [naming slots' parameters](#133-naming-slots-parameters), [laying out a package](#134-laying-out-a-package), [a struct or a map](#135-a-struct-or-a-map), [`afk fmt`](#136-afk-fmt), [the whole config](#137-the-whole-config)
14. [Scripts](#14-scripts): [writing a script](#141-writing-a-script), [running it](#142-running-it), [what a script holds](#143-what-a-script-holds), [its machine, text and data](#144-its-machine-text-and-data), [handing its services to the daemon](#145-handing-its-services-to-the-daemon)

## 1. A first service

A service is the unit afkd supervises: a name, the trigger that starts its runs, and the code each run executes. This chapter writes one, checks it, and runs it.

### 1.1 The config file

afkd reads its config from one entry file, `~/.config/afkd/daemon.afk`. If afkd has already seeded a `welcome` service there on its first run, replace the file. Save this as the whole file:

```afk
import "svc:manual"

hello :: service(manual) {
  on_run proc(_run) {
    $ echo hello from afkd
  }
}
```

Line by line:

- `import "svc:manual"` brings in the `manual` trigger kind. Nothing outside the keywords is available without an import, and each file imports what it uses.
- `hello :: service(manual) { … }` declares a service named `hello`. The word in the parentheses is its trigger kind. A `manual` service runs only when you ask it to.
- `on_run proc(_run) { … }` is a slot: the code that runs once per run. A slot is a setting whose value is a proc, and it names every parameter its kind passes, here the run itself. The kind gives each its type, here an `afkd.Run`, so the slot need not write it. A name starting with `_` says the code never reads it: a parameter that is bound and never read is a warning, a local that is never read is an error, and the hint is to rename it so, `_run`.
- `$ echo hello from afkd` is a shell line. The rest of the line goes to the shell, and a failing command fails the run.

Full rules: [declaring a service](reference.md#101-declaring-a-service), [slots](reference.md#103-slots), [std imports](reference.md#125-std-imports).

### 1.2 Check it with `afk validate`

Before you start anything, check the file:

```sh
afk validate
```

```text
✓ /home/you/.config/afkd/daemon.afk: valid
```

With no path, `afk validate` checks the entry file. It loads the config the way the daemon would and runs nothing.

Now make a mistake. Say you add the directory the service should run in (section 1.4), and spell its key `workdir` instead of `work_dir`. The check refuses the file:

```text
daemon.afk:4:3: error: unknown setting "workdir" for service(manual)
  workdir "/tmp"
  ^^^^^^^
  hint: did you mean "work_dir"?
✗ /home/you/.config/afkd/daemon.afk: invalid — 1 error
```

Each fault names the file, line and column, marks the code at fault, and usually carries a `hint:` that writes the fix. Every fault in the file is reported in one pass, and the command exits `1`, so a script or a commit hook can run it. The daemon refuses a config with an error in the same way, so a mistake never reaches a run.

`afk fmt` rewrites a file in the language's one layout, aligning settings and spacing slots, and `afk fmt --check` only lists what it would change. Every example in this guide is in that layout, except the file [section 13.6](#136-afk-fmt) gives `afk fmt` to rewrite.

Full rules: [`afk validate`](../cli.md#afk-validate-path--check-a-config-offline), [`afk fmt`](../cli.md#afk-fmt-path--format-config-files), [the diagnostic shape](reference.md#162-the-diagnostic-shape).

### 1.3 Start the daemon and run it

A bare `afkd` is the daemon. It loads the entry file, prints one plan line per service, arms every trigger, and stays in the foreground narrating what happens:

```sh
afkd
```

```text
hello - manual trigger, in .
261017 08:10:27.429 socket bound: path=/home/you/.local/state/afkd/sock
afkd: supervising 1 service(s) - Ctrl-C to stop
261017 08:10:27.429 started: version=0.2.339 pid=242 config=/home/you/.config/afkd/daemon.afk
261017 08:10:27.429 loaded: armed=hello parked=(none)
261017 08:10:27.430 service hello: armed
```

The first line is the plan: the service, its trigger and the directory its runs start in. The `.` is afkd's own working directory, since `hello` sets none.

From a second terminal, ask for a run:

```sh
afk run hello
```

```text
hello: run started
```

The daemon narrates the run as a tree, its own line first and each `$` line indented beneath it, abridged here to the run's two lines:

```text
261017 08:10:29.434 [hello] on_run
261017 08:10:29.434 [hello]   $ echo hello from afkd
```

What the command printed goes to the run's log, `run.log`, in a directory of its own under `~/.local/state/afkd/runs/hello/`, beside the tree:

```text
261017 08:10:29.434 [hello] on_run
261017 08:10:29.434 [hello]   $ echo hello from afkd
261017 08:10:29.434 [hello] [echo] hello from afkd
```

`afk top` opens the live dashboard on the same daemon: it lists `hello`, and `t` runs the selected service. Ctrl-C in the daemon's terminal stops it gracefully, letting a run in flight finish first.

Full rules: [`afkd`](../cli.md#afkd-path--supervise), [`afk run`](../cli.md#afk-run-service--run-it-now), [`afk top`](../cli.md#afk-top--the-live-dashboard).

### 1.4 Where it runs, and its slots

A service's body holds its settings and its slots, flat in one block. `work_dir` sets the directory each run starts in, an absolute path. `on_start proc()` is a second slot: it runs once when the service starts, before any run, and is passed nothing. `on_stop proc()` is its counterpart.

<!-- validate: decl -->
```afk
hello :: service(manual) {
  work_dir "/tmp"

  on_start proc() {
    $ echo hello is armed
  }

  on_run proc(_run) {
    $ echo hello from afkd
  }
}
```

The run parameter carries the run's own data. `run.id` names the run's directory, and `run.scratch_dir` is that directory, a place for the run's files. Commands find it in `$AFKD_SCRATCH_DIR` too.

<!-- validate: steps -->
```afk
$ echo hello from run #{run.id}
$ date > #{run.scratch_dir}/when.txt
```

`#{…}` puts a value into the line. On a `$` line the value is shell-quoted as one argument, so write it bare. Inside quotes of your own, as in `"hello from run #{run.id}"`, it is part of that word, still only data:

```text
261017 08:16:33.906 [hello]   $ echo "hello from run 261017-081633-m"
261017 08:16:33.907 [hello] [echo] hello from run 261017-081633-m
```

Full rules: [service settings](reference.md#102-service-settings), [lifecycle](reference.md#104-lifecycle), [run data](reference.md#172-run-data).

### 1.5 The whole config

```afk
import "svc:manual"

hello :: service(manual) {
  work_dir "/tmp"

  on_start proc() {
    $ echo hello is armed
  }

  on_run proc(run) {
    $ echo hello from run #{run.id}
    $ date > #{run.scratch_dir}/when.txt
  }
}
```

Run `afk validate`, restart the daemon, and `afk run hello` again. The startup log now shows `on_start` running, and the run's directory holds `when.txt`.

## 2. Triggers

A service's trigger kind decides when it runs. The kind is the argument of `service(…)`, its settings sit flat in the body beside the service's own, and each kind is imported from its own package: `service(daily)` needs `import "svc:daily"`.

afkd has seven trigger kinds built in: `interval`, `daily`, `hourly`, `monthly`, `fswatch`, `webhook` and `manual`. This chapter uses five of them on one task, a folder of notes kept in git at `/home/you/notes`. `hourly` and `monthly` work like `daily`, and the reference covers them.

Full rules: [trigger kinds](reference.md#111-trigger-kinds), [`hourly`](reference.md#114-hourly), [`monthly`](reference.md#115-monthly).

### 2.1 On a timer: `interval`

To commit the notes every hour or so, use `interval`:

<!-- validate: decl -->
```afk
backup :: service(interval) {
  every      50m~70m
  run_missed true

  work_dir "/home/you/notes"

  on_run proc(run) {
    message := "backup #{run.id}"
    $ git add -A
    $ git diff --cached --quiet || git commit --quiet -m #{message}
  }
}
```

`every` is the gap between one run's end and the next run's start, and `50m~70m` draws a fresh gap in that range each time. The first run starts one gap after the service starts, not at once. `run_missed true` keeps the countdown across a restart of afkd, and runs once on its return if a gap ended while it was down.

The commit line shows a pattern you will use often: build the text in a local, then pass the local to the command.

Full rules: [`interval`](reference.md#112-interval).

### 2.2 At a time of day: `daily`

To write a digest of yesterday's changes every weekday morning, use `daily`:

<!-- validate: decl -->
```afk
digest :: service(daily) {
  at       "08:30"
  day      Mon, Tue, Wed, Thu, Fri
  timezone "Europe/Oslo"

  work_dir "/home/you/notes"

  on_run proc(run) {
    $ git log --since=yesterday --oneline > #{run.scratch_dir}/digest.txt
  }
}
```

`at` takes 24-hour times, and several are written with commas between them, `at "08:30", "17:00"`. `day` limits the days, the members `Mon` to `Sun` of `time.Weekday`, which `time.weekday` reads in code, and `timezone` names the zone the times are read in, the system's own if you leave it out. A time that passes while afkd is down is skipped, unless the service sets `run_missed true`.

Full rules: [`daily`](reference.md#113-daily).

### 2.3 When files change: `fswatch`

To render each note to HTML as soon as you save it, use `fswatch`:

<!-- validate: decl -->
```afk
render :: service(fswatch) {
  paths    "."
  events   Create, Modify
  match    "**/*.md"
  ignore   "site/**"
  debounce 2s

  work_dir "/home/you/notes"

  on_run proc(_run, changes) {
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
```afk
publish :: service(webhook) {
  secret env.get("PUBLISH_SECRET") ?? fail("PUBLISH_SECRET is unset")

  work_dir "/home/you/notes"

  on_run proc(_run, request) {
    if request.method != "POST" {
      return
    }
    $ rsync -a site/ web:/srv/notes/
  }
}
```

The hook listens on `127.0.0.1:8787` unless the service sets `listen`, and the secret is the last segment of its URL:

```sh
curl -X POST "http://127.0.0.1:8787/hook/$PUBLISH_SECRET"
```

A request to any other path gets a `404`, so the secret is the hook's only credential. Keep a long random one in the daemon's environment, never in the file. `env.get` reads `PUBLISH_SECRET` when the config loads, and when it is unset, `??` runs `fail(…)`, which fails the load with its message, so the hook never listens without its secret. Make the secret with a command such as this one:

```sh
openssl rand -hex 16
```

`on_run` is passed the `request` that rang: its `method`, `path`, `headers` and `body`. A run you start by hand gets an empty one, so the `if` ends that run at once with `return`.

Full rules: [`webhook`](reference.md#117-webhook), [`env`](reference.md#145-env), [calls at load](reference.md#52-constants).

### 2.5 When you ask: `manual`

To tidy the repository only when you decide to, use `manual`. It takes no settings:

<!-- validate: decl -->
```afk
tidy :: service(manual) {
  work_dir "/home/you/notes"

  on_run proc(_run) {
    $ git gc --quiet
  }
}
```

Run it with `afk run tidy`, or with `t` in `afk top`. Either one runs a service of any kind, not only a `manual` one.

Full rules: [`manual`](reference.md#118-manual).

### 2.6 The whole config

The five services in one file. A constant, `NOTES`, holds the path they share. A constant is named in `UPPER_SNAKE` and fixed when the config loads. It may call a proc or a std function that computes, such as `str.lower(…)`, which runs at load.

```afk
import "std:env"
import "svc:daily"
import "svc:fswatch"
import "svc:interval"
import "svc:manual"
import "svc:webhook"

NOTES :: "/home/you/notes"

backup :: service(interval) {
  every      50m~70m
  run_missed true

  work_dir NOTES

  on_run proc(run) {
    message := "backup #{run.id}"
    $ git add -A
    $ git diff --cached --quiet || git commit --quiet -m #{message}
  }
}

digest :: service(daily) {
  at       "08:30"
  day      Mon, Tue, Wed, Thu, Fri
  timezone "Europe/Oslo"

  work_dir NOTES

  on_run proc(run) {
    $ git log --since=yesterday --oneline > #{run.scratch_dir}/digest.txt
  }
}

render :: service(fswatch) {
  paths    "."
  events   Create, Modify
  match    "**/*.md"
  ignore   "site/**"
  debounce 2s

  work_dir NOTES

  on_run proc(_run, changes) {
    for path in changes {
      $ pandoc #{path} -o site/#{path}.html
    }
  }
}

publish :: service(webhook) {
  secret env.get("PUBLISH_SECRET") ?? fail("PUBLISH_SECRET is unset")

  work_dir NOTES

  on_run proc(_run, request) {
    if request.method != "POST" {
      return
    }
    $ rsync -a site/ web:/srv/notes/
  }
}

tidy :: service(manual) {
  work_dir NOTES

  on_run proc(_run) {
    $ git gc --quiet
  }
}
```

Full rules: [constants](reference.md#52-constants).

## 3. Running commands

Most of a run's work is commands. afkd executes one with a `$` line, and a command that needs options, or is held in a string, with the `sh(…)` and `exec(…)` functions. This chapter builds a nightly build of a project at `/home/you/src/app`.

### 3.1 `$` lines

A line that starts with `$` hands the rest of the line to the shell, `/bin/sh`, as written:

<!-- validate: steps -->
```afk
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
261017 08:14:46.644 [nightly] on_run
261017 08:14:46.644 [nightly]   $ git pull --ff-only
261017 08:14:46.646 [nightly] [git:err] fatal: not a git repository (or any of the parent directories): .git
261017 08:14:46.646 [nightly]     ✗ git pull --ff-only failed: exit status 128
```

`afk runs` lists a service's runs in flight and the ones it kept, by default its failed ones, and how each ended:

```sh
afk runs nightly
```

```text
SERVICE  RUN            WHEN    TOOK  OUTCOME
nightly  261017-081446  2s ago  1ms   failed
```

Full rules: [shell lines](reference.md#410-shell-lines), [the current directory](reference.md#173-the-current-directory).

### 3.2 Putting values in a command

`#{x}` on a `$` line puts a value into the command as exactly one argument, quoted for the shell. A value holding spaces, a `;`, quotes or any other text stays data:

<!-- validate: steps -->
```afk
note := "nightly; built by afkd — 夜間"
$ echo #{note} > #{run.scratch_dir}/note.txt
$ git tag --force --annotate nightly --message #{note}
$ rm -f $AFKD_SCRATCH_DIR/*.tmp
```

`echo` writes `nightly; built by afkd — 夜間`, and the shell never runs `built by afkd` as a command. Shell syntax you do want, such as the glob and the variable on the last line, goes in the line's own text. Inside quotes of your own, as in section 1.4, it is part of that word.

Full rules: [shell lines](reference.md#410-shell-lines), [strings](reference.md#18-strings).

### 3.3 Keeping the result

A `$` command can be the right side of `:=`. Then it no longer fails the run: its value is the command's result, which `match` reads, `Ok` when the command exited 0 and `Err` when it did not, and checking it is up to you:

<!-- validate: steps -->
```afk
status := $ git status --porcelain
match status {
  Ok(s) => {
    if s.stdout != "" {
      fail("the build dirtied the tree:\n#{s.stdout}")
    }
  }
  Err(e) => fail("git status: #{e.message}")
}
```

`fail(…)` ends the run there with a fault, and its message is the reason.

Full rules: [shell lines](reference.md#410-shell-lines), [`fail`](reference.md#49-fail), [failure rules](reference.md#413-failure-rules).

### 3.4 Options

All a `$` line starts belongs to it, and is stopped when it ends, times out or is cancelled; more output is waited for up to 2 seconds after its own process ends. What is to live on is started with `sh(…, detached=true)`. In a script, or under a daemon that cannot make systemd scopes, only the command's process group is stopped, so a process that moved to a group or session of its own lives on.

A `$` line takes no options: it runs with `sh`'s defaults, and is stopped after 10 minutes. A command that needs another `timeout`, or `cwd`, `env`, `capture` or `detached`, is an `sh(…)` or `exec(…)` call with them as named arguments, read with `if Err(e) := … { fail(…) }` to fail the run on a failure as a `$` line does:

<!-- validate: steps -->
```afk
if Err(e) := sh("cargo test --workspace", timeout=30m, capture=false) {
  fail("command failed: cargo test --workspace (#{e.message})")
}
if Err(e) := sh(
  "pnpm build",
  cwd="web",
  env={ NODE_ENV: "production" },
  timeout=15m,
  capture=false,
) {
  fail("command failed: pnpm build (#{e.message})")
}
archive := "/home/you/builds/app #{run.id}"
if Err(e) := exec(["cp", "target/release/app", archive], timeout=1m, capture=false) {
  fail("command failed: cp target/release/app #{archive} (#{e.message})")
}
```

- **`sh(cmd)`** runs a command held in a string, such as a constant or a script built in code, and takes the options as named arguments: `sh(CHECK, timeout=10m)`. Unlike a `$` line, `#{x}` in its string is not quoted: it inserts shell text, and `afk lint` warns at it, with the safe form to write instead. `sh` never fails the run by itself, even as a statement on its own: read its result, as above, or drop it on purpose with `_ = sh(…)`. As the right side of `:=`, `tests := sh("cargo test", timeout=30m)`, it gives the result, as in §3.3.
- **`exec`** takes a list: a program and its arguments, `exec([ "cp", from, to ])`, with the same options and result, and no shell reads any item, so `archive` reaches `cp` as one argument, its space included. It is for a command built from data.
- **`capture=false`** holds no output, which a statement has no use for: it still reaches the run's log.

Full rules: [shell lines](reference.md#410-shell-lines), [prelude](reference.md#142-prelude).

### 3.5 Reading a result

A command's result holds one of two things. `Ok` holds an `afkd.Process_Result` when the program exited 0, and `Err` an `afkd.Process_Error` when it did not, and a `match` runs the arm of the one it holds:

<!-- validate: steps -->
```afk
tests := sh("cargo test --workspace", timeout=30m)
match tests {
  Ok(done) => {
    $ echo tests took #{duration.to_str(done.duration)} >> #{run.scratch_dir}/timings.txt
  }
  Err(e) => fail("cargo test exited #{int.to_str(e.code)}: #{e.message}\n#{e.stderr}")
}
```

An arm whose `=>` ends its line takes its value from the next line, which reads best for a long `if`; the arm after it starts at the next pattern:

<!-- validate: steps -->
```afk
tests := sh("cargo test --workspace", timeout=30m)
summary := match tests {
  Ok(done) =>
    if done.stdout != "" {
      done.stdout
    } else {
      "no output — 出力なし"
    }
  Err(e) => fail("cargo test exited #{int.to_str(e.code)}: #{e.message}")
}
$ echo #{summary}
```

An `afkd.Process_Result` has three fields: `stdout` and `stderr`, the output, which reaches the run's log as well, and `duration`. An `afkd.Process_Error` has the same three, and two more: `message` says why in words, such as `exit status 101` or `timed out after 30m`, and `code` is the exit status, `127` when the program does not exist and `-1` when there is none, as after a timeout.

Full rules: [runtime and agent types](reference.md#28-runtime-and-agent-types), [prelude](reference.md#142-prelude).

### 3.6 The whole config

```afk
import "std:duration"
import "std:int"
import "svc:daily"

REPO :: "/home/you/src/app"

nightly :: service(daily) {
  at "02:00"

  work_dir REPO

  on_run proc(run) {
    $ git pull --ff-only
    $ cargo build --release --locked
    status := $ git status --porcelain
    match status {
      Ok(s) => {
        if s.stdout != "" {
          fail("the build dirtied the tree:\n#{s.stdout}")
        }
      }
      Err(e) => fail("git status: #{e.message}")
    }
    tests := sh("cargo test --workspace", timeout=30m)
    match tests {
      Ok(done) => {
        $ echo tests took #{duration.to_str(done.duration)} >> #{run.scratch_dir}/timings.txt
      }
      Err(e) => fail("cargo test exited #{int.to_str(e.code)}: #{e.message}\n#{e.stderr}")
    }
    $ cd web && \
      pnpm install --frozen-lockfile && \
      pnpm build
    archive := "/home/you/builds/app #{run.id}"
    if Err(e) := exec(["cp", "target/release/app", archive], timeout=1m, capture=false) {
      fail("command failed: cp target/release/app #{archive} (#{e.message})")
    }
  }
}
```

## 4. A first agent

An agent is a coding agent you ask with a prompt, such as Claude Code, declared once with its settings and a deadline. This chapter gives the nightly build a `fixer` that repairs failing tests.

### 4.1 Making an agent

<!-- validate: decl -->
```afk
fixer :: agent(claude) {
  timeout         1h
  model           "sonnet"
  permission_mode Accept_Edits
  allow           "Bash", "Edit", "Read"
}
```

`name :: agent(claude) { … }` declares one, as a service is declared, and the kind comes from an import, `import "ai:claude"`. `codex` works the same way, `agent(codex)` from `ai:codex`. With `::` an agent is always this block, at the top level and in a proc's block alike; the call that makes one, `claude.agent(…)`, is for a local. Every setting is a line of the block, or a named argument of the call: `timeout` is the deadline of one call, an hour unless written, `model` and `permission_mode` are passed to claude, and `allow` names the built-in tools the agent has: a tool's name for all of it, or a rule such as `"Bash(cargo *)"` for the part it matches. A block writes a word bare, `Accept_Edits`, and a list as its items, as any setting does; a call writes `Accept_Edits` and `[ … ]`. Claude is still given its own spelling, `acceptEdits`. A setting the kind does not take is a load error.

Made with `:=` inside code instead, an agent is a local, made each time that code runs, so its settings can be values the run picked:

<!-- validate: decl -->
```afk
pick :: proc(model: str) -> str {
  writer := claude.agent(model=model)

  ok(ask writer("write one line about #{model}")) ?? fail("no line")
}
```

The agent runs the vendor's command-line tool, which has to be installed. `afk doctor` checks the host for everything a config needs:

```sh
afk doctor
```

```text
✓ claude  2.1.296 (Claude Code)

✓ ready — 1 of 1 checks passed
```

Full rules: [making an agent](reference.md#71-making-an-agent), [agent settings](reference.md#72-agent-settings), [`afk doctor`](../cli.md#afk-doctor-path--check-the-host).

### 4.2 Calling an agent

`ask fixer(prompt)` asks the agent with a prompt, runs it once, and returns a result, `Ok` of its reply or `Err` of why it failed. `ask` stands in front of every call to an agent or a session, so a call that runs an agent at a cost reads differently from a proc call; the call without it is a load error that writes it with `ask`:

<!-- validate: steps -->
```afk
match ask fixer("Make cargo test pass, then stop — テストを直して") {
  Ok(_) => {}
  Err(e) => fail("fixer: #{e.message}")
}
```

- **A call never fails the run by itself.** A failed or timed-out call is an `Err`: `match` it, as above, or drop it on purpose with `_ =`.
- **The agent works where the run is.** It starts in the current directory, the service's `work_dir`, with the same environment as the run's commands.
- **The prompt is the first argument**, a `str`. A call may pass `timeout`, `model` and `effort` for itself: `ask fixer(prompt, model="opus")`. The next call uses the agent's own again.

A longer prompt is a backtick string inside the parentheses. It spans lines, its indentation up to the closing backtick is stripped, and `#{…}` interpolates. The closing backtick stands alone on its line, so the `)` goes on the next:

<!-- validate: steps -->
```afk
tests := sh("cargo test --workspace", timeout=30m)
output := match tests {
  Ok(_) => return
  Err(e) => e.stdout
}
match ask fixer(`
  The workspace tests fail. Their output:

  #{output}

  Fix the code, not the tests, and run them again before you stop.
  `
) {
  Ok(_) => {}
  Err(e) => fail("fixer: #{e.message}")
}
```

Full rules: [calling an agent](reference.md#73-calling-an-agent), [strings](reference.md#18-strings).

### 4.3 Reading the reply

`Ok` binds the agent's final message, a `str`. `Err` binds a `claude.Error`, whose `message` says why the agent did not finish. What the agent has spent this run is read off it, `cost`, `turns` and `duration`:

<!-- validate: steps -->
```afk
match ask fixer("Summarise the last commit in one line.") {
  Ok(summary) => $ echo #{summary} >> #{run.scratch_dir}/summary.txt
  Err(e) => fail("fixer: #{e.message} after #{duration.to_str(fixer.duration)}")
}
$ echo #{int.to_str(fixer.turns)} turns, #{float.to_str(fixer.cost)} USD >> #{run.scratch_dir}/fixer.log
```

`ok(ask fixer("…")) ?? ""` takes the message with a fallback instead. The agent's fields sum every call to it in the run. Reading one the kind does not have, such as `cost` on a codex agent, is a load error. Each call starts a fresh conversation unless the agent sets `session`, which the reference covers.

A call can say what type its answer has, in brackets after the agent's name, as a list says its item's. An agent takes no reply type of its own: each call names the one it wants. afkd hands the agent's CLI a JSON schema of the type, and the `Ok` holds that type:

<!-- validate: decl -->
```afk
Bad_File :: struct { path: str, reason: str }

finder :: agent(claude) { model "sonnet" }

audit :: proc(run: afkd.Run) {
  match ask finder[list[Bad_File]]("Find every invalid file in the dir — 無効なファイル.") {
    Ok(files) => {
      for bad in files {
        $ echo #{bad.path}: #{bad.reason} >> #{run.scratch_dir}/bad-files.txt
      }
    }
    Err(e) => fail("finder: #{e.message}")
  }
}
```

A reply that is not JSON, or does not fit the type, is a failed call: an `Err` whose `message` says where it falls short, such as `the reply does not fit list[Bad_File]: value[1].reason is missing, not a string`.

A proc that takes an agent writes its type as a plain `claude.Agent`, with no reply type: one type stands for every agent of its kind, and each call in the proc names its own, as it does on `finder`. A session is the plain `claude.Session`, and a call's result `result[list[Bad_File], claude.Error]`:

<!-- validate: decl -->
```afk
Bad_File :: struct { path: str, reason: str }

finder :: agent(claude) { model "sonnet" }

count_bad :: proc(a: claude.Agent, dir: str) -> int {
  files := ok(ask a[list[Bad_File]]("Find every invalid file in #{dir} — 無効なファイル.")) ?? []
  len(files)
}

report :: proc(run: afkd.Run) {
  $ echo #{int.to_str(count_bad(finder, "src"))} invalid files >> #{run.scratch_dir}/bad-files.txt
}
```

Full rules: [results and spend](reference.md#74-results-and-spend), [sessions](reference.md#75-sessions).

### 4.4 The whole config

The nightly build from chapter 3, cut down to its tests. When they fail, `fixer` gets their output, and the run matches the result, logs what the agent cost, and runs the tests again, failing the run if they still fail.

```afk
import "ai:claude"
import "std:float"
import "std:int"
import "svc:daily"

REPO :: "/home/you/src/app"

fixer :: agent(claude) {
  timeout         1h
  model           "sonnet"
  permission_mode Accept_Edits
  allow           "Bash", "Edit", "Read"
}

nightly :: service(daily) {
  at "02:00"

  work_dir REPO

  // Run every slot on the host, with no jail.
  jail unconfined

  on_run proc(run) {
    tests := sh("cargo test --workspace", timeout=30m)
    output := match tests {
      Ok(_) => return
      Err(e) => e.stdout
    }
    match ask fixer(`
      The workspace tests fail. Their output:

      #{output}

      Fix the code, not the tests, and run them again before you stop.
      `
    ) {
      Ok(_) => {}
      Err(e) => fail("fixer: #{e.message}")
    }
    $ echo fixer took #{int.to_str(fixer.turns)} turns and cost #{float.to_str(fixer.cost)} USD >> #{run.scratch_dir}/fixer.log
    if Err(e) := sh("cargo test --workspace", timeout=30m, capture=false) {
      fail("command failed: cargo test --workspace (#{e.message})")
    }
  }
}
```

## 5. Procs

Chapter 4's nightly run does one thing twice: it runs the tests, then decides what their result means. A proc names a piece of code once, so a run, or several services, can call it. This chapter moves the nightly build's steps into procs.

### 5.1 Declaring a proc

<!-- validate: decl -->
```afk
run_tests :: proc(dir: str) -> bool {
  tests := sh("cargo test --workspace", cwd=dir, timeout=30m)
  match tests {
    Ok(_) => true
    Err(_) => false
  }
}

note :: proc(text: str) {
  $ echo #{text} >> $AFKD_SCRATCH_DIR/notes.txt
}

nightly :: service(daily) {
  at "02:00"

  on_run proc(_run) {
    if !run_tests("/home/you/src/app") {
      note("the tests fail — テストが失敗")
      fail("the tests fail")
    }
    note("the tests pass")
  }
}
```

- `name :: proc(parameters) -> T { … }` declares a proc at the top level of the file. Its name is `lower_snake`, as a service's is.
- `-> bool` is the type it returns, and the body's last expression, the `match`, is the value it gives back: `true` or `false`, from the arm that runs. `return value` gives one back early, from inside an `if` or a loop. A proc that returns nothing, such as `note`, leaves the arrow out.
- An `if` with an `else` gives a value the same way, the last line of the branch that runs: `word := if passed { "pass" } else { "fail" }`. Every branch gives one type, except that a branch of `nil` beside one of a type `X`, in either order, makes the value an `X?`: `card := if title != "" { Card{ title } } else { nil }` is a `Card?`, read with `card ?? fallback` or `if card != nil { … }`. Without the `else` it gives none, so using one as a value is a load error whose hint adds the `else`.
- A call is the name and its arguments. A call that returns a value goes wherever the value does, here a condition, and one that returns nothing is a statement of its own.
- A proc may call itself, directly or through other procs, up to 256 calls deep: a call past that fails the run.

A proc that declares `-> T` ends every path on its value, a `return` or a `fail(…)`. Say its `match` were `Ok(_) => return true` and `Err(_) => {}`, with nothing after it. The load refuses it:

```text
daemon.afk:9:1: error: proc "run_tests" can reach its end without returning bool
}
^
  hint: end the body on its value, or every path with return or fail(…)
```

A last line that gives nothing, such as a `$` line, is refused too: `proc "run_tests" returns bool, but its last line gives nothing`.

Full rules: [declaring a proc](reference.md#61-declaring-a-proc), [`return`](reference.md#48-return), [calling a proc](reference.md#63-calling-a-proc).

### 5.2 Parameters

Some tests fail now and then for reasons of their own. A proc that runs a command until it passes takes the command, a number of tries and a pause:

<!-- validate: decl -->
```afk
retry :: proc(cmd: str, tries := 3, ~pause := 30s) -> bool {
  for _ in 0..<tries {
    if afkd.is_stopping() {
      fail("stopped before #{cmd} passed")
    }
    r := sh(cmd, timeout=30m)
    match r {
      Ok(_) => return true
      Err(_) => {}
    }
    time.sleep(pause)
  }
  false
}

nightly :: service(daily) {
  at "02:00"

  work_dir "/home/you/src/app"

  on_run proc(_run) {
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
- A `~` before the name makes a parameter named-only: a call passes it as `pause=2m`, without the `~`, never by position.
- A default is fixed when the config loads: a literal, a constant, `env.get(…)`, a named proc, or a call of a top-level proc or of a std function that runs at load, never another call or a local.
- A parameter is a local of the proc's body, and it holds a copy of what it was given. To change it, copy it into a local, `mut t := tries`, and change that.
- A parameter declared `mut`, `mut xs: list[str]`, is the caller's variable instead: the caller passes it with `mut`, `push(mut problems, "x")`, and sees what the proc did to it once the call returns. A `mut` parameter is positional, with no `~` and no default.

`0..<tries` counts from `0` up to `tries`, not including it, and `time.sleep` waits, from `import "std:time"`.

`afkd.is_stopping()`, from `import "afkd"`, is `true` once `afk stop`, a restart or a quit drains the run. A stop lets the run finish and wakes `time.sleep` at once, so a loop that did not check would run its remaining tries back to back. `retry` checks before each try and ends the run with the reason.

A loop can also stop on the clock. This one calls the researcher with one row of a catalogue at a time, and stops after half an hour even if rows remain, or as soon as a stop drains the run, rather than calling the researcher on after `afk stop`:

<!-- validate: steps -->
```afk
start := time.now()
for _ in 0..<50 {
  if afkd.is_stopping() || start |> time.since > 30m {
    break
  }
  match ask researcher(
    "Research the next row of the catalogue — カタログ, or answer done when every row is done.",
  ) {
    Ok(said) => {
      if said == "klart" {
        break
      }
    }
    Err(e) => fail("researcher: #{e.message}")
  }
}
$ echo stopped after #{duration.to_str(time.since(start))}, started #{time.to_str(start)}
```

- `time.now()` reads the clock, and `time.since(start)` says how long ago that was, as a duration. Both come from `import "std:time"`.
- `time.to_str` writes a reading as the date and time in the daemon's zone: `2026-10-09T15:16:00+02:00`.

`continue` skips the rest of one iteration and goes on with the next. This loop passes over the rows already marked done, without an `if` around the rest of its body:

<!-- validate: steps -->
```afk
for row in ["pricing", "done: support", "日本 — market"] {
  if row |> str.starts_with("done:") {
    continue
  }
  $ echo researching #{row}
}
```

- `continue` and `break` each act on the innermost `for`, and neither leaves a `parallel` branch.

Full rules: [parameters](reference.md#62-parameters), [`for`](reference.md#46-for), [`time`](reference.md#148-time).

### 5.3 Returning several values

<!-- validate: decl -->
```afk
COMMANDS :: ["cargo clippy --workspace", "cargo test --workspace", "pnpm --dir web test"]

count_failures :: proc(cmds: list[str]) -> int, str {
  mut failed := 0
  mut first := ""
  for cmd in cmds {
    match sh(cmd, timeout=30m) {
      Ok(_) => {}
      Err(_) => {
        failed = failed + 1
        if first == "" {
          first = cmd
        }
      }
    }
  }
  return failed, first
}

nightly :: service(daily) {
  at "02:00"

  work_dir "/home/you/src/app"

  on_run proc(_run) {
    failed, first := count_failures(COMMANDS)
    if failed > 0 {
      fail("#{int.to_str(failed)} of #{int.to_str(len(COMMANDS))} checks fail, the first: #{first}")
    }
  }
}
```

- A name is immutable unless it is declared `mut`, so `mut failed := 0` can take the `failed = failed + 1` below, and a name that is not `mut` holds its value to the end of its block. `mut` covers the whole value: through a `mut` name its fields and items change too. A name changed without it is `` `failed` is not mut ``, hinted `declare it mut failed := …`, and a `mut` that nothing changes is a warning, `` `failed` is mut but never changed ``, from `afk lint`. In a destructuring it stands before each name it marks, `a, mut b := f()`, and in a `match` arm before the name it binds, `Ok(mut v) => …`.
- `-> int, str` declares two return values, written bare, and `return failed, first` gives both, in order. A proc that returns several values ends on `return`, its last line too. A proc type of several values, nested in another type, is named with an alias first, `Counts :: proc(cmds: list[str]) -> int, str`.
- The call stands on the right of a destructuring, one name per value. `_` drops a value you do not need, as in `failed, _ := count_failures(COMMANDS)`.
- A call that returns several values goes nowhere else: not in a condition, an argument or an interpolation.

**A value or an error.** A proc whose work can fail returns a result, written `result[T, E]`: `Ok(value)` when it worked, `Err(error)` when it did not. The caller reads it with `match`, one arm for each case, or drops the error where it shows with `ok(…) ??`, which gives the value or a fallback:

<!-- validate: decl -->
```afk
LANES :: { ops: 1, web: 2 }

lane_of :: proc(name: str) -> result[int, str] {
  lane := LANES[name] ?? 0
  if lane == 0 {
    return Err("no lane named #{name}")
  }
  Ok(lane)
}

route :: service(manual) {
  on_run proc(_run) {
    match lane_of("web") {
      Ok(lane) => $ echo routing to lane #{int.to_str(lane)}
      Err(e) => fail("routing: #{e}")
    }
    fallback := lane_of("ドキュメント") |> ok ?? 0
    $ echo docs go to lane #{int.to_str(fallback)}
  }
}
```

- `Ok` and `Err` take the result's other type from where they stand: `Ok(lane)` here is a `result[int, str]` because the proc returns one.
- `match` runs the arm of the case the result holds, with its value, or its error, under the arm's name. Each case needs an arm, or a last `_ =>` arm takes the rest; a case left out is a load error.
- `match` takes an enum value too, one arm per member, as `Low => …`. A member that carries values, declared `Failed(str, int)` and built `Failed("red", 101)`, is matched with a place for each value: `Failed(why, _) => fail(why)`.
- A `match` is a value too, the value of the arm that runs: `lane := match lane_of("web") { Ok(n) => n; Err(_) => 0 }`. Every arm gives one type, but arms of `nil` beside arms of a type `X` give an `X?`, and an arm that ends in `fail(…)` or `return` fits beside any.
- A place may be a literal as well as a name: `Ok([]) => return 0, []` takes only an empty list, and the `Ok(w) => w` arm below it takes every other one. A literal arm covers nothing by itself, so each case still needs an arm without literals, or `_`.
- An arm may take a guard, `if <condition>` after its pattern: `Ok(c) if len(c) > 3 => "many"` runs only for a result that worked with more than three items, and any other value goes on to the next arm, such as `_ => nil`. The guard sees the names the pattern binds, runs only once the pattern took the value, and covers nothing, as a literal arm does.
- `ok` is a prelude function: `ok(r)` gives the `Ok` value, or `nil` on `Err`, so `ok(r) ??` gives the value or the fallback. `??` takes a `T?` alone: a result on its left is a load error, because an error says what went wrong and a fallback over it would hide it.

Full rules: [`return`](reference.md#48-return), [calls](reference.md#37-calls), [results](reference.md#213-results), [`match`](reference.md#414-match).

### 5.4 A proc and its run

<!-- validate: decl -->
```afk
REPO :: "/home/you/src/app"

run_tests :: proc(run: afkd.Run) -> bool {
  tests := sh("cargo test --workspace", timeout=30m)
  match tests {
    Ok(_) => true
    Err(e) => match fs.write_file("#{run.scratch_dir}/tests.log", "#{e.stdout}#{e.stderr}") {
      Ok() => false
      Err(err) => fail("cannot keep the test output: #{err.message}")
    }
  }
}

nightly :: service(daily) {
  at "02:00"

  work_dir REPO

  on_run proc(run) {
    if !run_tests(run) {
      fail("the tests fail; their output is in tests.log")
    }
  }
}
```

- **A proc runs where its caller is.** `run_tests` names no directory, yet its tests run in `REPO`, the calling service's `work_dir`. The service's environment, and every scope the call stands in (chapters 7 and 8), hold for the proc's commands and agent calls too.
- **A proc has no run of its own.** One that needs the run's data takes it as a parameter, `run: afkd.Run`, and the slot passes its own.
- **A proc's failure is its caller's.** A proc whose body fails, as at its `fail(…)`, fails its caller, which cannot catch it, and so the run. Chapter 10 covers what fails a run.

`fs.write_file(path, text)` writes a file, here the test output into the run's directory, from `import "std:fs"`. It returns a result, `Ok()` or `Err` of an error that says why it could not write, which chapter 10 covers too.

A slot can name a proc of its type in place of `proc(…) { … }`. With `check :: proc(run: afkd.Run) { … }` holding `nightly`'s steps, `on_run check` runs them as `nightly`'s own code, in its `work_dir`, and a second service can name the same proc.

A named proc is also a value, which can be passed to another proc or kept in a struct's field. It is called as the proc is: after `f := retry`, `f("cargo test", 5, pause=2m)` works and so does `f("cargo test")`. Its type writes each default as `= _`, `proc(cmd: str, tries: int = _, ~pause: duration = _) -> bool`. The reference covers procs as values.

A type that long is written once with an alias, a name cased as a type and a type after `::`: with `Step :: proc(cmd: str, tries: int = _, ~pause: duration = _) -> bool`, a parameter `step: Step` takes `retry`, since an alias is the type it names, not a new one. `Paths :: list[str]` works the same way.

Full rules: [context and tracing](reference.md#65-context-and-tracing), [`fs`](reference.md#143-fs), [slots](reference.md#103-slots), [procs as values](reference.md#64-procs-as-values), [aliases](reference.md#214-aliases).

### 5.5 Setting some parameters: `fn.partial`

<!-- validate: decl -->
```afk
REPO :: "/home/you/src/app"

check :: proc(run: afkd.Run, name: str, args: list[str]) -> bool {
  match exec(["cargo"] |> list.concat(args), timeout=30m) {
    Ok(_) => true
    Err(r) => match fs.write_file("#{run.scratch_dir}/#{name}.log", "#{r.stdout}#{r.stderr}") {
      Ok() => false
      Err(err) => fail("cannot keep the #{name} output: #{err.message}")
    }
  }
}

twice :: proc(step: proc(name: str, args: list[str]) -> bool, name: str, args: list[str]) -> bool {
  step(name, args) || step(name, args)
}

nightly :: service(daily) {
  at "02:00"

  work_dir REPO

  on_run proc(run) {
    step := fn.partial(check, run=run)
    if !twice(step, "tests", ["test", "--workspace"]) {
      fail("the tests failed twice; their output is in tests.log")
    }
  }
}
```

- **`fn.partial` sets some of a proc's parameters.** It is `std:fn`'s, so a file that calls it writes `import "std:fn"`. `fn.partial(check, run=run)` is `check` with its `run` set: a `proc(name: str, args: list[str]) -> bool`, which `twice` calls as it calls any proc value of that type, and never sees the run.
- **Each parameter it sets is named.** It is written `run=run`, as a named argument is. The parameters left are the value's, in order.
- **The values are copies.** `fn.partial` evaluates them when it runs, so a local changed after it does not change what the bound proc gets.

A test that needs a local is shorter written where it is passed. A proc with no name, `proc(…) { … }`, is a value made when the code runs, and it copies in the locals it reads, as `fn.partial` copies what it sets:

<!-- validate: decl -->
```afk
import "std:list"
import "std:str"

branches_for :: proc(names: list[str], prefix: str) -> list[str] {
  names |> list.filter(proc(n) { n |> str.starts_with(prefix) })
}
```

- **It reads the types from the call.** `list.filter` passes each name as a `str` and wants a `bool` back, so `proc(n) { … }` writes neither. After `:=`, where nothing says so, the types are written: `keep := proc(n: str) -> bool { … }`.
- **It sees what the local was.** `prefix` is copied when the proc is made, so a later change to it is not seen, and the proc cannot assign to it: copy it into a local of its own first.
- **`::` is for a proc that needs no local.** `name :: proc(…) { … }` is bound at load and reads none, which is also what `afk lint` asks of a `name := proc(…) { … }` that reads none.

Full rules: [`fn.partial`](reference.md#66-fnpartial), [procs as values](reference.md#64-procs-as-values).

### 5.6 Procs as an agent's tools

<!-- validate: decl -->
```afk
REPO :: "/home/you/src/app"

Check :: struct { name: str, ok: bool, log: str }

/// Runs one cargo command and says whether it passed, with its output.
///
/// Parameters:
///   name : The cargo command, such as test or clippy.
///
/// Returns whether it passed, and what it printed.
run_check :: proc(name: str) -> Check {
  match exec(["cargo", name], timeout=30m) {
    Ok(r) => Check{ name, ok: true, log: "#{r.stdout}#{r.stderr}" }
    Err(e) => Check{ name, ok: false, log: "#{e.stdout}#{e.stderr}" }
  }
}

fixer :: agent(claude) {
  timeout 1h
  model   "sonnet"
  allow   "Edit", "Read"
  tools   run_check
}

repair :: service(manual) {
  work_dir REPO

  // Run every slot on the host, with no jail.
  jail unconfined

  on_run proc(_run) {
    match ask fixer("Make cargo test and cargo clippy pass. Run each check with run_check.") {
      Ok(_) => {}
      Err(e) => fail("fixer: #{e.message}")
    }
  }
}
```

- **`tools` hands the agent procs.** `fixer` may call `run_check` whenever it likes, with the arguments it picks, and reads what it returns. The agent decides, and your own code does the work: `fixer` has no `Bash`, yet it runs the checks.
- **A tool says what it takes and gives.** The `///` lines above the proc are the tool's description: a summary, then a `Parameters:` block with an item `name : text` for each parameter, then a last paragraph that starts with `Returns` and says what the proc gives back. The agent reads them, so a proc in `tools` must have all three, and its parameters and return must be JSON data: strings, numbers, booleans, enums, structs, and lists, maps or optionals of them.
- **A tool call runs as your code.** `run_check` runs in `repair`'s `work_dir`, with its environment and jail, as if `on_run` had called it. A call that fails hands the agent its message, and the agent goes on.
- **An `fn.partial` hides a parameter.** `tools=[ fn.partial(comment, card=card) ]` hands the agent a tool of `comment`'s other parameters, and the card it comments on is yours to set. Kept in a local, a parameter or a field first, it is the same tool: `note := fn.partial(comment, card=card)` and `tools=[ note ]` hand the agent what `tools=[ fn.partial(comment, card=card) ]` does, and so does a whole list, `tools=project.tools`.
- **`tools` takes any list of procs.** A list written in place, a local, a parameter, a field or a call's result: each proc in it is a tool of its own name, description and parameters. A proc that is no tool, one with no description, fails the call and tells you which.

A project's own tools can be passed from its config, in a struct, so each project names its own:

<!-- validate: decl -->
```afk
Build_Run :: struct { target: str, ok: bool }

Project :: struct { name: str, tools: list[proc(worktree_dir: str) -> Build_Run] }

/// Builds the project in a worktree.
///
/// Parameters:
///   worktree_dir : The worktree to build in.
///
/// Returns how the build went.
build :: proc(worktree_dir: str) -> Build_Run {
  Build_Run{ target: worktree_dir, ok: true }
}

DEMO :: Project {
  name  "demo — デモ"
  tools build
}

implement :: proc(chat: claude.Session, p: str, project: Project) {
  match ask chat(p, tools=project.tools) {
    Ok(_) => {}
    Err(e) => fail("no change: #{e.message}")
  }
}
```

afkd serves the tools from the process that runs the agent, the daemon or a script, for as long as the call lasts, so two agents never reach each other's.

Full rules: [procs as tools](reference.md#76-procs-as-tools), [a proc's description](reference.md#12-comments).

### 5.7 One proc over any type

<!-- validate: decl -->
```afk
Row :: struct { name: str, seats: int }

first[T] :: proc(xs: list[T]) -> T? {
  for x in xs {
    return x
  }
  nil
}

none[T] :: proc() -> T? {
  nil
}

report :: service(manual) {
  on_run proc(_run) {
    names := ["夜間", "Zoë"]
    rows := [Row{ name: "日本 ✓", seats: 3 }]
    name := first(names) ?? "-"
    row := first(rows) ?? Row{ name: "nobody", seats: 0 }
    n := first[int]([7, 8]) ?? 0
    owner: str = none() ?? "nobody"
    $ echo "#{name} #{row.name} #{int.to_str(n)} #{owner}"
  }
}
```

- **`first[T]` takes a type parameter.** The `[T]` after the name says `first` works over a list of any type: `T` is whatever type its call gives it, a `str` for `names` and a `Row` for `rows`. A proc takes several the same way, `pair[A, B] :: proc(…)`.
- **A call reads `T` where it can.** `first(names)` reads it off its argument. A call may write it in brackets too, `first[int](…)`, and must where nothing gives it: `none()` takes no argument, so it reads `T` from the type its value is expected to have: `owner: str = none() ?? "nobody"` reads it from `owner`'s type, and so would `owner: str? = none()`, an argument or a `return`. `x := none() ?? "-"` expects nothing, so it is an error whose hint writes the brackets.
- **A `T` is any type, so the body treats it as one.** `first` passes, stores and returns a `T`, and may put one in a list or a map, but `x + 1`, `x.name` or `"#{x}"` would not load: not every type has them.
- **It is a value where a proc type says its types.** `list.map(names, wrap)` passes a `wrap[T] :: proc(x: T) -> list[T]` that reads `T` off `names`.
- **It decodes as the type its call gives.** A proc with type parameters is built once for each type its calls give it, so `parse[T] :: proc(text: str) -> result[T, json.Error]` may call `json.decode[T](text)`, and `nums: list[int] = ok(parse(raw)) ?? [ ]` decodes a `list[int]`.

Full rules: [type parameters](reference.md#67-type-parameters).

### 5.8 The whole config

Chapter 4's config with its steps in procs. A second service, `verify`, runs the same tests when you ask, and both services call `run_tests`.

```afk
import "afkd"
import "ai:claude"
import "std:fs"
import "svc:daily"
import "svc:manual"

REPO :: "/home/you/src/app"

fixer :: agent(claude) {
  timeout         1h
  model           "sonnet"
  permission_mode Accept_Edits
  allow           "Bash", "Edit", "Read"
}

run_tests :: proc(run: afkd.Run) -> bool {
  tests := sh("cargo test --workspace", timeout=30m)
  match tests {
    Ok(_) => true
    Err(e) => match fs.write_file("#{run.scratch_dir}/tests.log", "#{e.stdout}#{e.stderr}") {
      Ok() => false
      Err(err) => fail("cannot keep the test output: #{err.message}")
    }
  }
}

ask_fixer :: proc(run: afkd.Run) {
  match ask fixer(`
    The workspace tests fail. Their output is in #{run.scratch_dir}/tests.log.

    Fix the code, not the tests, and run them again before you stop.
    `
  ) {
    Ok(_) => {}
    Err(e) => fail("fixer: #{e.message}")
  }
}

nightly :: service(daily) {
  at "02:00"

  work_dir REPO

  // Run every slot on the host, with no jail.
  jail unconfined

  on_run proc(run) {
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

  on_run proc(run) {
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
```afk
Check :: struct {
  name: str,
  cmd: str,
  timeout: duration,
}
```

`Name :: struct { field: type, … }` declares a record type. Its name is cased as a type, a capital first and a small letter in it, as `Deploy_Target` is, and its fields are `lower_snake`. A field list over several lines ends each field in a comma, the last one included.

Full rules: [structs](reference.md#25-structs), [naming conventions](reference.md#15-naming-conventions).

### 6.2 Building and reading one

A constant of a struct is written as a settings body, with the struct's fields as its keys, as a service's settings are. `afk lint` asks for the body wherever a top-level constant is only a literal, `Team{ key: "DEV", … }`, and `afk fmt` writes it:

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

- It is the same constant the literal `Team{ key: "DEV", labels: [ "基盤" ], on_done: … }` makes, and `DEV_TEAM` is read, passed and compared as that struct is. Its name is `UPPER_SNAKE`, as any constant's.
- `tier` and `note` are left out, so they hold `2` and `nil`. A field with no default that is not `T?`, `key` and `on_done` here included, must be written, or the body is `missing required setting`.
- `labels "基盤"` is a list of one, and an enum's member is written bare, `stage Canary`.
- A proc field is written in place, `on_done proc() { … }`, and runs as the proc `DEV_TEAM::on_done`. A call through a `Team`, `team.on_done()`, may reach it, as it may any proc of that type.
- The header may name the struct through an alias that gives its types, `IntBox :: Box[int]` and then `BOXED :: IntBox { value 7 }`. A struct that takes type parameters is written as a literal with its types, `Box[int]{ value: 7 }`, which a body cannot give, and so is a plugin's struct.

The nightly build's `TESTS` is such a constant, and the procs around it read it, copy it and build another struct in code:

<!-- validate: decl -->
```afk
Check :: struct {
  name: str,
  cmd: str,
  timeout: duration,
}

TESTS :: Check {
  name    "tests"
  cmd     "cargo test --workspace"
  timeout 30m
}

run_check :: proc(check: Check) -> bool {
  r := sh(check.cmd, timeout=check.timeout)
  match r {
    Ok(_) => true
    Err(_) => false
  }
}

with_more_time :: proc(check: Check, extra: duration) -> Check {
  mut longer := check
  longer.timeout = check.timeout + extra
  longer
}

quick :: proc(name: str, cmd: str) -> Check {
  Check{ name, cmd, timeout: 5m }
}

nightly :: service(daily) {
  at "02:00"

  work_dir "/home/you/src/app"

  on_run proc(_run) {
    if !run_check(TESTS) && !run_check(with_more_time(TESTS, 15m)) {
      fail("#{TESTS.name} fails, with #{duration.to_str(TESTS.timeout)} and with 15m more")
    }
  }
}
```

- `Check{ field: value, … }` builds one in code, as `quick` does. A field with no default and not written `T?` must be set; a field with a default, `retries := 3`, or a `T?` field may be left out, and then holds its default or `nil`.
- `Check{ name, cmd, timeout: 5m }` fills `name` and `cmd` from the parameters of those names: a field alone is `name: name`, and `afk fmt` writes it so.
- `check.cmd` reads a field.
- A struct is a type like any other: a parameter, a return value, a list item.
- A struct can take type parameters, as a proc can: `Box[T] :: struct { value: T, seen: list[T] }` holds any type, written `Box[int]` where a type is, and `Box{ value: 3, seen: [ ] }` reads its `T` from `value`.
- An alias can take them too: `Slot[T] :: Box[T]` is written `Slot[int]`, which is `Box[int]`, while `Ints :: Box[int]` names one whole type and is written `Ints`.
- Assigning a struct copies it. `with_more_time` changes its own copy, `longer`, and `TESTS` stays as it was. A constant never changes at all.

On a busy night the tests may need longer, so `nightly` gives them a second try with 15 more minutes. `&&` runs that try only if the first one failed.

Full rules: [structs](reference.md#25-structs), [settings bodies](reference.md#53-settings-bodies), [value semantics](reference.md#212-value-semantics).

### 6.3 Optional fields

Only the tests come with advice for the fixer. A field that may hold nothing has an optional type, such as `str?`, and holds `nil` when it is empty:

<!-- validate: decl -->
```afk
Check :: struct {
  name: str,
  cmd: str,
  timeout: duration,
  hint: str?,
}

LINT :: Check {
  name    "lint"
  cmd     "cargo clippy --workspace -- -D warnings"
  timeout 20m
  hint    nil
}

advice :: proc(check: Check) -> str {
  hint := check.hint
  if hint == nil {
    return "No advice for #{check.name}."
  }
  "#{check.name}: #{hint}"
}
```

- A `T?` field may be left out of a body or a literal, and is then `nil`. `LINT` writes `hint nil` to show it has none, which loads the same.
- A `str?` is not a `str`. Interpolating it, or passing it where a `str` goes, is a load error until it is checked. After `if hint == nil { return … }`, and inside `if hint != nil { … }`, `hint` is a plain `str`.
- Only a local or a parameter is narrowed by the check, not a field, so `advice` copies `check.hint` into a local first.
- `??` gives a fallback instead: `check.hint ?? ""` is the hint, or an empty string when there is none.

Full rules: [optional types and nil](reference.md#26-optional-types-and-nil), [fallback](reference.md#35-fallback).

### 6.4 A list of structs

<!-- validate: decl -->
```afk
Check :: struct {
  name: str,
  cmd: str,
  timeout: duration,
  hint: str?,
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
  mut failed := 0
  for check in CHECKS {
    match sh(check.cmd, timeout=check.timeout) {
      Ok(_) => {}
      Err(_) => failed = failed + 1
    }
  }
  failed
}
```

- `CHECKS` is a `list[Check]`, and `for check in CHECKS` walks it in order.
- `afk fmt` keeps a literal on one line while it fits, and writes one field per line when it does not, as for the tests.
- A struct is a value, with fields that may have defaults. A constant of one may also be written as a settings body, with code of its own in proc fields, as section 13.5 shows.

Full rules: [structs](reference.md#25-structs), [lists and maps](reference.md#23-lists-and-maps), [`for`](reference.md#46-for), [settings bodies](reference.md#53-settings-bodies).

### 6.5 The whole config

`run_check` runs one check and keeps its output in the run's directory. `fix` hands a failing check to the fixer with its hint, and both services walk `CHECKS`. `nightly` checks `afkd.is_stopping()` before it hands a check to the fixer, as section 5.2's loops check before each try, so a stop does not wait for a fixer per failing check.

```afk
import "afkd"
import "ai:claude"
import "std:fs"
import "svc:daily"
import "svc:manual"

REPO :: "/home/you/src/app"

Check :: struct {
  name: str,
  cmd: str,
  timeout: duration,
  hint: str?,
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
  permission_mode Accept_Edits
  allow           "Bash", "Edit", "Read"
}

run_check :: proc(check: Check, run: afkd.Run) -> bool {
  match sh(check.cmd, timeout=check.timeout) {
    Ok(_) => true
    Err(r) => match fs.write_file(
      "#{run.scratch_dir}/#{check.name}.log",
      "#{r.stdout}#{r.stderr}",
    ) {
      Ok() => false
      Err(err) => fail("cannot keep the #{check.name} output: #{err.message}")
    }
  }
}

fix :: proc(check: Check, run: afkd.Run) {
  match ask fixer(`
    The #{check.name} check fails. Its output is in #{run.scratch_dir}/#{check.name}.log.

    #{check.hint ?? ""}
    `
  ) {
    Ok(_) => {}
    Err(e) => fail("fixer: #{e.message}")
  }
}

nightly :: service(daily) {
  at "02:00"

  work_dir REPO

  // Run every slot on the host, with no jail.
  jail unconfined

  on_run proc(run) {
    for check in CHECKS {
      if !run_check(check, run) {
        if afkd.is_stopping() {
          fail("stopped before fixing #{check.name}")
        }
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

  on_run proc(run) {
    for check in CHECKS {
      if !run_check(check, run) {
        fail("#{check.name} fails")
      }
    }
  }
}
```

## 7. Jails

The checks run code from the repository: its build scripts, its tests and the packages it pulls in. A jail confines what that code can reach, and the operating system enforces it: on Linux, a confined command runs under Bubblewrap.

### 7.1 Declaring a jail

<!-- validate: decl -->
```afk
REPO :: "/home/you/src/app"

build_jail :: jail {
  network    []
  read_write REPO, "/home/you/.cargo"
  read_only  "/usr/", "/etc/", "/home/you/.rustup"
  env        "HOME", "PATH"
}
```

- `network` lists the `name:port` entries a confined command may reach, such as `"github.com:443"` or `"localhost:5432"`, and it reaches nothing else. `[]` reaches nothing at all. Names go through a proxy afkd starts, so a command that reads `HTTPS_PROXY`, as `git`, `cargo`, `curl` and the agents' tools do, reaches a listed name.
- `read_write` and `read_only` list what a confined command can see, each an absolute path. Here that is the repository and cargo's cache, read-write, and the system and the Rust toolchain, read-only.
- `env` names the daemon's environment variables a confined command gets, and it gets no others. `cargo` is found through `PATH` and finds its cache and toolchain through `HOME`, so `build_jail` passes those two. The service's own `env` setting and afkd's variables, such as `AFKD_SCRATCH_DIR`, reach it whatever the list names.
- The run's directory, `run.scratch_dir`, is always bound read-write, so it is never listed.
- A jail's name is `lower_snake`.

Full rules: [declaring a jail](reference.md#81-declaring-a-jail).

### 7.2 What it protects

Inside `build_jail`, a command lists the SSH keys and another fetches a page. After the block, the same `ls` runs unconfined:

<!-- validate: steps -->
```afk
jailed build_jail {
  listed := $ ls /home/you/.ssh
  page := $ curl -sS https://example.com
  match listed {
    Ok(_) => fail("the keys were readable")
    Err(e) => $ echo ls exit #{int.to_str(e.code)}
  }
  match page {
    Ok(_) => fail("the page was reachable")
    Err(e) => $ echo curl exit #{int.to_str(e.code)}
  }
}
$ ls /home/you/.ssh
```

The run's log, from a `manual` service named `peek` whose `work_dir` is `REPO`:

```text
261017 10:14:08.806 [peek] on_run
261017 10:14:08.806 [peek]   $ ls /home/you/.ssh
261017 10:14:08.815 [peek] [ls:err] ls: cannot access '/home/you/.ssh': No such file or directory
261017 10:14:08.816 [peek]     ✗ ls /home/you/.ssh failed: exit status 2
261017 10:14:08.816 [peek]   $ curl -sS https://example.com
261017 10:14:08.829 [peek] [curl:err] curl: (6) Could not resolve host: example.com
261017 10:14:08.830 [peek]     ✗ curl -sS https://example.com failed: exit status 6
261017 10:14:08.831 [peek]   $ echo ls exit '2'
261017 10:14:08.833 [peek] [echo] ls exit 2
261017 10:14:08.834 [peek]   $ echo curl exit '6'
261017 10:14:08.836 [peek] [echo] curl exit 6
261017 10:14:08.837 [peek]   $ ls /home/you/.ssh
261017 10:14:08.838 [peek] [ls] id_ed25519.pub
```

- **Files.** A path outside the binds is not there at all, not merely read-only, so `ls` finds no `.ssh`. Nothing a confined command writes outside the binds reaches the host.
- **The network.** Under `network []` nothing is reachable, not even a name server, so `curl` cannot resolve the host.
- **Processes.** Each confined command runs in a process namespace of its own, so nothing it starts outlives it.
- **The environment.** A confined command gets only the `HOME` and `PATH` `build_jail` passes of the daemon's variables, so a token in the daemon's environment, such as `GH_TOKEN`, never reaches the repository's build scripts.

The `jailed` block has no line of its own: its commands sit at the depth of the block around it. A command whose result is kept in a local has its failure told under it, with a `✗` line, and the failure does not fail the run, which is why the `echo` runs.

Full rules: [declaring a jail](reference.md#81-declaring-a-jail), [applying a jail](reference.md#82-applying-a-jail).

### 7.3 Confining a service

The `jail` setting confines every slot of a service, with all its commands and agent calls. `verify` runs the checks and nothing else, so it takes the setting:

<!-- validate: decl -->
```afk
REPO :: "/home/you/src/app"

build_jail :: jail {
  network    []
  read_write REPO, "/home/you/.cargo"
  read_only  "/usr/", "/etc/", "/home/you/.rustup"
  env        "HOME", "PATH"
}

verify :: service(manual) {
  work_dir REPO
  jail     build_jail

  on_run proc(_run) {
    $ cargo clippy --workspace -- -D warnings
    $ cargo test --workspace
  }
}
```

- `work_dir` belongs at or under a path the jail binds, or its commands would start in a directory that shows them only the paths the jail grants under it, and refuses their writes. `afk lint` reports it when it is not.
- Wrapping every slot of a service in the same `jailed` block is a load error: the setting says it once.

Full rules: [applying a jail](reference.md#82-applying-a-jail), [service settings](reference.md#102-service-settings).

### 7.4 Confining a block

`jailed name { … }` confines one block, and is the one way to confine a block. `nightly` needs it that way: `git pull` and the fixer need the network, and only the checks run the repository's code.

<!-- validate: steps -->
```afk
$ git pull --ff-only
jailed build_jail {
  r := sh("cargo test --workspace", timeout=30m)
  match r {
    Ok(_) => {}
    Err(_) => $ touch #{run.scratch_dir}/tests.failed
  }
}
if fs.is_file("#{run.scratch_dir}/tests.failed") {
  match ask fixer("The workspace tests fail. Fix the code, not the tests.") {
    Ok(_) => {}
    Err(e) => fail("fixer: #{e.message}")
  }
}
```

- **Everything called inside the block is confined:** its commands, the procs it calls and the agents it calls. An agent's command-line tool reaches its vendor over the network, which `network []` takes away, so the call to `fixer` stays outside. That is also why `nightly` sets `jail unconfined`, which runs on the host, and confines only the checks.
- **A file carries the outcome out.** The run's directory is bound in every jail, so a command inside can leave a file there, and `fs.is_file` reads it after the block.
- **Or the block's value does.** Where a value stands, a `jailed` block is the value of its last line: `report := jailed build_jail { … }` holds what the block ended on, with the jail left behind. The block reads the locals around it as copies taken when it starts, so it changes none of them: the new value of one comes back as the block's value.
- **Nothing leaves it early.** `return`, `break` and `continue` stay inside the block, which ends at its last line.
- **The name is a declared jail.** `jailed build_jail`, or `jailed ops.build_jail` for a package's: not a local and not a parameter.
- **Nesting tightens.** An inner `jailed` block meets the outer one: only what both network lists name, only the paths both bind, and only the variables both `env` lists name. It never widens it.

Full rules: [applying a jail](reference.md#82-applying-a-jail).

### 7.5 The whole config

`git pull` runs first, unconfined. The checks run inside `build_jail`, and each failure leaves a `.failed` file. Then, outside the jail, the fixer gets each check that failed. `verify` takes the setting.

```afk
import "afkd"
import "ai:claude"
import "std:fs"
import "svc:daily"
import "svc:manual"

REPO :: "/home/you/src/app"

Check :: struct {
  name: str,
  cmd: str,
  timeout: duration,
  hint: str?,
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

build_jail :: jail {
  network    []
  read_write REPO, "/home/you/.cargo"
  read_only  "/usr/", "/etc/", "/home/you/.rustup"
  env        "HOME", "PATH"
}

fixer :: agent(claude) {
  timeout         1h
  model           "sonnet"
  permission_mode Accept_Edits
  allow           "Bash", "Edit", "Read"
}

run_check :: proc(check: Check, run: afkd.Run) -> bool {
  match sh(check.cmd, timeout=check.timeout) {
    Ok(_) => true
    Err(r) => match fs.write_file(
      "#{run.scratch_dir}/#{check.name}.log",
      "#{r.stdout}#{r.stderr}",
    ) {
      Ok() => false
      Err(err) => fail("cannot keep the #{check.name} output: #{err.message}")
    }
  }
}

fix :: proc(check: Check, run: afkd.Run) {
  match ask fixer(`
    The #{check.name} check fails. Its output is in #{run.scratch_dir}/#{check.name}.log.

    #{check.hint ?? ""}
    `
  ) {
    Ok(_) => {}
    Err(e) => fail("fixer: #{e.message}")
  }
}

nightly :: service(daily) {
  at "02:00"

  work_dir REPO

  // Run every slot on the host, with no jail.
  jail unconfined

  on_run proc(run) {
    $ git pull --ff-only
    jailed build_jail {
      for check in CHECKS {
        if !run_check(check, run) {
          $ touch #{run.scratch_dir}/#{check.name}.failed
        }
      }
    }
    for check in CHECKS {
      if fs.is_file("#{run.scratch_dir}/#{check.name}.failed") {
        if afkd.is_stopping() {
          fail("stopped before fixing #{check.name}")
        }
        fix(check, run)
      }
    }
  }
}

verify :: service(manual) {
  work_dir REPO
  jail     build_jail

  on_run proc(run) {
    for check in CHECKS {
      if !run_check(check, run) {
        fail("#{check.name} fails")
      }
    }
  }
}
```

## 8. Scopes with `with`

`with` runs a block inside a scope: the scope's setup runs before the block, and its teardown after it, always. Chapter 7's `jailed` is a block of its own kind, with its own keyword. This chapter adds two scopes the language has built in, a throwaway git worktree and environment variables, so that the fixer works on a copy of the checkout, and shows how to write one of your own. The last built-in, `queue(…)`, runs a block on one place of a lane, and comes with lanes in [11.4](#114-sharing-between-packages).

### 8.1 A throwaway worktree: `git.worktree`

<!-- validate: steps -->
```afk
with git.worktree("HEAD") {
  match ask fixer(
    "The workspace tests fail. Fix the code, not the tests, and commit your fix.",
  ) {
    Ok(_) => {}
    Err(e) => fail("fixer: #{e.message}")
  }
  ref := "HEAD:refs/heads/fix/#{run.id}"
  $ git push origin #{ref}
}
```

- `git.worktree(rev)` checks `rev` out into a new worktree of the current directory's repository, under its `.afkd/worktrees/`, on a branch of its own. It moves the current directory there for the block, so the block's commands and agents start in the worktree. It comes from `import "std:git"`.
- The fixer edits a copy, and the checkout stays as it was. Its work leaves as a branch pushed to `origin`.
- At teardown the worktree is removed and its branch deleted, however the block ended. The pushed branch stays on `origin`. Teardowns of one repository take turns, and a git lock held elsewhere is waited out a few times. If git still refuses, the worktree's line in the run's log reads `✗ git.worktree failed: git.worktree teardown: could not remove <dir>: <git's words>` (or `could not delete branch <branch>: …`), the run's outcome is unchanged, and the copy stays where it is.
- A `with` is a value too, its block's last line, given once the teardown has run: `version := with git.worktree("origin/main") { ok(fs.read_file("VERSION")) ?? "" }` reads the file in the worktree and keeps the text after it is gone.

`repo=` names another checkout. Here the run cuts a worktree of the plugins' repository inside its own, so the build and the bump each work on a copy:

<!-- validate: steps -->
```afk
with git.worktree("HEAD") {
  $ cargo build --release
  with git.worktree("origin/main", repo="/srv/afkd-plugins") {
    $ ./bump-afkd.sh
    $ git commit --all --message "chore: build against this afkd"
    $ git push origin HEAD:refs/heads/main
  }
}
```

- `with git.worktree(rev, repo=dir)` cuts the worktree from the repository at `dir`, under that repository's `.afkd/worktrees/`, and leaves the current directory's repository as it is. At teardown it is removed from there. So it can stand inside a worktree of the run's own, as above: each is cut and removed in its own repository.
- Every other `git` call but `git.clone` takes `repo` too, as in `git.is_clean(repo="/srv/afkd-plugins")`. A relative path starts at the current directory, and one that is no checkout gives git's own error.

A `with git.worktree` of the same repository inside another, whether it leaves `repo` out or names the repository or the outer worktree, fails the run at the inner `with`, and its block does not run. The outer worktree keeps its files, and its teardown removes it as usual. Each branch of a `parallel` (chapter 9) can cut one of its own.

Full rules: [`with`](reference.md#412-with), [`git`](reference.md#144-git).

### 8.2 Environment variables: `env.vars`

<!-- validate: steps -->
```afk
$ cargo build --workspace
with env.vars({ CARGO_TERM_COLOR: "never", RUST_BACKTRACE: "1" }) {
  $ cargo test --workspace
}
```

- `env.vars(vars)` overlays `vars` on the environment of the block's commands and agents, which read them as `$NAME`. Leaving the block removes them. It comes from `import "std:env"`.
- Here the test output stays free of colour codes, and a panic prints its backtrace.
- A service's `env` setting sets variables for every slot. Wrapping every slot in the same `with env.vars(…)` is a load error, as for a jail.
- `env.get(name)` reads the daemon's own environment only, never an overlay.
- A variable set only inside a `jailed` block reaches a plugin the daemon starts for the block only where the jail's `env` lists it. Set it around the block to reach the plugin ([applying a jail](reference.md#82-applying-a-jail)).

Full rules: [`env`](reference.md#145-env), [the child environment](reference.md#174-the-child-environment).

### 8.3 Nesting, and when teardown runs

<!-- validate: steps -->
```afk
with git.worktree("HEAD") {
  match ask fixer(
    "The workspace tests fail. Fix the code, not the tests, and commit your fix.",
  ) {
    Ok(_) => {}
    Err(e) => fail("fixer: #{e.message}")
  }
  with env.vars({ CARGO_TARGET_DIR: "/home/you/src/app/target" }) {
    jailed build_jail {
      $ cargo test --workspace
    }
  }
  ref := "HEAD:refs/heads/fix/#{run.id}"
  $ git push origin #{ref}
}
```

- Scopes nest, and an inner one sees the outer ones: the tests run in the worktree, with the overlay, inside the jail.
- `CARGO_TARGET_DIR` points the worktree's build at the checkout's `target`, so it reuses what the checkout has built. That path is under `REPO`, which `build_jail` binds read-write.
- Teardown runs when its block ends, whatever ended it: success, `return`, `fail(…)`, a timeout or a stop. Nested scopes tear down innermost first. If the tests still fail, the run fails at that line, and the worktree is removed all the same.

Full rules: [`with`](reference.md#412-with), [stops, timeouts and teardown](reference.md#176-stops-timeouts-and-teardown).

### 8.4 A scope of your own: a proc that returns `afkd.Scope`

A proc that returns `afkd.Scope` is a withable, with no new keyword. Its body is the setup, and the `cleanup` proc of the `afkd.Scope { … }` it gives runs after the block:

<!-- validate: decl -->
```afk
mongo :: proc(port: int) -> afkd.Scope {
  name := "mongo-#{int.to_str(port)}"
  $ docker run -d --rm --name #{name} -p #{int.to_str(port)}:27017 mongo:7
  afkd.Scope{
    cleanup: proc() {
      $ docker stop #{name}
    },
  }
}

integration :: proc() {
  with mongo(27_017) {
    $ yak test
  }
}
```

- `with mongo(27017)` runs the call first, so the proc's body is the setup: the container starts. Then the block runs, then `cleanup`, whenever the block ends: success, `return`, `break`, `continue`, `fail(…)`, a fault or a stop. Nested scopes clean up innermost first.
- `cleanup` is an inline proc, so it copies the locals it reads, `name` here, and needs nothing passed to it.
- A cleanup runs as any code does under a drain: after a stop it reads `afkd.is_stopping()` as `true`, and its commands run to their own timeouts.
- When only the cleanup fails, the run fails with its fault, so a cleanup that must not fail the run reads its own result, as in `_ = $ docker stop #{name}`. When the block failed too, the run fails with the block's fault, and the cleanup's is written to the run's log beside it.
- A setup that fails before the proc gives its `afkd.Scope` runs no cleanup, and fails the run as any failed proc does.
- A scope never leaks: a call of `mongo` is valid only directly after `with`, so `db := mongo(27017)` and `fn.partial(mongo, port=1)` are load errors, and the `afkd.Scope { … }` literal stands only as the value of a proc that returns `afkd.Scope`.

Full rules: [`with`](reference.md#412-with), [declarations](reference.md#51-declarations), [`afkd`](reference.md#146-afkd-services).

### 8.5 The whole config

For each check that failed, the fixer now works in a worktree. The check runs again there, inside the jail, and the fix leaves as a `fix/<name>-<run id>` branch, one per run, so a branch left unmerged from an earlier night does not reject the push. A check that still fails fails the run.

```afk
import "afkd"
import "ai:claude"
import "std:env"
import "std:fs"
import "std:git"
import "svc:daily"
import "svc:manual"

REPO :: "/home/you/src/app"

Check :: struct {
  name: str,
  cmd: str,
  timeout: duration,
  hint: str?,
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

build_jail :: jail {
  network    []
  read_write REPO, "/home/you/.cargo"
  read_only  "/usr/", "/etc/", "/home/you/.rustup"
  env        "HOME", "PATH"
}

fixer :: agent(claude) {
  timeout         1h
  model           "sonnet"
  permission_mode Accept_Edits
  allow           "Bash", "Edit", "Read"
}

run_check :: proc(check: Check, run: afkd.Run) -> bool {
  match sh(check.cmd, timeout=check.timeout) {
    Ok(_) => true
    Err(r) => match fs.write_file(
      "#{run.scratch_dir}/#{check.name}.log",
      "#{r.stdout}#{r.stderr}",
    ) {
      Ok() => false
      Err(err) => fail("cannot keep the #{check.name} output: #{err.message}")
    }
  }
}

fix :: proc(check: Check, run: afkd.Run) {
  match ask fixer(`
    The #{check.name} check fails. Its output is in #{run.scratch_dir}/#{check.name}.log.

    #{check.hint ?? ""}
    Commit your fix.
    `
  ) {
    Ok(_) => {}
    Err(e) => fail("fixer: #{e.message}")
  }
}

nightly :: service(daily) {
  at "02:00"

  work_dir REPO

  // Run every slot on the host, with no jail.
  jail unconfined

  on_run proc(run) {
    $ git pull --ff-only
    jailed build_jail {
      for check in CHECKS {
        if !run_check(check, run) {
          $ touch #{run.scratch_dir}/#{check.name}.failed
        }
      }
    }
    for check in CHECKS {
      if fs.is_file("#{run.scratch_dir}/#{check.name}.failed") {
        if afkd.is_stopping() {
          fail("stopped before fixing #{check.name}")
        }
        with git.worktree("HEAD") {
          fix(check, run)
          with env.vars({ CARGO_TARGET_DIR: "#{REPO}/target" }) {
            jailed build_jail {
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
  jail     build_jail

  on_run proc(run) {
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
```afk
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

A branch can hand back what it found, so a result comes out of it without a file. Where its value is used, `parallel` gives one value per branch, in written order, each of its branch's own type:

<!-- validate: steps -->
```afk
web, api := parallel {
  fs.read_file("web/VERSION") |> ok ?? "0.0.0"
  {
    $ cargo build --workspace
    fs.read_file("target/report.txt") |> ok ?? "レポートなし"
  }
}
$ echo #{web} #{int.to_str(len(api))}
```

- A branch's value is its statement's expression, or the last line of its bare block, which the lines above it run before. A `$` line gives no value, so a branch that runs one ends on the value it gives.
- Two or more branches are several values, so they stand on the right of `a, b := …`, `a, b = …` or `_ = …`, with one name per branch. A `parallel` that starts a line is a statement and gives nothing, as above.

Full rules: [`parallel`](reference.md#411-parallel).

### 9.2 One branch per item: `parallel for`

<!-- validate: decl -->
```afk
Check :: struct {
  name: str,
  cmd: str,
  timeout: duration,
}

CHECKS :: [
  Check{ name: "lint", cmd: "cargo clippy --workspace -- -D warnings", timeout: 20m },
  Check{ name: "tests", cmd: "cargo test --workspace", timeout: 30m },
]

count_failures :: proc() -> int {
  verdicts := parallel for check in CHECKS {
    match sh(check.cmd, timeout=check.timeout) {
      Ok(_) => true
      Err(_) => false
    }
  }
  mut failed := 0
  for passed in verdicts {
    if !passed {
      failed = failed + 1
    }
  }
  failed
}
```

- `parallel for` runs each item as a branch of its own.
- Where its value is used, it gives a list of what each body's last line gives, in the order of the items, whatever order the branches end in: `verdicts` is a `list[bool]`, the first item's verdict first.
- A branch reads the locals around it as they were when it started, and never assigns one. A local it declares with `:=` is its own.
- So a branch hands back what it found as its value, and the counting happens after the `parallel`. Counting in an outer local instead, with `failed = failed + 1` inside the branch, is refused:

```text
daemon.afk:12:9: error: a parallel branch cannot assign failed, declared outside it
        failed = failed + 1
        ^^^^^^
  note: failed is declared here (daemon.afk:8)
  hint: declare a local in the branch with :=, or assign after the parallel
```

`return`, `break` and `continue` never leave a branch either.

Full rules: [`parallel`](reference.md#411-parallel).

### 9.3 Bounding it: `max`

<!-- validate: steps -->
```afk
parts := ["api", "web", "docs — ドキュメント"]
parallel(max=2) for part in parts {
  with git.worktree("HEAD") {
    match exec(["make", "-C", part, "test"], timeout=20m) {
      Ok(_) => {}
      Err(r) => fail("#{part}: #{r.message}")
    }
  }
}
```

- `parallel(max=2)` runs at most two branches at once, and starts them in order, so the third starts when one of the first two ends.
- Each branch cuts a worktree of its own, so the builds never share a directory.

Full rules: [`parallel`](reference.md#411-parallel), [`git`](reference.md#144-git).

### 9.4 When a branch fails

<!-- validate: steps -->
```afk
parallel {
  $ cargo build --release
  $ ./scripts/check-licenses.sh
}
$ echo every check passed
```

The licence check fails while the build is still compiling. The run's log, from a `manual` service named `ci`:

```text
261017 10:14:13.900 [ci] on_run
261017 10:14:13.900 [ci]   $ cargo build --release
261017 10:14:13.900 [ci]   $ ./scripts/check-licenses.sh
261017 10:14:13.902 [ci] [cargo:err]    Compiling app v0.4.1 (/home/you/src/app)
261017 10:14:13.902 [ci] [./scripts/check-licenses.sh:err] deny.toml: crate left-pad 1.3.0 has no allowed licence
261017 10:14:13.904 [ci]     ✗ ./scripts/check-licenses.sh failed: exit status 1
261017 10:14:13.907 [ci]   $ cargo build --release
261017 10:14:13.907 [ci]     ✗ cargo build --release failed: killed by SIGTERM
```

- `parallel` and its branches have no lines of their own: the two commands sit under `on_run`, side by side. When a line follows a step other than the last one written, the step is written again first, as the build's line is before its failure, so a line is never left under the wrong step.
- The first branch to fail cancels the others. Their running commands get SIGTERM, then SIGKILL 10 seconds later, their agents are stopped, and no further branch starts.
- The `parallel` statement then fails, and the run with it, so the `echo` never runs.
- A branch fails only on what fails a run: a `$` line on its own, a `fail(…)`, a failed proc. A branch that matches a failed result, as section 9.2's `sh` does, goes on.

Full rules: [`parallel`](reference.md#411-parallel), [failure rules](reference.md#413-failure-rules).

### 9.5 The whole config

The checks run two at a time inside `build_jail`, each with colour codes off. The fixer's loop after them is unchanged.

```afk
import "afkd"
import "ai:claude"
import "std:env"
import "std:fs"
import "std:git"
import "svc:daily"
import "svc:manual"

REPO :: "/home/you/src/app"

Check :: struct {
  name: str,
  cmd: str,
  timeout: duration,
  hint: str?,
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

build_jail :: jail {
  network    []
  read_write REPO, "/home/you/.cargo"
  read_only  "/usr/", "/etc/", "/home/you/.rustup"
  env        "HOME", "PATH"
}

fixer :: agent(claude) {
  timeout         1h
  model           "sonnet"
  permission_mode Accept_Edits
  allow           "Bash", "Edit", "Read"
}

run_check :: proc(check: Check, run: afkd.Run) -> bool {
  match sh(check.cmd, timeout=check.timeout) {
    Ok(_) => true
    Err(r) => match fs.write_file(
      "#{run.scratch_dir}/#{check.name}.log",
      "#{r.stdout}#{r.stderr}",
    ) {
      Ok() => false
      Err(err) => fail("cannot keep the #{check.name} output: #{err.message}")
    }
  }
}

fix :: proc(check: Check, run: afkd.Run) {
  match ask fixer(`
    The #{check.name} check fails. Its output is in #{run.scratch_dir}/#{check.name}.log.

    #{check.hint ?? ""}
    Commit your fix.
    `
  ) {
    Ok(_) => {}
    Err(e) => fail("fixer: #{e.message}")
  }
}

nightly :: service(daily) {
  at "02:00"

  work_dir REPO

  // Run every slot on the host, with no jail.
  jail unconfined

  on_run proc(run) {
    $ git pull --ff-only
    jailed build_jail {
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
        if afkd.is_stopping() {
          fail("stopped before fixing #{check.name}")
        }
        with git.worktree("HEAD") {
          fix(check, run)
          with env.vars({ CARGO_TARGET_DIR: "#{REPO}/target" }) {
            jailed build_jail {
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
  jail     build_jail

  on_run proc(run) {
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
- a fault at run time, such as a write to an index out of range or a division by zero.

<!-- validate: decl -->
```afk
REPO :: "/home/you/src/app"

build :: proc() {
  $ cargo build --release --locked
}

nightly :: service(daily) {
  at "02:00"

  work_dir REPO

  on_run proc(_run) {
    $ git pull --ff-only
    build()
    status := $ git status --porcelain
    match status {
      Ok(s) => {
        if s.stdout != "" {
          fail("the build dirtied the tree:\n#{s.stdout}")
        }
      }
      Err(e) => fail("git status: #{e.message}")
    }
  }
}
```

If `git pull` fails, nothing after it runs. If the build fails, `build` fails, and the run with it at the call. If the tree is dirty, `fail(…)` ends the run with that reason.

A failure runs the teardown of every scope around it, so a worktree is still removed, and it cancels the other branches of a `parallel`.

Full rules: [failure rules](reference.md#413-failure-rules), [`fail`](reference.md#49-fail).

### 10.2 Inspecting a result instead

Any other call hands its failure back as a value, and the run goes on. `sh`, `git.fetch` and a `$` command after `:=` give a result, `Ok` of an `afkd.Process_Result` or `Err` of an `afkd.Process_Error`, as an agent call does (§10.3):

<!-- validate: steps -->
```afk
match git.fetch("origin", "master") {
  Ok(_) => {}
  Err(fetched) => fail("git fetch: #{fetched.message}")
}
tests := $ cargo test --workspace
match tests {
  Ok(_) => {}
  Err(e) => $ echo exit #{int.to_str(e.code)}: #{e.message} >> #{run.scratch_dir}/flaky.txt
}
_ = $ cargo clean --doc
```

- On a line of its own, the tests' `$` line would fail the run. With `tests :=` in front, the run goes on, and its `Err` arm reads the exit `code` and the `message`.
- `_ =` drops a result on purpose: the docs are cleaned if they can be, and the run does not mind if not.
- A proc that returns a result is a call like any other: the failure is the caller's to read.


A call left on a line of its own would drop its result without a word, so a result nobody reads is a load error. `afk validate` refuses the config, and the hint says to match it or to drop it on purpose:

```text
daemon.afk:8:5: error: the result[afkd.Process_Result, afkd.Process_Error] that sh returns is never used
    sh("cargo clean --doc")
    ^^^^^^^^^^^^^^^^^^^^^^^
  hint: match it, as in match sh(…) { Ok(v) => …; Err(e) => fail(e.message) }, or drop it with _ = sh(…)
✗ /home/you/.config/afkd/daemon.afk: invalid — 1 error
```

Any other value a call gives and nothing reads, such as the `int` of `len(files)`, is the `unused-value` warning, which `afk lint` reports and `afk validate` passes.

Full rules: [failure rules](reference.md#413-failure-rules), [shell lines](reference.md#410-shell-lines), [expression statements](reference.md#42-expression-statements).

### 10.3 Calls that return a result

Every call that can fail returns a `result`, as section 5 showed for a proc. One that gives nothing back, such as the `fs` writes `fs.make_dir` and `fs.write_file`, the `git` writes such as `git.push`, and the `afkd` calls that act on the daemon, returns a `result[nil, E]`: `Ok()` when the call worked, and `Err` of an error with a `message` when it did not. So does a call that gives a value: `fs.read_file`, `fs.list_dir`, the `git` reads such as `git.is_merged`, `afkd.get_capacity`, `time.parse`, `int.from_str`, `float.from_str` and `bool.from_str`, `json.decode`, `fs.sha256`, the `re` calls, the `csv` decoders, the `net` calls and a call to an agent. Its `Ok` holds the value, and its `Err` the error.


<!-- validate: steps -->
```afk
dir := "#{run.scratch_dir}/レポート"
match fs.make_dir(dir, parents=true) {
  Ok() => {}
  Err(made) => fail("cannot make #{made.path}: #{made.message}")
}
mut notes := "(no notes)"
match fs.read_file("NOTES — メモ.md") {
  Ok(text) => notes = text
  Err(err) => notes = "(no notes: #{err.message})"
}
match fs.write_file("#{dir}/夜間.md", notes) {
  Ok() => {}
  Err(written) => fail(written.message)
}
match git.is_merged("HEAD", into="origin/master") {
  Ok(merged) => {
    if !merged {
      $ echo HEAD is not on origin/master yet
    }
  }
  Err(git_err) => fail("cannot tell: #{git_err.message}")
}
```

- `fs.make_dir` and `fs.write_file` give nothing back, so they return a `result[nil, fs.Error]`. A `match` runs `Ok()` when the call worked and `Err(err)` when it did not, where `err` names the error with its `message` and `path`.
- `fs.read_file` returns a `result[str, fs.Error]`, and `git.is_merged` a `result[bool, git.Error]`. A `match` runs the arm of the case it holds: `Ok(text)` names the text, `Err(err)` the error. `int.from_str` and `bool.from_str` work the same way.
- To go on after an error, assign a fallback in the `Err` arm, as `notes` does when the file is missing, or write it with `ok(…) ??`: `ok(fs.read_file("NOTES — メモ.md")) ?? "(no notes)"`.

**A chain of calls.** A call whose argument is another call reads inside out: `int.from_str(str.trim(line))` trims first and parses second, but is written the other way round. `|>` hands the value on its left to the call on its right as that call's first argument, and the std calls take the value they work on first, so a chain reads in the order it runs. Here the free space `df` prints is read off its second line:

<!-- validate: steps -->
```afk
df_ran := $ df --output=avail -k .
out := match df_ran {
  Ok(p) => p.stdout
  Err(e) => fail("df: #{e.message}")
}
lines := out |> str.lines
match (lines[1] ?? "") |> str.trim |> int.from_str {
  Ok(kib) => $ echo #{int.to_str(kib)} KiB free
  Err(_) => fail("df printed no figure: #{out}")
}
```

- `(lines[1] ?? "") |> str.trim |> int.from_str` is the call `int.from_str(str.trim(lines[1] ?? ""))`: it trims the line, then parses it, and the `match` reads the parse's result. `x |> f(a)` is `f(x, a)`, so a call after `|>` writes only the arguments after the first.
- A chain too long for its line is broken before each `|>`, one step a line, and `afk fmt` writes a long one so. It also writes a call on its own type's value as such a chain: `int.from_str(str.trim(line))` becomes `line |> str.trim |> int.from_str`. That is a call into `str`, `int`, `float`, `bool`, `duration`, `list`, `map`, `result` or `time` whose first parameter is the package's own type, one of the `str` parsers (`int.from_str`, `float.from_str`, `bool.from_str`, `bool.parse_str`, `time.parse`), or `ok`; `str.join`, `time.sleep`, `fs.read_file` and a call with a `mut` first argument stay as written (reference §3.8).

**Looping over an API answer.** An API answers in JSON text. A `$` command used as a value fetches it, and `json.decode` reads it whole as a type the config declares for it, so a loop over the rows of an answer is written in afk:

<!-- validate: steps -->
```afk
Row :: struct { id: str, title: str }
Page :: struct { items: list[Row], total: int }

page_ran := $ curl -fsS 'https://catalog.example.com/api/rows?missing=true&limit=50'
page := match page_ran {
  Ok(p) => p
  Err(e) => fail("catalog: #{e.message}")
}
mut rows: list[Row] = []
match json.decode[Page](page.stdout) {
  Ok(found) => rows = found.items
  Err(err) => fail("catalog: #{err.message}")
}
for row in rows {
  if afkd.is_stopping() {
    break
  }
  match ask researcher("Fill catalog row #{row.id} — 日本語の行も.") {
    Ok(_) => {}
    Err(e) => fail("researcher: #{e.message}")
  }
}
```

- `json.decode[Page]` reads the whole answer as a `Page`. Each object is read as its struct by the struct's own fields, a key it holds that the struct does not declare being skipped, and `items` as a list of `Row`s in order. An answer with no rows gives an empty `items`, so nothing is sent.
- `afkd.is_stopping()` ends the loop when a stop drains the run (section 5.2). The rows left are still missing at the API, so the next run's request finds them.
- The `Err` arm runs when the answer cannot be read as a `Page`: text that is not JSON, a row whose `id` is missing or not a string, as in `items[1].id is missing, not a string`. A key the struct does not declare is skipped, not an error. A field typed `str?` is `nil` where the answer leaves it out or writes `null`.
- The type goes in brackets after `json.decode`, or comes from a typed local when the decode is the operand of an `ok(…)` on the left of its `??`: an answer that is a bare array of rows reads as `rows: list[Row] = ok(json.decode(page.stdout)) ?? [ ]`. The error's `path` says where the answer falls short of the type, as in `items[1].id`.

Full rules: [error types](reference.md#29-error-types), [failure rules](reference.md#413-failure-rules), [pipes](reference.md#38-pipes), [`fs`](reference.md#143-fs), [`json`](reference.md#1410-json).

### 10.4 When a value is missing

A missing value is not a failure. Reading a key a map does not have, an index a list does not reach, past its end or below `0`, and `env.get` of a variable that is not set, give `nil`:

<!-- validate: steps -->
```afk
owners := { api: "backend", web: "frontend — フロント" }
team := owners["docs"] ?? "everyone"
first := (team |> str.split(" "))[0] ?? "nobody"
token := env.get("GH_TOKEN") ?? fail("GH_TOKEN is unset")
with env.vars({ GH_TOKEN: token }) {
  $ gh issue create --title "nightly failed" --label #{team} --assignee #{first} --body-file $AFKD_SCRATCH_DIR/report.md
}
```

- `??` gives a fallback for `nil`, so `team` is `everyone` when `owners` has no `docs`, and `first` is `nobody` for a list with no item `0`. A list read, `xs[i]`, is a `T?` as a map read is. Writing to an index the list lacks, `xs[i] = v`, is a fault, and fails the run.
- `fail(…)` stands wherever a value does, so `?? fail(…)` turns a missing value into a failure where it is one: without `GH_TOKEN`, the run fails there.
- On a call that returns a result, `ok(…)` gives the `Ok` value, or `nil` on an `Err`, so `ok(…) ??` takes a fallback: `ok(fs.read_file("NOTES.md")) ?? ""`. A result on the left of `??` itself is a load error, `?? takes a T?, found result[str, fs.Error]`. A result is one value, so taking it apart as two is a load error whose hint writes the `match`:

```text
daemon.afk:9:19: error: fs.read_file("NOTES.md") gives one result[str, fs.Error], not 2 values
    notes, err := fs.read_file("NOTES.md")
                  ^^^^^^^^^^^^^^^^^^^^^^^^
  hint: match it: match fs.read_file("NOTES.md") { Ok(notes) => …; Err(err) => … }
```

Full rules: [optional types and nil](reference.md#26-optional-types-and-nil), [fallback](reference.md#35-fallback), [`fail`](reference.md#49-fail).

### 10.5 The whole config

The finished nightly build. `fix` now quotes the failing check's output to the fixer, read back with `fs.read_file`. It falls back to a note with `ok(…) ??` when no output was kept, and puts the log's path in its place when the output runs past 20 000 characters, since a whole workspace's log is too big for a prompt.

```afk
import "afkd"
import "ai:claude"
import "std:env"
import "std:fs"
import "std:git"
import "svc:daily"
import "svc:manual"

REPO :: "/home/you/src/app"

Check :: struct {
  name: str,
  cmd: str,
  timeout: duration,
  hint: str?,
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

build_jail :: jail {
  network    []
  read_write REPO, "/home/you/.cargo"
  read_only  "/usr/", "/etc/", "/home/you/.rustup"
  env        "HOME", "PATH"
}

fixer :: agent(claude) {
  timeout         1h
  model           "sonnet"
  permission_mode Accept_Edits
  allow           "Bash", "Edit", "Read"
}

run_check :: proc(check: Check, run: afkd.Run) -> bool {
  match sh(check.cmd, timeout=check.timeout) {
    Ok(_) => true
    Err(r) => match fs.write_file(
      "#{run.scratch_dir}/#{check.name}.log",
      "#{r.stdout}#{r.stderr}",
    ) {
      Ok() => false
      Err(err) => fail("cannot keep the #{check.name} output: #{err.message}")
    }
  }
}

fix :: proc(check: Check, run: afkd.Run) {
  log_path := "#{run.scratch_dir}/#{check.name}.log"
  mut output := fs.read_file(log_path) |> ok ?? "(no output kept)"
  if len(output) > 20_000 {
    output = "(too long to quote: read #{log_path})"
  }
  match ask fixer(`
    The #{check.name} check fails. Its output:

    #{output}

    #{check.hint ?? ""}
    Commit your fix.
    `
  ) {
    Ok(_) => {}
    Err(e) => fail("fixer: #{e.message}")
  }
}

nightly :: service(daily) {
  at "02:00"

  work_dir REPO

  // Run every slot on the host, with no jail.
  jail unconfined

  on_run proc(run) {
    $ git pull --ff-only
    jailed build_jail {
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
        if afkd.is_stopping() {
          fail("stopped before fixing #{check.name}")
        }
        with git.worktree("HEAD") {
          fix(check, run)
          with env.vars({ CARGO_TARGET_DIR: "#{REPO}/target" }) {
            jailed build_jail {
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
  jail     build_jail

  on_run proc(run) {
    for check in CHECKS {
      if !run_check(check, run) {
        fail("#{check.name} fails")
      }
    }
  }
}
```

## 11. Packages

Chapter 10's config is one file of about 120 lines, and it will grow. This chapter splits it into files and packages, and moves a lane it shares with other work into a package of its own.

### 11.1 More files, one package

Every `.afk` file beside `daemon.afk` belongs to the same package, `main`. So the first split needs no new syntax: move the checks into a second file in the same directory.

```text
~/.config/afkd/
  daemon.afk    the fixer, fix, nightly and verify
  checks.afk    REPO, Check, CHECKS, build_jail and run_check
```

- A file sees every top-level name of its package, whichever file declares it. `daemon.afk` calls `run_check` and reads `CHECKS` without naming `checks.afk`.
- Imports are per file. `checks.afk` takes an `afkd.Run` and calls `fs.write_file`, so it imports `afkd` and `fs` itself, though `daemon.afk` imports both too.
- A name is declared once per package, across all of its files. Declaring `REPO` in both files is an error. A script's `main` is the one exception: it is local to its file (§14.5).
- Top-level names are visible in every order, so which file a name sits in, and where, never changes what loads.

Full rules: [packages](reference.md#121-packages), [the entry file and package main](reference.md#122-the-entry-file-and-package-main).

### 11.2 A package of your own

A directory under the config's directory is a package of its own. Move the build into `build/`, and leave `daemon.afk` with one line, `import "build"`:

```text
~/.config/afkd/
  daemon.afk            package main: import "build"
  build/checks.afk      package build
  build/services.afk    package build
```

- The directory's path from the config's directory is the package's name, so `build/` is package `build`, and a package in `acme/web/` is `acme/web`. Every directory of the path is written in `lower_snake`, as a proc's name is.
- No file says which package it belongs to: the language has no `package` line, and a file's directory decides.
- An `import` line, `import "build"`, loads the package, and in that file its names are `build.run_check`, `build.CHECKS` and so on. An import path starts at the config's directory, whichever file imports it, and binds the path's last segment: `import "acme/web"` binds `web`. Two imports in one file that end in the same segment take `as` on one of them, `import "wharf/web" as wharf_web`.
- Importing a package loads all of it, its services included. `nightly` and `verify` run though `daemon.afk` names neither.

Full rules: [packages](reference.md#121-packages), [`import`](reference.md#124-import).

### 11.3 What a package shares

- Every top-level name of `build` is visible to its files, and to every file that imports it as `build.name`. There is no private name.
- A service in a package is known by its package and its name, `build.verify`, everywhere outside the config: on the command line, in the runs directory and in `afk top`, which groups `build`'s services under `build`. Package main's services keep their bare names.

```sh
afk run build.verify
```

```text
build.verify: run started
```

Its runs go under `~/.local/state/afkd/runs/build.verify/`. Inside the config, the name is whatever the importing file calls the package: `build.verify` beside `import "build"`, `ci.verify` beside `import "build" as ci`. The service's own name, outside the config, stays `build.verify`. A package in a nested directory is named by its whole path: `acme/web.deploy` on the command line, in `afk top`'s group `acme/web` and under `runs/acme/web.deploy/`, so `acme/web` and `wharf/web` are two packages whose services never meet.

Full rules: [name resolution](reference.md#126-name-resolution), [qualified identity](reference.md#127-qualified-identity).

### 11.4 Sharing between packages

The nightly build is heavy, and so is a release build another package runs. A `queue` is a lane that runs at most `capacity` of its services' runs at once, and a service joins one with its `queue` setting. Put the lane in a package both can import:

<!-- validate: decl -->
```afk
heavy :: queue { capacity 2 }
```

That is the whole of `shared/queues.afk`. `nightly`, in `build/services.afk`, imports `"shared"` and joins the lane as `queue shared.heavy`. A misspelt name off a package is caught at load, with the nearest name the package has:

```text
build/services.afk:43:19: error: package shared has no name "hevy"
  queue    shared.hevy
                  ^^^^
  hint: did you mean "heavy" (shared/queues.afk:2)?
✗ /home/you/.config/afkd/build/services.afk: invalid — 1 error
```

- Package paths are written from the config's directory: `build/services.afk` writes `import "shared"`, never a path relative to itself.
- A package cannot import `main`, and two packages cannot import each other. What both need goes in a third package, as `heavy` does here.

A run that needs the lane for one step, a build or a GPU job, need not put the whole run on it. `with queue(heavy) { … }` takes one place for one block: the block waits for a place, holds it while it runs, and gives it back when it ends, whatever ended it. The steps around the block stay off the lane:

```afk
import "svc:daily"

heavy :: queue { capacity 2 }

nightly :: service(daily) {
  at "03:00"

  on_run proc(_run) {
    $ ./fetch.sh
    with queue(heavy) {
      $ ./build.sh
    }
    $ ./report.sh
  }
}
```

- While the block waits, `afk top` shows `nightly` as `Queued`, waiting on `heavy`, and `afk runs` lists its run as `waiting on heavy`. The wait is part of the run's time.
- A block on a lane the run already holds goes straight through, so `with queue(heavy)` in a service that has `queue heavy` takes no second place. Wrapping the whole of `on_run` in one `with queue(…)` is a load error: the `queue` setting says it once.

Full rules: [`import`](reference.md#124-import), [queues](reference.md#9-queues), [a block on a lane](reference.md#94-a-block-on-a-lane).

### 11.5 The whole config

The nightly build from chapter 10, as three packages:

```text
~/.config/afkd/
  daemon.afk            package main: imports build
  shared/queues.afk     package shared: the heavy lane
  build/checks.afk      package build: the checks and how to run one
  build/services.afk    package build: the fixer, nightly and verify
```

<!-- validate: file daemon.afk -->
```afk
// daemon.afk: package main
import "build"
```

<!-- validate: file shared/queues.afk -->
```afk
// shared/queues.afk: package shared
heavy :: queue { capacity 2 }
```

<!-- validate: file build/checks.afk -->
```afk
// build/checks.afk: the checks and how to run one
import "afkd"
import "std:fs"

REPO :: "/home/you/src/app"

Check :: struct {
  name: str,
  cmd: str,
  timeout: duration,
  hint: str?,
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

build_jail :: jail {
  network    []
  read_write REPO, "/home/you/.cargo"
  read_only  "/usr/", "/etc/", "/home/you/.rustup"
  env        "HOME", "PATH"
}

run_check :: proc(check: Check, run: afkd.Run) -> bool {
  match sh(check.cmd, timeout=check.timeout) {
    Ok(_) => true
    Err(r) => match fs.write_file(
      "#{run.scratch_dir}/#{check.name}.log",
      "#{r.stdout}#{r.stderr}",
    ) {
      Ok() => false
      Err(err) => fail("cannot keep the #{check.name} output: #{err.message}")
    }
  }
}
```

<!-- validate: file build/services.afk -->
```afk
// build/services.afk: the fixer, nightly and verify
import "afkd"
import "ai:claude"
import "std:env"
import "std:fs"
import "std:git"
import "svc:daily"
import "svc:manual"

import "shared"

fixer :: agent(claude) {
  timeout         1h
  model           "sonnet"
  permission_mode Accept_Edits
  allow           "Bash", "Edit", "Read"
}

fix :: proc(check: Check, run: afkd.Run) {
  log_path := "#{run.scratch_dir}/#{check.name}.log"
  mut output := fs.read_file(log_path) |> ok ?? "(no output kept)"
  if len(output) > 20_000 {
    output = "(too long to quote: read #{log_path})"
  }
  match ask fixer(`
    The #{check.name} check fails. Its output:

    #{output}

    #{check.hint ?? ""}
    Commit your fix.
    `
  ) {
    Ok(_) => {}
    Err(e) => fail("fixer: #{e.message}")
  }
}

nightly :: service(daily) {
  at "02:00"

  work_dir REPO
  queue    shared.heavy

  // Run every slot on the host, with no jail.
  jail unconfined

  on_run proc(run) {
    $ git pull --ff-only
    jailed build_jail {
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
        if afkd.is_stopping() {
          fail("stopped before fixing #{check.name}")
        }
        with git.worktree("HEAD") {
          fix(check, run)
          with env.vars({ CARGO_TARGET_DIR: "#{REPO}/target" }) {
            jailed build_jail {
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
  jail     build_jail

  on_run proc(run) {
    for check in CHECKS {
      if !run_check(check, run) {
        fail("#{check.name} fails")
      }
    }
  }
}
```

## 12. Plugins and a tracker pipeline

So far every run started on a clock, a change, a request or a hand. A tracker starts one per card: it claims a card from a board, hands it to the run, and the run's hooks write back. This chapter builds a pipeline in which a builder agent implements each card on a Trello board and a critic agent reviews the work, all inside a jail.

### 12.1 Installing a plugin

Trackers are not built into afkd. Each is a plugin: a program installed beside afkd that adds trigger kinds, actions and types to the language. Install the Trello one, and list what is installed:

```sh
afk install @afkd/trello
afk plugins
```

`@afkd/gitea`, `@afkd/gitlab` and `@afkd/github` are installed the same way. This one is a provider, a plugin a config imports. A plugin can take two other shapes: a companion runs whenever it is installed and is never imported, and a conf pack is a package of `.afk` files, imported as a plugin and used as a package.

Full rules: [plugins](reference.md#13-plugins), [writing a plugin](../plugins.md).

### 12.2 Importing it

<!-- validate: decl -->
```afk
import "@afkd/trello"

triage :: service(trello) {
  board     "https://trello.com/b/BOARDID/app"
  api_key   "REPLACE_ME"
  token     "REPLACE_ME"
  pick_from "Inbox"

  on_run proc(run, card) {
    $ echo #{card.title} >> #{run.scratch_dir}/seen.txt
  }
}
```

- `import "@afkd/trello"` imports the plugin by the name it was installed under. The file then uses it under its leaf, the last part of that name: `trello`.
- `service(trello)` is the plugin's trigger kind, `trello.Card` the type of a card, and `trello.Error` the type of an error one of its actions returns.
- Imports are per file, as for a package: every file that writes `trello.Card` imports the plugin itself.
- `as` renames a plugin's import, as it does a package's: beside `import "@afkd/trello" as board`, the same file writes `service(board)` and `board.Card`.

Full rules: [importing a plugin](reference.md#131-importing-a-plugin), [leaves and `as`](reference.md#132-leaves-and-as).

### 12.3 A tracker service

<!-- validate: decl -->
```afk
import "@afkd/trello"

develop :: service(trello) {
  board        "https://trello.com/b/BOARDID/app"
  api_key      env.get("TRELLO_API_KEY") ?? fail("TRELLO_API_KEY is unset")
  token        env.get("TRELLO_TOKEN") ?? fail("TRELLO_TOKEN is unset")
  pick_from    "Up for Grabs"
  every        1m~3m
  max_attempts 2

  work_dir "/home/you/src/app"

  on_run proc(_run, _card) {
    $ cat $AFKD_SCRATCH_DIR/task/README.md
  }
}
```

- `board`, `api_key`, `token` and `pick_from` are the plugin's own settings: which board, the credentials, and the list to take cards from. The credentials come from the daemon's environment, so they stay out of the file.
- `every` is how often the plugin looks for work, here a random gap between one and three minutes. `max_attempts` is how many attempts one card gets, each a run of its own. afkd reads these two itself, for every tracker.
- Each run claims one card, and `on_run` is passed it beside the run: `card: trello.Card`. Its `title`, `url` and `labels` are the card's, and `id` and `key` name it.
- afkd writes the card's brief into the run's directory as the folder `task/`: the card's text in `task/README.md`, under a header that marks it as data rather than instructions, and the files it links, such as its attachments, beside it. Whoever can write on the board writes into that folder, so treat it as untrusted input: what bounds an agent that reads it is the jail around it and the permissions it is given.

Full rules: [plugin trigger kinds](reference.md#119-plugin-trigger-kinds).

### 12.4 Hooks and actions

A tracker adds hooks, slots that run around the run, and actions, calls that write back to the tracker:

<!-- validate: decl -->
```afk
import "@afkd/trello"

develop :: service(trello) {
  board     "https://trello.com/b/BOARDID/app"
  api_key   env.get("TRELLO_API_KEY") ?? fail("TRELLO_API_KEY is unset")
  token     env.get("TRELLO_TOKEN") ?? fail("TRELLO_TOKEN is unset")
  pick_from "Up for Grabs"

  on_claim proc(card) {
    match trello.move_to(card, "In Progress", at=Top) {
      Ok() => {}
      Err(moved) => fail("trello.move_to: #{moved.message}")
    }
  }

  on_run proc(_run, card) {
    $ ./build-card.sh #{card.key}
  }

  on_done proc(_run, card, _outcome) {
    _ = trello.move_to(card, "Review", at=Top)
  }

  on_fail proc(run, card, outcome) {
    if outcome.error == nil { return }
    match trello.comment(card, "Failed in #{run.id}: #{outcome.error.message}") {
      Ok() => {}
      Err(err) => fail("trello.comment: #{err.message}")
    }
  }
}
```

- `on_claim` runs once the card is claimed, before the run starts, so it is passed the card and no run. If it fails, the claim is given back and `on_run` never starts.
- `on_done`, `on_fail` and `on_park` run after the run: when it ended well, when it failed, and when it parked, waiting for a person's reply. A run that parked counts as parked, not failed, even when it ended with `fail`. Each is passed the run, the card and the run's `outcome`, whose `duration` and `error` say how it went: its `error` is `nil` unless the run failed. A failing one is logged, and never changes the outcome.
- An action, such as `trello.move_to(…)` or `trello.comment(…)`, returns a `result[nil, trello.Error]`. Match it as section 10.3 matches an `fs` call, or drop it with `_ =` when it does not matter. An action never fails the run by itself, and afkd never retries one.
- `at=Top` is one of the action's own words, written bare.

Full rules: [plugin trigger kinds](reference.md#119-plugin-trigger-kinds), [actions](reference.md#135-actions).

### 12.5 The pipeline

Each card gets a builder and a critic. The builder implements the card, the critic reviews the work, and the critic signs off by creating a file in the run's directory. If it does not, the builder tries again with the critic's notes, for up to three rounds:

<!-- validate: decl -->
```afk
builder :: agent(claude) {
  timeout         45m
  model           "opus"
  permission_mode Bypass_Permissions
  session         Per_Item
}

critic :: agent(claude) {
  timeout         20m
  model           "opus"
  permission_mode Bypass_Permissions
  deny            "Edit", "Write", "Bash(git commit *)", "Bash(git push *)"
}

build_and_review :: proc(run: afkd.Run) {
  verdict := "#{run.scratch_dir}/review.ok"
  for round in 0..<3 {
    if afkd.is_stopping() {
      fail("stopped before round #{int.to_str(round + 1)}")
    }
    match ask builder(
      "Implement the card in $AFKD_SCRATCH_DIR/task/README.md, and address review.md there if it exists.",
    ) {
      Ok(_) => {}
      Err(e) => fail("builder, round #{int.to_str(round + 1)}: #{e.message}")
    }
    match ask critic(
      "Review the work. Create $AFKD_SCRATCH_DIR/review.ok if it is sound, or write review.md there.",
    ) {
      Ok(_) => {}
      Err(e) => fail("critic, round #{int.to_str(round + 1)}: #{e.message}")
    }
    if fs.is_file(verdict) {
      break
    }
  }
  if !fs.is_file(verdict) {
    fail("the critic did not sign off in three rounds")
  }
}
```

- `session=Per_Item` keeps one conversation per card, so the builder's second round remembers its first. It needs a tracker: a clock or a hand claims nothing.
- The critic may read and run what it likes, but `deny` takes away editing and committing, so it can only judge.
- `break` leaves the loop as soon as the verdict file exists. The run's directory is new for each attempt, so a verdict from an earlier attempt never counts.
- `afkd.is_stopping()` is checked before each round, so a stop waits for the round in flight, not for every round left, and the run fails with the reason.
- The agents run inside a jail, through the service's `jail` setting. An agent's command-line tool needs the network and its own files, so this jail lets it reach its vendor's API and binds its configuration, unlike chapter 7's `build_jail`. It finds that configuration through the `HOME` the jail passes, and afkd starts it by name, through the `PATH`. The plugin's actions run in the plugin's own process, outside it.

Full rules: [agents and replies](reference.md#7-agents-and-replies), [sessions](reference.md#75-sessions), [applying a jail](reference.md#82-applying-a-jail).

### 12.6 The whole config

One package, `pipeline`, holds the agents in one file and the service in another. The service's identity is `pipeline.develop`, so `afk stop pipeline.develop` stops it taking cards until `afk start pipeline.develop`. The plugin also ships a write-back skill, `@afkd/trello/trello`: named in an agent's `skills` setting, it lets the agent comment on its card itself.

```text
~/.config/afkd/
  daemon.afk              package main: imports pipeline
  pipeline/agents.afk     the jail and the two agents
  pipeline/develop.afk    the gate and the tracker service
  plugins/@afkd/trello/    the installed plugin, which afk install put there
```

<!-- validate: file daemon.afk -->
```afk
// daemon.afk: package main
import "pipeline"
```

<!-- validate: file pipeline/agents.afk -->
```afk
// pipeline/agents.afk: the jail and the two agents
import "ai:claude"
import "std:list"

REPO :: "/home/you/src/app"

// Git commands the critic may never run.
GIT_WRITES :: ["Bash(git commit *)", "Bash(git push *)", "Bash(git reset *)"]

// What the critic is denied: edits, and those git commands.
CRITIC_DENY :: ["Edit", "Write"] |> list.concat(GIT_WRITES)

agent_jail :: jail {
  network    "api.anthropic.com:443"
  read_write REPO, "/home/you/.cargo", "/home/you/.claude/", "/home/you/.claude.json"
  read_only "/usr/",
            "/etc/",
            "/home/you/.gitconfig",
            "/home/you/.rustup",
            "/home/you/.local/bin/",
            "/home/you/.local/share/claude/"
  env "HOME", "PATH"
}

builder :: agent(claude) {
  timeout         45m
  model           "opus"
  permission_mode Bypass_Permissions
  session         Per_Item
}

critic :: agent(claude) {
  timeout         20m
  model           "opus"
  permission_mode Bypass_Permissions
  deny            CRITIC_DENY
}
```

<!-- validate: file pipeline/develop.afk -->
```afk
// pipeline/develop.afk: the gate and the tracker service
import "afkd"
import "std:duration"
import "std:env"
import "std:fs"
import "std:int"

import "@afkd/trello"

BOARD :: "https://trello.com/b/BOARDID/app"

// Builds, then reviews, up to three rounds, until the critic signs off.
build_and_review :: proc(run: afkd.Run, card: trello.Card) {
  verdict := "#{run.scratch_dir}/review.ok"
  for round in 0..<3 {
    if afkd.is_stopping() {
      fail("stopped before round #{int.to_str(round + 1)}")
    }
    match ask builder(`
      Implement the card in $AFKD_SCRATCH_DIR/task/README.md: #{card.title}.
      If $AFKD_SCRATCH_DIR/review.md exists, address every point in it first.
      Build and test as you go, and leave the tree green.
      `
    ) {
      Ok(_) => {}
      Err(e) => fail("builder, round #{int.to_str(round + 1)}: #{e.message}")
    }
    match ask critic(`
      Review the working tree against the card in $AFKD_SCRATCH_DIR/task/README.md.
      If it is sound, create $AFKD_SCRATCH_DIR/review.ok.
      If not, write what to fix to $AFKD_SCRATCH_DIR/review.md.
      `
    ) {
      Ok(_) => {}
      Err(e) => fail("critic, round #{int.to_str(round + 1)}: #{e.message}")
    }
    if fs.is_file(verdict) {
      break
    }
  }
  if !fs.is_file(verdict) {
    fail("the critic did not sign off in three rounds")
  }
  $ git commit -am #{card.title}
}

develop :: service(trello) {
  board        BOARD
  api_key      env.get("TRELLO_API_KEY") ?? fail("TRELLO_API_KEY is unset")
  token        env.get("TRELLO_TOKEN") ?? fail("TRELLO_TOKEN is unset")
  pick_from    "Up for Grabs"
  every        1m~3m
  max_attempts 2

  work_dir REPO
  jail     agent_jail

  on_claim proc(card) {
    match trello.move_to(card, "In Progress", at=Top) {
      Ok() => {}
      Err(moved) => fail("trello.move_to: #{moved.message}")
    }
  }

  on_run proc(run, card) {
    build_and_review(run, card)
  }

  on_done proc(_run, card, outcome) {
    _ = trello.move_to(card, "Review", at=Top)
    took := outcome.duration |> duration.to_str
    _ = trello.comment(card, "Built and reviewed in #{took} — レビュー待ち")
  }

  on_park proc(_run, card, _outcome) {
    _ = trello.add_label(card, "waiting on a reply")
  }

  on_fail proc(run, card, outcome) {
    _ = trello.move_to(card, "Backlog", at=Bottom)
    if outcome.error == nil { return }
    match trello.comment(card, "Failed in #{run.id}: #{outcome.error.message}") {
      Ok() => {}
      Err(err) => fail("trello.comment: #{err.message}")
    }
  }
}
```

## 13. Conventions and style

Some of the language's conventions are rules, and a config that breaks one does not load. Others are style: afkd loads the config either way, and following them keeps one config reading like the next. This chapter covers both, and `afk fmt`, which writes the layout for you.

### 13.1 Naming rules (enforced)

Every name you declare is written in the case of what it names:

| Case | For | Right | Wrong |
| --- | --- | --- | --- |
| Cased as a type | types: a `struct`, an `enum` or a type alias; and an enum's members | `Deploy_Target`, `DeployTarget`, `Http_request`, `HTTPRequest`, `Check`, `In_Review` | `deployTarget`, `DEPLOY_TARGET`, `in_review` |
| `UPPER_SNAKE` | constants | `SITES`, `GIT_WRITES` | `sites`, `GitWrites` |
| `lower_snake` | everything else: procs, agents, jails, queues, services, parameters, locals, fields and package directories | `fetch_card`, `build_jail` | `fetchCard`, `Build_Jail` |

A type's or an enum member's name only has to tell it from a constant's, so it starts with a capital and holds a small letter, or is one capital such as `T`. `DeployTarget`, `Http_request`, `HTTP_request` and `HTTPRequest` load as written, with no warning, and work as `Deploy_Target` would. A name in capitals only, `DEPLOY_TARGET`, is a constant's case and an error, and so is one that starts with a small letter. `Ada_Case` is still the language's style, and the spelling a hint offers. A plugin's manifest names its types as a config does, but the members and words it declares are `Ada_Case`, and a manifest that spells one otherwise is refused.

The eight built-in types, `int`, `float`, `bool`, `str`, `duration`, `list`, `map` and `result`, are written in small letters: a list, a map and a result are `list[T]`, `map[K, V]` and `result[T, E]`, and `List`, `Map` or `Result` where a type goes is a load error whose hint writes the small letters, `write list`. As names `list`, `map` and `result` stay free, and no struct, enum or alias may take one of them.

A name out of case is an error, and its hint writes the name in case:

```text
daemon.afk:4:1: error: constant "sites" is not UPPER_SNAKE
sites :: [ "blog", "docs — ドキュメント" ]
^^^^^
  hint: rename it to "SITES"
daemon.afk:6:1: error: struct "deployTarget" is not cased as a type
deployTarget :: struct {
^^^^^^^^^^^^
  hint: a type's name starts with a capital and holds a small letter: rename it to "Deploy_Target"
daemon.afk:10:1: error: proc "fetchCard" is not lower_snake
fetchCard :: proc(target: deployTarget) -> str {
^^^^^^^^^
  hint: rename it to "fetch_card"
✗ /home/you/.config/afkd/daemon.afk: invalid — 3 errors
```

The same declarations in case:

<!-- validate: decl -->
```afk
SITES :: ["blog", "docs — ドキュメント"]

Deploy_Target :: struct {
  host: str,
}

fetch_card :: proc(target: Deploy_Target) -> str {
  target.host
}
```

- A name splits into words at each `_` and where its case changes, so `fetchCard` is `fetch` and `Card`, and its hint is `fetch_card`.
- Map keys are data, and are not checked: `{ "web-ui": 8788 }` is a fine map.
- Words that afkd or a plugin defines are not checked either: a setting's words such as `Bypass_Permissions`, and a plugin's actions and fields.
- The keywords and the definition kinds, such as `proc` and `service`, cannot be declared as names. No name hides another already in scope: a prelude function's name, such as `len`, a name the package declares and a name a file imports name no local, parameter, loop variable or declaration, and the error is `` `len` is already the prelude function len ``; a field may carry any word that is not a keyword: `r.len` is fine.

Full rules: [naming conventions](reference.md#15-naming-conventions), [reserved words](reference.md#16-reserved-words).

### 13.2 Naming procs and actions (style)

A proc's name says what it does, as `verb_object` or as `type_verb`, as Odin names its procedures, or names the type it makes. This is style, not a rule: a name of any shape loads.

| Form | When | Right | Wrong |
| --- | --- | --- | --- |
| `verb_object` | the proc acts on the package's main thing | `fs.remove_dir`, `fs.read_file`, `afkd.set_capacity`, `trello.add_label(card, "x")` | `fs.dir_remove`, `afkd.capacity_set`, `trello.label_add(card, "x")` |
| `type_verb` | the package holds several types, and the proc belongs to one that is not its main one | `gitea.pr_add_label(pr, "x")` | `gitea.add_pr_label(pr, "x")` |
| `type` | the proc makes a value of one of the package's types | `claude.session(coder)` | `claude.open_session(coder)`, `claude.session_open(coder)` |

Odin writes `strings.builder_make` and `sync.mutex_lock` the same way: `strings` is about strings, so a builder's procedures start with `builder`. The std packages read alike: `fs` is about files, so `fs.read_file` and `fs.remove_dir` are `verb_object`, and so is `afkd.set_capacity`, since `afkd` is about the running daemon. `claude` holds an agent kind and its sessions, and the call that makes a `claude.Session` is the type's name in lower case, `claude.session`. A forge plugin's main thing is an issue, so an issue's action is `add_label`, and a pull request's, a second type, is `pr_add_label`, which keeps a pull request's actions together when they are sorted. A plugin's actions are named by its author, so not every installed plugin follows this yet.

The same goes for your own procs. In a package about checks that also writes reports, a check's procs are `verb_object`, and a report's start with `report`:

<!-- validate: decl -->
```afk
Check :: struct {
  name: str,
  cmd: str,
}

Report :: struct {
  title: str,
  lines: list[str],
}

run_check :: proc(check: Check) -> bool {
  match sh(check.cmd, timeout=20m) {
    Ok(_) => true
    Err(_) => false
  }
}

report_add_line :: proc(report: Report, line: str) -> Report {
  Report{ title: report.title, lines: report.lines |> list.concat([line]) }
}

report_write :: proc(report: Report, path: str) -> result[nil, fs.Error] {
  mut text := "# #{report.title}\n"
  for line in report.lines {
    text = "#{text}- #{line}\n"
  }
  fs.write_file(path, text)
}
```

`check_run`, `add_report_line` and `write_report` would load just as well. In a package about reports, `write_report` would be the right name.

Full rules: [declaring a proc](reference.md#61-declaring-a-proc), [actions](reference.md#135-actions).

### 13.3 Naming slots' parameters

A slot names every parameter its kind passes, but the names are yours. Name each for what it holds:

<!-- validate: decl -->
```afk
import "@afkd/trello"

notify :: proc(s: afkd.Service, card: trello.Card, outcome: afkd.Outcome) {
  if outcome.error != nil {
    $ ./notify.sh #{s.name} #{card.title} #{outcome.error.message}
  }
}

develop :: service(trello) {
  board     "https://trello.com/b/BOARDID/app"
  api_key   "REPLACE_ME"
  token     "REPLACE_ME"
  pick_from "Up for Grabs"

  on_run proc(run, card) {
    $ ./build-card.sh #{card.key} #{run.scratch_dir}
  }

  on_fail proc(_run, card, outcome) {
    notify(self, card, outcome)
  }
}
```

- The run is `run`, a tracker's item is named for what it is, `card` or `issue`, a webhook's request is `request` and an `fswatch` service's list is `changes`. A post-run hook's last parameter is `outcome`.
- A slot names every parameter its kind passes. One it does not read is written `_name`, as the example's `on_fail proc(_run, card, outcome)` does, or `_`, which skips it. A plain name it never reads is the `unused-parameter` warning, ``parameter `run` is never read``.
- `self` is the service whose slot is running, an `afkd.Service`. A proc never sees it, so a proc that needs the service takes it as a parameter, and the slot passes `self`. The definition kinds, `agent`, `jail`, `queue` and `service`, are reserved words, so that parameter is `s`, not `service`.
- A struct constant's proc field written in place (section 13.5) is the same: the body names the field type's parameters, their types left to the type, and the names are its own.

Full rules: [slots](reference.md#103-slots), [`self` and service values](reference.md#107-self-and-service-values).

### 13.4 Laying out a package

Top-level names can come in any order, but a reader finds them faster in this one:

1. the imports, which `afk fmt` lays out in three sections: std with `afkd` first, then plugins, then the config's own packages;
2. the constants, each `struct` or `enum` right above the first constant that uses it;
3. the definitions: jails, queues and agents;
4. the procs;
5. the services.

Within a package, give each concern a file of its own, as chapter 12 does with `agents.afk` and `develop.afk`, and as chapter 11 does with `checks.afk` and `services.afk`. Each file follows the same order.

A package's tests sit beside the code they test: a `test` block, `test "rejects a full stop" { … }`, in a file of the package, or in a `_test.afk` file next to it, such as `checks_test.afk` beside `checks.afk`, which sees every name of the package and holds tests, procs and constants only. `afk test` runs them and prints a line a test; every other command skips them, so a test file that does not load never breaks the config.

A test that compares a value writes it out with `inspect(value, want="…")`, which fails the test unless the value written as source is `want`, and `afk test --update` writes the `want` of each `inspect` that has none, or a stale one, into the file. A fenced block written ```` ```afk test ```` in the `///` description of a proc is a test too, so the example it shows is run.

A test may not run the commands its package's procs run: `sh`, `exec` and a `$` line are load errors in a test, so it would run nothing. It fakes them instead. `import "std:test"` and a call of `test.fake_sh(command, answer)` in its body make it a faked test, and each command its code reaches, in the body or in the procs it calls, is answered by the last fake whose `command` matches it, where `*` is any text and every other character is itself. Nothing runs, and a command no fake answers fails the test, `no test.fake_sh answers git rev-parse main`, at the line that ran it. The import is the test's alone, so the example is a fragment:

```afk fragment
import "std:test"

latest :: proc(branch: str) -> str {
  r := exec(["git", "rev-parse", branch])
  if Ok(out) := r {
    return out.stdout
  }
  "nothing yet"
}

test "the latest commit is read" {
  test.fake_sh("git rev-parse *", Ok("9f2c1ab fix: 日本語\n"))
  if latest("main") != "9f2c1ab fix: 日本語\n" {
    fail("got #{latest("main")}")
  }
}

test "a missing branch reads as nothing yet" {
  test.fake_sh("git rev-parse *", Err({ code: 128, message: "unknown revision" }))
  if latest("gone") != "nothing yet" {
    fail("got #{latest("gone")}")
  }
}
```

`Ok("text")` answers as a command that printed that text, and `Err({ code: 128, message: "unknown revision" })` as one that failed: `code` is 1, `message` is `exit status <code>` and the output is `""` unless the literal says. `afk test -h` shows it all.

The network is faked the same way, with `test.fake_http(url, answer)`: each `net.http_get`, `net.http_post` and `net.http_request` the code reaches is answered by the last fake whose `url` matches the whole URL, whatever the method, and sends nothing. A URL no fake answers fails the test, `no test.fake_http answers https://api.example.com/v2/latest`, at the call:

```afk fragment
import "std:net"
import "std:test"

latest_tag :: proc() -> str {
  match net.http_get("https://api.example.com/v2/latest") {
    Ok(r) => r.body
    Err(e) => "unreachable: #{e.message}"
  }
}

test "the latest tag is read" {
  test.fake_http("https://api.example.com/*", Ok({ status: 200, body: "v2 日本" }))
  if latest_tag() != "v2 日本" {
    fail("got #{latest_tag()}")
  }
}

test "a refused connection reads as unreachable" {
  test.fake_http("https://api.example.com/*", Err({ message: "connection refused" }))
  if latest_tag() != "unreachable: connection refused" {
    fail("got #{latest_tag()}")
  }
}
```

`Ok({ status: 200, body: "v2 日本" })` answers with a response whose `headers` are `{ }` unless the literal gives `headers`, and `Err({ message: "connection refused" })` with a `net.Http_Error`; a `status` of 404 or 500 is still an `Ok`, as it is for a real call.

The files are faked with `test.fake_fs(files)`, whose map of paths to text goes into an in-memory file system the test has to itself: rooted at `/`, which is its current directory, with `/home/test` made, and gone when the test ends. Every `fs` call but `fs.temp_dir` and `fs.lock`, and `path.abs` and `path.home`, reads and writes it, in the test and in the procs it calls, so the disk is never touched and a call fails with the words a real one does. Here the three fakes set up an `upgrade` for two apps, and `afk test --update` wrote the two `want`s:

```afk fragment
import "std:fs"
import "std:list"
import "std:net"
import "std:path"
import "std:str"
import "std:test"

upgrade :: proc() -> list[str] {
  mut upgraded: list[str] = []
  mut latest := ""
  if Ok(r) := net.http_get("https://releases.example.com/latest") {
    latest = r.body |> str.trim
  }
  if Ok(apps) := fs.glob("/apps/*") {
    for app in apps {
      file := path.join([app, "VERSION"])
      current := (fs.read_file(file) |> ok ?? "") |> str.trim
      if current != latest {
        name := path.base(app)
        $ systemctl restart app-#{name}
        _ = fs.write_file(file, "#{latest}\n")
        upgraded = upgraded |> list.concat([name])
      }
    }
  }
  upgraded
}

test "an app that is behind is restarted and its version rewritten" {
  test.fake_fs({ "/apps/api/VERSION": "1.2.0\n", "/apps/web/VERSION": "1.3.0\n" })
  test.fake_http("https://releases.example.com/*", Ok({ status: 200, body: "1.3.0" }))
  test.fake_sh("systemctl restart *", Ok(""))
  inspect(fs.glob("/apps/*") |> ok, want="[ \"/apps/api\", \"/apps/web\" ]")
  inspect(upgrade(), want="[ \"api\" ]")
}
```

`api` is behind, so it is restarted by the fake and its `VERSION` rewritten in the tree, and `web` is left alone.

Full rules: [declarations](reference.md#51-declarations), [packages](reference.md#121-packages), [tests](reference.md#19-tests), [snapshots](reference.md#195-snapshots-and-example-tests), [fakes](reference.md#196-fakes).

### 13.5 A struct or a map

Two types hold several values under names. Pick by what the names are:

- **A struct** when the names are fixed, and known when you write the code. Each field has its own type, and a misspelt field is a load error. `Check` and `Site` are structs. A list of structs, such as `CHECKS`, holds records. A struct constant may also be written as a settings body, as an agent is, with code of its own in its proc fields, below.
- **A `map`** when the names are data. Its type names its key and its value: a key is a `str`, `map[str, int]`, or a member of an enum whose members carry no values, `map[Target, int]`, and every value has the value type. Reading a key gives a `V?`, since the key may be missing. `map.has_key` asks whether it holds a key, `map.delete(mut m, key)` removes one from a map a local holds, `len` counts its entries, and `for name, value in m` walks it in key order. `map.keys` lists its keys in that order and `map.values` its values. `list.contains` asks the same of a `list` of plain values, and `list.sort`, `list.reverse`, `list.unique` and `list.slice` give a new list from one; `str.slice` cuts a string.
A struct constant written as a settings body is checked at load, and its proc fields hold code of their own:

<!-- validate: decl -->
```afk
Target :: struct {
  host: str,
  retries: int = 3,
  on_done: proc() = quiet,
}

quiet :: proc() {}

STAGING :: Target {
  host "staging.example.com"

  on_done proc() {
    $ ./notify.sh "staging is live — ステージング"
  }
}

PRODUCTION :: Target {
  host    "example.com"
  retries 5
}

deploy_target :: proc(t: Target) {
  match exec(["./deploy.sh", t.host, t.retries |> int.to_str], timeout=30m) {
    Ok(_) => {}
    Err(r) => fail("#{t.host}: #{r.message}")
  }
  t.on_done()
}
```

- A struct constant is a constant, `UPPER_SNAKE`, written as an agent is: a body of settings. `retries` takes its default where a body leaves it out, and `PRODUCTION` leaves `on_done` out, so it runs `quiet`.
- A struct's values are built in code, `Check{ name: "lint", … }`, or declared at the top level, once, as a settings body, and never change.
- The number types are `int` and `float`, and `int(x)` and `float(x)` convert between them. A yes-or-no is a `bool`.

Full rules: [structs](reference.md#25-structs), [settings bodies](reference.md#53-settings-bodies), [lists and maps](reference.md#23-lists-and-maps).

### 13.6 `afk fmt`

`afk fmt` rewrites `.afk` files in the language's one layout, so a diff only ever shows a change in meaning. Given this file:

```text
import "svc:manual"
import "ai:claude"
reviewer :: agent(claude) {
  timeout 20m; model "opus"
  allow "Bash(git log *)", "Bash(git diff *)", "Bash(git show *)", "Bash(cargo test *)"
  deny "Edit", "Write"
}
CHANNELS :: { "ops": "#ops", "web-ui": "#web — ウェブ" }
publish :: service(manual) {
  work_dir "/home/you/src/app"
  // Run every slot on the host, with no jail.
  jail unconfined
  on_run proc(_run) {
    status := sh("git status --porcelain")
    match status { Ok(s) => { if s.stdout != "" { fail("the tree is dirty") } }; Err(e) => fail(e.message) }
    match ask reviewer("Review the last commit and post a summary to #{CHANNELS["ops"] ?? "#general"}.") {
      Ok(_) => {}
      Err(e) => fail(e.message)
    }
  }
}
```

it writes:

```afk
import "ai:claude"
import "svc:manual"

reviewer :: agent(claude) {
  timeout 20m
  model   "opus"
  allow   "Bash(git log *)", "Bash(git diff *)", "Bash(git show *)", "Bash(cargo test *)"
  deny    "Edit", "Write"
}

CHANNELS :: { ops: "#ops", "web-ui": "#web — ウェブ" }

publish :: service(manual) {
  work_dir "/home/you/src/app"
  // Run every slot on the host, with no jail.
  jail unconfined

  on_run proc(_run) {
    status := $ git status --porcelain
    match status {
      Ok(s) => { if s.stdout != "" { fail("the tree is dirty") } }
      Err(e) => fail(e.message)
    }
    match ask reviewer(
      "Review the last commit and post a summary to #{CHANNELS["ops"] ?? "#general"}.",
    ) {
      Ok(_) => {}
      Err(e) => fail(e.message)
    }
  }
}
```

- It lays the imports out in sections, std with `afkd` first, then plugins, then the config's own packages, with a blank line between sections. It puts a blank line between declarations of different kinds, and sets each slot apart.
- It puts each of the `;`-separated settings on a line of its own, and aligns the values of consecutive settings.
- It drops a setting's list brackets, and writes a map key that is a name, `ops`, without quotes. `"web-ui"` is not a name, so it keeps them.
- It writes `sh("…")` with one plain string after `:=` as the `$` line that runs the same command. A bare `sh("…")` statement stays, since a `$` line would fail the run where `sh` does not.
- It drops the `return` of a `return value` that ends a proc's body, since a proc returns its last value, and the bare `return` that ends a proc that returns nothing, keeping its comment. An early `return` stays, and so do `return a, b` and `return $ …`. `afk lint` flags each one it drops as `needless-return`.
- A list or parameter list that does not fit in 100 columns breaks into one item per line, as `agent_jail`'s `read_only` does in chapter 12.
- A short block written on one line, such as the `if`, stays on one line.

Lines you lay out by hand go between a `// fmt: off` and a `// fmt: on`, each on a line of its own, and `afk fmt` writes them back exactly as they stand. Here the map stays aligned over four lines, where it would otherwise be put on one:

<!-- validate: decl -->
```afk
// fmt: off
CHANNELS :: {
  ops:      "#ops",
  "web-ui": "#web — ウェブ",
  release:  "#release",
}
// fmt: on

RETRIES :: 3
```

The markers go between whole statements, settings, declarations, list items or map entries. A `// fmt: off` with no `// fmt: on` keeps the rest of its block, or of the file. A marker anywhere else, such as among a call's arguments, is a plain comment, which `afk lint` reports under `fmt-marker`.

It never loads the config, so it formats a file with a load error, but not one that does not parse.

```sh
afk fmt                  # every .afk file under the current directory
afk fmt build            # every .afk file under build/
afk fmt --check .        # change nothing; list what would change, and exit 1 if anything would
```

A walk skips `plugins/`, which holds what `afk install` put there. `afk fmt --check` on the file above prints its path, `./daemon.afk`, and exits `1`, so a CI step that runs `afk fmt --check .` fails until the config is formatted.

Full rules: [`afk fmt`](../cli.md#afk-fmt-path--format-config-files).

### 13.7 The whole config

An uptime check. Every ten minutes it checks each site that is not muted, checks the ones that failed again 30 seconds later, and pages the team of each critical site still down. It is laid out as section 13.4 says: the imports; the `enum` and the `struct` above the constants that use them; the procs, each named `verb_object`; and the service. It declares no jail, queue or agent, so it has no definitions. On the way it uses a `map` and a `list`, and an `if` with `else` inside a `for` … `in` loop.

```afk
import "afkd"
import "std:fs"
import "std:int"
import "std:list"
import "std:map"
import "std:time"
import "svc:interval"

Tier :: enum { Critical, Best_Effort }

Site :: struct {
  name: str,
  url: str,
  tier: Tier,
}

SITES :: [
  Site{ name: "api", url: "https://api.example.com/health", tier: Critical },
  Site{ name: "shop", url: "https://shop.example.com/", tier: Critical },
  Site{ name: "blog", url: "https://blog.example.com/", tier: Best_Effort },
  Site{ name: "docs", url: "https://docs.example.com/ドキュメント/", tier: Best_Effort },
]

TEAMS :: { api: "backend", shop: "payments — 決済" }
MUTED :: ["docs"]

check_site :: proc(site: Site) -> bool {
  r := exec(["curl", "-fsS", "--max-time", "10", "-o", "/dev/null", site.url], timeout=30s)
  match r {
    Ok(_) => true
    Err(_) => false
  }
}

find_down_sites :: proc() -> map[str, str] {
  mut down: map[str, str] = {}
  for site in SITES {
    if MUTED |> list.contains(site.name) {
      $ echo #{site.name} is muted
    } else if !check_site(site) {
      if site.tier == Critical {
        down[site.name] = TEAMS[site.name] ?? "on-call"
      } else {
        $ echo #{site.name} is down, best effort only
      }
    }
  }
  down
}

recheck_down_sites :: proc(down: map[str, str]) -> map[str, str] {
  mut still := down
  for site in SITES {
    if still |> map.has_key(site.name) && check_site(site) {
      map.delete(mut still, site.name)
    }
  }
  still
}

write_report :: proc(down: map[str, str], run: afkd.Run) -> str {
  mut report := "#{int.to_str(len(down))} site(s) down:\n"
  for name, team in down {
    report = "#{report}- #{name}: page #{team}\n"
  }
  path := "#{run.scratch_dir}/down.md"
  match fs.write_file(path, report) {
    Ok() => {}
    Err(err) => fail("cannot write #{err.path}: #{err.message}")
  }
  path
}

uptime :: service(interval) {
  every 10m

  work_dir "/home/you/ops"

  on_run proc(run) {
    mut down := find_down_sites()
    if len(down) > 0 {
      time.sleep(30s)
      down = recheck_down_sites(down)
    }
    if len(down) == 0 {
      return
    }
    report := write_report(down, run)
    $ ./page-on-call.sh #{report}
    fail("#{int.to_str(len(down))} site(s) down")
  }
}
```

With every site unreachable, a run logs `blog is down, best effort only` and `docs is muted`, sleeps, checks `api` and `shop` again, and hands `./page-on-call.sh` the report it wrote:

```text
2 site(s) down:
- api: page backend
- shop: page payments — 決済
```

Then `fail(…)` ends the run as a failure, with the count as its reason.

## 14. Scripts

Not every job needs a daemon. A script is one `.afk` file run once in the terminal, with arguments: the same language, agents and std library, in a file you can keep anywhere.

### 14.1 Writing a script

A file with a `main` proc is a script when you run it. Save this as `hello.afk`:

```afk
import "std:io"

main :: proc() {
  io.println("hello from a script")
}
```

Run it with `afk hello.afk`, and it prints its line and exits 0.

A script that takes arguments names them as `main`'s one parameter. Save this as `do_something.afk`:

```afk
#!/usr/bin/env afk
import "ai:claude"
import "std:git"

reviewer :: agent(claude) { model "opus" }

main :: proc(args: list[str]) {
  if len(args) == 0 { fail("usage: do_something.afk <branch>") }
  // Run the review on the host, with no jail.
  jailed unconfined {
    with git.worktree(args[0] ?? "HEAD") {
      match ask reviewer("Review this branch and summarise the risks.") {
        Ok(review) => $ echo #{review} > "$AFKD_SCRATCH_DIR/review.md"
        Err(e) => fail("reviewer: #{e.message}")
      }
    }
  }
}
```

- `main` takes nothing, `main :: proc()`, or its arguments, `main :: proc(args: list[str])`. It never takes the run.
- `args` is every word after the file's path, as typed, flags included, so `afk do_something.afk -v` hands `main` the `-v`. A script whose `main` takes nothing refuses any: `afk hello.afk x` exits 1 before its first line, with `afk: hello.afk takes no arguments, given 1`.
- `$AFKD_SCRATCH_DIR` is a fresh directory for this run, as in a service, which every command and agent sees. It is removed when `main` returns, and kept when the script fails.
- The file may declare services too. Run by hand, it still runs as a script: each service is skipped, which `afk lint` reports. Loaded by the daemon, by `afk validate` or by `afk reload`, the same file is a daemon config: its services load, and `main` is a proc nobody calls.

### 14.2 Running it

Run it from the repository it reviews:

```sh
afk do_something.afk feature/x
```

Or make it executable, `chmod +x do_something.afk`, and run `./do_something.afk feature/x`: the `#!` line does the same.

- The commands' output goes to the terminal as from a shell, so stdout holds only what the script prints. afk writes on stderr only what went wrong: a command or a call that failed, and the error a failed run ends with.
- `afk -v do_something.afk feature/x` adds afk's narration on stderr: each step the run takes as a line, indented under the proc it ran in, an agent's words beneath its line, and its end line, `reviewer  done in 4m12s, 31 turns, 1.2M tokens, $3.40`. Without `-v` only a failed step is written, with the lines above it. `--log-format json` before the path writes each of afk's lines as a JSON record instead.
- The current directory is where you ran it, so `git.worktree` checks the branch out of that repository.
- Ctrl-C stops it: the running command is stopped, the worktree is removed, and it exits with 130.

Run without a branch, it fails at its first line, exits 1, and says where its scratch directory is:

```text
$ afk do_something.afk
afk: do_something.afk:8: usage: do_something.afk <branch>
afk: the run's scratch dir is kept: /tmp/afkd/scripts/do_something/261023-113340
```

### 14.3 What a script holds

- A script is loaded alone. Other `.afk` files beside it are never read, so scripts kept in one folder never collide.
- It imports std packages and installed plugins, but no package of its own: copy what it needs into the file.
- It declares constants, structs, enums, type aliases, procs, agents and jails. A queue or a `daemon` block is an error in a script. A service is skipped when the file runs by hand, which `afk lint` reports, and a service's own errors are still reported.
- `afkd.reload()` asks your running daemon to reload its config, and gives an `Err` when none is running.
- `afkd.quit()` makes the daemon drain and exit, as stopping it with SIGTERM does.
- `afkd.stop("lunchbox.develop", wait=true)`, `afkd.set_capacity("ops.heavy", 1)` and the other calls that take a service or a lane name it by a string, as `afk stop` and `afk queue` do, and your daemon judges the name: one it has no service by gives an error naming it.
- Each of these calls takes a daemon last, as `daemon`, to act on another machine's daemon the way `afk @orion stop` does. `afkd.connect("orion")` names it, and the password is the one you write as `afkd.connect("orion", password=…)`. A gated daemon's call with none gives an `Err` that says to write one, and never prompts.

This script stops a service on two machines, logging in with the password in `AFKD_PASSWORD`, then reloads the daemon on this one:

```afk
import "afkd"
import "std:env"
import "std:io"

main :: proc(args: list[str]) {
  password := env.get("AFKD_PASSWORD")
  for host in args {
    target := afkd.connect(host, password=password)
    match afkd.stop("lunchbox.develop", wait=true, daemon=target, timeout=30m) {
      Ok() => {}
      Err(stopped) => fail("#{host}: #{stopped.message}")
    }
    io.println("stopped on #{host}")
  }
  match afkd.reload() {
    Ok() => {}
    Err(reloaded) => io.eprintln("reload here: #{reloaded.message}")
  }
}
```

```sh
afk stop_everywhere.afk orion build-box.lan:9000
```

- It can ask you for input through the `io` package, `import "std:io"`: `io.read_line("branch to review: ")` shows its prompt on stderr and returns the line you type. Ctrl-D, or the end of a piped input, gives `nil`, so `echo feature/x | afk review.afk` answers it too. A service has no one to ask, so there it is always `nil`.

This script asks for the branch instead of taking it as an argument:

```afk
import "std:io"

main :: proc() {
  name := io.read_line("branch to review: ") ?? ""
  if name == "" { fail("no branch given") }
  $ git fetch origin #{name}
}
```

- It prints with the same package: `io.println("text")` writes a line to stdout, `io.print` writes its text with no newline, and `io.eprintln` writes a line to stderr. Unlike `$ echo`, nothing goes through a shell, so `$HOME` or a backtick in the text is printed as written. Piped into `head`, the script stops quietly with exit code 0 once `head` has its lines. In a service the same calls write to the run's log, beside the output of its `$` lines.

```afk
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

### 14.4 Its machine, text and data

A script reaches past `afkd` and `io` through more std packages, each imported by its name:

- It can look at the machine it runs on through the `os` package, `import "std:os"`: `os.platform()` is `"linux"`, `"macos"` or `"windows"`, `os.hostname()` is the machine's name, and `os.which("rsync")` is the path of `rsync` on `PATH`, or `nil` when it is not installed. So a script says what is missing before a command fails halfway: `if os.which("rsync") == nil { fail("install rsync first") }`.
- It can tell whether something changed by its checksum, with `std:str` and `std:fs`: `str.sha256(text)` and `fs.sha256(path)` give the checksum `sha256sum` prints, so a script that keeps the last one in a file skips work it has already done. `fs.sha256` reads the file in pieces, so a large archive is fine, and like `fs.read_file` it returns a result, the checksum or its error: `digest := ok(fs.sha256("dist/site.tar")) ?? ""`.
- It reads and writes dates without `date` through the `time` package, `import "std:time"`: `time.format(time.now(), "%y%m%d_%H%M")` stamps a run as `date +%y%m%d_%H%M` would, with the strftime layout `date` takes, in the daemon's time zone. `day := time.weekday(time.now())` is today's `time.Weekday`, `Mon` to `Sun`, the enum a `daily` service's `day` takes, so `day == Sat || day == Sun` is the weekend, `time.today()` is midnight, `time.add(t, 24h)` moves a time and `time.from_unix(seconds)` makes one. `time.parse(text, layout)` reads a date back and, like `fs.read_file`, returns a result: `match time.parse(last.stdout, "%Y-%m-%dT%H:%M:%S%z") { Ok(t) => …; Err(err) => … }`. `time.to_str(t)` writes a reading as the date and time in the daemon's zone, RFC 3339, `2026-10-09T15:16:00+02:00`, and `duration.to_str(d)` from `import "std:duration"` writes a duration in at most its two largest units: `duration.to_str(1h + 59m + 31s)` is `"2h"`. A file that imports `std:duration` cannot have a local called `duration`; write `import "std:duration" as span` to keep the name.

- It ages files without running find in a `$` line through `std:fs`: `fs.stat(path)` gives an entry's `modified` and `changed` times, and `time.since(stat.changed) > 7d` ages a file by when it came into the directory even when its mtime was kept, as a copy that keeps times and an unpacked archive do.

- It matches text without `grep` or `sed` through the `re` package, `import "std:re"`: `re.match(s, pattern=…)` says whether the pattern matches, `re.find_all` lists the matches, or each match's first group, and `re.replace` rewrites them, `$1` naming a group. Each returns a result of its answer or an `re.Error`, so `ids := ok(re.find_all(log, pattern="PROJ-(\\d+)")) ?? [ ]`. A pattern written in the code is checked when the file loads, so a typo such as an unclosed `(` is an error before anything runs.

- It adds up and rounds numbers through the `math` package, `import "std:math"`: `math.sum(oere)` totals a list, `math.min` and `math.max` pick its least and greatest item, and `math.round(float(total) / 100.0, places=2)` shows öre as kronor, rounding half away from zero. Money is best kept as whole öre in an `int` and rounded only to show it, since `0.1 + 0.2` is `0.30000000000000004` in a float. `math.floor`, `math.ceil`, `math.abs` and `math.pow` are there too. None returns an error: `math.min` of an empty list, for one, fails the run.

- It reads and writes comma-separated values through the `csv` package, `import "std:csv"`: `csv.decode(text, sep=";")` reads a price list into a result of one map per row, keyed by the header's names, `csv.decode_rows` gives every row as its fields, and `csv.encode(report)` writes rows back, quoting a field that needs it. A file that is not CSV, such as one with a quote left open, is an `Err` whose error's `line` and `column` say where, and its `message` says so too, so `Err(err) => fail(err.message)` is enough.

- It calls an API without `curl` through the `net` package, `import "std:net"`: `net.http_get(url, headers={ authorization: "Bearer #{token}" })` gives a result of the response, whose `status`, `headers` and `body` it reads, and `json.decode[Repo](resp.body)` reads it as a struct `Repo` that names each of its keys. `net.http_post(url, body)` sends a body, as JSON when it is JSON, and `net.http_request("DELETE", url)` any other method. A 404 is a response, so check `resp.status`; an `Err` is for a request that got no answer, such as a refused connection or a timeout, `30s` unless `timeout=` says otherwise. Inside a `jailed` block whose network list does not name the host and port, nothing is sent and the error says which jail stopped it.

- It builds paths through the `path` package, `import "std:path"`: `path.join([ dir, "logs", name ])` puts one `/` between the parts however each one ends or starts, where `"#{dir}/#{name}"` doubles one or drops one. `path.base(p)`, `path.dir(p)` and `path.ext(p)` take a path apart, `path.abs("notes.md")` is the file in the current directory as a full path, and `path.home() ?? "/tmp"` is the home directory, with a fallback when `HOME` is not set. They read the text alone, so a path need not exist. A file that imports `std:path` cannot have a local called `path`; write `import "std:path" as paths` to keep the name.

- It works on text without `sed`, `cut`, `tr` or `grep` through the `str` package, `import "std:str"`: `str.lines(out)` gives a command's output as its lines, without the `\n` or `\r\n` that ends each one, `str.trim(line)` drops the spaces around one, `str.split(line, ",")` cuts it at every comma and `str.join(fields, " ")` puts the pieces back together. `str.replace(s, "*", "")` replaces every match, `str.contains`, `str.starts_with` and `str.ends_with` look for text, and `str.lower` and `str.upper` change case for any language, `straße` too. `str.from_enum(x)` writes the name of an enum member as text, which `#{…}` takes no enum to give, and for a member that carries values, `Failed("red", 101)`, the name alone, `"Failed"`. None returns an error. A file that imports `std:str` cannot have a local called `str`; write `import "std:str" as text` to keep the name.

- It reads a flag through the `bool` package, `import "std:bool"`: `bool.parse_str(env.get("VERBOSE") ?? "") ?? false` takes `yes`, `On`, `1` or `off` as people write them, with the spaces and newline around them trimmed, and is `nil` for anything else, so the `?? false` picks the default. `bool.from_str` is the strict one: it reads only `true` and `false`, the text `bool.to_str(b)` writes, and gives a result whose `Err` says `not a bool`. `bool.to_str(b)` writes a `bool` back as text. A file that imports `std:bool` cannot have a local called `bool`; write `import "std:bool" as flag` to keep the name.

- It draws random values through the `rnd` package, `import "std:rnd"`: `rnd.uuid_v4()` names a scratch file or a request nobody can guess, `rnd.int(5, 30)` picks a wait from 5 up to but not including 30 seconds, and `rnd.float() < 0.1` samples a tenth of the runs. They draw from the operating system's secure source with no seed, so no two runs draw alike, and none runs in a constant, where a random value is not yet known.

- It sifts and sorts lists of its own types through `std:list`'s functions that take a proc, `import "std:list"`: `list.filter(cards, is_bug)` keeps the items a proc says yes to, `list.sort_by(cards, age)` orders them by the key a proc gives each one, which `list.sort` cannot do for a struct, and `list.map(cards, title)` turns each into what a proc returns. `list.any`, `list.all` and `list.find` ask whether some or every item passes, or which one passes first, and `fn.compose(title, shout)`, from the `fn` package, `import "std:fn"`, makes one proc of two. Each takes a proc by its name, and the types are checked when the file loads, so a `key` that returns a `bool` is an error before anything runs. This script lists the bugs, the youngest first:

```afk
import "std:int"
import "std:io"
import "std:list"

Card :: struct { title: str, labels: list[str], age: int }

is_bug :: proc(c: Card) -> bool { c.labels |> list.contains("bug") }
age :: proc(c: Card) -> int { c.age }

main :: proc() {
  cards := [
    Card{ title: "crash on start — 起動", labels: ["bug"], age: 9 },
    Card{ title: "dark mode", labels: ["feature"], age: 3 },
    Card{ title: "typo in the guide", labels: ["bug", "docs"], age: 2 },
  ]
  for card in cards |> list.filter(is_bug) |> list.sort_by(age) {
    io.println("#{card.title}, #{int.to_str(card.age)} days old")
  }
}
```

### 14.5 Handing its services to the daemon

A file can hold a job you run by hand and the services that run it for you. Save this as `update.afk`:

```afk
#!/usr/bin/env afk
import "svc:manual"

pull :: proc() {
  $ git -C ~/src/afkd pull --ff-only
}

update :: service(manual) {
  on_run proc(_run) {
    pull()
  }
}

main :: proc() {
  pull()
}
```

- `afk update.afk` runs `main`, which pulls at once. It skips `update`, since a script runs no service itself.
- `pull` is an ordinary proc that both share. By hand, `main` cannot name `update`, since the script skips it.

`afk --install update.afk` hands the file to the daemon:

```text
$ afk --install update.afk
installed update.afk as /home/me/.config/afkd/update.afk
Config reloaded · 1 added
update: armed
```

- It copies the file into the daemon's config folder (`~/.config/afkd`), beside `daemon.afk`. It validates the config with the file there, as `afk validate` does.
- A running daemon then reloads and starts the file's services, so `afk run update` runs it by its own name. With no daemon running, the services start with it.
- A service written `autostart false` stays stopped, as it would at boot, until `afk start` arms it.
- It refuses, and copies nothing, when the config does not validate with the file or a file of that name is already there.
- The file joins package main, and each file's `main` is its own, so a second installed file with its own `main` installs beside the first. No other file can call it.

Full rules: [Scripts](reference.md#18-scripts) in the language reference.

## Where next

The guide is complete. From here:

- The [language reference](reference.md) holds every rule this guide leaves out, and every error message.
- The [language overview](overview.md) tours the language one feature at a time, for a reader who knows what they want.
- The [CLI reference](../cli.md) documents every command, and [the configuration reference](../configuration.md) every setting of afkd's features.
- [Writing an afkd plugin](../plugins.md) covers the other side of chapter 12: a tracker, an agent kind or a companion of your own.
- The [gallery](../../examples/gallery/) holds complete configs to copy, one lesson each.

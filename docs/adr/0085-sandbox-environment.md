# ADR-0085 — A sandbox passes on only the environment variables it names

Status: accepted; **implemented**, 2026-11-14.

Scope: adds the environment as a sandbox axis. It decides the open question
[ADR-0008](0008-agent-isolation.md) §12 recorded ("Env/secret confinement"), adds the axis
[ADR-0011](0011-sandbox-composition.md) §4.4 and §10 deferred ("env/secret scrubbing"), and
narrows [ADR-0023](0023-conf-declared-env.md)'s and [ADR-0056](0056-env-var-references-in-config-values.md)'s
statement that a child inherits afkd's whole environment to an unconfined child. The network
([ADR-0084](0084-sandbox-network-lists.md)), the filesystem, the pid namespace and the memory
ceilings are unchanged, and so is what an unconfined spawn inherits. Per
[ADR-0069](0069-no-backward-compat-before-1.0.md), a config whose confined steps leaned on
the inherited environment is not converted: its sandboxes list the names they need.

---

## 1. Context

Every process afkd started inherited the daemon's whole environment, a confined one too:
`SpawnSpec::build` set the run's variables on top of it, and `bwrap` was never given
`--clearenv`. A daemon's environment commonly holds credentials, an agent's OAuth token, a
forge token, a cloud key, and its desktop session's sockets and cookies. So the code a
sandbox exists to confine, a repository's build scripts, its tests and the packages they
pull in, could read every one of them, and with any network list, send them on. The
security review recorded it as an accepted risk of the confinement row, and ADR-0008 §12
and ADR-0011 §4.4 left it for later.

## 2. Decision — `env` lists the names a sandbox passes on

```afk
repo_jail :: sandbox {
  env        "HOME", "PATH", "LANG", "CLAUDE_CODE_OAUTH_TOKEN"
  network    "api.anthropic.com:443"
  read_write "/srv/app"
}
```

- `env` is a sandbox setting, a list of variable names. A command or agent inside the
  sandbox starts with none of the daemon's environment variables but the listed ones, each
  with the daemon's value. A listed name the daemon does not have stays unset.
- **Deny by default.** A sandbox with no `env`, or `env []`, passes none, not even `HOME`
  or `PATH`. No list is built in, so nothing passes that nobody chose.
- **What the config sets is added.** The service's `env { }`, `env.vars(…)`, an `sh` or `$`
  call's `env=`, afkd's `AFKD_SCRATCH_DIR`, `AFKD_INSTANCE` and `AFKD_INSTANCE_COUNT`, a
  trigger's injected variables, an agent kind's own (claude's background-task and Bash
  ceiling switches, codex's `CODEX_HOME`) and the launcher's proxy variables reach the
  child whatever `env` lists: they are values the config or afkd set for the run, not the
  daemon's. Their order is unchanged, and the run's value wins over the daemon's for a name
  both carry.
- **A list of names, not values.** A sandbox's `env` names variables; a service's `env { }`
  is a map that sets values. A map written in a sandbox is a type error.
- **Validation.** An entry is a name, `[A-Za-z_][A-Za-z0-9_]*`, the rule a service's `env`
  keys follow (`afkd_lang::is_env_name`). The checker refuses any other with a hint that
  writes the name meant: `"GH-TOKEN"` hints `write "GH_TOKEN"`, and `"$HOME"` hints
  `write "HOME"`, since an entry names the variable rather than reading it. `afkd-sandbox`
  checks the same rule again at spawn. A second `env` line is set twice, and `env` alone
  does not count as one of `network`, `read_only` and `read_write`, as `memory` and `swap`
  do not.
- **Composition** (ADR-0011): the names every level that sets `env` lists, a level silent
  on `env` inheriting, and none when no level sets it. This is how the network and the
  paths compose: an inner `with sandbox(offline) { … }` that only takes the network away
  keeps its parent's `HOME` and `PATH`. The meet is commutative and associative, and the
  result canonical, sorted without repeats (`ResolvedPolicy::env`).

## 3. Decision — the chokepoint clears and sets; no value in an argv

`ChildProcessGroups::spawn_in_group`, the one path every confined spawn takes (a `$` line,
`sh`, an agent of any kind, a plugin action started under a run's sandbox), reads the
daemon's value of each composed name and hands them to `SpawnSpec::build`, which clears
the command's environment and sets them, then the spec's variables and the launch plan's.
The cleared environment covers the whole launch, `afkd sandbox-net`, `bwrap` and the
program, so the values travel only through the environment, which `/proc/<pid>/environ`
shows to its owner alone. `afkd-sandbox` stays free of I/O: it composes names, and the
effectful crate reads their values.

Since `bwrap` itself now starts without the daemon's `PATH`, the confiner execs it by the
absolute path the daemon found on its own `PATH` when it chose the confiner
(`afkd_app::bwrap_path`, the host lookup that skips an empty or relative entry), and the
same lookup decides whether `bwrap` is available, so selection and launch agree. A confiner
with no `bwrap` fails closed, `afkd cannot find bwrap on its PATH`.

`afkd sandbox-net` reads its own environment, which is now the sandbox's: it sets
`GIT_SSH_COMMAND` unless the step's environment already holds one, which a daemon's own
holds only where `env` lists it.

## 4. Consequences

- A sandbox lists what its runs need from the daemon. An agent's command-line tool is
  started by name, so it needs `PATH`, keeps its login and settings under the home
  directory, so it needs `HOME`, and logs in with the variable its credential is in, such
  as `CLAUDE_CODE_OAUTH_TOKEN`, unless the service's `env` sets it. A locale, `LANG`, keeps
  sorting and tools' output as they were.
- A confined `$` line whose sandbox passes no `PATH` still finds a program in `/usr/bin`
  and `/bin`, through the shell's built-in default search path. That path is the shell's,
  not the daemon's, so "not even `PATH`" does not mean no program is found.
- `os.which` answers from the run's `PATH` or the daemon's, since the engine does not read
  sandbox policy; inside a sandbox that passes no `PATH` it can name a program a command
  will not find. The reference and the language spec say so.
- A `$TOKEN` in a confined `$` line expands only where the sandbox's `env` lists `TOKEN` or
  the config sets it.
- An afkd that itself runs inside a sandbox with a network list tells "inside another list"
  from "inside an empty network" by `AFKD_SANDBOX_PROXY` in its environment; where its own
  sandbox's `env` does not pass that name, a nested list fails closed with the second
  wording. Both refuse the same steps.
- The security review's accepted environment risk of the confinement row is closed.

## 5. Alternatives rejected

- **A default allow list**, such as `HOME`, `PATH` and `LANG`. Every sandbox would pass
  names nobody chose for it, and the list would grow by habit; listing three names is
  cheap.
- **A deny list.** It leaks every name nobody thought of, which is the risk this closes.
- **A silent level as `env []`.** It also fits "only the names both list", but every nested
  sandbox that only narrows the network or the paths would start with no `PATH` or `HOME`
  and repeat its parent's list, and it would compose unlike the other axes.
- **`bwrap --clearenv` with `--setenv NAME VALUE`.** It puts each passed value, a token
  among them, into an argv, which the user's other processes read in `/proc/<pid>/cmdline`,
  and inside the sandbox from `bwrap`'s own pid. It would also leave the launcher with the
  daemon's whole environment.

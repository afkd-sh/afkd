# First try: does an agent's job pass `afkd validate`?

afkd's aim is that an agent writes a job that passes `afkd validate` on the first try. This
directory measures how often that holds, so a change to the language, its error messages or
the docs can be judged against it.

- `tasks/` holds 22 everyday job descriptions, one per file: a nightly build, a board triage, a
  watch on a folder, a scheduled report, and so on. Each one is written the way a user would ask
  and holds no config. Every job can be written with what afkd ships, with no plugin to install.
  A task whose job reads an environment variable ends on a line naming it, such as
  `env: DEPLOY_HOOK_SECRET`. The agent is not handed that line: the description already names
  the variable in the user's words.
- `prompt.md` is the fixed instruction sent to the agent ahead of each description.
- [`tools/first-try`](../../tools/first-try) runs the measurement.

## What the agent is given

Each task runs in a directory of its own, holding:

- `afkd/`: `llms.txt` and every page its *Further reading* list publishes on afkd.sh
  (`docs/getting-started.md`, `docs/concepts.md`, `docs/language/guide.md`,
  `docs/language/reference.md`, `docs/language/idioms.md`, `docs/language/overview.md`,
  `docs/configuration.md`, `docs/cli.md`, `docs/plugins.md`, `docs/glossary.md`), with
  `examples/README.md`, `examples/gallery/` and `examples/tour/`. They keep their repo paths, so
  their links resolve. `docs/adr/` is left out: it needs the checkout, so a user's agent has
  neither.
- `job/`, empty. The agent writes the job as `job/daemon.afk`.

The agent reads the description on stdin after `prompt.md`, without its `env:` line. It cannot
run commands, so it cannot run `afkd validate` itself, and the verdict is its first try.

## What the agent is cut off from

The score must not depend on whose machine takes it, or two results cannot be compared. So the
default agent, `claude -p`, is cut off from everything on the host that is not the docs:

| Source | Closed by |
|---|---|
| CLAUDE.md files, user skills, installed plugins, hooks, custom commands and agents | `--safe-mode` |
| MCP servers | `--safe-mode` and `--strict-mcp-config`, with no `--mcp-config` |
| Auto-memory | `CLAUDE_CODE_DISABLE_AUTO_MEMORY=1` in the agent's environment |
| The afkd checkout, through CLAUDE.md walk-up or project memory | each agent's directory is under a temp dir outside any git work tree; the tool refuses an `--out` inside one |
| Settings files, tools that run code, WebFetch, and files outside its directory | `--restricted` and `--tools Read,Glob,Grep,Write` |

The agent keeps its own login, which is why it is not run with `--bare`: that flag reads only
`ANTHROPIC_API_KEY`. `tools/first-try --print-agent-argv` prints the exact command and the
environment it adds.

An agent passed with `--agent` gets the same directory, stdin and environment, and nothing
more. A result taken with one is comparable only if it closes the same sources.

The one afkd call, `validate`, runs under an empty `AFKD_HOME` inside the work dir, so the
operator's config and installed plugins play no part either. Each variable the task's `env:`
line names is set for that call to `0123456789abcdef0123456789abcdef`, the placeholder afkd's
own doc checks give a secret. It is 32 characters, so a webhook secret loads without a warning.
A job that fails the load when its secret is unset, as the docs teach, then loads, as it does
on the machine that runs it.

## Running it

It needs a logged-in `claude` on `PATH`. Each run is 22 agent sessions, which takes a while and
spends money, so it is in no gate and `cargo test` never runs it.

```sh
tools/first-try                    # every task, claude's default model
tools/first-try --model sonnet     # every task, that model
tools/first-try 03-watch-rebuild   # the named tasks only
```

| Flag | Default | |
|---|---|---|
| `--model M` | claude's own default | the model passed to claude |
| `--afkd PATH` | this checkout's, built with `cargo build --locked -p afkd` | the afkd that validates |
| `--out DIR` | a new `afkd-first-try-*` dir in the system temp dir | where the work happens, outside any git work tree; it must not exist or be empty |
| `-j N` | 4 | tasks run at once |
| `--timeout S` | 1200 | seconds an agent gets |
| `--tasks DIR` | `evals/first-try/tasks` | the task set |
| `--agent CMD` | the claude command above | another agent, split like a shell line |
| `--print-agent-argv` | | print the agent command, then exit |

The work dir is kept after the run. It holds `report.md`, and one `tasks/<slug>/` per task with
the job the agent wrote, `agent.log` and `validate.log`.

## Reading the report

The report goes to stdout and to `report.md`. Its first line is the score, as in this made-up one:

```text
first-try: 17/21 passed, 1 not measured — afkd 406dc0de, agent claude (model claude-opus-5-5), 2026-11-01 18:00 UTC
```

- A job **passes** when `afkd validate job/daemon.afk` exits 0. Warnings do not count against
  it. Validate runs once for each job.
- A job **fails** when validate exits non-zero, when the agent wrote no `job/daemon.afk`, or
  when the agent ran out of time. The report shows each failed job under `## <slug> — <reason>`,
  with validate's errors or the agent's last words.
- A job is **not measured** when its agent errored: it exited non-zero, or its JSON result says
  `"is_error": true`. A lapsed login, an API error or an outage lands here. None of them says
  anything about the language, so the job is left out of the count and listed at the end with
  the agent's message. When no job was measured, the tool exits 2 with
  `first-try: no job was measured: <reason>`, so a missing login never reads as a score.

The model in the first line is the one claude reports using, or the one `--model` named.

Read a passed job and a failed one before trusting a score: open `tasks/<slug>/job/daemon.afk`,
run `afkd validate` on it by hand, and check it does what its task asks. Validate checks that a
job is well formed, not that it is the job asked for.

## Comparing a change

1. Take a result on the commit before the change and one on the change, with the same `--model`
   and the same tasks. Name the model: claude's default can move between the two runs.
2. Compare the first lines. Agents are not deterministic, so a difference of a job or two is
   noise. A change worth claiming moves the score by more, or turns a failure that repeated
   across runs into a pass.
3. Compare the failures too: the same error on several tasks points at the docs or the error
   message that misled the agent.

Changing a task or `prompt.md` starts a new series. Results taken on different task sets are
not comparable.

## Recording a result

A build run holds no agent credential, so every result is taken by a person, outside the
pipeline. Post the report on the issue that made the change, or on the issue that asked for the
measurement: the whole report, failures included. Then add one row to the table below. The row
and the issue comment record the same run; the comment is the full record, and the row is its
summary.

| Date | Commit | Model | Passed | Not measured | Issue |
|---|---|---|---|---|---|

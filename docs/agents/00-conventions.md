# Rules for every change

These hold whatever a change touches. *No hacks* comes before every other rule of the
repository. If two other rules conflict, ask which one holds; do not choose one yourself.

## No hacks

Every flag, setting, function, type and code path does what its name says, and nothing else. A
hack does something else too, or hides that the design does not fit. Examples are a special
case for one caller, a setting that also changes a second thing, a value that means something
its type does not say, a wait in place of a signal, and a branch that only a test takes.

- Change the design that makes the hack look necessary. If that is more than the change can
  hold, the design is an issue of its own and comes first.
- A hack in something the change edits anyway is removed in the same change. Any other hack
  gets an issue of its own.
- If a check refuses correct code, fix the check. Do not bend the code to satisfy it.
- No setting, comment or note makes a hack permitted.

## Tidy what you touch

- A change tidies each function, type, constant, comment and `use` block that it edits: a stale
  comment, a helper written twice, a name that no longer fits, a function with two jobs, a test
  that asserts nothing.
- It leaves the rest of the file alone. A fault in other code gets an issue of its own, so a
  change stays one piece of work.
- A small fault is still a fault. The change that has it fixes it.
- Code that breaks a rule is not a pattern to copy, however much of it there is.

## Finish what you start

- A change does all that was asked for, and nothing that was not.
- It leaves no stub, no `TODO`, no dead code and no branch that cannot be reached.
- It updates each doc and decision record that it makes untrue. Search for every name that it
  changes or removes.
- An issue that a change leaves behind stands on its own. It says what is wrong, as it was
  measured, what is true when it is done, and how to check that.

## Language

- Write American English in code, comments, docs, messages and commits: `color`, `behavior`,
  `canceled`, `license`. Much of the older text is British. A change respells the text that it
  edits and no other text, so no change is made only to respell.
- A name in the afk language, a setting, a file format or a program's output is respelled only
  as a change to that surface, never in passing.
- Write simple technical English: short sentences with one idea each, the active voice and the
  present tense. Use no idioms.
- Use one word for one thing: the word that [the glossary](../glossary.md) gives.
- Say what something is or does. A denial belongs in the text only where a reader would expect
  the opposite.

## What stays out of the repository

Nothing outside the repository is named in it: not in code, tests, fixtures, docs, file names or
commit messages. So it holds:

- no other project or product, and no person, apart from the author that git records;
- no machine, host name, address, hardware or home directory that exists;
- no plan or discussion of the work: no tracker, board, card, issue, list or chat message;
- nothing about how a change was made or reviewed. Write "a review", not who does it;
- no secret, e-mail address or data of a real user, and no settings of one person's editor.

An example uses a value that is clearly made up, such as `ENG-123` or `example.com`. A service,
a tool or a vendor that afkd itself works with is named where afkd works with it, and an
official source that a rule follows is named and linked where the rule is.

## Building and testing

- Build and test with cargo as you go. [`20-tests.md`](20-tests.md) says how to run one test.
- `tools/gate` is green before a change is done. It checks the format, runs clippy, builds the
  docs, builds the code and runs the tests, in the usual `target/`. `tools/bcx` does the same
  from a cold tree, as CI does. Both skip the adversarial cases, which CI and
  `tools/timing-tests` run.
- `tools/gate` and `tools/bcx` run in the foreground, as one call with a limit of an hour.
- Only a process that must keep running while you work on, such as a server, runs detached. It
  writes its pid to a file and its exit status to its log. Wait for it in a loop with a limit,
  by the `EXIT=` line or by `kill -0 "$(cat PIDFILE)"`:

  ```sh
  setsid nohup sh -c 'CMD; echo "EXIT=$?"' > LOG 2>&1 & echo $! > PIDFILE
  for i in $(seq 1 120); do grep -q '^EXIT=' LOG && break; sleep 5; done; tail -n 5 LOG
  kill -- -"$(cat PIDFILE)"   # to stop it early, with its children
  ```

- Never wait for or stop a process with `pgrep -f` or `pkill -f`. They match the command line of
  the shell that runs the wait, so the loop never ends.

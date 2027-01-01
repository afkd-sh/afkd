# Rules for the tests

## What gets a test

- New behavior gets a test that fails without it.
- A bug fix starts with the test that shows the bug. Run it on the code without the fix and see
  it fail for the reason the bug gives, then fix the code until it passes.
- A change that a user can observe, such as the dashboard's drawing and keys, a service's
  states, or what the language accepts, is also tested through the real program: an
  end-to-end test, a PTY session, or a run of `afk validate` or `afk doctor`. A unit test alone
  does not show it. For the dashboard, a PTY session (`script -qec`) on realistic data, or
  `afk trace <run>`, which prints the narration tree, shows more than a canned fixture.
- Two paths that render or fold the same value get a parity test: both read one realistic
  fixture, and the test asserts that they agree. Two expected strings written by hand do not show
  it. Examples are the service peek and the run tree, the backfill on attach and the live stream,
  and a footer and its help legend. `crates/client/src/parity.rs` is the pattern.
- A rule that a program can hold gets a check in the gate.

## Where a test is

- A unit test is in a `tests` module at the end of the file whose code it tests. When code moves
  to another file, its tests move with it.
- A test of a crate from the outside is a file in the crate's `tests/`, listed in its
  `tests/main.rs`. A test that needs the real program is in `crates/cli/tests/`.
- A helper is at the top of the module that uses it. A helper that several crates use is in the
  `testutil` module of the crate whose types it builds.

## What a good test asserts

- It asserts what a caller or a user gets: a value, an error, a file, a line on the screen. It
  does not assert how the code stores or computes it.
- It states the expected value as a literal or takes it from another source. It does not compute
  that value as the code does, and it does not repeat a constant.
- It checks one behavior, and its name says what is true: `a_listed_file_may_not_grow`.
- Its inputs are ones that break things: empty, at the limit and one past it, many lines, wide
  and combining characters, very long, and the error path. Code that renders, parses or formats
  needs them most. `foo` and one short line only repeat what the code already expects.
- It reaches only states that the program can be in.
- Its assertion message says what went wrong, with the values.

## What a test may not do

- Nothing in the product exists only for a test: no parameter, branch, hook or public item. Test
  code is behind a test gate, and a test double goes behind a seam that the product itself uses.
- It does not depend on another test, on the order, or on the machine it runs on. It writes only
  in a temporary directory of its own, and it reaches no network but the loopback.
- It takes the time from a clock that it sets. It waits for an event, with a limit that only
  stops a hang, and never sleeps for a guessed time.
- It is not weakened to pass: no deleted or looser assertion, no new `#[ignore]`, and no skipped
  check. A test that is rewritten or replaced still fails in each case where the old one did.

## Running one test

Each crate has its unit tests in its library and its integration tests in one program,
`<crate directory>_tests`. A name starts with its file:

```sh
cargo test --locked -p afkd-lang --lib -- types::tests::NAME --exact
cargo test --locked -p afkd --test cli_tests -- file_length::NAME --exact
```

`afkd` is the package in `crates/cli`, `xtask` the one in `crates/xtask`, and every other package
is `afkd-<directory>`. Without `--exact`, a part of a name runs every test that holds it.
`tools/tt` runs the full suite.

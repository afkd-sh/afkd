# Rules for a commit

One change is one commit, with its code, its tests and its docs. Each commit builds and is green
by itself. A red tree is never pushed.

## The version

- Every commit raises the patch number of `[workspace.package] version` in `Cargo.toml`:
  `0.1.0`, `0.1.1`, `0.1.2`.
- A commit that breaks an existing install raises the minor number and sets the patch number to
  `0`. It does not raise the patch number too, so the new count starts at `0.X.0`.
  [ADR-0077](../adr/0077-version-numbering.md) says what each number means and what a break is.
- `Cargo.lock` follows in the same commit: `cargo update --workspace` writes the new version of
  afkd's own crates and changes nothing else. Do it before the gate, since every step of the gate
  runs with `--locked`, which refuses a lock file that does not match.

## Before the commit

- Run `cargo fmt --all`, then `tools/gate`. Run `tools/bcx` before the change goes to `master`.
- Read the whole diff. Stage by name what belongs to the change, `Cargo.toml` and `Cargo.lock`
  with it, and nothing else.
- Search the diff and the message for what
  [stays out of the repository](00-conventions.md#what-stays-out-of-the-repository).

## The message

[`CONTRIBUTING.md`](../../CONTRIBUTING.md#working-on-the-code) has its layout, which
`tools/commit-msg` checks. Besides that:

- The type says what the change is to a user of afkd. `feat` adds something they can use, and
  `fix` mends something they can notice. Anything else is `refactor`, `perf`, `test`, `docs`,
  `build`, `ci`, `style` or `chore`. A break has `!` before the colon.
- The scope is the crate, or the crates with a comma between them. A change to the whole
  repository has none.
- The subject says what the code does now, and the body says why. The body does not list the
  files, and it does not tell how the work was done.
- A change to what [afkd.sh](https://afkd.sh) publishes from this repository says so in the body.
- The message stands on its own. It is in simple technical American English, names no issue or
  discussion, and credits no tool.

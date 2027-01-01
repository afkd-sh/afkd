# Rules for a change to afkd

These rules hold for every change to this repository. Read the ones that a change needs before
you write it or judge it:

- [Every change](docs/agents/00-conventions.md): no hacks, tidy what you touch, the language,
  what stays out of the repository, and how to build and test.
- [Code](docs/agents/10-code.md): one job each, state, naming, errors, comments and files.
- [Tests](docs/agents/20-tests.md): what gets a test, and what a good test asserts.
- [Commits](docs/agents/40-commit.md): one commit per change, its version and its message.
- [Review](docs/agents/60-review.md): what a review checks before a change goes in.

[CONTRIBUTING.md](CONTRIBUTING.md) shows the crates, the direction of their dependencies and the
gate. [The glossary](docs/glossary.md) has the one word for each concept, and
[the decision records](docs/adr/README.md) say why afkd is built as it is.

Four rules to know before any other:

- Every flag, setting, function and code path does only what its name says.
- A fault in a change is fixed in that change, however small it is.
- Nothing outside the repository is named in it, and its commit messages are part of it.
- `tools/gate` is green before a change is done.

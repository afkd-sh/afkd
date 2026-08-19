# afkd config — VS Code syntax highlighting

TextMate grammar for the afkd configuration DSL (`workflow` / `service` / `agent` /
`sandbox` blocks, `run_agent` steps, triggers, `@{env:…}` / `@{run:…}` refs,
`"""…"""` prompts). No language server or compiler — pure regex→scope highlighting.

## Files

| File | Role |
| --- | --- |
| `package.json` | Declares the `afkd` language + grammar contribution and file associations. |
| `language-configuration.json` | Comment (`#`) and bracket/quote editor behavior. |
| `afkd.tmLanguage.json` | The grammar (keyword, string, number, interpolation scopes). |

## File association

Bound to the DSL's real filenames — `afkd.conf`, `agents.conf` — plus `*.afkd.conf`
and `*.afkd`, and every `*.conf` under an `afkd/` or `.afkd/` directory
(`**/afkd/*.conf` claims the whole live `~/.config/afkd/` set, fragments included, not
just the root; `**/.afkd/*.conf` keeps ADR-0019's project-relative namespace). It
deliberately does **not** claim all `*.conf`, which is shared with many unrelated
formats.

A config outside those paths — a copy in a repo, or a file in `/tmp` — is still
matched by `firstLine` (`^#!.*\bafkd\b`) if it opens with a `#!/usr/bin/env afkd`
shebang; `#` is a comment to the parser, so the shebang is invisible to the DSL. For
a one-off file with neither a matching path nor a shebang, set the language manually
via the VS Code status-bar language picker (bottom right), or add a
`"files.associations"` entry in your workspace settings.

## Install

From the repo root:

```sh
./tools/vscode          # packages the vsix from source if missing, then installs
```

Then reload the editor: Command Palette → "Developer: Reload Window". The vsix is
a gitignored build artifact, so the first run packages it with `vsce` (needs
node/npx on PATH); later runs reuse it unless you pass `--build`. Use
`CODE=codium ./tools/vscode` for other editors.

Don't symlink the folder into `~/.vscode/extensions` — VS Code registers that as
an "external source" extension and won't bind the grammar reliably. Install the
vsix.

## Repackage (maintainers)

After editing the grammar, force a rebuild:

```sh
./tools/vscode --build   # npx @vscode/vsce package, then install
```

## Known conflict: extensions that grab `.conf`

Some extensions (e.g. `xshrim.txt-syntax`) force every `.conf` file to their own
language on open, which overrides this one — the afkd colors flash in, then revert.
If highlighting won't stick, check for such an extension and drop `.conf` from its
association list (for txt-syntax: remove `.conf` from `txtsyntax.associations` in
settings), or disable it.

## Extending the grammar

The vocabulary mirrors the parser's token sets in
[`crates/config/src/grammar.rs`](../../crates/config/src/grammar.rs) — when a keyword
is added there (a new step, service key, or trigger kind), add it to the matching
pattern in `afkd.tmLanguage.json`.

# afk language — VS Code syntax highlighting

TextMate grammar for the afk language, afkd's hybrid scripting language
(`docs/language/reference.md`). No language server or compiler — pure regex→scope
highlighting, by syntax and case only: a grammar cannot know whether `foo.bar` is a package
proc or a local's field.

It paints `//` and nesting `/* */` comments, the §1.6 reserved words (keywords, definition
kinds, the prelude, and `match` where it opens a match, before the value it matches), the std package names (`fs`, `git`, `env`, `afkd.`,
`claude.`), the primitive types (`str`, `int`, `list[…]`, `result[…]`, …),
the kind in `service(kind)`
(a plugin's dotted kind included), names by their case (types, a capital and a small letter, as `Http_Request`, `HttpRequest` and `HTTPRequest`,
`UPPER_SNAKE` constants, the name before `::`), integers, durations, `true`/`false`,
`"..."` strings and N-backtick multi-line strings with `#{...}` interpolation (`##{` stays
literal), `$` command lines and their `\` continuations as shell (command words, flags,
quotes, `$VAR`s, operators and `# comment`s, with `#{...}` still afkd's), the operators `::`
`:=` `??` `->` `=>` `..<`, plugin imports `"@scope/name"`, and an import's `as`. Setting keys and slot names are not painted: a
key is a bare lower-case word like any call or local, and so is a proc a slot names, as in
`on_run build`.

## Files

| File | Role |
| --- | --- |
| `package.json` | Declares the `afk` language + grammar contribution and file associations. |
| `language-configuration.json` | Comments (`//`, `/* */`) and bracket/quote editor behavior. |
| `afk.tmLanguage.json` | The grammar. A rule afkd's lexer outruns says so in its `comment`. |

## File association

Bound to the language's extension, `*.afk`, and to a first line that is a `#!…afkd`
shebang (`^#!.*\bafkd\b`), which the language allows on line 1 only. For a one-off file
with neither, set the language manually via the VS Code status-bar language picker
(bottom right), or add a `"files.associations"` entry in your workspace settings.

## Install

From the repo root:

```sh
./tools/vscode          # packages the vsix from source if missing, then installs
```

Then reload the editor: Command Palette → "Developer: Reload Window". The vsix is
a gitignored build artifact named by the version in `package.json`,
`afkd-<version>.vsix`. A run packages it with `vsce` when it is missing or when any file
of the extension is newer than it, and otherwise reuses it, so one `./tools/vscode`
always installs what is in the tree. Packaging needs node/npx on PATH: where node comes
from nvm, run it from a login shell. Use `CODE=codium ./tools/vscode` for other editors.

Don't symlink the folder into `~/.vscode/extensions` — VS Code registers that as
an "external source" extension and won't bind the grammar reliably. Install the
vsix.

## Repackage (maintainers)

An edit to the grammar or any other file of the extension repackages on the next
`./tools/vscode` by itself. To force a rebuild anyway:

```sh
./tools/vscode --build   # npx @vscode/vsce package, then install
```

Bump `version` in `package.json` with a release, releasing the CHANGELOG's section with
it, so the editor installs the vsix as an update.

## Extending the grammar

The vocabulary mirrors the language's own tables: §1.6's reserved words
(`afkd_lang::reserved_words()`), the compiled-in trigger kinds (`TRIGGER_KINDS`), the words a
type is spelled with (`afkd_lang::type_words()`) and an import's `as`
(`afkd_lang::IMPORT_AS`). `grammar_covers_the_full_language_vocabulary` in `crates/app` requires
each of them among the grammar's literal words, so a reserved word or kind added to the
language goes red until a rule in `afk.tmLanguage.json` paints it. It also allows no
grammar word outside them and the names the std imports bind (`afkd_lang::std_names(…)`), so
a stale word goes red too. A package's name is painted by its position before a `.`, alike
for every package, so the grammar lists none but `fs`, `git` and `env`, which it paints
wherever they stand.

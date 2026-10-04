# afkd language — VS Code syntax highlighting

TextMate grammar for the afkd language, afkd's hybrid scripting language
(`docs/lang-v2.md`). No language server or compiler — pure regex→scope highlighting, by
syntax and case only: a grammar cannot know whether `foo.bar` is a package proc or a
local's field.

It paints `//` and nesting `/* */` comments, the §2.5 reserved words (keywords, definition
kinds, the prelude), the std package names (`core`, `fs`, `git`, `env`, `daemon.`), the
kind in `service(kind)` / `agent(kind)`
(a plugin's dotted kind included), names by their case (`Ada_Case` types,
`UPPER_SNAKE` constants, the name before `::`), integers, durations, `true`/`false`,
`"..."` strings and N-backtick multi-line strings with `#{...}` interpolation (`##{` stays
literal), `$` command lines and their `\` continuations, the operators `::` `:=` `<-` `??`
`->`, and plugin imports `"@scope/name"`. Setting keys and slot names are not painted: a
key is a bare lower-case word like any call or local.

## Files

| File | Role |
| --- | --- |
| `package.json` | Declares the `afkd` language + grammar contribution and file associations. |
| `language-configuration.json` | Comments (`//`, `/* */`) and bracket/quote editor behavior. |
| `afkd.tmLanguage.json` | The grammar. A rule the spec's lexer outruns says so in its `comment`. |

## File association

Bound to the language's extension, `*.afkd`, and to a first line that is a `#!…afkd`
shebang (`^#!.*\bafkd\b`), which the language allows on line 1 only. For a one-off file
with neither, set the language manually via the VS Code status-bar language picker
(bottom right), or add a `"files.associations"` entry in your workspace settings.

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

## Extending the grammar

The vocabulary mirrors the language's own tables: §2.5's reserved words
(`afkd_lang::reserved_words()`), the compiled-in kinds (`afkd_lang::schema::AGENT_KINDS`,
`TRIGGER_KINDS`) and the names the std imports bind (`afkd_lang::std_names()`). `grammar_covers_the_full_dsl_vocabulary` in `crates/app` diffs them
against the grammar's literal words both ways, so a reserved word or kind added to the
language goes red until a rule in `afkd.tmLanguage.json` paints it.

# Changelog

Entries before 0.15.0 show the language's file extension and scope suffix as 0.15.0 spells
them, `.afk`.

## 0.20.0

- A first line that is a `#!/usr/bin/env afk` shebang claims a file as afk, and an `afkd` one
  no longer does.

## 0.19.0

- A `(` right after a `$` paints as the line's shell text, as it does after a blank: a `$`
  line takes no options, so `$(cd web && make)` is the subshell `$ (cd web && make)` is.

## 0.18.0

- A type's case is a capital first, then letters, digits and `_`, with a small letter among
  them, so `Http_request`, `HTTP_request` and `HTTPRequest` paint as types,
  `entity.name.type.afk`, as `Http_Request` and `HttpRequest` do. A word in capitals only,
  `HTTP_REQUEST`, still paints as a constant.

## 0.17.0

- `agent` is a definition kind again: `agent(claude)` paints as `service(manual)` does, the
  word `storage.type.afk` and its kind `support.class.kind.afk`, and a bare `agent` paints
  as a definition kind. After a `.`, `claude.agent(…)` keeps the ink of a package's member.

## 0.16.0

- The global types are written `list[…]`, `map[…]` and `result[…]`, as the primitives are,
  and each paints right before its `[` as a primitive type does,
  `support.type.primitive.afk`. So does a local named `list` or `map` before an index, which
  nothing in its position tells apart. `List`, `Map` and `Result` paint as any `Ada_Case`
  word does.

## 0.15.0

- The language is afk: its id is `afk`, it claims the `.afk` files, and its grammar's scope is
  `source.afk`, every scope in it ending in `.afk`. A file whose first line is a
  `#!/usr/bin/env afkd` shebang is still claimed, whatever its name.

## 0.14.0

- A `PascalCase` word, `DeployTarget` or `Http2Request`, paints as a type,
  `entity.name.type.afk`, as an `Ada_Case` one does: a type's case is a capital and a small
  letter or digit, then words that each start with a capital, with or without a `_` before it.

## 0.13.0

- `continue`, which goes on with a `for`'s next iteration, paints as `break` does, a
  control keyword.

## 0.12.0

- `fn.partial`, which sets some of a proc's parameters, paints as any package's function
  does: `fn` as a package and `partial` as the name after it.

## 0.11.0

- A `$` line's options, `$(timeout=10m, cwd="web") cargo test`, paint as an interpolation
  does, `meta.interpolation.afk`, a string in them a string, and the command word after them
  as after a bare `$`, `entity.name.function.shell.afk`. `$ (cd web && make)`, with a blank,
  is still a command that starts with a subshell.

## 0.10.0

- A lower-case word before a `.` paints as a package, `support.type.namespace.afk`, by its
  position alone and alike for every package: a std package, an agent kind's or a plugin's.
  The grammar lists no package names but `fs`, `git` and `env`, which paint wherever they
  stand. A local before a `.` paints the same, and a word right after a `.` is no package.

## 0.9.0

- `bind` paints as the prelude's `support.function.afk`, as `sh` does.

## 0.8.0

- `exec` paints as the prelude's `support.function.afk`, as `sh` does.

## 0.7.0

- The global types are written `List[…]`, `Map[…]` and `Result[…]`, and paint as every
  `Ada_Case` type name does, `entity.name.type.afk`. `list`, `map` and `result` are no type
  words any more: before `[` too, each paints as any name.

## 0.6.0

- `Ok` and `Err` are no words of the language any more: a result's members are `.ok(…)` and
  `.err(…)`, which paint as every enum member does, `variable.other.enummember.afk`.

## 0.5.0

- `match` paints as `keyword.control.afk` where it starts a statement, before the value it
  matches; fswatch's `match "…"` setting, a `match :=` local and `re.match` keep the ink.
  `=>` between an arm's pattern and its statement is a `keyword.operator.afk`, and a `$`
  after it opens a command line, as one after `:=`, `=` or `return` does.
- `Ok` and `Err` paint as the prelude's `support.function.afk`, and `result` before `[` as
  the primitive types do.

## 0.4.0

- `agent` is no word of the language any more: a call makes an agent, `claude.agent(…)`, so
  `agent` paints as any name and only `service(…)` holds a kind in its parentheses.

## 0.3.0

- `<-` is no operator of the language any more: an agent is called with its prompt,
  `critic(prompt)`. The `keyword.operator.send.afk` scope goes, so `:=` and the `$` that
  opens a command line are the two operators with scopes of their own.

## 0.2.0

- `:=`, `<-` and the `$` that opens a command line take scopes of their own:
  `keyword.operator.assignment.afk`, `keyword.operator.send.afk` and
  `keyword.operator.shell.afk`. The other operators stay `keyword.operator.afk`. A theme
  that colours `keyword.operator` still colours all of them alike.
- Enum values (`.blocked` where an operand starts, never the `.` of a field or the point in
  `1.5`) are `variable.other.enummember.afk`.
- The primitive types `int`, `float`, `bool`, `string`, `duration`, and `list` / `map`
  before `[`, are `support.type.primitive.afk` wherever a type is written. `int` and `float`
  before `(` stay the prelude's conversion functions, and a package's own proc after a `.`
  (`json.string`) stays plain.
- `..<` is `keyword.operator.afk`, and `as` after an import's path is `keyword.other.afk`.
- `claude.`, `codex.` and `webhook.` are namespaces before a `.`, as `fs.` is, and stay kinds
  inside `service(…)` and `agent(…)`.
- A `$` command line is coloured as shell by rules of the grammar's own: the command word,
  flags, `"…"` and `'…'` quotes, `$VAR` and `${…}`, `|` `&&` `;` `>` and the other operators,
  and a `# comment`. A `#{...}` stays afkd interpolation anywhere in the line, inside shell
  quotes and comments too, and the line paints the same whether or not a shell grammar is
  loaded.

## 0.1.0

- A new grammar for the afk language, written from `docs/lang-design.md` §2: `//` and
  nesting `/* */` comments, the §2.5 reserved words, `service(kind)` / `agent(kind)`
  kinds, names by case, durations, N-backtick multi-line strings, `#{...}` interpolation
  and `##{`, `$` command lines, the `::` `:=` `<-` `??` `->` operators and `"@scope/name"`
  plugin imports. The rules of the language before 1 (`#` comments, `@{...}`, `"""` strings,
  steps, directives and settings keys) are gone.
- Claims `*.afk` files and `#!…afkd` first lines; the `.conf` file names and patterns
  are dropped.
- The editor's comment toggle writes `//` and `/* */`.

## 0.0.1

- Initial release: TextMate syntax highlighting for afkd's language.
- Sync the syntax grammar with the current language vocabulary: every trigger kind
  (`monthly`, `webhook`, `none`, and the forge kinds), the `afkd_reload` step, the
  `worker claude` kind, the `else` control keyword, and the missing
  service/settings/vendor keys (`group`, `icon`, `day`, `id`, `listen`, `session`, and
  the forge settings keys) now highlight; the
  never-real `watch` kind was dropped. An in-tree test now diffs the grammar against
  the parser's own tables, so the two can no longer drift silently.

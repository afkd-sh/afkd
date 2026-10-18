# Changelog

## Unreleased

- `:=`, `<-` and the `$` that opens a command line take scopes of their own:
  `keyword.operator.assignment.afkd`, `keyword.operator.send.afkd` and
  `keyword.operator.shell.afkd`. The other operators stay `keyword.operator.afkd`. A theme
  that colours `keyword.operator` still colours all of them alike.

## 0.1.0

- A new grammar for the v2 config language, written from `docs/lang-v2.md` §2: `//` and
  nesting `/* */` comments, the §2.5 reserved words, `service(kind)` / `agent(kind)`
  kinds, names by case, durations, N-backtick multi-line strings, `#{...}` interpolation
  and `##{`, `$` command lines, the `::` `:=` `<-` `??` `->` operators and `"@scope/name"`
  plugin imports. The v1 rules (`#` comments, `@{...}`, `"""` strings, steps, directives
  and settings keys) are gone.
- Claims `*.afkd` files and `#!…afkd` first lines; the `.conf` file names and patterns
  are dropped.
- The editor's comment toggle writes `//` and `/* */`.

## 0.0.1

- Initial release: TextMate syntax highlighting for the afkd configuration DSL.
- Sync the syntax grammar with the current DSL vocabulary: every trigger kind
  (`monthly`, `webhook`, `none`, and the forge kinds), the `afkd_reload` step, the
  `worker claude` kind, the `else` control keyword, and the missing
  service/settings/vendor keys (`group`, `icon`, `day`, `id`, `listen`, `session`, and
  the forge settings keys) now highlight; the
  never-real `watch` kind was dropped. An in-tree test now diffs the grammar against
  the parser's own tables, so the two can no longer drift silently.

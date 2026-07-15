# Changelog

## 0.0.1

- Initial release: TextMate syntax highlighting for the afkd configuration DSL.
- Sync the syntax grammar with the current DSL vocabulary: every trigger kind
  (`monthly`, `webhook`, `none`, and the forge kinds), the `afkd_reload` step, the
  `worker claude` kind, the `else` control keyword, and the missing
  service/settings/vendor keys (`group`, `icon`, `day`, `id`, `listen`, `session`, and
  the forge settings keys) now highlight; the
  never-real `watch` kind was dropped. An in-tree test now diffs the grammar against
  the parser's own tables, so the two can no longer drift silently.

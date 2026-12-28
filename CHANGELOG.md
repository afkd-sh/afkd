# Changelog

## 1.0.0

The afk language is 1. Nothing before 1 is kept.

- No config in the language before 1, an `afkd.conf` or a `.conf` file it included, is
  read, migrated or aliased; no plugin that speaks a plugin protocol before 2 is loaded; and
  no run directory a service of the language before 1 wrote is renamed into its history now.
  There is no flag, path or setting that turns an older form back on. Rewrite such a config
  in the language the reference states, and reinstall such a plugin from a release that
  speaks plugin protocol 2.
- A plugin at `plugins/<name>/` is no longer loaded: it stops a daemon's start and reload
  until you delete `plugins/<name>/` and install the plugin again, which places it at
  `plugins/@local/<name>/`. Note the `source` its manifest records before you delete it.

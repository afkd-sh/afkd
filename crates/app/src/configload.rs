//! The one place the app loads a config, and so the one place it picks a language
//! (ADR-0083, lang-v2 §21.3): an entry file whose first line that is not blank or a comment
//! opens `package` loads through config language v2 ([`afkd_config::load_v2`]), any other
//! through the v1 loader. Both produce the same [`LoadOutcome`] / [`Config`] /
//! [`ConfigError`], so daemon start, reload, `validate`, `doctor` and the client verbs
//! reach a v2 config through the bodies they already had.
//!
//! The client half ([`client`]) reads only what a client needs: a v1 config's `top`/`keys`
//! blocks as today, or, for a v2 entry file, the settings-only `top.conf` beside it
//! (§17.2). A v2 client never loads the daemon's package tree — the daemon's config is not
//! the client's business.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use afkd_config::{Config, ConfigError, ConfigLoader, ConfigWarning, Finding, LoadOutcome};

use crate::factories::ProviderRegistry;
use crate::paths::{state_dir, RUNS_LEAF};

/// Which language an entry file is written in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Language {
    V1,
    V2,
}

/// The language of the entry file at `path`. A file that cannot be read is v1, whose
/// loader reports it as [`ConfigError::ReadMainConfig`].
pub(crate) fn language(path: &Path) -> Language {
    match std::fs::read_to_string(path) {
        Ok(text) if afkd_config::is_v2_source(&text) => Language::V2,
        _ => Language::V1,
    }
}

/// The collecting load of the config at `path` — every fault, not the first — and the
/// language it was read as.
pub(crate) fn collecting(path: &Path, providers: &ProviderRegistry) -> (LoadOutcome, Language) {
    match language(path) {
        Language::V2 => (load_v2(path, providers), Language::V2),
        Language::V1 => {
            let outcome = ConfigLoader::builder()
                .root(path.to_path_buf())
                .load_collecting();
            (outcome, Language::V1)
        }
    }
}

/// The strict load of the config at `path`: the config and its warnings, or the first
/// fault.
pub(crate) fn strict(
    path: &Path,
    providers: &ProviderRegistry,
) -> Result<(Config, Vec<ConfigWarning>), ConfigError> {
    match language(path) {
        Language::V2 => {
            let outcome = load_v2(path, providers);
            match outcome.errors.into_iter().next() {
                Some(first) => Err(first.error),
                // A v2 load carries a config exactly when it carries no error.
                None => Ok((outcome.config.unwrap_or_default(), outcome.warnings)),
            }
        }
        Language::V1 => ConfigLoader::builder()
            .root(path.to_path_buf())
            .load_with_warnings(),
    }
}

/// What a client verb reads for its defaults (§17.2): the `top` endpoint, password and
/// colour and the keymap, from the file named in [`ClientRead::path`].
#[derive(Debug)]
pub(crate) struct ClientRead {
    /// The client settings, or `None` when the file does not load (the defaults apply).
    pub(crate) config: Option<Config>,
    /// The file the settings came from: `top.conf` beside a v2 entry file, else the entry
    /// file itself. Every client-side message about those settings names it.
    pub(crate) path: PathBuf,
    /// The lines `afkd top` prints before the dashboard about a file it could not fully
    /// read: the §18.1 headline of a bad `color` that was set aside, or of each fault that
    /// made the whole file fall back. Empty for a v1 config, which stays silent as it always
    /// has.
    pub(crate) notices: Vec<String>,
}

/// The client settings for the daemon config at `path`: a v1 config's own `top`/`keys`
/// blocks (a config that does not load is the defaults), or, for a v2 entry file,
/// `<its dir>/top.conf` — absent is the defaults, a bad `color` alone falls back on its
/// own, and any other fault drops the whole file.
pub(crate) fn client(path: &Path) -> ClientRead {
    client_in(path, &process_env)
}

/// [`client`], reading `env.NAME` from `env`.
fn client_in(path: &Path, env: &dyn Fn(&str) -> Option<String>) -> ClientRead {
    if language(path) == Language::V1 {
        return ClientRead {
            config: strict(path, &ProviderRegistry::builtin())
                .ok()
                .map(|(config, _)| config),
            path: path.to_path_buf(),
            notices: Vec::new(),
        };
    }
    let top_conf = path.with_file_name(TOP_CONF);
    match afkd_config::load_top(&top_conf, env) {
        Ok(read) => ClientRead {
            config: Some(Config {
                top: read.top,
                keymap: read.keymap,
                ..Config::default()
            }),
            path: top_conf,
            notices: read.color_fault.into_iter().collect(),
        },
        Err(findings) => ClientRead {
            config: None,
            path: top_conf,
            notices: findings.iter().map(headline).collect(),
        },
    }
}

/// The client file beside a v2 entry file (§17.2).
const TOP_CONF: &str = "top.conf";

/// One line naming `finding`: a v2 fault's §18.1 headline, or `file:line: message` for a
/// `keys` binding the keymap refused in v1's words.
fn headline(finding: &Finding) -> String {
    match &finding.error {
        ConfigError::Lang { .. } => finding.error.to_string(),
        error => format!("{}: {}", finding.location(), error.card_message()),
    }
}

/// The process environment, which `env.NAME` reads.
fn process_env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// The v2 load of `path` against the plugins `providers` carries.
fn load_v2(path: &Path, providers: &ProviderRegistry) -> LoadOutcome {
    let installed = providers.lang_plugins();
    let schemas = LangSchemas {
        plugins: providers.lang_schemas(),
        plugin_skills: providers.plugin_skill_names(),
    };
    let runs_dir = state_dir().map(|state| state.join(RUNS_LEAF));
    afkd_config::load_v2(
        path,
        &afkd_config::V2Options {
            installed: &installed,
            schemas: &schemas,
            env: &process_env,
            runs_dir: runs_dir.as_deref(),
        },
    )
}

/// The app's answer to config language v2's plugin and skill questions (§16.3, §9.1).
///
/// A plugin's schema is its proto 2 manifest's, as discovery read it. A proto 1 manifest
/// declares none, so importing a proto 1 provider is the checker's error, and a proto 1
/// companion has no config schema. A skill resolves when the binary bundles it or an
/// installed plugin supplies it as `<plugin>/<skill>`, the two sources `validate` can
/// prove without touching disk.
struct LangSchemas {
    plugins: BTreeMap<String, afkd_lang::PluginSchema>,
    plugin_skills: Vec<String>,
}

impl afkd_lang::Schemas for LangSchemas {
    fn plugin(&self, install: &str) -> Option<&afkd_lang::PluginSchema> {
        self.plugins.get(install)
    }

    fn has_skill(&self, name: &str) -> bool {
        crate::is_bundled_skill(name) || self.plugin_skills.iter().any(|skill| skill == name)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::ffi::OsStr;

    use afkd_config::{KeyChord, KeyToken, Keymap, Scope};
    use afkd_tui::palette::Palette;

    use super::*;
    use crate::host::{parse_tcp_endpoint, TcpAuth};
    use crate::top::{parse_palette, resolve_target};

    /// The e2e's v2 tree: `main` importing `tools`.
    fn fixture_entry() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../cli/tests/fixtures/v2/afkd.conf")
    }

    /// `files` under a fresh directory; the path of its `afkd.conf`.
    fn tree(files: &[(&str, &str)]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("a temp dir");
        for (rel, text) in files {
            let path = dir.path().join(rel);
            std::fs::create_dir_all(path.parent().expect("a parent")).expect("mk a dir");
            std::fs::write(path, text).expect("write a file");
        }
        let entry = dir.path().join("afkd.conf");
        (dir, entry)
    }

    fn env_of(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let vars: BTreeMap<String, String> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |name| vars.get(name).cloned()
    }

    const V2_MAIN: &str = "#!/usr/bin/env afkd\n// the daemon\npackage main\n\nhello :: service(manual) {\n  on_run {\n    $ true\n  }\n}\n";

    #[test]
    fn the_switch_routes_by_the_entry_files_first_line() {
        let (_dir, v2) = tree(&[("afkd.conf", V2_MAIN)]);
        assert_eq!(language(&v2), Language::V2);
        let (_dir, v1) = tree(&[(
            "afkd.conf",
            "# package main is only a comment here\nservice hello {\n  trigger none\n  run { run_cmd \"true\" }\n}\n",
        )]);
        assert_eq!(language(&v1), Language::V1);
        let (config, _) = strict(&v1, &ProviderRegistry::builtin()).expect("v1 still loads");
        assert_eq!(config.services[0].name, "hello");
        // An unreadable entry is v1's to report.
        let missing = v1.with_file_name("absent.conf");
        assert_eq!(language(&missing), Language::V1);
        assert!(matches!(
            strict(&missing, &ProviderRegistry::builtin()),
            Err(ConfigError::ReadMainConfig { .. })
        ));
    }

    #[test]
    fn strict_and_collecting_agree_on_a_v2_tree() {
        let providers = ProviderRegistry::builtin();
        let (outcome, lang) = collecting(&fixture_entry(), &providers);
        assert_eq!(lang, Language::V2);
        let (config, warnings) = strict(&fixture_entry(), &providers).expect("the tree loads");
        assert_eq!(Some(&config), outcome.config.as_ref());
        assert_eq!(warnings, outcome.warnings);

        let (_dir, broken) = tree(&[
            ("afkd.conf", "package main\n\nimport \"tools\"\n"),
            (
                "tools/tools.conf",
                "package tools\n\nbeat :: service(interval) {\n  evrey 1h\n  on_run {\n    sya()\n  }\n}\n",
            ),
        ]);
        let (outcome, _) = collecting(&broken, &providers);
        assert_eq!(outcome.errors.len(), 2, "{:?}", outcome.errors);
        let first = strict(&broken, &providers).expect_err("the tree is broken");
        assert_eq!(first.to_string(), outcome.errors[0].error.to_string());
        assert_eq!(
            first.to_string(),
            "tools/tools.conf:4:3: error: unknown setting \"evrey\" for service(interval)"
        );
    }

    #[test]
    fn v2_groups_are_packages_and_main_is_top_level() {
        let config = crate::load(fixture_entry(), &ProviderRegistry::builtin()).expect("loads");
        let groups: Vec<(&str, &str)> = config
            .services
            .iter()
            .map(|s| (s.name.as_str(), s.group.as_str()))
            .collect();
        assert_eq!(groups, [("hello", ""), ("tools.beat", "tools")]);
    }

    #[test]
    fn a_v2_daemon_block_feeds_runs_dir_and_bind() {
        let daemon = |block: &str| {
            let (dir, entry) =
                tree(&[("afkd.conf", &format!("{V2_MAIN}\ndaemon {{\n{block}}}\n"))]);
            let config = crate::load(&entry, &ProviderRegistry::builtin())
                .unwrap_or_else(|e| panic!("`{block}` loads: {e}"));
            (dir, entry, config)
        };
        let (_dir, entry, config) = daemon(
            "  runs_dir \"/srv/afkd runs/日本\"\n  listen   \"127.0.0.1:8788\"\n  password \"s3cret ✓\"\n",
        );
        assert_eq!(
            crate::runs_base(&config, None, Path::new("/srv")),
            Path::new("/srv/afkd runs/日本")
        );
        let bind = config.bind.as_ref().expect("a bind block");
        let endpoint = parse_tcp_endpoint(bind, &entry).expect("the endpoint parses");
        assert_eq!(
            endpoint.listen,
            "127.0.0.1:8788".parse().expect("an address")
        );
        assert!(matches!(&endpoint.auth, TcpAuth::Password(p) if &**p == "s3cret ✓"));

        let (_dir, entry, config) = daemon("  listen \"127.0.0.1:8788\"\n  password none\n");
        let bind = config.bind.as_ref().expect("a bind block");
        let endpoint = parse_tcp_endpoint(bind, &entry).expect("the endpoint parses");
        assert!(matches!(endpoint.auth, TcpAuth::Open));
        assert!(config.runs_dir.is_none());
    }

    fn quit_on(keymap: &Keymap, c: char) -> bool {
        let chord = KeyChord {
            ctrl: true,
            key: KeyToken::Char(c),
        };
        keymap.action_for(Scope::Global, chord) == Some("quit")
    }

    #[test]
    fn a_v2_client_reads_top_conf() {
        let (_dir, entry) = tree(&[
            ("afkd.conf", V2_MAIN),
            (
                "top.conf",
                "endpoint \"münchen.example:9000\"\npassword env.AFKD_PASSWORD\ncolor    truecolor\n\nkeys {\n  global   { quit [ \"ctrl-q\" ] }\n  overview { show_info [ ] }\n}\n",
            ),
        ]);
        let client = client_in(&entry, &env_of(&[("AFKD_PASSWORD", "s3cret 日本")]));
        assert!(client.notices.is_empty(), "{:?}", client.notices);
        assert_eq!(client.path, entry.with_file_name("top.conf"));
        let config = client.config.expect("top.conf reads");
        let spec = resolve_target(None, Some(&config));
        assert_eq!(spec.addr.as_deref(), Some("münchen.example:9000"));
        assert_eq!(spec.stored_password.as_deref(), Some("s3cret 日本"));
        assert_eq!(
            parse_palette(
                config.top.as_ref(),
                Some(OsStr::new("truecolor")),
                &client.path
            ),
            (Palette::Rgb, None)
        );
        assert!(quit_on(&config.keymap, 'q'), "the rebind took");
        assert!(
            config
                .keymap
                .chords(Scope::Overview, "show_info")
                .is_empty(),
            "`[ ]` unbinds"
        );

        // No `top.conf`: the defaults, and nothing to say.
        let (_dir, bare) = tree(&[("afkd.conf", V2_MAIN)]);
        let client = client_in(&bare, &env_of(&[]));
        assert!(client.notices.is_empty());
        let config = client.config.expect("the defaults");
        assert_eq!(resolve_target(None, Some(&config)).addr, None);
        assert_eq!(config.keymap, Keymap::default());
    }

    #[test]
    fn a_v1_client_still_reads_its_own_top_and_keys_blocks() {
        let (_dir, entry) = tree(&[
            (
                "afkd.conf",
                "top {\n  endpoint \"orion:9000\"\n  password \"s3cret\"\n}\nkeys {\n  global { quit \"ctrl-q\" }\n}\n",
            ),
            // A v1 config's client ignores a `top.conf` beside it.
            ("top.conf", "endpoint \"elsewhere:1\"\n"),
        ]);
        let client = client_in(&entry, &env_of(&[]));
        assert_eq!(client.path, entry);
        let config = client.config.expect("the v1 config loads");
        assert_eq!(
            resolve_target(None, Some(&config)).addr.as_deref(),
            Some("orion:9000")
        );
        assert!(quit_on(&config.keymap, 'q'));
    }

    #[test]
    fn a_bad_color_in_top_conf_falls_back_alone() {
        let (_dir, entry) = tree(&[
            ("afkd.conf", V2_MAIN),
            (
                "top.conf",
                "endpoint \"h:1\"\npassword env.AFKD_PASSWORD\ncolor    neon\nkeys {\n  global { quit [ \"ctrl-q\" ] }\n}\n",
            ),
        ]);
        let client = client_in(&entry, &env_of(&[("AFKD_PASSWORD", "s3cret")]));
        let top_conf = entry.with_file_name("top.conf");
        assert_eq!(client.path, top_conf);
        assert_eq!(
            client.notices,
            [format!(
                "{}:3:10: error: color has no value \"neon\"",
                top_conf.display()
            )],
            "one line, naming top.conf's `color`"
        );
        let config = client.config.expect("the rest of the file reads");
        let spec = resolve_target(None, Some(&config));
        assert_eq!(spec.addr.as_deref(), Some("h:1"));
        assert_eq!(spec.stored_password.as_deref(), Some("s3cret"));
        // No `color` reached the palette, so it says nothing more.
        assert_eq!(
            parse_palette(
                config.top.as_ref(),
                Some(OsStr::new("truecolor")),
                &client.path
            ),
            (Palette::Ansi, None)
        );
        assert!(quit_on(&config.keymap, 'q'));
    }

    /// A config tree with the proto 2 `@acme/kanban` provider, the proto 2
    /// `@examples/web_ui` companion and the proto 1 `@local/legacy` provider installed
    /// under its `plugins/`, and the registry discovery builds over them — the path daemon
    /// start, reload and `validate` all take.
    fn installed_tree(files: &[(&str, &str)]) -> (tempfile::TempDir, PathBuf, ProviderRegistry) {
        let web_ui = "name = \"@examples/web_ui\"\nversion = \"0.2.0\"\nproto = 2\n\
                      shape = \"companion\"\nsource = \"/src/web_ui\"\nexec = \"web_ui\"\n\
                      [[config.setting]]\nname = \"port\"\ntype = \"int\"\ndefault = 8770\n\
                      [[config.setting]]\nname = \"token\"\ntype = \"string\"\nrequired = true\n";
        let legacy = "name = \"legacy\"\nversion = \"0.3.1\"\nproto = 1\nshape = \"provider\"\n\
                      source = \"/src/legacy\"\nexec = \"afkd-legacy\"\n\
                      [[trigger]]\nkind = \"legacy\"\nsettings = [\"team\"]\n";
        let kanban = crate::manifest_v2::kanban_fixture("@acme/kanban");
        let mut all: Vec<(&str, &str)> = vec![
            ("plugins/@acme/kanban/afkd-plugin.toml", &kanban),
            ("plugins/@examples/web_ui/afkd-plugin.toml", web_ui),
            ("plugins/@local/legacy/afkd-plugin.toml", legacy),
        ];
        all.extend_from_slice(files);
        let (dir, entry) = tree(&all);
        let (plugins, faults) = ProviderRegistry::load_plugins_from(&dir.path().join("plugins"));
        assert!(faults.is_empty(), "{faults:?}");
        (dir, entry, ProviderRegistry::with_plugins(plugins))
    }

    /// Every v2 diagnostic a collecting load of `entry` raised, errors then warnings, in
    /// the §18.1 text form.
    fn rendered(entry: &Path, providers: &ProviderRegistry) -> String {
        let (outcome, lang) = collecting(entry, providers);
        assert_eq!(lang, Language::V2);
        let errors = outcome.errors.iter().map(|f| match &f.error {
            ConfigError::Lang { rendered, .. } => rendered.clone(),
            other => format!("{other}\n"),
        });
        let warnings = outcome.warnings.iter().map(|w| match w {
            ConfigWarning::Lang { rendered, .. } => rendered.clone(),
            other => format!("{other}\n"),
        });
        errors.chain(warnings).collect()
    }

    #[test]
    fn a_proto_2_manifest_types_a_v2_config() {
        // Each schema-driven check the manifest drives, over the real discovery path: an
        // unknown key with its near miss, an enum word outside `values`, a missing required
        // key, a jitter range on a key that takes none, `run.duration` in a pre-run hook,
        // and a companion's config file against its typed `[config]`. Then the import
        // rules: a file that does not import the plugin, a plugin that is not installed,
        // and a proto 1 provider, reported once at its import.
        let (_dir, entry, providers) = installed_tree(&[
            ("afkd.conf", "package main\n\nimport \"board\"\n"),
            (
                "board/cards.conf",
                r##"package board

import "@acme/kanban"

develop :: service(kanban) {
  review_lst   "Ready — 準備"
  discuss_with nobody
  settle       10s to 20s
  on_claim {
    $ echo "claimed after #{run.duration}"
  }
  on_run {
    $ make
  }
}
"##,
            ),
            (
                "board/elsewhere.conf",
                r##"package board

import "@acme/absent"
import "@local/legacy"

stray :: service(kanban.pr) {
  repo "acme/web"
  on_run {
    $ make
  }
}

old :: service(legacy) {
  on_run {
    $ make
  }
}
"##,
            ),
            (
                "plugins/@examples/web_ui.conf",
                "port \"8080\"\ntokn \"s3cret\"\n",
            ),
        ]);
        assert_eq!(
            rendered(&entry, &providers),
            r##"board/cards.conf:5:1: error: missing required setting "board" for service(kanban)
develop :: service(kanban) {
^^^^^^^
board/cards.conf:6:3: error: unknown setting "review_lst" for service(kanban)
  review_lst   "Ready — 準備"
  ^^^^^^^^^^
  hint: did you mean "review_list"?
board/cards.conf:7:16: error: discuss_with has no value "nobody"
  discuss_with nobody
               ^^^^^^
  note: discuss_with takes owner or anyone
board/cards.conf:8:16: error: settle takes no jitter range
  settle       10s to 20s
               ^^^^^^^^^^
  hint: write one duration
board/cards.conf:10:29: error: run.duration is valid only in a post-run hook
    $ echo "claimed after #{run.duration}"
                            ^^^^^^^^^^^^
  note: on_claim is not a post-run hook
board/elsewhere.conf:3:1: error: plugin "@acme/absent" is not installed
import "@acme/absent"
^^^^^^^^^^^^^^^^^^^^^
  hint: `afkd plugins` lists what is installed; `afkd install <source>` adds a plugin
board/elsewhere.conf:4:1: error: plugin "@local/legacy" has no proto 2 manifest
import "@local/legacy"
^^^^^^^^^^^^^^^^^^^^^^
  note: a v2 config reads a plugin's kinds, actions and values from its proto 2 manifest
  hint: `afkd update @local/legacy` once its author ships one
board/elsewhere.conf:6:18: error: unknown service kind "kanban.pr"
stray :: service(kanban.pr) {
                 ^^^^^^^^^
  hint: no plugin named kanban is imported in this file: add import "@acme/kanban"
plugins/@examples/web_ui.conf:1:1: error: missing required setting "token" for plugin @examples/web_ui
port "8080"
^
plugins/@examples/web_ui.conf:1:6: error: expected int, found string
port "8080"
     ^^^^^^
plugins/@examples/web_ui.conf:2:1: error: unknown setting "tokn" for plugin @examples/web_ui
tokn "s3cret"
^^^^
  hint: did you mean "token"?
"##
        );
    }

    #[test]
    fn a_config_the_proto_2_manifest_allows_raises_none_of_its_checks() {
        // The positive twins of the test above. Lang is clean here, but lowering still
        // stops at the hook slots (step 17 runs plugin kinds), so each twin asserts its
        // own diagnostic is absent rather than that the load is.
        let (_dir, entry, providers) = installed_tree(&[
            (
                "afkd.conf",
                r##"package main

import "@acme/kanban"

develop :: service(kanban) {
  board        "Sprint — 監視"
  discuss_with anyone
  min_age      1m to 3m
  on_claim {
    $ echo claimed
  }
  on_done {
    $ echo "done in #{run.duration}"
  }
  on_run {
    $ make
  }
}

reviews :: service(kanban.pr) {
  repo "acme/web"
  on_run {
    $ make review
  }
}
"##,
            ),
            ("plugins/@examples/web_ui.conf", "token \"s3cret — 日本\"\n"),
        ]);
        let rendered = rendered(&entry, &providers);
        for absent in [
            "missing required setting",
            "unknown setting",
            "has no value",
            "takes no jitter range",
            "is valid only in a post-run hook",
            "marks no main service kind",
            "unknown service kind",
            "is the main kind of plugin",
            "has no proto 2 manifest",
            "expected int",
        ] {
            assert!(!rendered.contains(absent), "`{absent}` in:\n{rendered}");
        }
        // What is left is lowering's, not the checker's: the two hook slots.
        let headlines: Vec<&str> = rendered
            .lines()
            .filter(|l| l.contains(": error: "))
            .collect();
        assert_eq!(
            headlines,
            [
                "afkd.conf:9:3: error: trigger hook slot `on_claim` is not lowered yet (step 17)",
                "afkd.conf:12:3: error: trigger hook slot `on_done` is not lowered yet (step 17)",
            ]
        );
    }

    #[test]
    fn a_top_conf_error_outside_color_drops_the_file() {
        for (case, top_conf, notices) in [
            ("a bad endpoint", "endpoint 5\ncolor truecolor\n", 1),
            (
                "a keys collision",
                "color truecolor\nkeys {\n  global { quit [ \"ctrl-x\" ]; reload [ \"ctrl-x\" ] }\n}\n",
                1,
            ),
            ("a parse error", "endpoint \"h:1\"\nkeys {\n", 1),
            ("two faults", "endpoint 5\npassword env.NOPE\ncolor truecolor\n", 2),
        ] {
            let (_dir, entry) = tree(&[("afkd.conf", V2_MAIN), ("top.conf", top_conf)]);
            let client = client_in(&entry, &env_of(&[]));
            assert!(client.config.is_none(), "{case}: the defaults apply");
            assert_eq!(client.notices.len(), notices, "{case}: {:?}", client.notices);
            let shown = entry.with_file_name("top.conf").display().to_string();
            assert!(
                client.notices.iter().all(|n| n.starts_with(&shown)),
                "{case}: each names top.conf: {:?}",
                client.notices
            );
        }
    }
}

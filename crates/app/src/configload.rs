//! The one place the app loads a config, and so the one place it picks a language
//! (ADR-0083, lang-v2 §21.3): an entry file whose name ends in `.afkd` loads through config
//! language v2 ([`afkd_config::load_v2`]), any other through the v1 loader. Both produce the same [`LoadOutcome`] / [`Config`] /
//! [`ConfigError`], so daemon start, reload, `validate`, `doctor` and the client verbs
//! reach a v2 config through the bodies they already had.
//!
//! The client half ([`client`]) reads only what a client needs: a v1 config's `top`/`keys`
//! blocks as today, or, for a v2 entry file, the settings-only `top.afkd` beside it
//! (§17.2), whether or not the entry file itself exists. A v2 client never loads the
//! daemon's package tree — the daemon's config is not the client's business.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use afkd_config::{Config, ConfigError, ConfigLoader, ConfigWarning, Finding, LoadOutcome};

use crate::factories::ProviderRegistry;

/// Which language an entry file is written in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Language {
    V1,
    V2,
}

/// The language of the entry file at `path`, by its extension: `.afkd` is v2. A missing
/// file is v1 whatever its name, so its fault stays the v1 loader's
/// [`ConfigError::ReadMainConfig`]; that goes with v1.
pub(crate) fn language(path: &Path) -> Language {
    if path.extension() == Some(OsStr::new(V2_EXT)) && path.is_file() {
        Language::V2
    } else {
        Language::V1
    }
}

/// The extension of a v2 config file (lang-v2 §2.1).
const V2_EXT: &str = "afkd";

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
    /// The file the settings came from: `top.afkd` beside a v2 entry file (present or not),
    /// else the entry file itself. Every client-side message about those settings names it.
    pub(crate) path: PathBuf,
    /// The lines `afkd top` prints before the dashboard about a file it could not fully
    /// read: the §18.1 headline of a bad `color` that was set aside, or of each fault that
    /// made the whole file fall back. Empty for a v1 config, which stays silent as it always
    /// has.
    pub(crate) notices: Vec<String>,
}

/// The client settings for the daemon config at `path`: a v1 config's own `top`/`keys`
/// blocks (a config that does not load is the defaults), or, for a v2 entry file,
/// `<its dir>/top.afkd` — absent is the defaults, a bad `color` alone falls back on its
/// own, and any other fault drops the whole file.
///
/// The route is the entry file's **name**, never whether it exists: the client machine of
/// a remote daemon holds a `top.afkd` and no `daemon.afkd` (§17.2), and its home still
/// names the v2 entry file ([`entry_in`](crate::paths::entry_in) falls back to a v1
/// `afkd.conf` only when one is there).
pub(crate) fn client(path: &Path) -> ClientRead {
    client_in(path, &process_env)
}

/// [`client`], reading `env.get(name)` from `env`.
fn client_in(path: &Path, env: &dyn Fn(&str) -> Option<String>) -> ClientRead {
    if path.extension() != Some(OsStr::new(V2_EXT)) {
        return ClientRead {
            config: strict(path, &ProviderRegistry::builtin())
                .ok()
                .map(|(config, _)| config),
            path: path.to_path_buf(),
            notices: Vec::new(),
        };
    }
    let top_file = path.with_file_name(TOP_FILE);
    match afkd_config::load_top(&top_file, env) {
        Ok(read) => ClientRead {
            config: Some(Config {
                top: read.top,
                keymap: read.keymap,
                ..Config::default()
            }),
            path: top_file,
            notices: read.color_fault.into_iter().collect(),
        },
        Err(findings) => ClientRead {
            config: None,
            path: top_file,
            notices: findings.iter().map(headline).collect(),
        },
    }
}

/// The client file beside a v2 entry file (§17.2).
const TOP_FILE: &str = "top.afkd";

/// One line naming `finding`: a v2 fault's §18.1 headline, or `file:line: message` for a
/// `keys` binding the keymap refused in v1's words.
fn headline(finding: &Finding) -> String {
    match &finding.error {
        ConfigError::Lang { .. } => finding.error.to_string(),
        error => format!("{}: {}", finding.location(), error.card_message()),
    }
}

/// The process environment, which `env.get(name)` reads.
fn process_env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// The v2 load of `path` against the plugins `providers` carries, warning about each
/// installed manifest's ignored `[[value]]`s.
fn load_v2(path: &Path, providers: &ProviderRegistry) -> LoadOutcome {
    let installed = providers.lang_plugins();
    let schemas = LangSchemas {
        plugins: providers.lang_schemas(),
        plugin_skills: providers.plugin_skill_names(),
        time_zones: Some(afkd_system::wallclock::zone_names()).filter(|names| !names.is_empty()),
    };
    let mut outcome = afkd_config::load_v2(
        path,
        &afkd_config::V2Options {
            installed: &installed,
            schemas: &schemas,
            env: &process_env,
        },
    );
    let dir = path.parent().unwrap_or(Path::new(""));
    for (manifest, install, names) in providers.ignored_value_manifests() {
        outcome
            .warnings
            .push(ignored_values(dir, &manifest, &install, &names));
    }
    outcome
}

/// The warning that the manifest at `manifest`, of plugin `install`, declares the
/// `[[value]]`s `names`, which are not read: a plugin exposes no values (lang-v2 §16.3).
/// Install refuses such a manifest, so only one installed before values went has them,
/// and it still loads. The manifest is shown relative to `dir`, the entry file's, when it
/// is under it.
fn ignored_values(dir: &Path, manifest: &Path, install: &str, names: &[String]) -> ConfigWarning {
    let diagnostic = afkd_lang::Diagnostic::warning(
        afkd_lang::Span::default(),
        format!(
            "plugins expose no values, so `[[value]]` {} is ignored",
            crate::plugins::value_names(names)
        ),
    )
    .hint(format!(
        "update {install} to a release without [[value]]; afkd install and afkd update \
         refuse one"
    ));
    let shown = manifest.strip_prefix(dir).unwrap_or(manifest);
    // Not read: the warning is about the file, not its text.
    let source = afkd_lang::SourceFile::new(shown.display().to_string(), "");
    ConfigWarning::Lang {
        file: manifest.to_path_buf(),
        line: 1,
        message: diagnostic.message.clone(),
        rendered: diagnostic.render(&source),
        json: diagnostic.to_json(&source),
    }
}

/// The app's answer to config language v2's plugin and skill questions (§16.3, §9.1).
///
/// A plugin's schema is its proto 2 manifest's, as discovery read it. A proto 1 manifest
/// declares none, so importing a proto 1 provider is the checker's error, and a proto 1
/// companion has no config schema. A skill resolves when the binary bundles it or an
/// installed plugin supplies it as `<plugin>/<skill>`, the two sources `validate` can
/// prove without touching disk. A `timezone` is judged against the zone database the
/// wall clock resolves it in; a host with no database (no tzdata) lists no zone, and then
/// none is judged.
struct LangSchemas {
    plugins: BTreeMap<String, afkd_lang::PluginSchema>,
    plugin_skills: Vec<String>,
    time_zones: Option<Vec<String>>,
}

impl afkd_lang::Schemas for LangSchemas {
    fn plugin(&self, install: &str) -> Option<&afkd_lang::PluginSchema> {
        self.plugins.get(install)
    }

    fn has_skill(&self, name: &str) -> bool {
        crate::is_bundled_skill(name) || self.plugin_skills.iter().any(|skill| skill == name)
    }

    fn time_zones(&self) -> Option<&[String]> {
        self.time_zones.as_deref()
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
    use crate::testconfig::{v1, write_tree};
    use crate::top::{parse_palette, resolve_target};

    /// The e2e's v2 tree: `main` importing `tools`.
    fn fixture_entry() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../cli/tests/fixtures/v2/daemon.afkd")
    }

    fn env_of(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let vars: BTreeMap<String, String> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |name| vars.get(name).cloned()
    }

    const V2_MAIN: &str = "#!/usr/bin/env afkd\n// the daemon\nimport \"core\"\nimport \"core:manual\"\n\nhello :: service(manual) {\n  on_run(run: core.Run) {\n    $ true\n  }\n}\n";

    #[test]
    fn the_switch_routes_by_the_entry_files_extension() {
        // A `#!` line and a comment above the first declaration are still v2.
        let (_dir, v2) = write_tree(&[("daemon.afkd", V2_MAIN)]);
        assert_eq!(language(&v2), Language::V2);
        let (config, _) = strict(&v2, &ProviderRegistry::builtin()).expect("v2 loads");
        assert_eq!(config.services[0].name, "hello");
        // v2 text in a `.conf` is v1 all the same.
        let dir = tempfile::tempdir().expect("a temp dir");
        let conf = v1::write(dir.path(), "afkd.conf", "hello :: service(manual) { }\n");
        assert_eq!(language(&conf), Language::V1);
        let v1 = v1::write(
            dir.path(),
            "v1.conf",
            "# package main is only a comment here\nservice hello {\n  trigger none\n  run { run_cmd \"true\" }\n}\n",
        );
        assert_eq!(language(&v1), Language::V1);
        let (config, _) = strict(&v1, &ProviderRegistry::builtin()).expect("v1 still loads");
        assert_eq!(config.services[0].name, "hello");
        // A missing entry is v1's to report, whatever its name.
        for name in ["absent.afkd", "absent.conf"] {
            let missing = v1.with_file_name(name);
            assert_eq!(language(&missing), Language::V1, "{name}");
            assert!(
                matches!(
                    strict(&missing, &ProviderRegistry::builtin()),
                    Err(ConfigError::ReadMainConfig { .. })
                ),
                "{name}"
            );
        }
    }

    #[test]
    fn strict_and_collecting_agree_on_a_v2_tree() {
        let providers = ProviderRegistry::builtin();
        let (outcome, lang) = collecting(&fixture_entry(), &providers);
        assert_eq!(lang, Language::V2);
        let (config, warnings) = strict(&fixture_entry(), &providers).expect("the tree loads");
        assert_eq!(Some(&config), outcome.config.as_ref());
        assert_eq!(warnings, outcome.warnings);

        let (_dir, broken) = write_tree(&[
            ("daemon.afkd", "\n\nimport \"tools\"\n"),
            (
                "tools/tools.afkd",
                "import \"core\"; import \"core:interval\"\n\nbeat :: service(interval) {\n  evrey 1h\n  on_run(run: core.Run) {\n    sya()\n  }\n}\n",
            ),
        ]);
        let (outcome, _) = collecting(&broken, &providers);
        assert_eq!(outcome.errors.len(), 2, "{:?}", outcome.errors);
        let first = strict(&broken, &providers).expect_err("the tree is broken");
        assert_eq!(first.to_string(), outcome.errors[0].error.to_string());
        assert_eq!(
            first.to_string(),
            "tools/tools.afkd:4:3: error: unknown setting \"evrey\" for service(interval)"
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
                write_tree(&[("daemon.afkd", &format!("{V2_MAIN}\ndaemon {{\n{block}}}\n"))]);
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

        let (_dir, entry, config) = daemon("  listen \"127.0.0.1:8788\"\n  password nil\n");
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
    fn a_v2_client_reads_top_afkd() {
        let (_dir, entry) = write_tree(&[
            ("daemon.afkd", V2_MAIN),
            (
                "top.afkd",
                "endpoint \"münchen.example:9000\"\npassword env.get(\"AFKD_PASSWORD\") ?? \"REPLACE_ME\"\ncolor    truecolor\n\nkeys {\n  global   { quit [ \"ctrl-q\" ] }\n  overview { show_info [ ] }\n}\n",
            ),
        ]);
        let client = client_in(&entry, &env_of(&[("AFKD_PASSWORD", "s3cret 日本")]));
        assert!(client.notices.is_empty(), "{:?}", client.notices);
        assert_eq!(client.path, entry.with_file_name("top.afkd"));
        let config = client.config.expect("top.afkd reads");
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

        // No `top.afkd`: the defaults, and nothing to say.
        let (_dir, bare) = write_tree(&[("daemon.afkd", V2_MAIN)]);
        let client = client_in(&bare, &env_of(&[]));
        assert!(client.notices.is_empty());
        let config = client.config.expect("the defaults");
        assert_eq!(resolve_target(None, Some(&config)).addr, None);
        assert_eq!(config.keymap, Keymap::default());
    }

    #[test]
    fn a_client_only_home_reads_top_afkd() {
        // The client machine of a remote daemon (§17.2): its home holds `top.afkd` and no
        // `daemon.afkd`. The entry path comes the way the default path composes it, so a home
        // without either entry file still names `daemon.afkd`, and its `top.afkd` is read.
        let (dir, _) = write_tree(&[(
            "top.afkd",
            "// the laptop; the daemon runs on orion\nendpoint \"münchen.example:9000\"\npassword env.get(\"AFKD_PASSWORD\") ?? \"REPLACE_ME\"\ncolor    truecolor\n\nkeys {\n  global   { quit [ \"ctrl-q\" ] }\n  overview { show_info [ ] }\n}\n",
        )]);
        let entry = crate::paths::entry_in(dir.path());
        assert!(!entry.exists(), "no daemon.afkd: {}", entry.display());
        let client = client_in(&entry, &env_of(&[("AFKD_PASSWORD", "s3cret 日本")]));
        assert!(client.notices.is_empty(), "{:?}", client.notices);
        assert_eq!(client.path, dir.path().join("top.afkd"));
        let config = client.config.expect("top.afkd reads without a daemon.afkd");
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
    }

    #[test]
    fn a_leftover_top_conf_is_not_the_client_file() {
        let (_dir, entry) = write_tree(&[
            ("daemon.afkd", V2_MAIN),
            (
                "top.conf",
                "// before v2 took .afkd\nendpoint \"münchen.example:9000\"\ncolor    truecolor\n",
            ),
        ]);
        let client = client_in(&entry, &env_of(&[]));
        assert_eq!(client.path, entry.with_file_name("top.afkd"));
        assert!(client.notices.is_empty(), "{:?}", client.notices);
        let config = client.config.expect("the defaults");
        assert_eq!(resolve_target(None, Some(&config)).addr, None);
    }

    #[test]
    fn a_v1_client_still_reads_its_own_top_and_keys_blocks() {
        // A v1 config's client ignores a `top.afkd` beside it.
        let (dir, _) = write_tree(&[("top.afkd", "endpoint \"elsewhere:1\"\n")]);
        let entry = v1::write(
            dir.path(),
            "afkd.conf",
            "top {\n  endpoint \"orion:9000\"\n  password \"s3cret\"\n}\nkeys {\n  global { quit \"ctrl-q\" }\n}\n",
        );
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
    fn a_bad_color_in_top_afkd_falls_back_alone() {
        let (_dir, entry) = write_tree(&[
            ("daemon.afkd", V2_MAIN),
            (
                "top.afkd",
                "endpoint \"h:1\"\npassword env.get(\"AFKD_PASSWORD\") ?? \"REPLACE_ME\"\ncolor    neon\nkeys {\n  global { quit [ \"ctrl-q\" ] }\n}\n",
            ),
        ]);
        let client = client_in(&entry, &env_of(&[("AFKD_PASSWORD", "s3cret")]));
        let top_file = entry.with_file_name("top.afkd");
        assert_eq!(client.path, top_file);
        assert_eq!(
            client.notices,
            [format!(
                "{}:3:10: error: color has no value \"neon\"",
                top_file.display()
            )],
            "one line, naming top.afkd's `color`"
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
        let (dir, entry) = write_tree(&all);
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
        // key, a jitter range on a key that takes none, a hook the manifest runs before the
        // run naming a run (the item the manifest's own handle type), and a companion's
        // config file against its typed `[config]`. Then the import
        // rules: a file that does not import the plugin, a plugin that is not installed,
        // and a proto 1 provider, reported once at its import.
        let (_dir, entry, providers) = installed_tree(&[
            ("daemon.afkd", "\n\nimport \"board\"\n"),
            (
                "board/cards.afkd",
                r##"import "core"

import "@acme/kanban"

develop :: service(kanban) {
  review_lst   "Ready — 準備"
  discuss_with nobody
  settle       10s~20s
  on_claim(run: core.Run, card: kanban.Card, outcome: core.Outcome) {
    $ echo "claimed #{card.title}"
  }
  on_run(run: core.Run, card: kanban.Card) {
    $ make
  }
}
"##,
            ),
            (
                "board/elsewhere.afkd",
                r##"import "core"

import "@acme/absent"
import "@local/legacy"

stray :: service(kanban.pr) {
  repo "acme/web"
  on_run(run: core.Run, pr: kanban.Pull_Request) {
    $ make
  }
}

old :: service(legacy) {
  on_run(run: core.Run) {
    $ make
  }
}
"##,
            ),
            (
                "plugins/@examples/web_ui.afkd",
                "port \"8080\"\ntokn \"s3cret\"\n",
            ),
        ]);
        assert_eq!(
            rendered(&entry, &providers),
            r##"board/cards.afkd:5:1: error: missing required setting "board" for service(kanban)
develop :: service(kanban) {
^^^^^^^
  hint: add board "…"
board/cards.afkd:6:3: error: unknown setting "review_lst" for service(kanban)
  review_lst   "Ready — 準備"
  ^^^^^^^^^^
  hint: did you mean "review_list"?
board/cards.afkd:7:16: error: discuss_with has no value "nobody"
  discuss_with nobody
               ^^^^^^
  hint: write one of its words, such as discuss_with owner
  note: discuss_with takes owner or anyone
board/cards.afkd:8:16: error: settle takes no jitter range
  settle       10s~20s
               ^^^^^^^
  hint: write one duration
board/cards.afkd:9:12: error: on_claim under service(kanban) takes no run: it runs before any run exists
  on_claim(run: core.Run, card: kanban.Card, outcome: core.Outcome) {
           ^^^^^^^^^^^^^
  hint: write on_claim(card: kanban.Card)
board/elsewhere.afkd:3:8: error: plugin "@acme/absent" is not installed
import "@acme/absent"
       ^^^^^^^^^^^^^^
  hint: `afkd plugins` lists what is installed; `afkd install <source>` adds a plugin
board/elsewhere.afkd:4:1: error: plugin "@local/legacy" has no proto 2 manifest
import "@local/legacy"
^^^^^^^^^^^^^^^^^^^^^^
  note: a v2 config reads a plugin's kinds and actions from its proto 2 manifest
  hint: `afkd update @local/legacy` once its author ships one
board/elsewhere.afkd:6:18: error: unknown service kind "kanban.pr"
stray :: service(kanban.pr) {
                 ^^^^^^^^^
  hint: no plugin named kanban is imported in this file: add import "@acme/kanban"
board/elsewhere.afkd:8:29: error: unknown type "kanban.Pull_Request"
  on_run(run: core.Run, pr: kanban.Pull_Request) {
                            ^^^^^^^^^^^^^^^^^^^
  hint: no plugin named kanban is imported in this file: add import "@acme/kanban"
plugins/@examples/web_ui.afkd:1:6: error: expected int, found string
port "8080"
     ^^^^^^
  note: setting "port" takes an int
  hint: write 8080 without quotes
plugins/@examples/web_ui.afkd:2:1: error: unknown setting "tokn" for plugin @examples/web_ui
tokn "s3cret"
^^^^
  hint: did you mean "token"?
"##
        );
    }

    #[test]
    fn a_config_the_proto_2_manifest_allows_raises_none_of_its_checks() {
        // The positive twins of the test above: each twin's diagnostic is absent, and so
        // is every other — the hook slots lower too.
        let (_dir, entry, providers) = installed_tree(&[
            (
                "daemon.afkd",
                r##"import "core"

import "@acme/kanban"

develop :: service(kanban) {
  board        "Sprint — 監視"
  discuss_with anyone
  min_age      1m~3m
  on_claim(card: kanban.Card) {
    $ echo claimed
  }
  on_done(run: core.Run, card: kanban.Card, outcome: core.Outcome) {
    $ echo "done in #{outcome.duration}"
  }
  on_run(run: core.Run, card: kanban.Card) {
    $ make
  }
}

reviews :: service(kanban.pr) {
  repo "acme/web"
  on_run(run: core.Run, pr: kanban.Pull_Request) {
    $ make review
  }
}
"##,
            ),
            ("plugins/@examples/web_ui.afkd", "token \"s3cret — 日本\"\n"),
        ]);
        let rendered = rendered(&entry, &providers);
        for absent in [
            "missing required setting",
            "unknown setting",
            "has no value",
            "takes no jitter range",
            "too many parameters",
            "marks no main service kind",
            "unknown service kind",
            "is the main kind of plugin",
            "has no proto 2 manifest",
            "expected int",
        ] {
            assert!(!rendered.contains(absent), "`{absent}` in:\n{rendered}");
        }
        let headlines: Vec<&str> = rendered
            .lines()
            .filter(|l| l.contains(": error: "))
            .collect();
        assert_eq!(headlines, Vec::<&str>::new(), "{rendered}");
    }

    #[test]
    fn a_services_env_and_sandbox_cover_its_trigger_hooks() {
        // A service's `env` and `sandbox` cover every slot it has (lang-v2 §12.1): its
        // trigger hooks are confined by its sandbox exactly as `init`/`cleanup` are, and
        // run with its env baseline, which `ServiceRunner::context_for` merges for every
        // body (`service_env_baseline_reaches_every_lifecycle_body`). The sandbox lists no
        // scratch dir and still binds it read-write.
        let (_dir, entry, providers) = installed_tree(&[
            (
                "daemon.afkd",
                r##"import "core"

import "@acme/kanban"

jail :: sandbox {
  read_only [ "/usr/", "/etc/" ]
  network   none
}

develop :: service(kanban) {
  board   "Sprint — 監視"
  env     { HOOK_TAG: "hook ✓ 日本" }
  sandbox jail
  on_claim(card: kanban.Card) {
    $ echo "claimed $HOOK_TAG"
  }
  on_done(run: core.Run, card: kanban.Card, outcome: core.Outcome) {
    $ echo "done $HOOK_TAG"
  }
  on_park(run: core.Run, card: kanban.Card, outcome: core.Outcome) {
    $ echo "parked $HOOK_TAG"
  }
  on_fail(run: core.Run, card: kanban.Card, outcome: core.Outcome) {
    $ echo "failed $HOOK_TAG"
  }
  on_run(run: core.Run, card: kanban.Card) {
    $ make
  }
}
"##,
            ),
            ("plugins/@examples/web_ui.afkd", "token \"s3cret — 日本\"\n"),
        ]);
        let (outcome, _) = collecting(&entry, &providers);
        assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
        let config = outcome.config.expect("the config lowers");
        let develop = config
            .services
            .iter()
            .find(|s| s.name == "develop")
            .expect("develop");
        let env: Vec<(&str, &str)> = develop
            .env
            .iter()
            .map(|b| (b.name.as_str(), b.value.as_str()))
            .collect();
        assert_eq!(env, [("HOOK_TAG", "hook ✓ 日本")]);

        let hooks = crate::service_hooks(develop);
        let names: Vec<&str> = hooks.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(names, ["on_claim", "on_done", "on_park", "on_fail"]);
        for (hook, written) in hooks.iter().zip(&develop.hooks) {
            assert!(
                matches!(
                    hook.body.as_slice(),
                    [afkd_config::Step::InSandbox { name, body }]
                        if name == "jail" && body == &written.body
                ),
                "{} runs inside the service's sandbox: {:?}",
                hook.name,
                hook.body
            );
        }
        let jail = config
            .sandboxes
            .iter()
            .find(|s| s.name == "jail")
            .expect("jail");
        assert_eq!(
            jail.policy.list("read_write"),
            ["@{run:scratch_dir}"],
            "the run's scratch dir, which the sandbox never listed"
        );
    }

    #[test]
    fn a_manifest_still_declaring_a_value_loads_with_a_warning() {
        // A plugin installed before values went keeps its `[[value]]`s: the config still
        // loads, and each such manifest is warned about once, imported or not.
        let value = |name: &str| format!("\n[[value]]\nname = \"{name}\"\ntype = \"string\"\n");
        let tracker = crate::manifest_v2::kanban_fixture("@acme/tracker") + &value("me");
        let spare =
            crate::manifest_v2::kanban_fixture("@acme/spare") + &value("me") + &value("自分");
        let (dir, entry, providers) = installed_tree(&[
            ("plugins/@acme/tracker/afkd-plugin.toml", &tracker),
            ("plugins/@acme/spare/afkd-plugin.toml", &spare),
            ("plugins/@examples/web_ui.afkd", "token \"s3cret\"\n"),
            (
                "daemon.afkd",
                r##"import "core"

import "@acme/tracker"

develop :: service(tracker) {
  board "Board — ボード ✓"
  on_run(run: core.Run, card: tracker.Card) {
    _ = tracker.move_to(card, "In Progress — 進行中\nline two")
  }
}
"##,
            ),
        ]);
        let (outcome, lang) = collecting(&entry, &providers);
        assert_eq!(lang, Language::V2);
        assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
        let warnings: Vec<(PathBuf, usize, String, String)> = outcome
            .warnings
            .iter()
            .map(|w| match w {
                ConfigWarning::Lang {
                    file,
                    line,
                    message,
                    rendered,
                    ..
                } => (file.clone(), *line, message.clone(), rendered.clone()),
                other => panic!("not a lang warning: {other}"),
            })
            .collect();
        let manifest = |install: &str| {
            dir.path()
                .join(format!("plugins/{install}/afkd-plugin.toml"))
        };
        assert_eq!(
            warnings,
            [
                (
                    manifest("@acme/spare"),
                    1,
                    "plugins expose no values, so `[[value]]` `me`, `自分` is ignored".to_string(),
                    "plugins/@acme/spare/afkd-plugin.toml:1:1: warning: plugins expose no \
                     values, so `[[value]]` `me`, `自分` is ignored\n\n^\n  hint: update \
                     @acme/spare to a release without [[value]]; afkd install and afkd update \
                     refuse one\n"
                        .to_string(),
                ),
                (
                    manifest("@acme/tracker"),
                    1,
                    "plugins expose no values, so `[[value]]` `me` is ignored".to_string(),
                    "plugins/@acme/tracker/afkd-plugin.toml:1:1: warning: plugins expose no \
                     values, so `[[value]]` `me` is ignored\n\n^\n  hint: update @acme/tracker to \
                     a release without [[value]]; afkd install and afkd update refuse one\n"
                        .to_string(),
                ),
            ]
        );
    }

    #[test]
    fn leftover_conf_settings_files_are_load_warnings() {
        // What `afkd validate` renders: one warning per file, naming its `.afkd` spelling.
        let (dir, entry, providers) = installed_tree(&[
            ("daemon.afkd", V2_MAIN),
            ("top.conf", "endpoint \"orion:8788\"\n"),
            ("plugins/@examples/web_ui.afkd", "token \"s3cret — 日本\"\n"),
            (
                "plugins/@examples/web_ui.conf",
                "token \"stale\"\nport  9090\n",
            ),
        ]);
        let (outcome, lang) = collecting(&entry, &providers);
        assert_eq!(lang, Language::V2);
        assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
        let warnings: Vec<(PathBuf, String)> = outcome
            .warnings
            .iter()
            .map(|w| match w {
                ConfigWarning::Lang { file, message, .. } => (file.clone(), message.clone()),
                other => panic!("not a lang warning: {other}"),
            })
            .collect();
        assert_eq!(
            warnings,
            [
                (
                    dir.path().join("top.conf"),
                    "the client file is top.afkd, so this file is ignored".to_string()
                ),
                (
                    dir.path().join("plugins/@examples/web_ui.conf"),
                    "a plugin's settings file is plugins/@examples/web_ui.afkd, so this file \
                     is ignored"
                        .to_string()
                ),
            ]
        );
    }

    #[test]
    fn a_top_afkd_error_outside_color_drops_the_file() {
        for (case, top_file, notices) in [
            ("a bad endpoint", "endpoint 5\ncolor truecolor\n", 1),
            (
                "a keys collision",
                "color truecolor\nkeys {\n  global { quit [ \"ctrl-x\" ]; reload [ \"ctrl-x\" ] }\n}\n",
                1,
            ),
            ("a parse error", "endpoint \"h:1\"\nkeys {\n", 1),
            (
                "two faults",
                "endpoint 5\npassword env.get(\"NOPE\")\ncolor truecolor\n",
                2,
            ),
        ] {
            let (_dir, entry) = write_tree(&[("daemon.afkd", V2_MAIN), ("top.afkd", top_file)]);
            let client = client_in(&entry, &env_of(&[]));
            assert!(client.config.is_none(), "{case}: the defaults apply");
            assert_eq!(client.notices.len(), notices, "{case}: {:?}", client.notices);
            let shown = entry.with_file_name("top.afkd").display().to_string();
            assert!(
                client.notices.iter().all(|n| n.starts_with(&shown)),
                "{case}: each names top.afkd: {:?}",
                client.notices
            );
        }
    }
}

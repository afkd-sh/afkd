//! The one place the app loads a config: the entry file through [`afkd_lang::load_v2`], for
//! daemon start, reload, `validate`, `doctor` and the client verbs. The client half
//! ([`client`]) reads only the settings-only `top.afkd` beside the entry file, never the
//! daemon's package tree.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use afkd_engine::host::Host as _;
use afkd_lang::{Config, ConfigError, Finding, LoadOutcome, TopConf};
use afkd_system::host::SystemHost;

use crate::factories::ProviderRegistry;

/// The strict load of the config at `path`: the config, or the first fault. Its lint findings
/// are dropped: only `afkd lint` prints them.
pub(crate) fn strict(path: &Path, providers: &ProviderRegistry) -> Result<Config, ConfigError> {
    strict_as(path, providers, false)
}

/// [`strict`] for a file run by hand, `afkd FILE` (lang-v2 §3.7).
pub(crate) fn strict_script(
    path: &Path,
    providers: &ProviderRegistry,
) -> Result<Config, ConfigError> {
    strict_as(path, providers, true)
}

/// [`strict`], the entry file run by hand when `by_hand`.
fn strict_as(
    path: &Path,
    providers: &ProviderRegistry,
    by_hand: bool,
) -> Result<Config, ConfigError> {
    let outcome = collect(path, providers, by_hand);
    match outcome.errors.into_iter().next() {
        Some(first) => Err(first.error),
        // A load carries a config exactly when it carries no error.
        None => Ok(outcome.config.unwrap_or_default()),
    }
}

/// What a client verb reads for its defaults: the `top` settings and the keymap.
#[derive(Debug)]
pub(crate) struct ClientRead {
    /// The client settings, or `None` when the file does not load (the defaults apply).
    pub(crate) config: Option<Config>,
    /// The file the settings came from, present or not, which every message about them names.
    pub(crate) path: PathBuf,
    /// The lines `afkd top` prints before the dashboard about a file it could not fully read.
    pub(crate) notices: Vec<String>,
}

/// The client settings for the daemon config at `path`, from `top.afkd` beside it: absent
/// is the defaults, a bad `color` alone is set aside, and any other fault drops the file. The
/// entry file need not exist: a remote daemon's client machine holds only `top.afkd`.
pub(crate) fn client(path: &Path) -> ClientRead {
    client_in(path, &process_env)
}

/// [`client`], reading `env.get(name)` from `env`.
fn client_in(path: &Path, env: &dyn Fn(&str) -> Option<String>) -> ClientRead {
    let top_file = top_file(path);
    match afkd_lang::load_top(&top_file, env) {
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

/// `top.afkd` beside the daemon config's entry file `path`, as `afkd lint` reads it: `None`
/// when it holds a fault, which is `afkd top`'s to report. An absent file is the defaults.
pub(crate) fn top(path: &Path) -> Option<TopConf> {
    afkd_lang::load_top(&top_file(path), &process_env).ok()
}

/// The client file beside the entry file.
const TOP_FILE: &str = "top.afkd";

/// The client file `top.afkd` beside the daemon config's entry file `path`.
pub(crate) fn top_file(path: &Path) -> PathBuf {
    path.with_file_name(TOP_FILE)
}

/// One line naming `finding`: a language fault's headline, or `file:line: message` for a
/// refused `keys` binding.
pub(crate) fn headline(finding: &Finding) -> String {
    match &finding.error {
        ConfigError::Lang { .. } => finding.error.to_string(),
        error => format!("{}: {}", finding.location(), error.card_message()),
    }
}

fn process_env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// The collecting load of the config at `path`, every fault rather than the first.
pub(crate) fn collecting(path: &Path, providers: &ProviderRegistry) -> LoadOutcome {
    collect(path, providers, false)
}

/// [`collecting`] for a file run by hand, `afkd FILE`: a `main` proc makes it a script
/// even beside services (lang-v2 §3.7).
pub(crate) fn collecting_script(path: &Path, providers: &ProviderRegistry) -> LoadOutcome {
    collect(path, providers, true)
}

/// [`collecting`], the entry file run by hand when `by_hand`.
fn collect(path: &Path, providers: &ProviderRegistry, by_hand: bool) -> LoadOutcome {
    let installed = providers.plugins.lang_installed();
    let schemas = LangSchemas {
        plugins: providers.plugins.lang_schemas(),
        plugin_skills: providers.plugins.skill_names(),
        time_zones: Some(afkd_system::wallclock::zone_names()).filter(|names| !names.is_empty()),
    };
    afkd_lang::load_v2(
        path,
        &afkd_lang::V2Options {
            installed: &installed,
            schemas: &schemas,
            env: &process_env,
            hostname: &|| SystemHost.hostname(),
            by_hand,
        },
    )
}

/// The app's answers to the language's plugin, skill and timezone questions. A skill resolves
/// when bundled or supplied by an installed plugin, what `validate` can prove without disk; a
/// host with no tzdata lists no zone, and then none is judged.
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

    use afkd_lang::{KeyChord, KeyToken, Keymap, Scope};
    use afkd_tui::palette::Palette;

    use super::*;
    use crate::host::{parse_tcp_endpoint, AuthPolicy};
    use crate::plugins::Plugins;
    use crate::testconfig::write_tree;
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

    const V2_MAIN: &str = "#!/usr/bin/env afkd\n// the daemon\nimport \"afkd\"\nimport \"service:manual\"\n\nhello :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    $ true\n  }\n}\n";

    /// An entry that is not a `.afkd` file — a v1 `afkd.conf`, or a `.conf` holding v2
    /// text, since the rule is the name — is refused by both loads with one
    /// [`ConfigError::NotAfkdFile`], before anything is read. A missing entry is one
    /// [`ConfigError::ReadMainConfig`] naming it, whatever its name, and an `afkd.conf`
    /// beside a missing `daemon.afkd` is not read in its place.
    #[test]
    fn an_entry_that_is_missing_or_not_a_afkd_file_is_one_error() {
        const V1: &str = "# 監視 — the old language\nservice hello {\n  trigger interval { every 1m }\n  run { run_cmd \"echo 日本\" }\n}\n";
        let providers = ProviderRegistry::builtin();
        let (dir, _) = write_tree(&[("afkd.conf", V1), ("v2.conf", V2_MAIN)]);
        for (name, not_afkd) in [
            ("afkd.conf", true),
            ("v2.conf", true),
            ("daemon.afkd", false),
            ("absent.conf", false),
        ] {
            let entry = dir.path().join(name);
            let outcome = collecting(&entry, &providers);
            assert!(outcome.stopped_early, "{name}");
            assert!(
                outcome.config.is_none() && outcome.files.is_empty(),
                "{name}"
            );
            let [finding] = outcome.errors.as_slice() else {
                panic!("{name}: one error, not {:?}", outcome.errors);
            };
            let strict = strict(&entry, &providers);
            if not_afkd {
                assert!(
                    matches!(&finding.error, ConfigError::NotAfkdFile { path } if *path == entry),
                    "{name}: {:?}",
                    finding.error
                );
                assert_eq!(
                    finding.error.card_message(),
                    format!("Not a .afkd config file: {}", entry.display())
                );
                assert!(
                    matches!(strict, Err(ConfigError::NotAfkdFile { .. })),
                    "{name}"
                );
            } else {
                assert!(
                    matches!(&finding.error, ConfigError::ReadMainConfig { path } if *path == entry),
                    "{name}: {:?}",
                    finding.error
                );
                assert!(
                    matches!(strict, Err(ConfigError::ReadMainConfig { .. })),
                    "{name}"
                );
            }
        }
    }

    #[test]
    fn strict_and_collecting_agree_on_a_v2_tree() {
        let providers = ProviderRegistry::builtin();
        let outcome = collecting(&fixture_entry(), &providers);
        let config = strict(&fixture_entry(), &providers).expect("the tree loads");
        assert_eq!(Some(&config), outcome.config.as_ref());

        let (_dir, broken) = write_tree(&[
            ("daemon.afkd", "\n\nimport \"tools\"\n"),
            (
                "tools/tools.afkd",
                "import \"afkd\"; import \"service:interval\"\n\nbeat :: service(interval) {\n  evrey 1h\n  on_run proc(run: afkd.Run) {\n    sya()\n  }\n}\n",
            ),
        ]);
        let outcome = collecting(&broken, &providers);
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
        assert!(matches!(&endpoint.auth, AuthPolicy::Password(p) if &**p == "s3cret ✓"));

        let (_dir, entry, config) = daemon("  listen \"127.0.0.1:8788\"\n  password nil\n");
        let bind = config.bind.as_ref().expect("a bind block");
        let endpoint = parse_tcp_endpoint(bind, &entry).expect("the endpoint parses");
        assert!(matches!(endpoint.auth, AuthPolicy::Open));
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
        assert_eq!(client.notices, [] as [String; 0]);
        let config = client.config.expect("the defaults");
        assert_eq!(resolve_target(None, Some(&config)).addr, None);
        assert_eq!(config.keymap, Keymap::default());
    }

    /// A config tree with the `@acme/kanban` provider and the `@examples/web_ui` companion
    /// installed under its `plugins/`, and the registry discovery builds over them — the path
    /// daemon start, reload and `validate` all take.
    fn installed_tree(files: &[(&str, &str)]) -> (tempfile::TempDir, PathBuf, ProviderRegistry) {
        let web_ui = "name = \"@examples/web_ui\"\nversion = \"0.2.0\"\nproto = 2\n\
                      shape = \"companion\"\nsource = \"/src/web_ui\"\nexec = \"web_ui\"\n\
                      [[config.setting]]\nname = \"port\"\ntype = \"int\"\ndefault = 8770\n\
                      [[config.setting]]\nname = \"token\"\ntype = \"str\"\nrequired = true\n";
        let kanban = crate::manifest_v2::kanban_fixture("@acme/kanban");
        let mut all: Vec<(&str, &str)> = vec![
            ("plugins/@acme/kanban/afkd-plugin.toml", &kanban),
            ("plugins/@examples/web_ui/afkd-plugin.toml", web_ui),
        ];
        all.extend_from_slice(files);
        let (dir, entry) = write_tree(&all);
        let (plugins, faults) = Plugins::load_from(&dir.path().join("plugins"));
        assert!(faults.is_empty(), "{faults:?}");
        (dir, entry, ProviderRegistry::with_plugins(plugins))
    }

    /// Every v2 diagnostic a collecting load of `entry` raised, errors then lint findings, in
    /// the §18.1 text form.
    fn rendered(entry: &Path, providers: &ProviderRegistry) -> String {
        let outcome = collecting(entry, providers);
        let errors = outcome.errors.iter().map(|f| match &f.error {
            ConfigError::Lang { rendered, .. } => rendered.clone(),
            other => format!("{other}\n"),
        });
        let lints = outcome.lints.iter().map(|finding| finding.rendered.clone());
        errors.chain(lints).collect()
    }

    #[test]
    fn a_proto_2_manifest_types_a_v2_config() {
        // Each schema-driven check the manifest drives, over the real discovery path: an
        // unknown key with its near miss, an enum word outside `values`, a missing required
        // key, a jitter range on a key that takes none, a hook the manifest runs before the
        // run naming a run (the item the manifest's own handle type), and a companion's
        // config file against its typed `[config]`. Then the import
        // rules: a file that does not import the plugin, and a plugin that is not
        // installed, reported once at its import.
        let (_dir, entry, providers) = installed_tree(&[
            ("daemon.afkd", "\n\nimport \"board\"\n"),
            (
                "board/cards.afkd",
                r#"import "afkd"

import "@acme/kanban"

develop :: service(kanban) {
  review_lst   "Ready — 準備"
  discuss_with nobody
  settle       10s~20s
  on_claim proc(run: afkd.Run, card: kanban.Card, outcome: afkd.Outcome) {
    $ echo "claimed #{card.title}"
  }
  on_run proc(run: afkd.Run, card: kanban.Card) {
    $ make
  }
}
"#,
            ),
            (
                "board/elsewhere.afkd",
                r#"import "afkd"

import "@acme/absent"

stray :: service(kanban.pr) {
  repo "acme/web"
  on_run proc(run: afkd.Run, pr: kanban.Pull_Request) {
    $ make
  }
}
"#,
            ),
            (
                "plugins/@examples/web_ui.afkd",
                "port \"8080\"\ntokn \"s3cret\"\n",
            ),
        ]);
        assert_eq!(
            rendered(&entry, &providers),
            r#"board/cards.afkd:5:1: error: missing required setting "board" for service(kanban)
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
board/cards.afkd:9:17: error: on_claim under service(kanban) takes no run: it runs before any run exists
  on_claim proc(run: afkd.Run, card: kanban.Card, outcome: afkd.Outcome) {
                ^^^^^^^^^^^^^
  hint: write on_claim proc(card: kanban.Card)
board/elsewhere.afkd:3:8: error: plugin "@acme/absent" is not installed
import "@acme/absent"
       ^^^^^^^^^^^^^^
  hint: `afkd plugins` lists what is installed; `afkd install <source>` adds a plugin
board/elsewhere.afkd:5:18: error: unknown service kind "kanban.pr"
stray :: service(kanban.pr) {
                 ^^^^^^^^^
  hint: no plugin named kanban is imported in this file: add import "@acme/kanban"
board/elsewhere.afkd:7:34: error: unknown type "kanban.Pull_Request"
  on_run proc(run: afkd.Run, pr: kanban.Pull_Request) {
                                 ^^^^^^^^^^^^^^^^^^^
  hint: no plugin named kanban is imported in this file: add import "@acme/kanban"
plugins/@examples/web_ui.afkd:1:6: error: expected int, found str
port "8080"
     ^^^^^^
  note: setting "port" takes an int
  hint: write 8080 without quotes
plugins/@examples/web_ui.afkd:2:1: error: unknown setting "tokn" for plugin @examples/web_ui
tokn "s3cret"
^^^^
  hint: did you mean "token"?
"#
        );
    }

    #[test]
    fn a_config_the_proto_2_manifest_allows_raises_none_of_its_checks() {
        // The positive twins of the test above: each twin's diagnostic is absent, and so
        // is every other — the hook slots lower too.
        let (_dir, entry, providers) = installed_tree(&[
            (
                "daemon.afkd",
                r#"import "afkd"

import "@acme/kanban"

develop :: service(kanban) {
  board        "Sprint — 監視"
  discuss_with anyone
  min_age      1m~3m
  on_claim proc(card: kanban.Card) {
    $ echo claimed
  }
  on_done proc(run: afkd.Run, card: kanban.Card, outcome: afkd.Outcome) {
    $ echo "done in #{outcome.duration}"
  }
  on_run proc(run: afkd.Run, card: kanban.Card) {
    $ make
  }
}

reviews :: service(kanban.pr) {
  repo "acme/web"
  on_run proc(run: afkd.Run, pr: kanban.Pull_Request) {
    $ make review
  }
}
"#,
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
        // body (`context_for_builds_each_runs_context`). The sandbox lists no
        // scratch dir and still binds it read-write.
        let (_dir, entry, providers) = installed_tree(&[
            (
                "daemon.afkd",
                r#"import "afkd"

import "@acme/kanban"

jail :: sandbox {
  read_only [ "/usr/", "/etc/" ]
  network   off
}

develop :: service(kanban) {
  board   "Sprint — 監視"
  env     { HOOK_TAG: "hook ✓ 日本" }
  sandbox jail
  on_claim proc(card: kanban.Card) {
    $ echo "claimed $HOOK_TAG"
  }
  on_done proc(run: afkd.Run, card: kanban.Card, outcome: afkd.Outcome) {
    $ echo "done $HOOK_TAG"
  }
  on_park proc(run: afkd.Run, card: kanban.Card, outcome: afkd.Outcome) {
    $ echo "parked $HOOK_TAG"
  }
  on_fail proc(run: afkd.Run, card: kanban.Card, outcome: afkd.Outcome) {
    $ echo "failed $HOOK_TAG"
  }
  on_run proc(run: afkd.Run, card: kanban.Card) {
    $ make
  }
}
"#,
            ),
            ("plugins/@examples/web_ui.afkd", "token \"s3cret — 日本\"\n"),
        ]);
        let outcome = collecting(&entry, &providers);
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
        let names: Vec<&str> = hooks.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["on_claim", "on_done", "on_park", "on_fail"]);
        for ((name, body), written) in hooks.iter().zip(&develop.hooks) {
            assert!(
                body.sandbox() == Some("jail") && body.code() == written.body.as_deref(),
                "{name} runs inside the service's sandbox: {body:?}",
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

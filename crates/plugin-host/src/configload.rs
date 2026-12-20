//! The one place afkd loads a config: the entry file through [`afkd_lang::load_config_from`]
//! against the installed plugins, for daemon start, reload, `validate`, `doctor` and the
//! install verbs, and a configuration's files held in memory. It sits with the plugins it reads,
//! so the install verbs load the operator's config the way the daemon does.

use std::collections::BTreeMap;
use std::path::Path;

use afkd_engine::host::Host as _;
use afkd_engine::wallclock::ClockZone;
use afkd_lang::{AgentDecl, Config, ConfigError, Finding, LoadOutcome, PackageDoc, Tests, Tree};
use afkd_system::host::SystemHost;
use afkd_system::wallclock::SystemWallClock;
use afkd_wire::paths::ENTRY_FILENAME;

use crate::plugins::Plugins;

/// How a load reads the config: what the entry file is run as, and whether it reads the tests
/// (reference §18, §19). Every load but `afk lint`'s and `afk test`'s skips tests (§12.3).
#[derive(Debug, Clone, Copy)]
pub enum Reading<'a> {
    /// The daemon's: a daemon config, whose tests are skipped.
    Daemon,
    /// The entry file run by hand, `afkd FILE`: a `main` proc makes it a script even beside
    /// services. Its tests are skipped.
    ByHand,
    /// A daemon config whose test files and test blocks are read as `Tests` says.
    Tests(Tests<'a>),
}

impl<'a> Reading<'a> {
    /// Whether the entry file is run by hand.
    #[must_use]
    pub fn by_hand(self) -> bool {
        matches!(self, Self::ByHand)
    }

    /// What the load does with the tests.
    #[must_use]
    pub fn tests(self) -> Tests<'a> {
        match self {
            Self::Daemon | Self::ByHand => Tests::Skip,
            Self::Tests(tests) => tests,
        }
    }
}

/// The strict load of the config at `path`, which knows the agent kinds `agents`: the config,
/// or the first fault. Its lint findings are dropped: only `afk lint` prints them.
///
/// # Errors
///
/// Returns the [`ConfigError`] of the first fault that stops the load.
pub fn strict(
    path: &Path,
    plugins: &Plugins,
    agents: &'static [AgentDecl],
) -> Result<Config, ConfigError> {
    strict_as(path, plugins, agents, Reading::Daemon)
}

/// [`strict`] for a file run by hand, `afkd FILE` (reference §18).
///
/// # Errors
///
/// Returns the [`ConfigError`] of the first fault that stops the load.
pub fn strict_script(
    path: &Path,
    plugins: &Plugins,
    agents: &'static [AgentDecl],
) -> Result<Config, ConfigError> {
    strict_as(path, plugins, agents, Reading::ByHand)
}

/// [`strict`] reading the environment from `env` in place of the process's: what each
/// `env.get(…)` the config evaluates at load gives. A check that must load a config the same on
/// every machine passes one, such as the docs' check environment, [`afkd_lang::fence::doc_env`].
///
/// # Errors
///
/// Returns the [`ConfigError`] of the first fault that stops the load.
pub fn strict_with_env(
    path: &Path,
    plugins: &Plugins,
    agents: &'static [AgentDecl],
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Config, ConfigError> {
    first_fault(collect(
        Tree::Disk,
        path,
        plugins,
        agents,
        Reading::Daemon,
        env,
    ))
}

/// The strict load of a config held in memory, `files` keyed by their `/`-separated path from
/// the config root, whose entry is `daemon.afk`: a configuration's files as the server sends
/// them. Its imports resolve among `files` alone, and nothing is read from disk but the
/// installed plugins.
///
/// # Errors
///
/// Returns the [`ConfigError`] of the first fault that stops the load.
pub fn strict_memory(
    files: &BTreeMap<String, String>,
    plugins: &Plugins,
    agents: &'static [AgentDecl],
) -> Result<Config, ConfigError> {
    first_fault(collect(
        Tree::Memory(files),
        Path::new(ENTRY_FILENAME),
        plugins,
        agents,
        Reading::Daemon,
        &process_env,
    ))
}

/// The plugins `files`, a configuration's files as [`strict_memory`] takes them, import that
/// `plugins` does not hold, sorted and each once: what a joined machine installs before it
/// loads them. A file that does not load still names its imports.
#[must_use]
pub fn missing_plugins(
    files: &BTreeMap<String, String>,
    plugins: &Plugins,
    agents: &'static [AgentDecl],
) -> Vec<String> {
    imported_versions(files, plugins, agents)
        .into_iter()
        .filter_map(|(plugin, version)| version.is_none().then_some(plugin))
        .collect()
}

/// Each plugin `files`, a configuration's files as [`strict_memory`] takes them, import, by the
/// name they import it by, with the version `plugins` holds of it as `afk plugins` shows it,
/// `None` for one it does not hold: what a joined machine tells its server of each configuration.
/// A file that does not load still names its imports.
#[must_use]
pub fn imported_versions(
    files: &BTreeMap<String, String>,
    plugins: &Plugins,
    agents: &'static [AgentDecl],
) -> BTreeMap<String, Option<String>> {
    let outcome = collect(
        Tree::Memory(files),
        Path::new(ENTRY_FILENAME),
        plugins,
        agents,
        Reading::Daemon,
        &process_env,
    );
    outcome
        .imports
        .into_iter()
        .map(|edge| {
            let version = plugins
                .installed_by_install_name(&edge.plugin)
                .map(|installed| installed.version.clone());
            (edge.plugin, version)
        })
        .collect()
}

/// [`strict`], the entry file read as `reading` says.
fn strict_as(
    path: &Path,
    plugins: &Plugins,
    agents: &'static [AgentDecl],
    reading: Reading<'_>,
) -> Result<Config, ConfigError> {
    first_fault(collect(
        Tree::Disk,
        path,
        plugins,
        agents,
        reading,
        &process_env,
    ))
}

/// The strict reading of `outcome`: its config, or its first fault.
fn first_fault(outcome: LoadOutcome) -> Result<Config, ConfigError> {
    match outcome.errors.into_iter().next() {
        Some(first) => Err(first.error),
        // A load carries a config exactly when it carries no error.
        None => Ok(outcome.config.unwrap_or_default()),
    }
}

/// One line naming `finding`: a language fault's headline, or `file:line: message` for any
/// other fault. `afk validate` heads each finding's card with it.
#[must_use]
pub fn headline(finding: &Finding) -> String {
    match &finding.error {
        ConfigError::Lang { .. } => finding.error.to_string(),
        error => format!("{}: {}", finding.location(), error.card_message()),
    }
}

/// The process's own environment, which every load but [`strict_with_env`]'s reads.
fn process_env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// The collecting load of the config at `path`, which knows the agent kinds `agents`: every
/// fault rather than the first.
#[must_use]
pub fn collecting(path: &Path, plugins: &Plugins, agents: &'static [AgentDecl]) -> LoadOutcome {
    collect(
        Tree::Disk,
        path,
        plugins,
        agents,
        Reading::Daemon,
        &process_env,
    )
}

/// [`collecting`] with the test files and test blocks read as `tests` says (reference §19):
/// `afk lint` checks them with [`Tests::Check`], and `afk test` runs them with
/// [`Tests::Run`], whose outcomes are [`LoadOutcome::tests`]; `afk test --update` runs them
/// with [`Tests::Update`], which also finds [`LoadOutcome::wants`]. Every other load skips them.
#[must_use]
pub fn collecting_tests(
    path: &Path,
    plugins: &Plugins,
    agents: &'static [AgentDecl],
    tests: Tests<'_>,
) -> LoadOutcome {
    collect(
        Tree::Disk,
        path,
        plugins,
        agents,
        Reading::Tests(tests),
        &process_env,
    )
}

/// [`collecting`] over a config held in memory, `files` as [`strict_memory`] takes them: every
/// fault rather than the first.
#[must_use]
pub fn collecting_memory(
    files: &BTreeMap<String, String>,
    plugins: &Plugins,
    agents: &'static [AgentDecl],
) -> LoadOutcome {
    collect(
        Tree::Memory(files),
        Path::new(ENTRY_FILENAME),
        plugins,
        agents,
        Reading::Daemon,
        &process_env,
    )
}

/// [`collecting`] for a file run by hand, `afkd FILE`: a `main` proc makes it a script
/// even beside services (reference §18).
#[must_use]
pub fn collecting_script(
    path: &Path,
    plugins: &Plugins,
    agents: &'static [AgentDecl],
) -> LoadOutcome {
    collect(
        Tree::Disk,
        path,
        plugins,
        agents,
        Reading::ByHand,
        &process_env,
    )
}

/// [`collecting`] over `files`, read as `reading` says, each `env.get(…)` it evaluates at load
/// answered by `env`.
fn collect(
    files: Tree<'_>,
    path: &Path,
    plugins: &Plugins,
    agents: &'static [AgentDecl],
    reading: Reading<'_>,
    env: &dyn Fn(&str) -> Option<String>,
) -> LoadOutcome {
    with_options(plugins, agents, reading, env, |opts| {
        afkd_lang::load_config_from(files, path, opts)
    })
}

/// What `afk doc` shows of the config at `path`, which knows the agent kinds `agents`: every
/// std package, then each installed plugin that declares something, by install name, then the
/// config's own packages, `main` first. A `path` that is not a readable `.afk` file adds none,
/// and a config with errors still shows the names it declares.
#[must_use]
pub fn doc_packages(
    path: &Path,
    plugins: &Plugins,
    agents: &'static [AgentDecl],
) -> Vec<PackageDoc> {
    let mut packages = afkd_lang::std_packages(agents);
    packages.extend(afkd_lang::plugin_packages(&plugins.lang_schemas()));
    let config = with_options(plugins, agents, Reading::Daemon, &process_env, |opts| {
        afkd_lang::load_docs_from(Tree::Disk, path, opts)
    });
    packages.extend(config.into_iter().flatten());
    packages
}

/// Runs `then` over the options every load of a config is made with: the installed plugins and
/// their schemas, the agent kinds `agents`, `reading` and each `env.get(…)` answered by `env`.
fn with_options<R>(
    plugins: &Plugins,
    agents: &'static [AgentDecl],
    reading: Reading<'_>,
    env: &dyn Fn(&str) -> Option<String>,
    then: impl FnOnce(&afkd_lang::ConfigOptions<'_>) -> R,
) -> R {
    let installed = plugins.lang_installed();
    let schemas = LangSchemas {
        agents,
        plugins: plugins.lang_schemas(),
        plugin_skills: plugins.skill_names(),
        time_zones: Some(afkd_system::wallclock::zone_names()).filter(|names| !names.is_empty()),
    };
    then(&afkd_lang::ConfigOptions {
        installed: &installed,
        schemas: &schemas,
        env,
        hostname: &|| SystemHost.hostname(),
        // The daemon's zone, which a run's calendar reads too, so a `time` call at load
        // gives what the same call in a run gives (§14.8).
        zone: Some(&ClockZone(&SystemWallClock)),
        by_hand: reading.by_hand(),
        tests: reading.tests(),
    })
}

/// afkd's answers to the language's plugin, skill, timezone and agent kind questions. A skill
/// resolves when an installed plugin supplies it, what `validate` can prove without disk; a
/// host with no tzdata lists no zone, and then none is judged; the agent kinds are the ones the
/// load was handed.
struct LangSchemas {
    agents: &'static [AgentDecl],
    plugins: BTreeMap<String, afkd_lang::PluginSchema>,
    plugin_skills: Vec<String>,
    time_zones: Option<Vec<String>>,
}

impl afkd_lang::Schemas for LangSchemas {
    fn plugin(&self, install: &str) -> Option<&afkd_lang::PluginSchema> {
        self.plugins.get(install)
    }

    fn has_skill(&self, name: &str) -> bool {
        self.plugin_skills.iter().any(|skill| skill == name)
    }

    fn time_zones(&self) -> Option<&[String]> {
        self.time_zones.as_deref()
    }

    fn agents(&self) -> &'static [AgentDecl] {
        self.agents
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::testutil::{agents, installed_tree, write_tree, DAEMON_AFK};

    /// The e2e's tree: `main` importing `tools`.
    fn fixture_entry() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../cli/tests/fixtures/tree/daemon.afk")
    }

    /// An entry that is not a `.afk` file — an `afkd.conf` of the language before 1, or a
    /// `.conf` holding valid text, since the rule is the name — is refused by both loads with one
    /// [`ConfigError::NotAfkFile`], before anything is read. A missing entry is one
    /// [`ConfigError::ReadMainConfig`] naming it, whatever its name, and an `afkd.conf`
    /// beside a missing `daemon.afk` is not read in its place.
    #[test]
    fn an_entry_that_is_missing_or_not_an_afk_file_is_one_error() {
        const OLD: &str = "# 監視 — the old language\nservice hello {\n  trigger interval { every 1m }\n  run { run_cmd \"echo 日本\" }\n}\n";
        let plugins = Plugins::default();
        let (dir, _) = write_tree(&[("afkd.conf", OLD), ("main.conf", DAEMON_AFK)]);
        for (name, not_afk) in [
            ("afkd.conf", true),
            ("main.conf", true),
            ("daemon.afk", false),
            ("absent.conf", false),
        ] {
            let entry = dir.path().join(name);
            let outcome = collecting(&entry, &plugins, agents());
            assert!(outcome.stopped_early, "{name}");
            assert!(
                outcome.config.is_none() && outcome.files.is_empty(),
                "{name}"
            );
            let [finding] = outcome.errors.as_slice() else {
                panic!("{name}: one error, not {:?}", outcome.errors);
            };
            let strict = strict(&entry, &plugins, agents());
            if not_afk {
                assert!(
                    matches!(&finding.error, ConfigError::NotAfkFile { path } if *path == entry),
                    "{name}: {:?}",
                    finding.error
                );
                assert_eq!(
                    finding.error.card_message(),
                    format!("Not a .afk config file: {}", entry.display())
                );
                assert!(
                    matches!(strict, Err(ConfigError::NotAfkFile { .. })),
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
    fn strict_and_collecting_agree_on_a_tree() {
        let plugins = Plugins::default();
        let outcome = collecting(&fixture_entry(), &plugins, agents());
        let config = strict(&fixture_entry(), &plugins, agents()).expect("the tree loads");
        assert_eq!(Some(&config), outcome.config.as_ref());

        let (_dir, broken) = write_tree(&[
            ("daemon.afk", "\n\nimport \"tools\"\n"),
            (
                "tools/tools.afk",
                "import \"afkd\"; import \"svc:interval\"\n\nbeat :: service(interval) {\n  evrey 1h\n  on_run proc(run: afkd.Run) {\n    sya()\n  }\n}\n",
            ),
        ]);
        let outcome = collecting(&broken, &plugins, agents());
        assert_eq!(outcome.errors.len(), 2, "{:?}", outcome.errors);
        let first = strict(&broken, &plugins, agents()).expect_err("the tree is broken");
        assert_eq!(first.to_string(), outcome.errors[0].error.to_string());
        assert_eq!(
            first.to_string(),
            "tools/tools.afk:4:3: error: unknown setting \"evrey\" for service(interval)"
        );
    }

    /// [`strict_with_env`] answers each `env.get(…)` the config evaluates at load from the
    /// environment it is handed, never the process's: a set variable is the value the setting
    /// holds, and an unset one fails the load at its `?? fail(…)`, with the reason written.
    #[test]
    fn strict_with_env_reads_the_environment_it_is_handed() {
        const NAME: &str = "AFKD_CONFIGLOAD_HOOK_SECRET";
        const SECRET: &str = "0123456789abcdef-秘密 ✓-0123456789abcdef";
        let read = format!("secret env.get(\"{NAME}\") ?? fail(\"{NAME} is unset — 監視\")");
        let text = format!(
            "import \"afkd\"\nimport \"std:env\"\nimport \"svc:webhook\"\n\n\
             hook :: service(webhook) {{\n  {read}\n\n  \
             on_run proc(run: afkd.Run, request: webhook.Request) {{\n    $ echo ジョブ\n  }}\n}}\n"
        );
        let (_dir, entry) = write_tree(&[("daemon.afk", text.as_str())]);
        let plugins = Plugins::default();

        let set = |name: &str| (name == NAME).then(|| SECRET.to_owned());
        let config = strict_with_env(&entry, &plugins, agents(), &set).expect("the secret is set");
        let [service] = config.services.as_slice() else {
            panic!("one service, not {:?}", config.services);
        };
        // The lowered model keeps a webhook's secret under the trigger's `id`.
        assert_eq!(
            service.trigger.settings.scalar("id").expect("a str secret"),
            SECRET
        );

        let unset = |_: &str| None;
        let failed =
            strict_with_env(&entry, &plugins, agents(), &unset).expect_err("the secret is unset");
        // The read is indented two spaces, and a column counts from 1.
        let col = 3 + read.find("fail(").expect("the read fails");
        assert_eq!(
            failed.to_string(),
            format!("daemon.afk:6:{col}: error: failed at load: {NAME} is unset — 監視")
        );
    }

    /// The docs of a config are every std package, then each plugin that declares something,
    /// then the config's own packages, `main` first.
    #[test]
    fn doc_packages_are_the_std_then_the_plugins_then_the_configs_own() {
        let main = DAEMON_AFK.replace(
            "import \"svc:manual\"\n",
            "import \"svc:manual\"\nimport \"tools\"\n",
        );
        let (_dir, entry, plugins) = installed_tree(&[
            ("daemon.afk", main.as_str()),
            (
                "tools/tools.afk",
                "import \"afkd\"\n\n/// How long to wait, 待つ.\nWAIT :: 30\n",
            ),
        ]);
        let packages = doc_packages(&entry, &plugins, agents());
        let paths: Vec<&str> = packages.iter().map(|p| p.path.as_str()).collect();
        let std_count = afkd_lang::std_packages(agents()).len();
        assert_eq!(paths[0], "afkd");
        assert_eq!(&paths[std_count - 1..std_count], ["ai:codex"]);
        // The examples' web_ui declares no kind or call, so only the kanban provider is one.
        assert_eq!(&paths[std_count..], ["@acme/kanban", "main", "tools"]);

        let kanban = &packages[std_count];
        assert_eq!(kanban.short, "kanban");
        assert!(
            kanban.entries.iter().all(|e| e.summary.is_none()),
            "a manifest has no doc text"
        );
        let main = &packages[std_count + 1];
        assert_eq!(main.entries[0].signature, "hello :: service(manual)");
        let tools = &packages[std_count + 2];
        assert_eq!(tools.entries[0].signature, "tools.WAIT: int");
        assert_eq!(
            tools.entries[0].full,
            "tools.WAIT: int = 30\n\nHow long to wait, 待つ."
        );
    }

    /// An entry that is missing or not a `.afk` file adds no config package, and the std and
    /// the plugins' stay.
    #[test]
    fn doc_packages_of_a_missing_entry_are_the_std_and_the_plugins() {
        let (dir, _entry, plugins) = installed_tree(&[]);
        let packages = doc_packages(&dir.path().join("absent.afk"), &plugins, agents());
        let std_count = afkd_lang::std_packages(agents()).len();
        let paths: Vec<&str> = packages.iter().map(|p| p.path.as_str()).collect();
        assert_eq!(paths.len(), std_count + 1, "{paths:?}");
        assert_eq!(paths[std_count], "@acme/kanban");
        let other = doc_packages(&dir.path().join("daemon.conf"), &plugins, agents());
        assert_eq!(other.len(), std_count + 1);
    }

    #[test]
    fn collecting_memory_heads_every_fault_of_a_broken_tree_as_validate_does() {
        let plugins = Plugins::default();
        let files = BTreeMap::from([
            ("daemon.afk".to_owned(), "\n\nimport \"tools\"\n".to_owned()),
            (
                "tools/tools.afk".to_owned(),
                "import \"afkd\"; import \"svc:interval\"\n\n// 監視\nbeat :: service(interval) {\n  evrey 1h\n  on_run proc(run: afkd.Run) {\n    sya()\n  }\n}\n"
                    .to_owned(),
            ),
        ]);
        let outcome = collecting_memory(&files, &plugins, agents());
        assert!(outcome.config.is_none(), "a broken tree builds no config");
        let headlines: Vec<String> = outcome.errors.iter().map(headline).collect();
        assert_eq!(headlines.len(), 2, "{headlines:#?}");
        assert_eq!(
            headlines[0],
            "tools/tools.afk:5:3: error: unknown setting \"evrey\" for service(interval)"
        );
        assert!(
            headlines[1].starts_with("tools/tools.afk:7:5: error: "),
            "{headlines:#?}"
        );
        assert_eq!(
            strict_memory(&files, &plugins, agents())
                .expect_err("the tree is broken")
                .to_string(),
            headlines[0],
            "the strict load's fault is the first one collected"
        );
    }

    #[test]
    fn strict_memory_loads_a_good_tree_and_gives_the_first_fault_of_a_broken_one() {
        let plugins = Plugins::default();
        let tree = |tools: &str| -> BTreeMap<String, String> {
            BTreeMap::from([
                ("daemon.afk".to_owned(), "\n\nimport \"tools\"\n".to_owned()),
                ("tools/tools.afk".to_owned(), tools.to_owned()),
            ])
        };
        let good = tree("import \"afkd\"; import \"svc:interval\"\n\n// 監視\nbeat :: service(interval) {\n  every 1h\n  on_run proc(run: afkd.Run) {\n    $ echo ジョブ\n  }\n}\n");
        let config = strict_memory(&good, &plugins, agents()).expect("the tree loads");
        assert_eq!(
            config
                .services
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>(),
            ["tools.beat"]
        );

        let broken = tree("import \"afkd\"; import \"svc:interval\"\n\nbeat :: service(interval) {\n  evrey 1h\n  on_run proc(run: afkd.Run) {\n    sya()\n  }\n}\n");
        let first = strict_memory(&broken, &plugins, agents()).expect_err("the tree is broken");
        assert_eq!(
            first.to_string(),
            "tools/tools.afk:4:3: error: unknown setting \"evrey\" for service(interval)"
        );
    }

    /// A configuration held in memory reads a plugin installed on the disk from its own
    /// `plugins/@scope/name.afk`, and never the machine's file beside the install.
    #[test]
    fn a_configuration_in_memory_sets_a_plugin_in_its_own_files() {
        use afkd_lang::ir::SettingValue;
        use afkd_lang::Value;

        let kanban = format!(
            "{}[config]\n[[config.setting]]\nname = \"token\"\ntype = \"str\"\nrequired = true\n",
            crate::testutil::manifest_v2::kanban_fixture("@acme/kanban")
        );
        let (machine, _) = write_tree(&[
            ("@acme/kanban/afkd-plugin.toml", kanban.as_str()),
            ("@acme/kanban.afk", "token \"machine — 機械\"\n"),
        ]);
        let (plugins, faults) = Plugins::load_from(machine.path());
        assert!(faults.is_empty(), "{faults:?}");
        let daemon = "import \"afkd\"; import \"svc:interval\"\n\n// 監視\nbeat :: service(interval) {\n  every 1h\n  on_run proc(run: afkd.Run) {\n    $ echo ジョブ\n  }\n}\n";
        let mut files = BTreeMap::from([
            ("daemon.afk".to_owned(), daemon.to_owned()),
            (
                "plugins/@acme/kanban.afk".to_owned(),
                "token \"develop — 開発 \\\"q\\\"\"\n".to_owned(),
            ),
        ]);
        let config = strict_memory(&files, &plugins, agents()).expect("the tree loads");
        let [kanban] = config.provider_configs.as_slice() else {
            panic!("one provider config, not {:?}", config.provider_configs);
        };
        assert_eq!(kanban.install, "@acme/kanban");
        assert_eq!(
            kanban.settings,
            [(
                "token".to_owned(),
                SettingValue::Value(Value::Str("develop — 開発 \"q\"".into()))
            )]
        );

        files.remove("plugins/@acme/kanban.afk");
        let refused = strict_memory(&files, &plugins, agents()).expect_err("no token is set");
        let ConfigError::Lang { rendered, .. } = refused else {
            panic!("a language error, not {refused:?}");
        };
        assert_eq!(
            rendered,
            "daemon.afk:1:1: error: missing required setting \"token\" for plugin @acme/kanban, which has no config file\nimport \"afkd\"; import \"svc:interval\"\n^\n  hint: create plugins/@acme/kanban.afk and set token there\n"
        );
    }

    #[test]
    fn missing_plugins_names_each_uninstalled_import_once() {
        let (_dir, _, plugins) = installed_tree(&[]);
        let tree = |files: &[(&str, &str)]| -> BTreeMap<String, String> {
            files
                .iter()
                .map(|(path, text)| ((*path).to_owned(), (*text).to_owned()))
                .collect()
        };
        // The entry and a package both import `@acme/jobs`; `@acme/kanban` is installed.
        let files = tree(&[
            (
                "daemon.afk",
                "import \"afkd\"; import \"svc:manual\"\nimport \"@acme/jobs\"\nimport \"@acme/kanban\"\nimport \"jobs\"\n\n// 監視 — the configuration\nhello :: service(manual) {\n  on_run proc(_run: afkd.Run) {\n    $ echo ジョブ\n  }\n}\n",
            ),
            (
                "jobs/jobs.afk",
                "import \"afkd\"; import \"svc:manual\"\nimport \"@acme/jobs\"\n\nnightly :: service(manual) {\n  on_run proc(_run: afkd.Run) {\n    $ true\n  }\n}\n",
            ),
        ]);
        assert_eq!(missing_plugins(&files, &plugins, agents()), ["@acme/jobs"]);

        // No files, or a config that imports no plugin, misses none.
        assert_eq!(
            missing_plugins(&BTreeMap::new(), &plugins, agents()),
            Vec::<String>::new()
        );
        assert_eq!(
            missing_plugins(&tree(&[("daemon.afk", DAEMON_AFK)]), &plugins, agents()),
            Vec::<String>::new()
        );
    }

    #[test]
    fn imported_versions_names_each_import_once_with_the_version_installed_or_none() {
        // `@acme/kanban` is installed at 0.1.0, and a flat `webui/` answers to `@local/webui`.
        let kanban = crate::testutil::manifest_v2::kanban_fixture("@acme/kanban");
        let webui =
            "name = \"webui\"\nversion = \"2.0.0-rc.1\"\nproto = 2\nshape = \"conf-pack\"\n\
                     source = \"https://example.com/afkd-webui\"\n";
        let (machine, _) = write_tree(&[
            ("@acme/kanban/afkd-plugin.toml", kanban.as_str()),
            ("webui/afkd-plugin.toml", webui),
        ]);
        let (plugins, faults) = Plugins::load_from(machine.path());
        assert!(faults.is_empty(), "{faults:?}");
        // The entry and a package both import `@acme/jobs`, which is not installed, and the
        // entry does not load: an unknown setting still leaves its imports named.
        let files = BTreeMap::from([
            (
                "daemon.afk".to_owned(),
                "import \"afkd\"; import \"svc:manual\"\nimport \"@acme/jobs\"\nimport \"@acme/kanban\"\nimport \"@local/webui\"\nimport \"jobs\"\n\n// 監視 — the configuration\nhello :: service(manual) {\n  evrey 1h\n  on_run proc(run: afkd.Run) {\n    $ echo ジョブ\n  }\n}\n".to_owned(),
            ),
            (
                "jobs/jobs.afk".to_owned(),
                "import \"afkd\"; import \"svc:manual\"\nimport \"@acme/jobs\"\n\nnightly :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    $ true\n  }\n}\n".to_owned(),
            ),
        ]);
        assert_eq!(
            imported_versions(&files, &plugins, agents()),
            BTreeMap::from([
                ("@acme/jobs".to_owned(), None),
                ("@acme/kanban".to_owned(), Some("0.1.0".to_owned())),
                ("@local/webui".to_owned(), Some("2.0.0-rc.1".to_owned())),
            ])
        );
        assert_eq!(missing_plugins(&files, &plugins, agents()), ["@acme/jobs"]);
        assert_eq!(
            imported_versions(&BTreeMap::new(), &plugins, agents()),
            BTreeMap::new(),
            "no files import nothing"
        );
    }

    /// Every diagnostic a collecting load of `entry` raised, errors then lint findings, in
    /// the §18.1 text form.
    fn rendered(entry: &Path, plugins: &Plugins) -> String {
        let outcome = collecting(entry, plugins, agents());
        let errors = outcome.errors.iter().map(|f| match &f.error {
            ConfigError::Lang { rendered, .. } => rendered.clone(),
            other => format!("{other}\n"),
        });
        let lints = outcome.lints.iter().map(|finding| finding.rendered.clone());
        errors.chain(lints).collect()
    }

    #[test]
    fn a_proto_2_manifest_types_a_config() {
        // Each schema-driven check the manifest drives, over the real discovery path: an
        // unknown key with its near miss, an enum word outside `values`, a missing required
        // key, a jitter range on a key that takes none, a hook the manifest runs before the
        // run naming a run (the item the manifest's own handle type), and a companion's
        // config file against its typed `[config]`. Then the import
        // rules: a file that does not import the plugin, and a plugin that is not
        // installed, reported once at its import.
        let (_dir, entry, plugins) = installed_tree(&[
            ("daemon.afk", "\n\nimport \"board\"\n"),
            (
                "board/cards.afk",
                r#"import "afkd"

import "@acme/kanban"

develop :: service(kanban) {
  review_lst   "Ready — 準備"
  discuss_with nobody
  settle       10s~20s
  on_claim proc(_run: afkd.Run, card: kanban.Card, _outcome: afkd.Outcome) {
    $ echo "claimed #{card.title}"
  }
  on_run proc(_run: afkd.Run, _card: kanban.Card) {
    $ make
  }
}
"#,
            ),
            (
                "board/elsewhere.afk",
                r#"import "afkd"

import "@acme/absent"

stray :: service(kanban.pr) {
  repo "acme/web"
  on_run proc(_run: afkd.Run, _pr: kanban.Pull_Request) {
    $ make
  }
}
"#,
            ),
            (
                "plugins/@examples/web_ui.afk",
                "port \"8080\"\ntokn \"s3cret\"\n",
            ),
        ]);
        assert_eq!(
            rendered(&entry, &plugins),
            r#"board/cards.afk:5:1: error: missing required setting "board" for service(kanban)
develop :: service(kanban) {
^^^^^^^
  hint: add board "…"
board/cards.afk:6:3: error: unknown setting "review_lst" for service(kanban)
  review_lst   "Ready — 準備"
  ^^^^^^^^^^
  hint: did you mean "review_list"?
board/cards.afk:7:16: error: discuss_with has no value "nobody"
  discuss_with nobody
               ^^^^^^
  hint: write one of its words, such as discuss_with Owner
  note: discuss_with takes Owner or Anyone
board/cards.afk:8:16: error: settle takes no jitter range
  settle       10s~20s
               ^^^^^^^
  hint: write one duration
board/cards.afk:9:17: error: on_claim under service(kanban) takes no run: it runs before any run exists
  on_claim proc(_run: afkd.Run, card: kanban.Card, _outcome: afkd.Outcome) {
                ^^^^^^^^^^^^^^
  hint: write on_claim proc(card)
board/elsewhere.afk:3:8: error: plugin "@acme/absent" is not installed
import "@acme/absent"
       ^^^^^^^^^^^^^^
  hint: `afk plugins` lists what is installed; `afk install <source>` adds a plugin
board/elsewhere.afk:5:18: error: unknown service kind "kanban.pr"
stray :: service(kanban.pr) {
                 ^^^^^^^^^
  hint: no plugin named kanban is imported in this file: add import "@acme/kanban"
board/elsewhere.afk:7:36: error: unknown type "kanban.Pull_Request"
  on_run proc(_run: afkd.Run, _pr: kanban.Pull_Request) {
                                   ^^^^^^^^^^^^^^^^^^^
  hint: no plugin named kanban is imported in this file: add import "@acme/kanban"
plugins/@examples/web_ui.afk:1:6: error: expected int, found str
port "8080"
     ^^^^^^
  note: setting "port" takes an int
  hint: write 8080 without quotes
plugins/@examples/web_ui.afk:2:1: error: unknown setting "tokn" for plugin @examples/web_ui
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
        let (_dir, entry, plugins) = installed_tree(&[
            (
                "daemon.afk",
                r#"import "afkd"
import "std:duration"

import "@acme/kanban"

develop :: service(kanban) {
  board        "Sprint — 監視"
  discuss_with Anyone
  min_age      1m~3m
  on_claim proc(card: kanban.Card) {
    $ echo claimed
  }
  on_done proc(run: afkd.Run, card: kanban.Card, outcome: afkd.Outcome) {
    $ echo "done in #{duration.to_str(outcome.duration)}"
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
            ("plugins/@examples/web_ui.afk", "token \"s3cret — 日本\"\n"),
        ]);
        let rendered = rendered(&entry, &plugins);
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

    /// `DAEMON_AFK` with a test block that calls `sh`, and a `_test.afk` that does not parse.
    fn tested_tree(test_block: &str, test_file: &str) -> (tempfile::TempDir, PathBuf) {
        let main = format!("{DAEMON_AFK}\n{test_block}");
        write_tree(&[
            ("daemon.afk", main.as_str()),
            ("daemon_test.afk", test_file),
        ])
    }

    /// The daemon's loads, `strict` and `collecting`, skip tests (reference §12.3): a test that
    /// reaches `sh` and a `_test.afk` that is broken are no part of the configuration.
    /// `collecting_tests` reads them, as `afk lint` and `afk test` do.
    #[test]
    fn only_a_load_that_reads_tests_sees_them() {
        let plugins = Plugins::default();
        let (_dir, entry) = tested_tree(
            "test \"shells out\" {\n  _ = sh(\"git log\")\n}\n",
            "this is not a package\nx :: (\n",
        );
        let config = strict(&entry, &plugins, agents()).expect("a daemon load skips tests");
        let outcome = collecting(&entry, &plugins, agents());
        assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
        assert_eq!(outcome.config.as_ref(), Some(&config));
        assert_eq!(outcome.files.len(), 1, "{:?}", outcome.files);

        let checked = collecting_tests(&entry, &plugins, agents(), Tests::Check);
        let headlines: Vec<String> = checked.errors.iter().map(headline).collect();
        // The reach error, and the broken file's three.
        assert_eq!(headlines.len(), 4, "{headlines:#?}");
        assert!(headlines[0].starts_with("daemon.afk:"), "{headlines:#?}");
        assert!(
            headlines[0].contains("test \"shells out\" cannot run at load: it reaches sh at"),
            "{headlines:#?}"
        );
        assert!(
            headlines[1].starts_with("daemon_test.afk:1:"),
            "{headlines:#?}"
        );
        assert!(checked.config.is_none() && checked.tests.is_empty());
    }

    #[test]
    fn a_run_returns_the_outcome_of_each_test() {
        let plugins = Plugins::default();
        let (_dir, entry) = tested_tree(
            "test \"holds\" {\n  _ = len(\"日本\")\n}\n",
            "test \"fails\" {\n  fail(\"こう言った\")\n}\n",
        );
        let checked = collecting_tests(&entry, &plugins, agents(), Tests::Check);
        assert!(checked.errors.is_empty(), "{:?}", checked.errors);
        assert!(checked.tests.is_empty(), "`Check` runs nothing");

        let ran = collecting_tests(&entry, &plugins, agents(), Tests::Run(&[]));
        let ended: Vec<_> = ran
            .tests
            .iter()
            .map(|test| {
                let failure = test
                    .failure
                    .as_ref()
                    .map(|f| (f.file.as_str(), f.line, f.reason.as_str()));
                (test.package.as_str(), test.name.as_str(), failure)
            })
            .collect();
        assert_eq!(
            ended,
            [
                ("main", "holds", None),
                ("main", "fails", Some(("daemon_test.afk", 2, "こう言った"))),
            ]
        );
    }
}

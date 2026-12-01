//! The configurations a joined daemon runs side by side. Each is loaded and checked from its
//! own files, apart from the others, and named under its own name ([`Config::under`]), so two
//! that both declare a `builder` run two. One that does not load, or does not build beside the
//! ones admitted before it, or would share a webhook route with one of them, is its own fault
//! alone: it keeps its last good config, or runs nothing, and the others run as sent. A
//! configuration on several machines places each service of `instances n(N)` on the live
//! machine whose id scores highest with its name, and runs it there only once no other machine
//! runs it. The base `.0` of an `n(N)` pool is placed so too, and its other copies run only where
//! the server asked for them, on any machine of the configuration, below N. A service of
//! `instances on({…})` runs on each machine whose name in its organization a pattern matches,
//! growing a pool of its own there up to the count of the pattern that wins when that is
//! `n(N)`, or running every copy of its list when it is `each(LIST)`, and on no machine none
//! matches. A service of `instances each(LIST)` is placed copy by copy: each copy is a service
//! of its own, placed as a single copy is. A machine coming or going so moves only the copies
//! it wins or held.

use std::collections::{BTreeMap, BTreeSet};
use std::iter;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use afkd_lang::{
    each_copies, fold_name, instance_base, instance_split, machine_copies, unqualified, Config,
    Copies, PoolSpec, Service,
};
use afkd_wire::cloud::Configuration;
use afkd_wire::paths::RUNS_LEAF;
use sha2::{Digest, Sha256};

use crate::autoscale::instance_copy;
use crate::factories::webhook_route;
use crate::{
    build_hermetic, confinement_fault, load_memory, select_confiner, ProviderRegistry, WEBHOOK_KIND,
};

/// The dir under a configuration's root its services work in when they name no `work_dir`.
/// The dot keeps it apart from every service's run dirs, since no name starts with one.
const WORK_LEAF: &str = ".work";

/// Why a configuration a reload was sent does not run as it was sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConfigurationFault {
    /// The line that says why: the first of `lines`.
    pub why: String,
    /// Every line that says why: each finding of a config that does not load, as `afkd
    /// validate` heads it, or the one reason it does not run.
    pub lines: Vec<String>,
    /// Whether its last good config still runs in its place.
    pub kept: bool,
}

/// One configuration a reload tries: its name, its new config prepared and placed or why it is
/// not, and the last good config it ran, if any.
#[derive(Debug)]
pub(crate) struct Candidate {
    /// The configuration's name.
    pub name: String,
    /// Its new config, as [`prepare`] and [`place`] made it, or each line that says why it does
    /// not run.
    pub new: Result<Config, Vec<String>>,
    /// The config it ran until now, under its name.
    pub last_good: Option<Config>,
}

/// What a reload admits: the merged config the daemon runs, each admitted configuration's own
/// config, and why each one that does not run as it was sent does not.
#[derive(Debug, Default)]
pub(crate) struct Admitted {
    /// Every admitted configuration's config, merged in name order.
    pub config: Config,
    /// Each admitted configuration's own config, under its name.
    pub configurations: BTreeMap<String, Config>,
    /// Each configuration that does not run as it was sent, and why.
    pub faults: BTreeMap<String, ConfigurationFault>,
}

/// The dir the services of configuration `name` work in when they name no `work_dir`:
/// `<state>/runs/<name>/.work`, inside the configuration's own root.
pub(crate) fn work_root(state: &Path, name: &str) -> PathBuf {
    state.join(RUNS_LEAF).join(name).join(WORK_LEAF)
}

/// Whether `name` is one a configuration can run under here: lowercase ASCII letters, digits
/// and hyphens, a hyphen at neither end, as the server names configurations. The name becomes
/// a path and a ref segment, so nothing else may reach either.
fn is_configuration_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && !name.ends_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Loads configuration `name` from the files of its `configuration` against `providers` and
/// checks it alone: its name, the settings only the machine has, and whether its sandboxes can
/// be confined on a chokepoint that `has_confiner` or not. Makes its working dir under `state`
/// and returns its whole config named under it: every service it declares, none dropped for the
/// machine it is placed on and none added for a copy the server asked for, which [`place`] does.
///
/// # Errors
///
/// Returns each line that says why the configuration does not run: each finding of files that
/// do not load, as `afkd validate` heads it, or the one reason a config that loads does not run.
pub(crate) fn prepare(
    name: &str,
    configuration: &Configuration,
    providers: &ProviderRegistry,
    has_confiner: bool,
    state: &Path,
) -> Result<Config, Vec<String>> {
    if !is_configuration_name(name) {
        return Err(vec![format!(
            "`{name}` is not a configuration name the machine can run"
        )]);
    }
    let config = load_memory(&configuration.files, providers)?;
    if config.runs_dir.is_some() {
        return Err(vec![
            "`runs_dir` is the machine's own setting: a joined machine keeps each \
                    configuration's runs under its state dir"
                .to_owned(),
        ]);
    }
    if config.bind.is_some() {
        return Err(vec![
            "the `daemon` block's `listen` and `password` are the machine's own \
                    settings, which a configuration cannot set"
                .to_owned(),
        ]);
    }
    if let Some(why) = confinement_fault(select_confiner(&config), has_confiner) {
        return Err(vec![why]);
    }
    let work_root = work_root(state, name);
    std::fs::create_dir_all(&work_root).map_err(|err| {
        vec![format!(
            "its working dir {} cannot be made: {err}",
            work_root.display()
        )]
    })?;
    Ok(config.under(name, &work_root))
}

/// The config of a daemon of its own files, `config` without the services of `instances
/// on({…})`: they place copies by a machine's name on a server, so a daemon not joined to one
/// runs none of them. `afkd doctor` says so.
pub(crate) fn own(mut config: Config) -> Config {
    config.services.retain(|service| service.on.is_empty());
    config
}

/// The config this machine, named `machine` in its organization, runs of `whole`, a
/// configuration's config as [`prepare`] returns it: keeps of its services the ones that
/// [`runs_here`] says this machine runs now, among the configuration's live machines and beside
/// the copies the others run, drops each `on` service no pattern matches `machine` for, sets the
/// pool of the ones whose winning entry is `n(N)`, replaces the ones whose winning entry is
/// `each(LIST)` with every copy of its list, and adds the copies of each `n(N)` pool the server
/// `asked` this machine for, by their declared names, whether or not it holds the pool's `.0`.
/// Names are matched as the configuration declares them, the service's own name under its
/// configuration's apart.
pub(crate) fn place(
    whole: &Config,
    configuration: &Configuration,
    machine: &str,
    asked: &BTreeSet<String>,
) -> Config {
    let mut config = whole.clone();
    // Built before the retain, from a pool's base whether or not this machine holds it: the
    // recipe is the base's.
    let asked = asked_copies(whole, asked);
    // A service with no copy here is not loaded; its lanes, agents and sandboxes stay, since a
    // copy that is here may share them.
    config.services = config
        .services
        .into_iter()
        .filter(|service| runs_here(configuration, service))
        .flat_map(|mut service| {
            if service.on.is_empty() {
                return vec![service];
            }
            match machine_copies(&service.on, machine) {
                None => Vec::new(),
                Some(Copies::N(count)) => {
                    service.pool = (*count > 1).then_some(PoolSpec::PerMachine(*count));
                    vec![service]
                }
                Some(Copies::Each(strings)) => each_copies(&service, strings),
            }
        })
        .collect();
    config.services.extend(asked);
    config
}

/// The copies the server `asked` for, by their declared names (`crew.2`), of each `n(N)` pool
/// `config` declares: the base's recipe, copied at each asked index of 1 or more and below N of
/// its family, matched as names fold. A name that is no copy of such a pool builds nothing, nor
/// does the base's own `.0`, an index of N or more, or a name no copy has. A copy arms nothing
/// at start: the call that asked for it arms it, so a reload never does.
fn asked_copies(config: &Config, asked: &BTreeSet<String>) -> Vec<Service> {
    let mut copies = Vec::new();
    for base in &config.services {
        let Some(PoolSpec::PerConfig(ceiling)) = base.pool else {
            continue;
        };
        let Some(family) = instance_base(unqualified(&base.name)).map(fold_name) else {
            continue;
        };
        let indices: BTreeSet<usize> = asked
            .iter()
            .filter_map(|name| instance_split(name))
            .filter(|(of, index)| (1..ceiling).contains(index) && fold_name(of) == family)
            .map(|(_, index)| index)
            .collect();
        for index in indices {
            let mut copy = instance_copy(base, index);
            copy.autostart = false;
            copies.push(copy);
        }
    }
    copies
}

/// Whether this machine runs `service` of `configuration` now, the service named as the
/// configuration declares it (`crew.2`, `triage`, `jobs.writer`), whether or not its name is
/// qualified under the configuration yet: a service of `on` on every machine, whatever the frame
/// says, [`place`] leaving it only where a pattern matches the machine's name; any other
/// service, and the `.0` of an `n(N)` pool, only on the live machine it is placed on, the
/// [`winner`] of its name among the configuration's `machines`, and there only while no other
/// machine runs it, so a copy rather waits than runs twice. The other copies of an `n(N)` pool
/// are no service of the config here until the server asks for one: [`asked_copies`] adds them.
/// The one check of a copy's kind.
fn runs_here(configuration: &Configuration, service: &Service) -> bool {
    if !service.on.is_empty() {
        return true;
    }
    let declared = unqualified(&service.name);
    winner(declared, &configuration.machines) == Some(configuration.machine.as_str())
        && !configuration.elsewhere.contains(declared)
}

/// The live machine among `machines` that service `copy`, or the `.0` of an `n(N)` pool, is
/// placed on: the one of the highest [`placement_score`], the
/// greater id on a tie, so every machine decides alike. `None` for no machines.
fn winner<'a>(copy: &str, machines: &'a BTreeSet<String>) -> Option<&'a str> {
    machines
        .iter()
        .map(|machine| (placement_score(copy, machine), machine.as_str()))
        .max()
        .map(|(_, machine)| machine)
}

/// The score `copy` is placed by on `machine`: the first 8 bytes of the SHA-256 of the copy's
/// name, a NUL byte and the machine's id, read big-endian. A fixed hash, never a seeded one, so
/// every machine scores alike, and each copy's scores on the machines are its own.
fn placement_score(copy: &str, machine: &str) -> u64 {
    let digest = Sha256::new()
        .chain_update(copy.as_bytes())
        .chain_update([0_u8])
        .chain_update(machine.as_bytes())
        .finalize();
    let mut first = [0; 8];
    first.copy_from_slice(&digest[..8]);
    u64::from_be_bytes(first)
}

/// Folds `candidates`, in the order given, into one config: each configuration's new config
/// if it fits beside the ones admitted before it, else its last good one if that does, else
/// nothing of it. Each one not admitted as it was sent is a fault of its own, which names why
/// its new config was refused.
pub(crate) fn admit(providers: &ProviderRegistry, candidates: Vec<Candidate>) -> Admitted {
    let mut admitted = Admitted::default();
    for Candidate {
        name,
        new,
        last_good,
    } in candidates
    {
        let lines = match new {
            Ok(config) => match fits(providers, &admitted, &config) {
                None => {
                    admitted.configurations.insert(name, config);
                    continue;
                }
                Some(why) => vec![why],
            },
            Err(lines) => lines,
        };
        let kept = last_good.filter(|config| fits(providers, &admitted, config).is_none());
        let fault = ConfigurationFault {
            why: lines.first().cloned().unwrap_or_default(),
            lines,
            kept: kept.is_some(),
        };
        if let Some(config) = kept {
            admitted.configurations.insert(name.clone(), config);
        }
        admitted.faults.insert(name, fault);
    }
    admitted.config = merged(admitted.configurations.values().cloned());
    admitted
}

/// Why `candidate` does not fit beside the configurations `admitted` holds, or `None` when it
/// does: the build `validate` makes, over the merge of them all, so a clash between two
/// configurations, such as two agents a worker cannot hold at once, is caught as well as a
/// fault of its own; then its webhook routes.
fn fits(providers: &ProviderRegistry, admitted: &Admitted, candidate: &Config) -> Option<String> {
    let beside = merged(
        admitted
            .configurations
            .values()
            .cloned()
            .chain(iter::once(candidate.clone())),
    );
    if let Err(err) = build_hermetic(providers, &beside) {
        return Some(err.to_string());
    }
    webhook_clash(admitted, candidate)
}

/// Why `candidate` cannot register its webhooks beside the configurations `admitted` holds, or
/// `None` when it can. A webhook's route on the shared server is its address and its id, and a
/// delivery to a route runs every trigger on it, so one configuration's sender would run
/// another's services. The line names the address, never the id, which is a secret.
fn webhook_clash(admitted: &Admitted, candidate: &Config) -> Option<String> {
    let routes = webhook_routes(candidate);
    admitted.configurations.iter().find_map(|(other, config)| {
        webhook_routes(config)
            .into_iter()
            .find(|route| routes.contains(route))
            .map(|(addr, _)| format!("its webhook `{addr}` route is `{other}`'s"))
    })
}

/// The routes `config`'s webhook triggers register, each its address and its id.
fn webhook_routes(config: &Config) -> Vec<(SocketAddr, String)> {
    config
        .services
        .iter()
        .filter(|service| service.trigger.kind == WEBHOOK_KIND)
        .filter_map(|service| webhook_route(&service.trigger.settings))
        .collect()
}

/// The one config the daemon runs for `parts`, each a configuration's under its own name: their
/// definitions side by side, in the order given. Each part's companions and plugin settings keep
/// their own names, so a plugin two configurations set runs a companion and keeps a settings entry
/// for each.
pub(crate) fn merged(parts: impl IntoIterator<Item = Config>) -> Config {
    let mut merged = Config::default();
    for part in parts {
        merged.workflows.extend(part.workflows);
        merged.services.extend(part.services);
        merged.agents.extend(part.agents);
        merged.sandboxes.extend(part.sandboxes);
        merged.queues.extend(part.queues);
        merged.companions.extend(part.companions);
        merged.provider_configs.extend(part.provider_configs);
        merged.plugin_imports.extend(part.plugin_imports);
    }
    merged
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use afkd_engine::control::{control_channel, ControlSender, ServiceControl};
    use afkd_engine::interrupt::{Interrupt, SignalSource};
    use afkd_engine::queue::QueueRegistry;
    use afkd_engine::report::Reporter;
    use afkd_engine::supervisor::{Shutdown, Supervisor};
    use afkd_lang::RunsDirSetting;
    use afkd_system::cgroup::MemoryCeilings;
    use afkd_system::SignalListener;

    use super::*;
    use crate::daemonlog::DaemonLog;
    use crate::headless::{HeadlessReporter, InterruptInbox, NoDialer};
    use crate::{
        build_first, build_reload_config, ConfinerSelection, FirstBuild, LogFormat, ReloadBuild,
    };

    /// How long a run that should not start is watched for.
    const QUIET: Duration = Duration::from_millis(1500);

    /// How long a run that should start may take to.
    const BUDGET: Duration = Duration::from_secs(15);

    /// A configuration's `daemon.afk`: `builder` and `tester` take turns on its lane `heavy`,
    /// each writing `<configuration>/<service>` to `@WORK@/started` and holding its run until
    /// `@WORK@/release` exists; `kick`, run by hand, starts `builder` and widens `heavy`.
    /// `@AUTO@` says whether the two arm at start.
    const CONFIGURATION: &str = r#"import "afkd"; import "svc:interval"; import "svc:manual"

// 重い — the lane this configuration's builds take turns on
heavy :: queue { capacity 1 }

builder :: service(interval) {
  every     100ms
  autostart @AUTO@
  queue     heavy
  work_dir  "@WORK@"
  on_run proc(run: afkd.Run) {
    $ sh -c "echo @NAME@/builder >> started; while [ ! -f release ]; do sleep 0.05; done"
  }
}

tester :: service(interval) {
  every     100ms
  autostart @TESTS@
  queue     heavy
  work_dir  "@WORK@"
  on_run proc(run: afkd.Run) {
    $ sh -c "echo @NAME@/tester >> started; while [ ! -f release ]; do sleep 0.05; done"
  }
}

// キック — a run of this configuration naming its own builder and lane
kick :: service(manual) {
  on_run proc(run: afkd.Run) {
    _ = afkd.start("builder")
    _ = afkd.set_capacity("heavy", 3)
  }
}
"#;

    /// [`CONFIGURATION`] as `name`, working in `work`, its builder arming at start when
    /// `builds`, and its tester when `tests`.
    fn configuration(
        name: &str,
        work: &Path,
        builds: bool,
        tests: bool,
    ) -> BTreeMap<String, String> {
        let text = CONFIGURATION
            .replace("@NAME@", name)
            .replace("@WORK@", &work.display().to_string())
            .replace("@AUTO@", if builds { "true" } else { "false" })
            .replace("@TESTS@", if tests { "true" } else { "false" });
        BTreeMap::from([("daemon.afk".to_owned(), text)])
    }

    /// A configuration's `daemon.afk` whose `deploy` runs on a delivery to the webhook route
    /// `secret` on `listen`.
    fn webhook(secret: &str, listen: &str) -> BTreeMap<String, String> {
        let text = format!(
            "import \"afkd\"; import \"svc:webhook\"\n\n\
             // 配備 — deploys on a signed push\n\
             deploy :: service(webhook) {{\n  secret \"{secret}\"\n  listen \"{listen}\"\n  \
             on_run proc(run: afkd.Run, request: webhook.Request) {{\n    $ echo \"配備\"\n  \
             }}\n}}\n"
        );
        BTreeMap::from([("daemon.afk".to_owned(), text)])
    }

    /// A configuration of `files` as a frame sends it to `machine`, among the live `machines`,
    /// the other machines running `elsewhere`.
    fn placed(
        files: &BTreeMap<String, String>,
        machine: &str,
        machines: &[&str],
        elsewhere: &[&str],
    ) -> Configuration {
        Configuration {
            files: files.clone(),
            machine: machine.to_owned(),
            machines: machines.iter().map(|&id| id.to_owned()).collect(),
            elsewhere: elsewhere.iter().map(|&copy| copy.to_owned()).collect(),
        }
    }

    /// A configuration of `files` on its one live machine, `orbit`, which runs every copy.
    fn whole(files: &BTreeMap<String, String>) -> Configuration {
        placed(files, "orbit", &["orbit"], &[])
    }

    /// `configuration` as `develop`, prepared under `state` on a chokepoint with no confiner and
    /// placed with the pool copies `asked`, its machine named as it is identified.
    fn placed_config(
        providers: &ProviderRegistry,
        state: &Path,
        configuration: &Configuration,
        asked: &BTreeSet<String>,
    ) -> Config {
        named_config(
            providers,
            state,
            configuration,
            &configuration.machine,
            asked,
        )
    }

    /// [`placed_config`] for a machine named `name` in its organization.
    fn named_config(
        providers: &ProviderRegistry,
        state: &Path,
        configuration: &Configuration,
        name: &str,
        asked: &BTreeSet<String>,
    ) -> Config {
        let whole = prepare("develop", configuration, providers, false, state)
            .expect("the configuration prepares");
        place(&whole, configuration, name, asked)
    }

    /// `sent`'s configurations, each prepared under `state` on a chokepoint with no confiner,
    /// as first sent.
    fn candidates(
        providers: &ProviderRegistry,
        state: &Path,
        sent: &[(&str, BTreeMap<String, String>)],
    ) -> Vec<Candidate> {
        sent.iter()
            .map(|(name, files)| Candidate {
                name: (*name).to_owned(),
                new: prepare(name, &whole(files), providers, false, state),
                last_good: None,
            })
            .collect()
    }

    /// A joined daemon running `sent`'s configurations, wired as `run_headless` wires one: booted
    /// on the empty config, then the merged config built against the retained registries as a
    /// reload builds it, under a supervisor whose reporter applies a run's capacity requests to the
    /// lanes.
    struct Joined {
        queues: Arc<QueueRegistry>,
        control: ControlSender,
        inbox: Arc<InterruptInbox>,
        handle: Option<JoinHandle<Shutdown>>,
        home: tempfile::TempDir,
    }

    impl Joined {
        fn start(home: tempfile::TempDir, sent: &[(&str, BTreeMap<String, String>)]) -> Self {
            let providers = ProviderRegistry::builtin();
            let admitted = admit(&providers, candidates(&providers, home.path(), sent));
            assert!(admitted.faults.is_empty(), "{:?}", admitted.faults);
            let mut config = admitted.config;
            // The run dirs land in the temp home, as a joined daemon's land in its state dir.
            config.runs_dir = Some(RunsDirSetting {
                value: home.path().join(RUNS_LEAF).display().to_string(),
                line: 0,
            });
            let reporter = Arc::new(HeadlessReporter::new(
                Arc::new(InterruptInbox::new()),
                Arc::new(SignalListener::install().expect("install")),
                Arc::new(DaemonLog::disabled()),
                Arc::new(NoDialer),
            ));
            let observer = Arc::clone(&reporter) as Arc<dyn Reporter>;
            let booted = build_first(
                &providers,
                &Config::default(),
                ConfinerSelection::Unconfined,
                None,
                Some(Arc::clone(&observer)),
                LogFormat::Console,
                MemoryCeilings::unmanaged(),
            );
            let Ok(FirstBuild::Ready {
                process_groups,
                active_runs,
                queues,
                provider_settings,
                ..
            }) = booted
            else {
                panic!("the empty config does not build");
            };
            reporter.set_lanes(Arc::clone(&queues));
            let built = build_reload_config(
                &providers,
                config,
                &process_groups,
                &active_runs,
                &queues,
                &provider_settings,
                None,
                Some(Arc::clone(&observer)),
                LogFormat::Console,
            );
            let Ok(ReloadBuild::Ready { config, services }) = built else {
                panic!("the merged config does not build");
            };
            queues.apply_capacity(&config.queues);
            let (control, control_rx) = control_channel();
            let inbox = Arc::new(InterruptInbox::new());
            let supervisor = Supervisor::new(services)
                .with_reporter(observer)
                .with_control(Some(control_rx))
                .with_active_runs(active_runs);
            let signals = Arc::clone(&inbox) as Arc<dyn SignalSource + Send + Sync>;
            let handle =
                thread::spawn(move || supervisor.run(&signals, process_groups.as_ref(), &|_| {}));
            Self {
                queues,
                control,
                inbox,
                handle: Some(handle),
                home,
            }
        }

        /// What the runs wrote to `started`, a line each.
        fn started(&self) -> Vec<String> {
            std::fs::read_to_string(self.home.path().join("started"))
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect()
        }

        /// Waits until `started` holds every one of `names`.
        fn wait_started(&self, names: &[&str]) {
            let deadline = Instant::now() + BUDGET;
            while !names
                .iter()
                .all(|name| self.started().iter().any(|s| s == name))
            {
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for {names:?}; started {:?}",
                    self.started()
                );
                thread::sleep(Duration::from_millis(20));
            }
        }

        /// The capacity the lane `name` holds now, `None` for a lane never made.
        fn capacity(&self, name: &str) -> Option<usize> {
            self.queues.existing(name).map(|slot| slot.capacity())
        }

        /// Lets every held run end, then drains the daemon.
        fn finish(mut self) {
            std::fs::write(self.home.path().join("release"), "").expect("release the runs");
            self.inbox.raise(Interrupt::Signal);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    #[test]
    fn prepare_refuses_what_a_configuration_cannot_set_and_names_what_it_declares() {
        let state = tempfile::tempdir().expect("a state dir");
        let providers = ProviderRegistry::builtin();
        let develop = configuration("develop", state.path(), true, false);
        let refusal = |name: &str, files: &BTreeMap<String, String>| {
            prepare(name, &whole(files), &providers, false, state.path()).expect_err(name)
        };
        // A name that would not be one path segment, or one the server never makes.
        for name in [
            "",
            "Develop",
            "-develop",
            "develop-",
            "ops/develop",
            "..",
            "監視",
        ] {
            assert_eq!(
                refusal(name, &develop),
                [format!(
                    "`{name}` is not a configuration name the machine can run"
                )]
            );
        }
        // The settings that are the machine's own.
        let with = |block: &str| {
            let text = develop["daemon.afk"].replacen(
                "\n\n",
                &format!("\n\ndaemon {{\n  {block}\n}}\n\n"),
                1,
            );
            BTreeMap::from([("daemon.afk".to_owned(), text)])
        };
        assert_eq!(
            refusal("develop", &with("runs_dir \"/srv/runs\"")),
            [
                "`runs_dir` is the machine's own setting: a joined machine keeps each \
             configuration's runs under its state dir"
            ]
        );
        assert_eq!(
            refusal(
                "develop",
                &with("listen \"127.0.0.1:8788\"\n  password \"p\"")
            ),
            [
                "the `daemon` block's `listen` and `password` are the machine's own settings, \
             which a configuration cannot set"
            ]
        );
        // A config that does not load says each fault, as `afkd validate` heads it.
        let broken = BTreeMap::from([(
            "daemon.afk".to_owned(),
            develop["daemon.afk"]
                .replace("every     100ms", "every     soon")
                .replace("afkd.set_capacity(", "afkd.set_capacty("),
        )]);
        assert_eq!(
            refusal("nightly-2", &broken),
            [
                "daemon.afk:7:13: error: unknown name \"soon\"",
                "daemon.afk:17:13: error: unknown name \"soon\"",
                "daemon.afk:30:14: error: std namespace afkd has no member \"set_capacty\"",
            ]
        );

        // One that runs is named under its name, its working dir made in its own root.
        let config = prepare(
            "nightly-2",
            &whole(&develop),
            &providers,
            false,
            state.path(),
        )
        .expect("the configuration prepares");
        let names: Vec<&str> = config.services.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            ["nightly-2/builder", "nightly-2/tester", "nightly-2/kick"]
        );
        assert!(state.path().join("runs/nightly-2/.work").is_dir());
    }

    /// A configuration of three one-copy builds `build_a` to `build_c` and the one-copy `triage`,
    /// placed over its machines, with its `jobs` package's `writer`; and the services placed by
    /// a machine's name: `twin`, a pool of two on every machine, `pacer`, one copy on every
    /// machine, `pool`, a pool of ten on every machine but `nova`, where it is one copy, `solo`,
    /// on `orbit` alone, and `scout`, both copies of its list on `orbit` and one copy on every
    /// other machine; and `team`, an `each` of two copies, `team.0` and `team.1`, each placed as
    /// a single copy is.
    fn spread() -> BTreeMap<String, String> {
        let daemon = r#"import "afkd"; import "svc:interval"
import "jobs"

// 分散 — builds spread over the configuration's machines
build_a :: service(interval) {
  every     1h
  instances n(1)
  on_run proc(run: afkd.Run) {
    $ echo "ビルド"
  }
}

build_b :: service(interval) {
  every 1h
  on_run proc(run: afkd.Run) {
    $ echo "ビルド"
  }
}

build_c :: service(interval) {
  every 1h
  on_run proc(run: afkd.Run) {
    $ echo "ビルド"
  }
}

triage :: service(interval) {
  every     1h
  instances n(1)
  on_run proc(run: afkd.Run) {
    $ echo "トリアージ"
  }
}

twin :: service(interval) {
  every     1h
  instances on({ "*": n(2) })
  on_run proc(run: afkd.Run) {
    $ echo "双子 $AFKD_INSTANCE"
  }
}

pacer :: service(interval) {
  every     1h
  instances on({ "*": n(1) })
  on_run proc(run: afkd.Run) {
    $ echo "ペース"
  }
}

pool :: service(interval) {
  every     1h
  instances on({ "*": n(10), "nova": n(1) })
  on_run proc(run: afkd.Run) {
    $ true
  }
}

solo :: service(interval) {
  every     1h
  instances on({ "orbit": n(1) })
  on_run proc(run: afkd.Run) {
    $ echo "単独"
  }
}

team :: service(interval) {
  every     1h
  instances each(["a", "b"])
  on_run proc(run: afkd.Run) {
    $ echo "班 #{run.instance}"
  }
}

scout :: service(interval) {
  every     1h
  instances on({ "orbit": each(["a", "b"]), "*": n(1) })
  on_run proc(run: afkd.Run) {
    $ echo "斥候 #{run.instance}"
  }
}
"#;
        let jobs = r#"import "afkd"; import "svc:interval"

writer :: service(interval) {
  every 1h
  on_run proc(run: afkd.Run) {
    $ echo "ジョブ"
  }
}
"#;
        BTreeMap::from([
            ("daemon.afk".to_owned(), daemon.to_owned()),
            ("jobs/jobs.afk".to_owned(), jobs.to_owned()),
        ])
    }

    /// The services of [`spread`] a frame places over the machines, as it names them.
    const PLACED: [&str; 5] = ["build_a", "build_b", "build_c", "triage", "jobs.writer"];

    /// The live machines `ids`, as a frame carries them.
    fn ids(ids: &[&str]) -> BTreeSet<String> {
        ids.iter().map(|&id| id.to_owned()).collect()
    }

    #[test]
    fn a_machine_runs_the_services_it_wins_not_elsewhere_and_those_its_name_matches() {
        let state = tempfile::tempdir().expect("a state dir");
        let providers = ProviderRegistry::builtin();
        let services = |configuration: Configuration| {
            let config = placed_config(&providers, state.path(), &configuration, &BTreeSet::new());
            let mut names: Vec<String> = config.services.into_iter().map(|s| s.name).collect();
            names.sort();
            names
        };
        let both = ["nova", "orbit"];
        // The copies of `team`, an `each` of two, each placed as a single service is, on the
        // live machine it wins.
        let team = |machine: &str, live: &[&str]| -> Vec<String> {
            ["team.0", "team.1"]
                .into_iter()
                .filter(|copy| winner(copy, &ids(live)) == Some(machine))
                .map(|copy| format!("develop/{copy}"))
                .collect()
        };
        let expected = |names: &[&str], team: Vec<String>| -> Vec<String> {
            let mut all: Vec<String> = names
                .iter()
                .map(|name| format!("develop/{name}"))
                .chain(team)
                .collect();
            all.sort();
            all
        };
        // Of two live machines, `orbit` wins `build_a` to `build_c` and `triage`, `nova` the
        // `writer`, and each copy of `team` goes to the machine that wins it alone; each runs
        // every `on` service its name matches, `solo` on `orbit` alone, and `scout` on both,
        // every copy of its list on `orbit`.
        assert_eq!(
            services(placed(&spread(), "orbit", &both, &[])),
            expected(
                &[
                    "build_a", "build_b", "build_c", "pacer", "pool.0", "scout.0", "scout.1",
                    "solo", "triage", "twin.0"
                ],
                team("orbit", &both)
            )
        );
        assert_eq!(
            services(placed(&spread(), "nova", &both, &[])),
            expected(
                &["jobs.writer", "pacer", "pool.0", "scout.0", "twin.0"],
                team("nova", &both)
            )
        );
        assert_eq!(
            team("orbit", &both).len() + team("nova", &both).len(),
            2,
            "each copy of `team` runs on exactly one of the two"
        );
        // A service it wins that the other machine still runs waits; the other machine's own
        // `on` services are no bar to its.
        assert_eq!(
            services(placed(
                &spread(),
                "orbit",
                &both,
                &["build_a", "pacer", "twin.0", "pool.0"]
            )),
            expected(
                &[
                    "build_b", "build_c", "pacer", "pool.0", "scout.0", "scout.1", "solo",
                    "triage", "twin.0"
                ],
                team("orbit", &both)
            )
        );
        // A machine its frame does not name live wins nothing, and keeps the `on` services
        // alone.
        assert_eq!(
            services(placed(&spread(), "orbit", &["nova"], &[])),
            expected(
                &["pacer", "pool.0", "scout.0", "scout.1", "solo", "twin.0"],
                Vec::new()
            )
        );
        // A machine alone runs everything its name matches.
        assert_eq!(
            services(whole(&spread())),
            expected(
                &[
                    "build_a",
                    "build_b",
                    "build_c",
                    "jobs.writer",
                    "pacer",
                    "pool.0",
                    "scout.0",
                    "scout.1",
                    "solo",
                    "team.0",
                    "team.1",
                    "triage",
                    "twin.0"
                ],
                Vec::new()
            )
        );
    }

    #[test]
    fn an_on_each_runs_every_copy_of_the_winning_list() {
        let state = tempfile::tempdir().expect("a state dir");
        let providers = ProviderRegistry::builtin();
        let on = |machine: &str| {
            let configuration = placed(&spread(), machine, &["nova", "orbit"], &[]);
            placed_config(&providers, state.path(), &configuration, &BTreeSet::new())
        };
        let copies =
            |config: &Config, base: &str| -> Vec<(String, Option<String>, Option<PoolSpec>)> {
                let mut copies: Vec<_> = config
                    .services
                    .iter()
                    .filter(|s| s.name.starts_with(base))
                    .map(|s| {
                        let instance = s
                            .env
                            .iter()
                            .find(|binding| binding.name == "AFKD_INSTANCE")
                            .map(|binding| binding.value.clone());
                        (s.name.clone(), instance, s.pool)
                    })
                    .collect();
                copies.sort_by(|a, b| a.0.cmp(&b.0));
                copies
            };
        let owned = |name: &str, instance: &str| -> (String, Option<String>, Option<PoolSpec>) {
            (name.to_owned(), Some(instance.to_owned()), None)
        };

        // `orbit` matches the entry of its own name, so it runs both copies of its list.
        assert_eq!(
            copies(&on("orbit"), "develop/scout"),
            [owned("develop/scout.0", "a"), owned("develop/scout.1", "b")]
        );
        // `nova` matches only `*`, one copy of the service as `.0` with no instance string
        // of its own and no pool.
        assert_eq!(
            copies(&on("nova"), "develop/scout"),
            [owned("develop/scout.0", "0")]
        );
        // No copy of an `each` is a pool, whichever machine runs it.
        for machine in ["orbit", "nova"] {
            let config = on(machine);
            for service in config.services.iter().filter(|s| {
                s.name.starts_with("develop/scout") || s.name.starts_with("develop/team")
            }) {
                assert_eq!(service.pool, None, "{machine}: {}", service.name);
            }
        }
        // Each copy of a top-level `each` has the string of its place in the list.
        let whole = placed_config(
            &providers,
            state.path(),
            &placed(&spread(), "orbit", &["orbit"], &[]),
            &BTreeSet::new(),
        );
        assert_eq!(
            copies(&whole, "develop/team"),
            [owned("develop/team.0", "a"), owned("develop/team.1", "b")]
        );
    }

    #[test]
    fn an_on_service_runs_on_a_machine_its_pattern_matches_as_a_pool_of_its_count() {
        let state = tempfile::tempdir().expect("a state dir");
        let providers = ProviderRegistry::builtin();
        let on = |machine: &str| {
            let configuration = placed(&spread(), machine, &["nova", "orbit"], &[]);
            placed_config(&providers, state.path(), &configuration, &BTreeSet::new())
        };
        let service = |config: &Config, name: &str| -> Option<Service> {
            config.services.iter().find(|s| s.name == name).cloned()
        };
        let env = |service: &Service| -> Vec<(String, String)> {
            service
                .env
                .iter()
                .map(|binding| (binding.name.clone(), binding.value.clone()))
                .collect()
        };

        // A name that matches only `*` gets the pool of its count, the same on each machine.
        let orbit = on("orbit");
        let twin = service(&orbit, "develop/twin.0").expect("twin runs on orbit");
        assert_eq!(twin.pool, Some(PoolSpec::PerMachine(2)));
        assert!(
            env(&twin).contains(&("AFKD_INSTANCE".to_owned(), "0".to_owned())),
            "{:?}",
            env(&twin)
        );
        assert!(
            env(&twin)
                .iter()
                .all(|(name, _)| name != "AFKD_INSTANCE_COUNT"),
            "{:?}",
            env(&twin)
        );
        let pacer = service(&orbit, "develop/pacer").expect("pacer runs on orbit");
        assert_eq!(pacer.pool, None, "one copy is no pool");

        // Of two patterns that match, the one with the most characters of its own wins: `nova`
        // is the one copy of `pool` and `*` the ten of any other machine.
        assert_eq!(
            service(&orbit, "develop/pool.0").and_then(|s| s.pool),
            Some(PoolSpec::PerMachine(10))
        );
        let nova = on("nova");
        assert_eq!(
            service(&nova, "develop/pool.0")
                .expect("pool runs on nova")
                .pool,
            None
        );

        // A machine no pattern matches runs none of the service.
        assert!(service(&orbit, "develop/solo").is_some());
        assert!(service(&nova, "develop/solo").is_none());
        // Case counts: `Orbit` is not `orbit`.
        let capital = on("Orbit");
        assert!(service(&capital, "develop/solo").is_none());
        assert!(service(&capital, "develop/twin.0").is_some());
    }

    #[test]
    fn a_daemon_of_its_own_files_runs_no_on_service() {
        let state = tempfile::tempdir().expect("a state dir");
        let config = prepare(
            "develop",
            &whole(&spread()),
            &ProviderRegistry::builtin(),
            false,
            state.path(),
        )
        .expect("the configuration prepares");
        let names = |config: &Config| -> Vec<String> {
            let mut names: Vec<String> = config.services.iter().map(|s| s.name.clone()).collect();
            names.sort();
            names
        };
        assert_eq!(names(&config).len(), 12);
        assert_eq!(
            names(&own(config)),
            [
                "develop/build_a",
                "develop/build_b",
                "develop/build_c",
                "develop/jobs.writer",
                "develop/team.0",
                "develop/team.1",
                "develop/triage"
            ]
        );
    }

    #[test]
    fn one_whole_config_placed_again_gets_back_the_copies_a_placement_dropped() {
        let state = tempfile::tempdir().expect("a state dir");
        let providers = ProviderRegistry::builtin();
        let among = placed(&spread(), "orbit", &["nova", "orbit"], &[]);
        let whole = prepare("develop", &among, &providers, false, state.path())
            .expect("the configuration prepares");
        let writers = |config: &Config| -> Vec<String> {
            let mut names: Vec<String> = config
                .services
                .iter()
                .filter(|s| s.name.starts_with("develop/jobs."))
                .map(|s| s.name.clone())
                .collect();
            names.sort();
            names
        };
        // Among [orbit, nova], orbit drops the service nova wins; the whole config still holds it.
        let kept = place(&whole, &among, "orbit", &BTreeSet::new());
        assert_eq!(writers(&kept), Vec::<String>::new());
        // Placed on orbit alone, the same whole config gets back every service it dropped.
        let alone = place(
            &whole,
            &placed(&spread(), "orbit", &["orbit"], &[]),
            "orbit",
            &BTreeSet::new(),
        );
        assert_eq!(writers(&alone), ["develop/jobs.writer"]);
    }

    #[test]
    fn a_machine_builds_the_pool_copies_the_server_asked_it_for_whether_or_not_it_holds_the_base() {
        let state = tempfile::tempdir().expect("a state dir");
        let providers = ProviderRegistry::builtin();
        let files = BTreeMap::from([(
            "daemon.afk".to_owned(),
            r#"import "afkd"; import "svc:interval"

crew :: service(interval) {
  every     1h
  instances n(3)
  on_run proc(run: afkd.Run) {
    $ echo "班 $AFKD_INSTANCE"
  }
}

twin :: service(interval) {
  every     1h
  instances on({ "*": n(2) })
  on_run proc(run: afkd.Run) {
    $ echo "双子 $AFKD_INSTANCE"
  }
}
"#
            .to_owned(),
        )]);
        let machines = ["nova", "orbit"];
        let live = ids(&machines);
        let holder = winner("crew.0", &live).expect("a winner");
        let other = machines
            .into_iter()
            .find(|machine| *machine != holder)
            .expect("another machine");
        let built = |machine: &str, asked: &[&str]| {
            let asked = asked.iter().map(|name| (*name).to_owned()).collect();
            let configuration = placed(&files, machine, &machines, &[]);
            let config = placed_config(&providers, state.path(), &configuration, &asked);
            let mut services = config.services;
            services.sort_by(|a, b| a.name.cmp(&b.name));
            services
        };
        let names = |services: &[Service]| -> Vec<String> {
            services.iter().map(|s| s.name.clone()).collect()
        };

        // Only the winner of `crew.0` loads it, and no other copy is built unasked.
        assert_eq!(
            names(&built(holder, &[])),
            ["develop/crew.0", "develop/twin.0"]
        );
        let unasked = names(&built(other, &[]));
        assert_eq!(unasked, ["develop/twin.0"]);

        // A machine that does not hold `crew.0` builds the copy it is asked for, off the base.
        let services = built(other, &["crew.2"]);
        assert_eq!(names(&services), ["develop/crew.2", "develop/twin.0"]);
        let copy = &services[0];
        let env: Vec<(&str, &str)> = copy
            .env
            .iter()
            .map(|binding| (binding.name.as_str(), binding.value.as_str()))
            .collect();
        assert!(env.contains(&("AFKD_INSTANCE", "2")), "{env:?}");
        assert!(
            env.iter().all(|(name, _)| *name != "AFKD_INSTANCE_COUNT"),
            "{env:?}"
        );
        assert!(!copy.autostart, "the call that asked for it arms it");
        assert_eq!(copy.pool, None, "a copy is no pool");
        assert_eq!(
            copy.on,
            [],
            "a copy of an `n(N)` pool places by no machine's name"
        );

        // The holder builds it beside its own `.0`, the name matched as names fold.
        assert_eq!(
            names(&built(holder, &["CREW.2"])),
            ["develop/crew.0", "develop/crew.2", "develop/twin.0"]
        );

        // The base, no index, no copy of the pool, a copy past the pool's N and a copy of
        // another kind build nothing.
        for name in ["crew.0", "crew.x", "crew", "crew.3", "crew.9", "twin.1"] {
            assert_eq!(names(&built(other, &[name])), unasked, "{name}");
        }
    }

    #[test]
    fn the_placement_score_is_the_first_eight_bytes_of_sha256_of_copy_nul_machine() {
        // Worked out with `printf '<copy>\0<machine>' | sha256sum`, the first 16 hex digits.
        assert_eq!(placement_score("triage", "orbit"), 0xbde0_41ad_cce3_d74f);
        assert_eq!(
            placement_score("jobs.writer", "nova"),
            0xbdef_e9f8_0c08_e939
        );
        assert_eq!(placement_score("builder.2", "織女"), 0x6e51_58a4_63f1_fb5b);
        assert_eq!(placement_score("トリアージ", "nova"), 0xda9b_3247_fc31_2b83);
        assert_eq!(placement_score("トリアージ", "織女"), 0x58ee_bb6e_b1b3_b211);
        // The NUL keeps the copy's name and the machine's id apart.
        assert_ne!(
            placement_score("triage", "orbit"),
            placement_score("triag", "eorbit")
        );

        assert_eq!(
            winner("トリアージ", &ids(&["orbit", "織女"])),
            Some("orbit")
        );
        assert_eq!(
            winner("トリアージ", &ids(&["orbit", "nova", "織女"])),
            Some("nova")
        );
        assert_eq!(winner("builder.2", &ids(&["orbit", "織女"])), Some("織女"));
        assert_eq!(winner("triage", &ids(&["織女"])), Some("織女"));
        assert_eq!(winner("triage", &ids(&[])), None, "no machine wins it");
    }

    #[test]
    fn a_machine_coming_or_going_moves_only_the_copies_it_wins_or_held() {
        /// Where each of [`PLACED`] goes among `machines`.
        fn placing(machines: &BTreeSet<String>) -> Vec<(&'static str, &str)> {
            PLACED
                .iter()
                .map(|&copy| (copy, winner(copy, machines).expect("a winner")))
                .collect()
        }
        let two = ids(&["orbit", "nova"]);
        let three = ids(&["orbit", "nova", "vega"]);
        assert_eq!(
            placing(&two),
            [
                ("build_a", "orbit"),
                ("build_b", "orbit"),
                ("build_c", "orbit"),
                ("triage", "orbit"),
                ("jobs.writer", "nova"),
            ]
        );
        // `vega` coming up takes the copies it wins and moves no other.
        assert_eq!(
            placing(&three),
            [
                ("build_a", "vega"),
                ("build_b", "orbit"),
                ("build_c", "orbit"),
                ("triage", "vega"),
                ("jobs.writer", "nova"),
            ]
        );
        // `nova` going hands on the copies it held and moves no other.
        let without_nova = ids(&["orbit", "vega"]);
        assert_eq!(
            placing(&without_nova),
            [
                ("build_a", "vega"),
                ("build_b", "orbit"),
                ("build_c", "orbit"),
                ("triage", "vega"),
                ("jobs.writer", "orbit"),
            ]
        );
        // So it holds of every copy, whichever machine comes or goes.
        for (fewer, more, id) in [(&two, &three, "vega"), (&without_nova, &three, "nova")] {
            for copy in PLACED {
                let before = winner(copy, fewer).expect("a winner");
                let after = winner(copy, more).expect("a winner");
                assert!(
                    after == before || after == id,
                    "{copy} moved from {before} to {after} when {id} came"
                );
            }
        }
    }

    #[test]
    fn two_configurations_declaring_one_name_run_two_each_under_its_own_root() {
        let state = tempfile::tempdir().expect("a state dir");
        let work = tempfile::tempdir().expect("a work dir");
        let providers = ProviderRegistry::builtin();
        let mut ops = configuration("ops", work.path(), true, false);
        // `ops`'s builder names no `work_dir`, so it works in its configuration's root.
        let text = ops["daemon.afk"].replacen(
            &format!("  work_dir  \"{}\"\n", work.path().display()),
            "",
            1,
        );
        ops.insert("daemon.afk".to_owned(), text);
        let sent = [
            ("ops", ops),
            (
                "develop",
                configuration("develop", work.path(), true, false),
            ),
        ];
        let mut tried = candidates(&providers, state.path(), &sent);
        tried.sort_by(|a, b| a.name.cmp(&b.name));
        let admitted = admit(&providers, tried);
        assert!(admitted.faults.is_empty(), "{:?}", admitted.faults);
        let config = &admitted.config;

        let services: Vec<&str> = config.services.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            services,
            [
                "develop/builder",
                "develop/tester",
                "develop/kick",
                "ops/builder",
                "ops/tester",
                "ops/kick",
            ]
        );
        let lanes: Vec<&str> = config.queues.iter().map(|q| q.name.as_str()).collect();
        assert_eq!(lanes, ["develop/heavy", "ops/heavy"]);
        let lane_of = |name: &str| {
            let service = config.services.iter().find(|s| s.name == name);
            service
                .and_then(|s| s.queue.as_ref())
                .map(|q| q.name.clone())
        };
        assert_eq!(lane_of("develop/builder").as_deref(), Some("develop/heavy"));
        assert_eq!(lane_of("ops/builder").as_deref(), Some("ops/heavy"));

        // Each run dir is under its own configuration's root, and neither root holds the
        // other's.
        let root = |name: &str| {
            let service = config.services.iter().find(|s| s.name == name);
            let service = service.expect("the service");
            crate::runs_base(config, Some(state.path()), &service.root)
                .join(afkd_lang::name_segment(&service.name))
        };
        let runs = state.path().join(RUNS_LEAF);
        assert_eq!(root("develop/builder"), runs.join("develop/builder"));
        assert_eq!(root("ops/builder"), runs.join("ops/builder"));
        let ops_builder = config.services.iter().find(|s| s.name == "ops/builder");
        assert_eq!(
            ops_builder.map(|s| s.root.clone()),
            Some(runs.join("ops/.work"))
        );
        assert!(!root("develop/builder").starts_with(runs.join("ops")));
        assert!(!root("ops/builder").starts_with(runs.join("develop")));
    }

    #[test]
    fn a_configuration_that_does_not_build_beside_the_others_falls_back_alone() {
        let state = tempfile::tempdir().expect("a state dir");
        let providers = ProviderRegistry::builtin();
        let prepared = |name: &str| {
            let files = configuration(name, state.path(), true, false);
            prepare(name, &whole(&files), &providers, false, state.path()).expect(name)
        };
        let develop = prepared("develop");
        let ops_good = prepared("ops");
        // `ops`'s new config names a trigger kind this machine provides no factory for, which
        // only the build finds.
        let mut ops_new = ops_good.clone();
        ops_new.services[0].trigger.kind = "kanban".to_owned();
        let tried = |last_good: Option<Config>| {
            vec![
                Candidate {
                    name: "develop".to_owned(),
                    new: Ok(develop.clone()),
                    last_good: None,
                },
                Candidate {
                    name: "ops".to_owned(),
                    new: Ok(ops_new.clone()),
                    last_good,
                },
            ]
        };

        // With a last good config, `ops` keeps it, and `develop` runs as sent.
        let admitted = admit(&providers, tried(Some(ops_good.clone())));
        assert_eq!(
            admitted.configurations.keys().collect::<Vec<_>>(),
            ["develop", "ops"]
        );
        assert_eq!(admitted.configurations["develop"], develop);
        assert_eq!(admitted.configurations["ops"], ops_good);
        assert_eq!(admitted.faults.keys().collect::<Vec<_>>(), ["ops"]);
        let fault = &admitted.faults["ops"];
        assert!(fault.kept);
        assert!(fault.why.contains("kanban"), "{}", fault.why);

        // With none, it runs nothing, and the merge holds `develop` alone.
        let admitted = admit(&providers, tried(None));
        assert_eq!(
            admitted.configurations.keys().collect::<Vec<_>>(),
            ["develop"]
        );
        assert!(!admitted.faults["ops"].kept);
        assert!(admitted
            .config
            .services
            .iter()
            .all(|service| service.name.starts_with("develop/")));
    }

    #[test]
    fn two_configurations_never_share_a_webhook_route() {
        let state = tempfile::tempdir().expect("a state dir");
        let providers = ProviderRegistry::builtin();
        let secret = "配備-7f3a-a-secret-long-enough-for-a-capability-url";
        let other = "運用-9c2e-another-secret-long-enough-for-a-capability";
        let prepared = |name: &str, files: &BTreeMap<String, String>| {
            prepare(name, &whole(files), &providers, false, state.path()).expect(name)
        };
        let try_ops = |ops: &BTreeMap<String, String>, last_good: Option<Config>| {
            let develop = webhook(secret, "127.0.0.1:18787");
            admit(
                &providers,
                vec![
                    Candidate {
                        name: "develop".to_owned(),
                        new: Ok(prepared("develop", &develop)),
                        last_good: None,
                    },
                    Candidate {
                        name: "ops".to_owned(),
                        new: Ok(prepared("ops", ops)),
                        last_good,
                    },
                ],
            )
        };

        // `ops` registers `develop`'s id on the same address: it is refused, the line naming
        // the address and never the id.
        let clashing = webhook(secret, "127.0.0.1:18787");
        let admitted = try_ops(&clashing, None);
        assert_eq!(
            admitted.configurations.keys().collect::<Vec<_>>(),
            ["develop"]
        );
        let fault = &admitted.faults["ops"];
        assert_eq!(
            fault.why,
            "its webhook `127.0.0.1:18787` route is `develop`'s"
        );
        assert!(!fault.kept);
        assert!(!fault.why.contains(secret));
        assert!(admitted
            .config
            .services
            .iter()
            .all(|service| service.name.starts_with("develop/")));

        // With a last good config of its own route, it keeps that.
        let own = prepared("ops", &webhook(other, "127.0.0.1:18787"));
        let admitted = try_ops(&clashing, Some(own.clone()));
        assert_eq!(admitted.configurations.get("ops"), Some(&own));
        assert!(admitted.faults["ops"].kept);

        // Another id on the address, or the id on another address, is a route of its own.
        for ops in [
            webhook(other, "127.0.0.1:18787"),
            webhook(secret, "127.0.0.1:18788"),
        ] {
            let admitted = try_ops(&ops, None);
            assert!(admitted.faults.is_empty(), "{:?}", admitted.faults);
            assert_eq!(
                admitted.configurations.keys().collect::<Vec<_>>(),
                ["develop", "ops"]
            );
        }
    }

    #[test]
    fn each_configuration_runs_on_its_own_lanes_and_nothing_holds_them_together() {
        // A builder due in each configuration, each on its own `heavy` of 1: both run at once,
        // each held until the runs are released.
        let home = tempfile::tempdir().expect("a home");
        let work = home.path().to_path_buf();
        let run = Joined::start(
            home,
            &[
                ("develop", configuration("develop", &work, true, false)),
                ("ops", configuration("ops", &work, true, false)),
            ],
        );
        run.wait_started(&["develop/builder", "ops/builder"]);
        // Each configuration's lane is its own, and no lane of the bare name was made.
        assert_eq!(run.capacity("develop/heavy"), Some(1));
        assert_eq!(run.capacity("ops/heavy"), Some(1));
        assert_eq!(run.capacity("heavy"), None);
        run.finish();

        // develop's builder and tester on its lane of 1 and ops's builder: ops's runs beside one
        // of develop's, and develop's other waits on develop's lane.
        let home = tempfile::tempdir().expect("a home");
        let work = home.path().to_path_buf();
        let run = Joined::start(
            home,
            &[
                ("develop", configuration("develop", &work, true, true)),
                ("ops", configuration("ops", &work, true, false)),
            ],
        );
        run.wait_started(&["ops/builder"]);
        let deadline = Instant::now() + BUDGET;
        while run.started().len() < 2 {
            assert!(
                Instant::now() < deadline,
                "develop ran nothing: {:?}",
                run.started()
            );
            thread::sleep(Duration::from_millis(20));
        }
        thread::sleep(QUIET);
        let mut started = run.started();
        started.sort();
        assert_eq!(started.len(), 2, "{started:?}");
        assert!(started[0].starts_with("develop/"), "{started:?}");
        assert_eq!(started[1], "ops/builder");
        std::fs::write(work.join("release"), "").expect("release the runs");
        run.wait_started(&["develop/builder", "develop/tester"]);
        run.finish();
    }

    #[test]
    fn a_runs_start_and_capacity_reach_its_own_configuration_only() {
        let home = tempfile::tempdir().expect("a home");
        let work = home.path().to_path_buf();
        let run = Joined::start(
            home,
            &[
                ("develop", configuration("develop", &work, false, false)),
                ("ops", configuration("ops", &work, false, false)),
            ],
        );
        run.control.send(ServiceControl::Run {
            name: "develop/kick".to_owned(),
        });
        run.wait_started(&["develop/builder"]);
        let deadline = Instant::now() + BUDGET;
        while run.capacity("develop/heavy") != Some(3) {
            assert!(Instant::now() < deadline, "develop/heavy was not widened");
            thread::sleep(Duration::from_millis(20));
        }
        thread::sleep(QUIET);
        assert!(
            !run.started().iter().any(|s| s.starts_with("ops/")),
            "{:?}",
            run.started()
        );
        assert_eq!(run.capacity("ops/heavy"), Some(1));
        assert_eq!(run.capacity("heavy"), None);
        run.finish();
    }
}

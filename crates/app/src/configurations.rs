//! The configurations a joined daemon runs side by side. Each is loaded and checked from its
//! own files, apart from the others, and named under its own name ([`Config::under`]), so two
//! that both declare a `builder` run two. One that does not load, or does not build beside the
//! ones admitted before it, or would share a webhook route with one of them, is its own fault
//! alone: it keeps its last good config, or runs nothing, and the others run as sent. A
//! configuration on several machines runs on each only the `per_config` copies of its services
//! that the machine's share holds, and every `per_machine` copy and `auto_per_machine` pool.

use std::collections::BTreeMap;
use std::iter;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use afkd_lang::{instance_split, Config, Service};
use afkd_wire::cloud::Share;
use afkd_wire::paths::RUNS_LEAF;
use sha2::{Digest, Sha256};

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

/// One configuration a reload tries: its name, its new config prepared or why it is not, and
/// the last good config it ran, if any.
#[derive(Debug)]
pub(crate) struct Candidate {
    /// The configuration's name.
    pub name: String,
    /// Its new config, as [`prepare`] made it, or each line that says why it does not run.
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

/// Loads configuration `name` from its `files` against `providers` and checks it alone: its
/// name, the settings only the machine has, and whether its sandboxes can be confined on a
/// chokepoint that `has_confiner` or not. Keeps of its services the ones the machine's `share`
/// [`holds`], makes its working dir under `state` and returns its config named under it.
///
/// # Errors
///
/// Returns each line that says why the configuration does not run: each finding of files that
/// do not load, as `afkd validate` heads it, or the one reason a config that loads does not run.
pub(crate) fn prepare(
    name: &str,
    files: &BTreeMap<String, String>,
    share: Share,
    providers: &ProviderRegistry,
    has_confiner: bool,
    state: &Path,
) -> Result<Config, Vec<String>> {
    if !is_configuration_name(name) {
        return Err(vec![format!(
            "`{name}` is not a configuration name the machine can run"
        )]);
    }
    let mut config = load_memory(files, providers)?;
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
    // A service with no copy here is not loaded; its lanes, agents and sandboxes stay, since a
    // copy that is here may share them.
    config.services.retain(|service| holds(share, service));
    let work_root = work_root(state, name);
    std::fs::create_dir_all(&work_root).map_err(|err| {
        vec![format!(
            "its working dir {} cannot be made: {err}",
            work_root.display()
        )]
    })?;
    Ok(config.under(name, &work_root))
}

/// Whether the machine's `share` holds `service`, one of a configuration's services before it
/// is named under the configuration: copy `n` of an `instances per_config(N)` service when the
/// share holds `n`, a one-instance service when it holds the service's [`placement_hash`], and
/// every copy of `per_machine(N)` and of an `auto_per_machine` pool on every machine, each
/// growing a pool of its own.
fn holds(share: Share, service: &Service) -> bool {
    if service.per_machine {
        return true;
    }
    match instance_split(&service.name) {
        Some((_, copy)) => share.holds(copy as u64),
        None => share.holds(placement_hash(&service.name)),
    }
}

/// The number a one-instance service is placed by: the first 8 bytes of the SHA-256 of its
/// `name`, read big-endian. A fixed hash, never a seeded one, so every machine places it alike.
fn placement_hash(name: &str) -> u64 {
    let digest = Sha256::digest(name.as_bytes());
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
    afkd.start("builder")
    afkd.set_capacity("heavy", 3)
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
                new: prepare(name, files, Share::WHOLE, providers, false, state),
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
            prepare(name, files, Share::WHOLE, &providers, false, state.path()).expect_err(name)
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
                "daemon.afk:30:10: error: std namespace afkd has no member \"set_capacty\"",
            ]
        );

        // One that runs is named under its name, its working dir made in its own root.
        let config = prepare(
            "nightly-2",
            &develop,
            Share::WHOLE,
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

    /// A configuration of three `per_config` `builder` copies, the one-instance `triage`, two
    /// `per_machine` `twin` copies, the `per_machine(1)` `pacer`, an `auto_per_machine` `pool`
    /// and its `jobs` package's `writer`.
    fn spread() -> BTreeMap<String, String> {
        let daemon = r#"import "afkd"; import "svc:interval"
import "jobs"

// 分散 — builds spread over the configuration's machines
builder :: service(interval) {
  every     1h
  instances per_config(3)
  on_run proc(run: afkd.Run) {
    $ echo "ビルド $AFKD_INSTANCE"
  }
}

triage :: service(interval) {
  every     1h
  instances per_config(1)
  on_run proc(run: afkd.Run) {
    $ echo "トリアージ"
  }
}

twin :: service(interval) {
  every     1h
  instances per_machine(2)
  on_run proc(run: afkd.Run) {
    $ echo "双子 $AFKD_INSTANCE"
  }
}

pacer :: service(interval) {
  every     1h
  instances per_machine(1)
  on_run proc(run: afkd.Run) {
    $ echo "ペース"
  }
}

pool :: service(interval) {
  every     1h
  instances auto_per_machine
  on_run proc(run: afkd.Run) {
    $ true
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

    #[test]
    fn a_share_holds_every_ofth_copy_one_hashed_single_service_and_every_pool() {
        let state = tempfile::tempdir().expect("a state dir");
        let providers = ProviderRegistry::builtin();
        let services = |share: Share| {
            let config = prepare("develop", &spread(), share, &providers, false, state.path())
                .expect("the configuration prepares");
            let mut names: Vec<String> = config.services.into_iter().map(|s| s.name).collect();
            names.sort();
            names
        };
        assert_eq!(
            services(Share::new(0, 2).unwrap()),
            [
                "develop/builder.0",
                "develop/builder.2",
                "develop/pacer",
                "develop/pool.0",
                "develop/triage",
                "develop/twin.0",
                "develop/twin.1"
            ]
        );
        assert_eq!(
            services(Share::new(1, 2).unwrap()),
            [
                "develop/builder.1",
                "develop/jobs.writer",
                "develop/pacer",
                "develop/pool.0",
                "develop/twin.0",
                "develop/twin.1"
            ]
        );
        assert_eq!(
            services(Share::WHOLE),
            [
                "develop/builder.0",
                "develop/builder.1",
                "develop/builder.2",
                "develop/jobs.writer",
                "develop/pacer",
                "develop/pool.0",
                "develop/triage",
                "develop/twin.0",
                "develop/twin.1"
            ]
        );
        // A copy keeps its count whatever machine it lands on.
        let config = prepare(
            "develop",
            &spread(),
            Share::new(1, 2).unwrap(),
            &providers,
            false,
            state.path(),
        )
        .expect("the configuration prepares");
        let builder = config
            .services
            .iter()
            .find(|s| s.name == "develop/builder.1");
        let env: Vec<(&str, &str)> = builder
            .expect("builder.1")
            .env
            .iter()
            .map(|binding| (binding.name.as_str(), binding.value.as_str()))
            .collect();
        assert!(env.contains(&("AFKD_INSTANCE", "1")), "{env:?}");
        assert!(env.contains(&("AFKD_INSTANCE_COUNT", "3")), "{env:?}");
    }

    #[test]
    fn the_placement_hash_is_the_first_eight_bytes_of_sha256() {
        // Worked out with `printf %s <name> | sha256sum`, the first 16 hex digits.
        assert_eq!(placement_hash("triage"), 0x0f91_6789_d300_a986);
        assert_eq!(placement_hash("jobs.writer"), 0x1b7b_b5ef_ef99_a32b);
        assert_eq!(placement_hash("トリアージ"), 0x85c1_2ea1_58e9_9be0);
        let lands = |name: &str, of: u32| {
            (0..of)
                .find(|&index| Share::new(index, of).unwrap().holds(placement_hash(name)))
                .expect("one place holds it")
        };
        assert_eq!(lands("triage", 2), 0);
        assert_eq!(lands("triage", 3), 2);
        assert_eq!(lands("jobs.writer", 2), 1);
        assert_eq!(lands("トリアージ", 3), 0);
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
            prepare(name, &files, Share::WHOLE, &providers, false, state.path()).expect(name)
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
            prepare(name, files, Share::WHOLE, &providers, false, state.path()).expect(name)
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

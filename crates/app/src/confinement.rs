//! Platform-selected confinement: the one place that names a backend (`bwrap`), probes for
//! it and decides whether a run can be confined or must be refused. Selection runs at run
//! time, never in the hermetic `build_services`, since tool availability is liveness. Fail
//! closed, unconditionally: a declared sandbox with no backend refuses the run rather than
//! running it unconfined, and that refusal is not a config error.

use std::path::PathBuf;

use afkd_engine::host::Host as _;
use afkd_lang::Config;
use afkd_sandbox::Confiner;
use afkd_system::SystemHost;

use crate::{sandbox_registry, uses_in_sandbox};

/// The `bwrap` program this wiring probes for on `PATH`.
const BWRAP: &str = "bwrap";

/// Why a run was refused before it started: a sandbox this platform cannot honor. Not a
/// [`afkd_lang::ConfigError`], which would couple well-formedness to the platform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfinementUnavailable {
    /// The service whose sandbox could not be honored.
    service: String,
    /// Why the platform cannot confine.
    reason: String,
}

impl ConfinementUnavailable {
    /// The fail-closed message printed to stderr.
    #[must_use]
    pub fn message(&self) -> String {
        format!(
            "jail required but unavailable on this platform: \
             service `{}` declares a jail but {}. \
             Refusing to run unconfined (ADR-0011 §5: a jail is enforced or the \
             run does not start - there is no unconfined fallback).",
            self.service, self.reason
        )
    }
}

impl std::fmt::Display for ConfinementUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for ConfinementUnavailable {}

/// The outcome of a run's confinement selection.
pub enum ConfinerSelection {
    /// No service applies a sandbox, so the chokepoint keeps its no-backend default.
    Unconfined,
    /// A backend serves every service: one stateless confiner maps any composed policy to a
    /// plan.
    Confiner(Box<dyn Confiner>),
    /// A declared sandbox cannot be honored here, so the run is refused.
    Refused(ConfinementUnavailable),
}

impl std::fmt::Debug for ConfinerSelection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unconfined => f.write_str("Unconfined"),
            Self::Confiner(_) => f.debug_tuple("Confiner").finish_non_exhaustive(),
            Self::Refused(why) => f.debug_tuple("Refused").field(why).finish(),
        }
    }
}

/// Selects the chokepoint confiner for `config`'s services at run time: finds the services
/// whose reachable code applies a sandbox, probes for a backend, and maps the two.
#[must_use]
pub fn select_confiner(config: &Config) -> ConfinerSelection {
    // One registry for every service, so the walk is O(services + sandboxes).
    let registry = sandbox_registry(&config.sandboxes);

    // Key-blind: it inspects IR shape and reads no policy key.
    let sandboxed: Vec<&str> = config
        .services
        .iter()
        .filter(|service| uses_in_sandbox(config, service, &registry))
        .map(|service| service.name.as_str())
        .collect();

    // The one host touch stays out of the pure decision, so its arms are testable anywhere.
    decide_confiner(
        sandboxed.first().map(ToString::to_string),
        bwrap_available(),
    )
}

/// The chokepoint confiner of a joined daemon, chosen before any config it runs is known: the
/// `bwrap` backend when it is available, so a configuration that declares a sandbox can be
/// confined when it arrives, and none otherwise, so such a config is refused at its reload.
/// An empty policy composes to identity on it, so an unsandboxed service runs as on any
/// chokepoint.
pub(crate) fn joined_confiner() -> ConfinerSelection {
    if bwrap_available() {
        ConfinerSelection::Confiner(bwrap_confiner())
    } else {
        ConfinerSelection::Unconfined
    }
}

/// The `bwrap` backend, starting each sandbox through this afkd binary's network launcher and
/// the `bwrap` [`bwrap_path`] finds.
pub(crate) fn bwrap_confiner() -> Box<dyn Confiner> {
    Box::new(afkd_bwrap::BwrapConfiner::new(
        afkd_system::tools::afkd_binary(),
        bwrap_path(),
    ))
}

/// The pure selection over the host facts: the first sandboxed service, if any, and whether
/// a backend exists. A declared sandbox with no backend is always `Refused`.
fn decide_confiner(
    sandboxed_service: Option<String>,
    backend_available: bool,
) -> ConfinerSelection {
    let Some(service) = sandboxed_service else {
        return ConfinerSelection::Unconfined;
    };

    if backend_available {
        return ConfinerSelection::Confiner(bwrap_confiner());
    }

    ConfinerSelection::Refused(ConfinementUnavailable {
        service,
        reason: unavailable_reason(),
    })
}

/// Whether `bwrap` is available here: Linux with it on `PATH`, by the lookup the confiner
/// takes its path from. No spawn: a host whose user namespaces do not work fails the spawn
/// closed at the chokepoint instead.
#[must_use]
pub fn bwrap_available() -> bool {
    cfg!(target_os = "linux") && bwrap_path().is_some()
}

/// The absolute path of the first `bwrap` on the daemon's own `PATH`, an empty or relative
/// entry skipped, or `None`. The confiner execs it by this path, so a sandbox starts whatever
/// its working directory and whether or not its environment holds a `PATH`.
#[must_use]
pub fn bwrap_path() -> Option<PathBuf> {
    SystemHost.which(BWRAP, None).map(PathBuf::from)
}

/// The reason no backend was selected, for the fail-closed message.
fn unavailable_reason() -> String {
    unavailable_reason_for(cfg!(target_os = "linux"))
}

/// The fail-closed reason, on `is_linux`: on Linux the tool is missing from `PATH`, elsewhere
/// there is no backend for the OS.
fn unavailable_reason_for(is_linux: bool) -> String {
    if is_linux {
        format!("the `{BWRAP}` jail backend is not installed (not found on PATH)")
    } else {
        format!(
            "no confinement backend is available for this OS \
             (the `{BWRAP}` backend is Linux-only)"
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::confinable_stacks;
    use crate::testconfig::load_src;

    /// Whether a reload can run each selection on a chokepoint with a confiner and on one
    /// without: no backend is never runnable, a confiner only where the chokepoint has one,
    /// and an unconfined config anywhere.
    #[test]
    fn a_reload_runs_a_sandbox_only_on_a_chokepoint_that_confines() {
        let fault = |selection, has_confiner| crate::confinement_fault(selection, has_confiner);
        assert_eq!(fault(ConfinerSelection::Unconfined, false), None);
        assert_eq!(fault(ConfinerSelection::Unconfined, true), None);
        let confiner = || decide_confiner(Some("develop/builder".to_owned()), true);
        assert_eq!(fault(confiner(), true), None);
        assert_eq!(
            fault(confiner(), false).as_deref(),
            Some(crate::RELOAD_NEEDS_CONFINER)
        );
        for has_confiner in [false, true] {
            let refused = decide_confiner(Some("develop/builder".to_owned()), false);
            let why = fault(refused, has_confiner).expect("no backend never runs");
            assert!(
                why.contains("service `develop/builder` declares a jail"),
                "{why}"
            );
        }
    }

    #[test]
    fn a_with_sandbox_scope_alone_selects_a_backend_or_fails_closed() {
        // No `jail` setting, only a `jailed` block after an unconfined command.
        // It must select a backend or fail closed, and never read as unsandboxed. On this
        // host `bwrap_available()` decides which arm is correct, so there is no host-gated
        // dead arm: the expected selection is computed from the same probe. The control, a
        // config that enters no sandbox, is unconfined.
        let unconfined = load_src(
            "import \"afkd\"; import \"svc:interval\"\n\ns :: service(interval) {\n  every 1h\n  on_run proc(run: afkd.Run) {\n    $ true\n  }\n}\n",
        );
        assert!(matches!(
            select_confiner(&unconfined),
            ConfinerSelection::Unconfined
        ));
        let cfg = load_src(
            r#"import "afkd"; import "svc:interval"

repo_only :: jail { network []; read_write [ "/repo" ] }

s :: service(interval) {
  every 1h
  work_dir "/repo"
  on_run proc(run: afkd.Run) {
    $ echo before
    jailed repo_only {
      $ true
    }
  }
}
"#,
        );
        let selection = select_confiner(&cfg);
        if bwrap_available() {
            assert!(matches!(selection, ConfinerSelection::Confiner(_)));
        } else {
            let ConfinerSelection::Refused(r) = selection else {
                unreachable!("no bwrap + jailed ⇒ Refused (fail closed)")
            };
            assert_eq!(r.service, "s");
        }
    }

    #[test]
    fn the_built_in_jail_alone_selects_no_confiner() {
        // `unconfined` is no definition and confines nothing (§8.3): a service in it, and a
        // block in it, name no sandbox, so a host with no backend is no refusal and one with a
        // backend gets none selected.
        let cfg = load_src(
            "import \"afkd\"; import \"svc:interval\"\n\ns :: service(interval) {\n  every 1h\n  work_dir \"/srv/リポ\"\n  jail unconfined\n  on_run proc(run: afkd.Run) {\n    $ echo 日本\n    jailed unconfined {\n      $ true\n    }\n  }\n}\n",
        );
        let service = &cfg.services[0];
        assert_eq!(service.sandbox.as_deref(), Some("unconfined"));
        let registry = sandbox_registry(&cfg.sandboxes);
        assert!(!uses_in_sandbox(&cfg, service, &registry));
        assert_eq!(confinable_stacks(&cfg, service, &registry).len(), 0);
        // Whatever `bwrap_available()` says: the selection reads no host fact for it.
        assert!(matches!(
            select_confiner(&cfg),
            ConfinerSelection::Unconfined
        ));
    }

    #[test]
    fn the_refusal_names_the_service_on_either_platform() {
        // The fail-closed message names the service and the backend, in plain-hyphen prose
        // (the UI-string sweep), and `Display` renders the same message — the binary prints
        // it through `Error`/`Display`, not only `message()`. Both platform wordings are
        // exercised on one host through the pure helper, since the non-Linux arm is
        // otherwise unreachable from a Linux box.
        for (linux, says) in [(true, "not installed"), (false, "Linux-only")] {
            let refusal = ConfinementUnavailable {
                service: "build".to_owned(),
                reason: unavailable_reason_for(linux),
            };
            let msg = refusal.message();
            for needle in [
                "required but unavailable",
                "service `build`",
                "Refusing to run",
                BWRAP,
                says,
            ] {
                assert!(msg.contains(needle), "{needle}: {msg}");
            }
            assert!(!msg.contains('—'), "no em dash in the message: {msg}");
            assert_eq!(refusal.to_string(), msg);
        }
    }

    #[test]
    fn the_pure_decision_is_unconfined_confined_or_refused() {
        // No service applies a sandbox ⇒ Unconfined, whatever the backend. A sandboxed
        // service and an available backend ⇒ a Confiner. A sandboxed service and NO backend
        // ⇒ Refused, naming the first such service: the fail-closed arm, unreachable on a
        // bwrap-present host through `select_confiner` but exercised directly here. There is
        // no unconfined fallback (ADR-0011 §5). Compared by value against the exact expected
        // refusal, so the assertion has no dead "wrong variant" arm.
        for backend in [true, false] {
            assert!(
                matches!(
                    decide_confiner(None, backend),
                    ConfinerSelection::Unconfined
                ),
                "backend {backend}"
            );
        }
        assert!(matches!(
            decide_confiner(Some("s".to_owned()), true),
            ConfinerSelection::Confiner(_)
        ));
        let expected = ConfinementUnavailable {
            service: "build".to_owned(),
            reason: unavailable_reason_for(cfg!(target_os = "linux")),
        };
        assert!(matches!(
            decide_confiner(Some("build".to_owned()), false),
            ConfinerSelection::Refused(r) if r == expected
        ));
    }
}

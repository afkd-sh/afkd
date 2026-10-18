//! Platform-selected confinement wiring (ADR-0011 §5/§6/§8): the **one** place
//! that names a confinement backend (`bwrap`), probes the environment for it, and
//! decides whether a run can be confined or must be **refused** (fail-closed).
//!
//! ## Why this lives in `afkd-app` and not the core
//!
//! ADR-0011 §8 keeps backend *selection* in the wiring crate, keyed on the
//! **environment** (Linux + `bwrap` available → `bwrap`), never on a config token.
//! `config`/`engine`/`system`/`afkd-sandbox` name no backend; this module is
//! where the vendor name `bwrap` and the platform choice finally appear, exactly
//! as the provider registry is the only place that names Claude. The
//! `app → bwrap` crate edge is the analogue of `app → claude`.
//!
//! ## Why selection runs at RUN time, not in `build_services`
//!
//! ADR-0010 makes `build_services` **hermetic** (no network, no spawn, no probe)
//! so `validate` and the `shipped_example_parses_and_validates` guard stay
//! offline-safe. Tool **availability** (is `bwrap` installed?) is a *liveness*
//! concern — the class ADR-0010 excludes. So [`select_confiner`] is called from
//! [`crate::run`] at the start of a run, **after** the hermetic construction path
//! (which already validated every policy's well-formedness offline, via
//! `afkd_sandbox::validate`) and **before** the supervisor blocks; it never runs
//! under `validate`.
//!
//! ## Fail-closed is unconditional (ADR-0011 §5)
//!
//! `enforcement` is gone: there is no `best_effort` opt-out. If **any** service
//! declares a (non-empty) sandbox and **no** backend is available on this
//! platform, the run is **refused** — never run unconfined. The refusal is a
//! *liveness* error, not a [`afkd_config::ConfigError`] (the config is
//! well-formed; the platform simply cannot enforce it — the line ADR-0010 draws).

use afkd_config::Config;
use afkd_sandbox::Confiner;

use crate::{sandbox_registry, uses_in_sandbox};

/// The `bwrap` program this wiring probes for on `PATH`. Named here (the wiring)
/// and in `afkd-bwrap` alone — never in `config`/`engine`/`system`/`sandbox`
/// (ADR-0011 §6/§8).
const BWRAP: &str = "bwrap";

/// Why a run was **refused before it started** because a sandbox could not be
/// honored on this platform (ADR-0011 §5 fail-closed). This is a *liveness*
/// refusal — the config is well-formed (it validated through `build_services`);
/// the platform simply cannot enforce the declared sandbox. It is therefore
/// **not** a [`afkd_config::ConfigError`] (that would couple config
/// well-formedness to platform availability, the exact line ADR-0010 draws): the
/// caller renders it to stderr and exits failure, refusing to run unconfined.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfinementUnavailable {
    /// The service whose sandbox could not be honored.
    service: String,
    /// Why the platform cannot confine (no backend selected, with the reason).
    reason: String,
}

impl ConfinementUnavailable {
    /// The fail-closed message the binary prints to stderr.
    pub fn message(&self) -> String {
        format!(
            "sandbox isolation required but unavailable on this platform: \
             service `{}` declares a sandbox but {}. \
             Refusing to run unconfined (ADR-0011 §5: a sandbox is enforced or the \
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

/// The outcome of platform/capability selection for a run's confinement needs
/// (ADR-0011 §5/§6). Decided at **run time** from the environment + whether any
/// service declares a sandbox, then turned into the chokepoint's confiner.
pub enum ConfinerSelection {
    /// No service needs confinement (no sandbox declared anywhere): the chokepoint
    /// keeps its no-backend default and nothing changes (ADR-0011 §2). An
    /// unsandboxed spawn composes to `None` and runs unchanged.
    Unconfined,
    /// A backend was selected and at least one service needs confinement: install
    /// this confiner on the chokepoint so every policy-carrying spawn is confined.
    /// One stateless confiner serves all services (it maps any composed policy →
    /// plan).
    Confiner(Box<dyn Confiner>),
    /// A declared sandbox cannot be honored here (no backend available): the run is
    /// **refused** (ADR-0011 §5 fail-closed) rather than run unconfined.
    Refused(ConfinementUnavailable),
}

/// Select the chokepoint confiner for `config`'s services at **run time**
/// (ADR-0011 §5/§6). This is the liveness decision `build_services` deliberately
/// does not make (ADR-0010 hermeticity).
///
/// Steps:
/// 1. Find the services that **apply** a sandbox — i.e. whose reachable bodies use
///    an `in_sandbox` or `with sandbox(…)` scope, or name a sandbox in reachable v2
///    code, referencing a defined policy (ADR-0015 §2), reusing
///    the crate's key-blind `uses_in_sandbox` walk — **no key reads**, no
///    enforcement (it is gone, §5).
/// 2. Probe the environment for a backend ([`bwrap_available`]): Linux + `bwrap`
///    on `PATH` → the `bwrap` backend; otherwise none.
/// 3. Map the two together:
///    - no service applies a sandbox → [`ConfinerSelection::Unconfined`].
///    - a backend is available → install [`afkd_bwrap::BwrapConfiner`]
///      ([`ConfinerSelection::Confiner`]); it confines the policy-carrying spawns
///      and is identity for no-policy spawns.
///    - no backend, but some service applies a sandbox →
///      [`ConfinerSelection::Refused`] (fail closed, unconditional — ADR-0011 §5).
pub fn select_confiner(config: &Config) -> ConfinerSelection {
    // Build the name→policy registry **once** and reuse it across every service:
    // `uses_in_sandbox` resolves sandbox names through it, so threading the
    // prebuilt registry in keeps this an O(services + sandboxes) walk rather than
    // rebuilding the registry per service. Behavior is identical (same resolution).
    let registry = sandbox_registry(&config.sandboxes);

    // The services that apply a sandbox via an `in_sandbox` or `with sandbox(…)` scope.
    // The walk is key-blind (it inspects `Step` and IR shape, reads no policy key); a
    // service that names no sandbox is unsandboxed (ADR-0015 §3).
    let sandboxed: Vec<&str> = config
        .services
        .iter()
        .filter(|service| uses_in_sandbox(config, service, &registry))
        .map(|service| service.name.as_str())
        .collect();

    // Thin wrapper: probe the host (impure), then defer the whole selection
    // decision to the pure core below. Probing here keeps the one host touch
    // (`bwrap_available`) out of the decision logic so the core is unit-testable
    // with synthetic facts on any host (the host-gated arms are otherwise
    // unreachable from this Linux-with-bwrap box).
    decide_confiner(sandboxed.first().map(|s| s.to_string()), bwrap_available())
}

/// The **pure** confiner-selection decision (ADR-0011 §5/§6), factored out of
/// [`select_confiner`] so it can be unit-tested with synthetic host facts (the
/// fail-closed `Refused` arm and the non-Linux reason are otherwise unreachable
/// from a Linux box with `bwrap` installed). Takes the decision *facts* — whether
/// any service applies a sandbox (`sandboxed_service`, the first such service
/// name, or `None` when none does) and whether a backend is available on this
/// host (`backend_available`) — and maps them to a [`ConfinerSelection`],
/// touching neither the OS nor `PATH`. `Refused` is returned unconditionally when
/// a sandbox is declared but no backend exists — there is no best_effort fallback
/// (§5).
fn decide_confiner(
    sandboxed_service: Option<String>,
    backend_available: bool,
) -> ConfinerSelection {
    let Some(service) = sandboxed_service else {
        // "No sandbox applied anywhere" is unsandboxed (ADR-0011 §2): the
        // chokepoint needs no backend.
        return ConfinerSelection::Unconfined;
    };

    if backend_available {
        // Linux + bwrap: install the real backend. It is stateless wrt service —
        // one instance maps any composed policy → plan, and is never consulted for
        // an unsandboxed (empty-stack) spawn — so one installed confiner serves
        // every service.
        return ConfinerSelection::Confiner(Box::new(afkd_bwrap::BwrapConfiner));
    }

    // No backend on this platform, but a sandbox is declared: fail closed —
    // unconditionally, for the first such service (ADR-0011 §5). There is no
    // best_effort warn-and-continue path.
    ConfinerSelection::Refused(ConfinementUnavailable {
        service,
        reason: unavailable_reason(),
    })
}

/// Whether the `bwrap` confinement backend is available **in this environment**
/// (ADR-0011 §6): Linux with the `bwrap` binary on `PATH`.
///
/// A cheap capability probe — an OS check plus a `PATH` lookup, no spawn. (The
/// stronger "do unprivileged user namespaces actually work?" check is left to the
/// kernel: a spawn that bwrap cannot set up fails the spawn closed at the
/// chokepoint, ADR-0011 §5, rather than silently under-confining.) Runs at run
/// time only, never in the hermetic `build_services` (ADR-0010).
pub fn bwrap_available() -> bool {
    cfg!(target_os = "linux") && which_on_path(BWRAP).is_some()
}

/// The human-readable reason no backend was selected, for the fail-closed
/// message (ADR-0011 §5). Thin wrapper: reads the live platform, then defers to
/// the pure [`unavailable_reason_for`] so both wordings stay testable on one host.
fn unavailable_reason() -> String {
    unavailable_reason_for(cfg!(target_os = "linux"))
}

/// The **pure** fail-closed reason wording (ADR-0011 §5), parameterised on
/// `is_linux` so both arms are exercisable on a single host (the non-Linux arm is
/// otherwise unreachable on a Linux box). On Linux the backend is present but the
/// tool is absent from PATH; off Linux there is no backend for the OS at all.
fn unavailable_reason_for(is_linux: bool) -> String {
    if is_linux {
        format!("the `{BWRAP}` sandbox tool is not installed (not found on PATH)")
    } else {
        format!(
            "no confinement backend is available for this OS \
             (the `{BWRAP}` backend is Linux-only)"
        )
    }
}

/// Look up `program` on `PATH`, returning the first executable match — a minimal,
/// dependency-free `which`. Used by [`bwrap_available`]; a liveness probe, never
/// run during hermetic construction (ADR-0010).
fn which_on_path(program: &str) -> Option<std::path::PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).find_map(|dir| {
        let candidate = dir.join(program);
        is_executable_file(&candidate).then_some(candidate)
    })
}

/// Whether `path` is a regular file the current user may execute (`+x`). A best
/// guess sufficient for a `PATH` probe; the chokepoint's spawn is the real test.
fn is_executable_file(path: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(path) {
        Ok(meta) => meta.is_file() && (meta.permissions().mode() & 0o111 != 0),
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testconfig::load_src;

    #[test]
    fn no_sandbox_anywhere_selects_unconfined() {
        let cfg = load_src(
            "import \"core\"; import \"core:interval\"\n\ns :: service(interval) {\n  every 1h\n  on_run(run: core.Run) {\n    $ true\n  }\n}\n",
        );
        assert!(matches!(
            select_confiner(&cfg),
            ConfinerSelection::Unconfined
        ));
    }

    #[test]
    fn sandboxed_service_selects_a_backend_or_fails_closed() {
        // Gated on the probe so the test is correct on a host without bwrap too.
        let cfg = load_src(
            r#"import "core"; import "core:interval"

repo_only :: sandbox { network none; read_write [ "/repo" ] }

s :: service(interval) {
  every 1h
  work_dir "/repo"
  sandbox  repo_only
  on_run(run: core.Run) {
    $ true
  }
}
"#,
        );
        // The wrapper threads the host probe into the pure core: on this host
        // `bwrap_available()` decides which arm is correct. (The pure core covers
        // *both* arms directly in the `pure_decision_*` tests; here we only assert
        // the wrapper agrees with the live probe, so there is no host-gated dead
        // arm — the expected selection is computed from the same probe.)
        let selection = select_confiner(&cfg);
        if bwrap_available() {
            assert!(matches!(selection, ConfinerSelection::Confiner(_)));
        } else {
            // No bwrap: a declared sandbox must fail closed, never run unconfined.
            let ConfinerSelection::Refused(r) = selection else {
                unreachable!("no bwrap + sandbox ⇒ Refused (fail closed)")
            };
            assert_eq!(r.service, "s");
        }
    }

    #[test]
    fn a_with_sandbox_scope_alone_selects_a_backend_or_fails_closed() {
        // The v2 twin of the test above: no `sandbox` setting, only a `with sandbox(…)`
        // scope after an unconfined command. It must select a backend or fail closed,
        // and never read as unsandboxed.
        let cfg = load_src(
            r#"import "core"; import "core:interval"

repo_only :: sandbox { network none; read_write [ "/repo" ] }

s :: service(interval) {
  every 1h
  work_dir "/repo"
  on_run(run: core.Run) {
    $ echo before
    with sandbox(repo_only) {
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
                unreachable!("no bwrap + with sandbox ⇒ Refused (fail closed)")
            };
            assert_eq!(r.service, "s");
        }
    }

    #[test]
    fn refusal_message_names_the_service_and_is_fail_closed() {
        let refusal = ConfinementUnavailable {
            service: "build".to_string(),
            reason: "the `bwrap` sandbox tool is not installed".to_string(),
        };
        let msg = refusal.message();
        assert!(msg.contains("required but unavailable"), "{msg}");
        assert!(msg.contains("service `build`"), "{msg}");
        assert!(msg.contains("Refusing to run"), "{msg}");
        // The prose uses a plain hyphen, not an em dash (UI-string sweep).
        assert!(!msg.contains('—'), "no em dash in the message: {msg}");
        // `Display` renders the same fail-closed message (the binary prints it via
        // the `Error`/`Display` surface, not only `message()`).
        assert_eq!(refusal.to_string(), msg);
    }

    #[test]
    fn pure_decision_no_sandbox_is_unconfined() {
        // No service applies a sandbox ⇒ Unconfined regardless of backend.
        assert!(matches!(
            decide_confiner(None, true),
            ConfinerSelection::Unconfined
        ));
        assert!(matches!(
            decide_confiner(None, false),
            ConfinerSelection::Unconfined
        ));
    }

    #[test]
    fn pure_decision_backend_present_selects_confiner() {
        // A sandboxed service + an available backend ⇒ a Confiner is installed.
        assert!(matches!(
            decide_confiner(Some("s".to_string()), true),
            ConfinerSelection::Confiner(_)
        ));
    }

    #[test]
    fn pure_decision_backend_absent_refuses_fail_closed() {
        // A sandboxed service + NO backend ⇒ Refused, naming the first such
        // service: the fail-closed arm, unreachable on this bwrap-present host
        // through `select_confiner` but exercised directly here. There is no
        // unconfined fallback (ADR-0011 §5). Compared by value against the exact
        // expected refusal (`ConfinementUnavailable: PartialEq`) so the assertion
        // has no dead "wrong variant" arm.
        let expected = ConfinementUnavailable {
            service: "build".to_string(),
            reason: unavailable_reason_for(cfg!(target_os = "linux")),
        };
        assert!(matches!(
            decide_confiner(Some("build".to_string()), false),
            ConfinerSelection::Refused(r) if r == expected
        ));
        // And the carried reason names the backend (independent of host wording).
        assert!(expected.reason.contains(BWRAP), "{}", expected.reason);
    }

    #[test]
    fn pure_reason_wording_covers_both_platforms() {
        // Both platform wordings are exercised on one host via the pure helper:
        // the non-Linux arm is otherwise unreachable from a Linux box.
        let linux = unavailable_reason_for(true);
        assert!(linux.contains(BWRAP), "{linux}");
        assert!(linux.contains("not installed"), "{linux}");
        let other = unavailable_reason_for(false);
        assert!(other.contains(BWRAP), "{other}");
        assert!(other.contains("Linux-only"), "{other}");
    }

    #[test]
    fn bwrap_probe_finds_a_program_on_path() {
        // The probe finds a ubiquitous program; bwrap availability is environment
        // dependent and asserted via `bwrap_available()` in the selection test.
        assert!(which_on_path("sh").is_some(), "sh must be on PATH");
        assert!(which_on_path("definitely-not-a-real-binary-xyz").is_none());
    }

    #[test]
    fn is_executable_file_requires_a_regular_file_with_the_x_bit() {
        // The `PATH` probe's actual predicate. `bwrap_probe_finds_a_program_on_path` only
        // reaches the absent arm (`metadata` errors), so a probe that accepted *any*
        // existing entry passed it — these are the entries that tell the two apart. Asserted
        // on the helper rather than through `which_on_path` because reaching it that way
        // means mutating the process-wide `PATH`, which no parallel test may do.
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::TempDir::new().unwrap();

        // Present but not executable: the `mode & 0o111` conjunct is the only rejector.
        let plain = dir.path().join(BWRAP);
        std::fs::write(&plain, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&plain, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!is_executable_file(&plain), "a 0644 file is not a match");
        // The same file, `+x` for the owner: a match.
        std::fs::set_permissions(&plain, std::fs::Permissions::from_mode(0o744)).unwrap();
        assert!(is_executable_file(&plain), "a 0744 file is a match");

        // A *directory* named like the tool is the adversarial entry: 0755 satisfies
        // `mode & 0o111`, so only the `is_file()` conjunct rejects it.
        let subdir = dir.path().join("dir");
        std::fs::create_dir(&subdir).unwrap();
        assert!(
            !is_executable_file(&subdir),
            "an executable *directory* is not a match",
        );

        // A dangling symlink: `metadata` follows the link, so this lands on the `Err` arm.
        let dangling = dir.path().join("dangling");
        std::os::unix::fs::symlink(dir.path().join("absent"), &dangling).unwrap();
        assert!(
            !is_executable_file(&dangling),
            "a dangling symlink is not a match",
        );
    }
}

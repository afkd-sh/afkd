//! The OS-free host-readiness **declaration** seam (ADR-0014 §7): a construct
//! *names* what it needs from the host, without performing any host I/O.
//!
//! This mirrors the confinement seam discipline (ADR-0008/0011 §6) one level up:
//! an **OS-free declaration** lives here (and in the provider crates that
//! implement the construct seams), and the **OS-touching execution** — PATH
//! resolution, a benign spawn, a confine dry-run — lives entirely on the system
//! side, driven by the wiring (`afkd-app`). The engine names *what* is required
//! as plain data and never touches the host; the system side decides *whether* the
//! host satisfies it.
//!
//! A construct with a host dependency *declares* it by implementing the
//! **standalone** [`DeclaresHostNeeds`] trait — which is **decoupled** from the
//! [`crate::worker::Worker`] and [`crate::trigger::Trigger`] seams: `Worker` does
//! **not** require it, and neither does `Trigger`. A construct opts in by simply
//! `impl DeclaresHostNeeds for …`, and a construct with **no** local host
//! dependency declares nothing by **not implementing the trait at all** — silence
//! by omission, the SoC payoff (ADR-0014 §3/§7). The interval and provider triggers
//! contribute no requirement (they never implement this trait), so `doctor` says
//! nothing about them, with no empty/no-op probe.
//!
//! ## How requirements reach `doctor`: graph-walk over stored data, not a downcast
//!
//! Because the trait is decoupled from `Worker`, the wiring cannot ask a
//! `dyn Worker` whether it also implements `DeclaresHostNeeds` (Rust has no
//! impls-query on trait objects). So the requirements are collected **at
//! construction time**, where the concrete construct type is still known: the
//! provider factory invokes the construct's [`DeclaresHostNeeds::host_requirements`]
//! and the builder stores the resulting `Vec<HostRequirement>` as **data** on the
//! constructed service-graph node (each `SupervisedService` carries the host
//! requirements its worker plus composed sandbox stack declared). `doctor` then
//! **walks the constructed graph** reading that requirement data generically — no
//! `Worker` supertrait, no downcast, and no per-construct `match …kind` in the
//! command/wiring. A new host-needing construct adds its own `impl` and is picked
//! up automatically; `doctor` never learns a construct by name.
//!
//! ## Why the descriptor is data-only and OS-free
//!
//! [`HostRequirement`] holds **no** `std::process`, performs **no** PATH lookup,
//! and makes **no** `Confiner` call. It is a *name* of a need, expressive enough
//! for the two Slice-B probes (ADR-0014 §11):
//!
//! - [`HostRequirement::Executable`] — an executable that must resolve on `PATH`
//!   **and** be runnable (a benign `--version`-class run). The provider that needs
//!   a tool names it here; the core never spells the tool (the worker program name
//!   lives only in the vendor worker crate).
//! - [`HostRequirement::Confinable`] — a composed sandbox [`SandboxStack`] that a
//!   `Confiner` backend must be able to confine on this host, named by the sandbox
//!   policy (`in_sandbox NAME`) it was resolved from. Expressed against the
//!   **existing** confinement carriage ([`SandboxStack`]); the system-side probe
//!   asks the platform-selected `Confiner` for a dry-run (ADR-0014 §7), reusing the
//!   ADR-0011 §5 fail-closed check without spawning the workload. A policy needing
//!   no confinement (an empty stack) is **not** declared.
//! - [`HostRequirement::Skill`] — a declared `skills` name that must **resolve** on
//!   this host: an existing `SKILL.md` under one of the named candidate dirs, or
//!   membership of the compiled-in embed. The declarer (the wiring, which owns the
//!   embed and the roots) hands over both the ordered candidate paths and the
//!   embed answer as data; the system side only stats what it is given, staying
//!   embed-blind and skill-layout-blind.

use std::path::PathBuf;

use crate::sandbox::SandboxStack;

/// One host requirement a construct *declares*, as OS-free data (ADR-0014 §1/§7).
///
/// This is a **name** of a need — never the act of checking it. The system-side
/// probe runner turns each variant into a verdict against the real machine; the
/// engine performs no host I/O producing or holding one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostRequirement {
    /// An executable that must **resolve on `PATH` and be runnable** (ADR-0014
    /// §3): a present-but-unrunnable binary is the not-ready case worth catching,
    /// so the lean is *resolve + benign run* (ADR-0014 §12). The provider names the
    /// tool (`program`) and the benign, idempotent probe arguments
    /// (`probe_args`, e.g. `["--version"]`) it is safe to spawn with.
    Executable {
        /// The program name to resolve on `PATH` and run. Named by
        /// the provider that needs it; the core never spells the vendor tool.
        program: String,
        /// The benign, read-only, idempotent arguments the probe spawns the
        /// program with (a `--version`-class call). Empty runs the bare program.
        probe_args: Vec<String>,
    },
    /// A composed sandbox [`SandboxStack`] a `Confiner` backend must be able to
    /// **confine on this host** (ADR-0014 §3/§7), named by the sandbox policy
    /// (`in_sandbox NAME`) the stack was resolved from so `doctor` can tell N
    /// distinct policy checks apart. Carried as the existing OS-free confinement
    /// carriage, not a parallel mechanism; the system-side probe asks the
    /// platform-selected `Confiner` for a dry-run (the ADR-0011 §5 fail-closed
    /// check, without spawning the workload). Only a **non-empty** stack (a policy
    /// that actually needs confinement) is ever declared.
    Confinable {
        /// The sandbox policy name (`in_sandbox NAME`) the stack was resolved from —
        /// the identifier the confinable check keys on and the target `doctor`
        /// renders per row so repeated sandbox checks are individually named.
        name: String,
        /// The composed policy stack the backend must be able to confine.
        stack: SandboxStack,
    },
    /// A declared `skills` name that must **resolve to a source on this host**
    /// (ADR-0017 §5, ADR-0062 amendment): a name that resolves nowhere is silently
    /// dropped at run time — nothing is staged and the agent runs without the helper
    /// it was configured with — so `doctor` fails it up front.
    ///
    /// Resolution is the same project → user → embed precedence the run uses, but
    /// split across the seam: the declarer (the wiring, which owns both the physical
    /// roots and `include_dir!`) supplies the ordered `candidates` **and** the
    /// already-answered `bundled` fact, and the system-side probe only stats the paths
    /// it is handed. So `afkd-system` learns neither the embed nor the `SKILL.md`
    /// layout — the same shape as [`HostRequirement::Executable`]'s `probe_args`,
    /// which the declarer also supplies.
    Skill {
        /// The skill name as written (`trello`, `trello/commenting`) — the target
        /// `doctor` names the row by, so several skill checks are told apart.
        name: String,
        /// The candidate manifest paths, in the physical roots' precedence order
        /// (project → user): the first one that **exists** resolves the skill.
        candidates: Vec<PathBuf>,
        /// Whether the compiled-in bundled skills carry `name` — the virtual
        /// lowest-precedence root, consulted after every candidate misses. A declared
        /// fact, not a probe result: the embed is a static, so answering it touches no
        /// host.
        bundled: bool,
    },
}

/// The OS-free **declaration** port (ADR-0014 §7): a construct yields the host
/// requirements it needs, performing **no** host I/O.
///
/// A construct with a host dependency opts in by implementing it; a construct
/// without one **does not implement it at all** and so declares nothing (silence
/// by omission — there is no default-empty method to inherit, because there is no
/// supertrait to inherit it from). The provider factory invokes this at
/// **construction** time (where the concrete type is known) and the builder stores
/// the result as data on the constructed graph node; `doctor` later walks that
/// graph reading the stored requirements, never learning a construct by name and
/// never downcasting a `dyn Worker`.
pub trait DeclaresHostNeeds {
    /// The host requirements this construct declares — a non-empty list (a
    /// construct with no need simply does not implement this trait). Pure: no PATH
    /// lookup, no spawn, no `Confiner` call.
    fn host_requirements(&self) -> Vec<HostRequirement>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::{SandboxPolicy, SandboxStack};
    use afkd_config::SettingsTree;

    /// A construct that declares one executable requirement. A construct with no
    /// host dependency declares nothing by **not implementing** this trait at all
    /// (silence by omission) — there is no silent default impl to exercise.
    struct NeedsTool;
    impl DeclaresHostNeeds for NeedsTool {
        fn host_requirements(&self) -> Vec<HostRequirement> {
            vec![HostRequirement::Executable {
                program: "some-tool".to_string(),
                probe_args: vec!["--version".to_string()],
            }]
        }
    }

    #[test]
    fn an_executable_requirement_names_the_tool_and_probe_args() {
        let reqs = NeedsTool.host_requirements();
        assert_eq!(
            reqs,
            vec![HostRequirement::Executable {
                program: "some-tool".to_string(),
                probe_args: vec!["--version".to_string()],
            }]
        );
    }

    #[test]
    fn a_confinable_requirement_carries_the_stack() {
        let stack = SandboxStack(vec![SandboxPolicy::new(SettingsTree::default())]);
        // Round-trips by value: the variant carries the name and stack unchanged.
        assert_eq!(
            HostRequirement::Confinable {
                name: "repo-only".to_string(),
                stack: stack.clone(),
            },
            HostRequirement::Confinable {
                name: "repo-only".to_string(),
                stack: stack.clone(),
            }
        );
        // The name is part of the requirement's identity: same stack, different
        // policy name ⇒ distinct requirements (the dedup key `doctor` relies on).
        assert_ne!(
            HostRequirement::Confinable {
                name: "repo-only".to_string(),
                stack: stack.clone(),
            },
            HostRequirement::Confinable {
                name: "web-net".to_string(),
                stack,
            }
        );
    }

    #[test]
    fn requirements_compare_by_value() {
        let a = HostRequirement::Executable {
            program: "x".into(),
            probe_args: vec![],
        };
        let b = a.clone();
        assert_eq!(a, b);
    }
}

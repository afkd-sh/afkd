//! The OS-free host-readiness declaration seam (ADR-0014): a construct names what it
//! needs from the host as data, and the system side, driven by `doctor`, decides whether
//! the host satisfies it.
//!
//! [`DeclaresHostNeeds`] is decoupled from the `Worker` and `Trigger` seams, and Rust
//! cannot ask a trait object whether it also implements another trait, so the provider
//! factory reads it at construction, where the concrete type is known, and stores the
//! result as data on the service node for `doctor` to walk.

use std::path::PathBuf;

use crate::sandbox::SandboxStack;

/// One host requirement a construct declares: the name of a need, never the act of
/// checking it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostRequirement {
    /// An executable that must resolve on `PATH` and run: a present but unrunnable binary is
    /// the case worth catching. The provider names the tool; the core never spells it.
    Executable {
        /// The program name to resolve on `PATH` and run.
        program: String,
        /// The benign, idempotent arguments the probe spawns the program with, such as
        /// `--version`; empty runs the bare program.
        probe_args: Vec<String>,
    },
    /// A composed sandbox stack a confinement backend must be able to confine on this host,
    /// probed by a dry-run without spawning the workload. Only a non-empty stack is declared.
    Confinable {
        /// The sandbox policy name the stack was resolved from, which names its `doctor` row.
        name: String,
        /// The composed policy stack the backend must be able to confine.
        stack: SandboxStack,
    },
    /// A declared `skills` name that must resolve on this host: an unresolved name is
    /// silently dropped at run time, so `doctor` fails it up front. The declarer supplies the
    /// candidate paths and the embed answer, so the system side learns neither the embed nor
    /// the skill layout.
    Skill {
        /// The skill name as written, which names its `doctor` row.
        name: String,
        /// The candidate manifest paths in precedence order; the first that exists resolves it.
        candidates: Vec<PathBuf>,
        /// Whether the compiled-in embed carries `name`, the lowest-precedence root; a static
        /// fact, so answering it touches no host.
        bundled: bool,
    },
}

/// The OS-free declaration port: a construct with a host dependency implements it, and
/// one without simply does not, so there is no empty default to inherit.
pub trait DeclaresHostNeeds {
    /// The host requirements this construct declares. Pure: no lookup, spawn or confine.
    fn host_requirements(&self) -> Vec<HostRequirement>;
}

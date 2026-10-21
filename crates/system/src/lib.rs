//! afkd generic **system** adapters: the real facilities behind the engine's
//! concept seams (ADR-0005 decision 2, ADR-0006 §3/§8.1).
//!
//! This crate holds every effect that touches the outside world *without naming
//! a vendor* — processes, the filesystem, `git`, the clock, and signals — so the
//! pure [`afkd_engine`] interpreter and supervisor stay testable with zero real
//! effects, and the vendor provider crates (e.g. [`afkd-claude`])
//! build on these shared facilities rather than re-implementing them. The crate
//! DAG points one way (`config ◀ engine ◀ system`): system *implements* the seams
//! the engine *defines*, and depends on `nix`/`signal-hook` that the engine never
//! pulls in.
//!
//! [`afkd-claude`]: https://docs.rs/afkd-claude
//!
//! Adapters:
//! - [`subprocess::ChildProcessGroups`] — the child process-group adapter behind
//!   [`afkd_engine::process::ProcessGroups`], shared (`Arc`) by every spawner.
//!   It is also the single spawn chokepoint (ADR-0011 §7) where it **builds** the
//!   child `Command` from a [`subprocess::SpawnSpec`], **composes** the run's
//!   opaque [`afkd_engine::sandbox::SandboxStack`] (`afkd_sandbox::compose`),
//!   and **applies** the platform-selected [`afkd_sandbox::Confiner`]'s
//!   [`afkd_engine::sandbox::LaunchPlan`] (the launcher prefix) before spawn.
//!   With no backend installed, an unsandboxed spawn runs unchanged and a
//!   sandboxed one **fails closed** (ADR-0011 §5).
//! - [`agent::launch`] — the vendor-blind agent-CLI launch both worker providers
//!   share: spawn through the chokepoint, feed stdin, drain stdout and stderr, reap,
//!   deregister.
//! - [`command::ShellCommandRunner`] — [`afkd_engine::command::CommandRunner`].
//! - [`fs::RealFileSystem`] — [`afkd_engine::filesystem::FileSystem`].
//! - [`worktree::GitWorktrees`] — [`afkd_engine::worktree::Worktrees`].
//! - [`clock::SystemClock`] — [`afkd_engine::clock::Clock`].
//! - [`wallclock::SystemWallClock`] — [`afkd_engine::wallclock::WallClock`], civil
//!   time over the OS clock + a bundled IANA database (one of the two tz-library
//!   users, with [`logclock::SystemLogClock`]; ADR-0016 §5/§7).
//! - [`fswatch::SystemFsWatch`] — [`afkd_engine::fswatch::FsWatch`], a raw
//!   filesystem-event source over the maintained `notify` crate (the sole
//!   file-watch-library user; ADR-0016 §6/§7). It applies no filtering — the engine
//!   owns the `watch` glob/ignore/debounce policy — beyond scoping events to the
//!   configured roots, since a root naming a file is watched through its parent
//!   directory (so an atomic save cannot kill the watch). [`fswatch::LazyFsWatch`]
//!   defers the OS watch to arm time so the absent-root check stays out of hermetic
//!   config `validate` (ADR-0016 §9); an arm failure **faults** the service, which
//!   parks it `Crashed` with the reason rather than leaving it armed and idle.
//! - [`signals::SignalListener`] — [`afkd_engine::interrupt::SignalSource`].
//! - [`cgroup::sweep_own_cgroup`] — the daemon's empty-cgroup guarantee at final
//!   exit (ADR-0058): a `--managed` afkd SIGKILLs every other member of its own
//!   cgroup as its last act, so a leaked straggler cannot stall the next
//!   self-update restart. Inert for any non-managed (dev / test / manual) run.
//! - [`hostload::HostLoadSampler`] — the daemon's `/proc` load sampler
//!   (ADR-0080): whole-host CPU / memory / network, sampled once a second and
//!   broadcast to every attached `afkd top`. Daemon-side by construction — a
//!   client that read its own `/proc` would report the wrong machine over TCP —
//!   so it is constructed in exactly one place, `run_headless`.
//! - [`service::ServiceRunner`] — [`afkd_engine::step::StepsRunner`],
//!   bridging a trigger to the interpreter with per-run context setup.
//! - [`readiness::probe_host`] — the system-side host-readiness probe executor
//!   (ADR-0014 §7/§9): turns a construct's OS-free
//!   [`afkd_engine::readiness::HostRequirement`] declarations into verdicts
//!   against the real host (PATH resolution + a benign spawn through the one
//!   chokepoint; a `afkd_sandbox::Confiner` confine dry-run), time-bounded and
//!   fault-isolated. The OS-touching half of the declaration seam.

#![deny(clippy::unwrap_used, clippy::expect_used)]
#![warn(missing_docs)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

pub mod agent;
pub mod cgroup;
pub mod clock;
pub mod command;
pub mod fs;
pub mod fswatch;
pub mod hostload;
pub mod logclock;
pub mod prefix;
pub mod readiness;
pub mod service;
pub mod signals;
pub mod subprocess;
pub mod wallclock;
pub mod webhook;
pub mod worktree;

pub use clock::SystemClock;
pub use fs::RealFileSystem;
pub use fswatch::LazyFsWatch;
pub use logclock::SystemLogClock;
pub use prefix::{drain_capturing, source_prefix, LinePrefix};
pub use readiness::{probe_host, ProbeFinding, ProbeOutcome, ReadinessReport};
pub use service::{ServiceDef, ServiceRunner};
pub use signals::{Reload, SignalListener, SignalObserver};
// `Pid` is the process-group id [`ChildProcessGroups::spawn_in_group`] hands back, so it
// is part of that chokepoint's public signature; re-exported because a caller that has to
// *hold* one — rather than deregister it inside the same function — otherwise cannot name
// its type without depending on `nix` itself.
pub use subprocess::{ChildProcessGroups, Pid, SpawnSpec, SpawnStdio};
pub use wallclock::SystemWallClock;
pub use webhook::WebhookRegistry;
pub use worktree::GitWorktrees;

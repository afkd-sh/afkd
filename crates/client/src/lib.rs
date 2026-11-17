//! The daemon's clients: everything that dials a running daemon's control endpoint and reads
//! what it answers. The daemon never names this crate; both reach the wire they share through
//! `afkd-wire`, below them.
//!
//! The one-shot verbs share one dial ([`dial`]): `afkd status`, `afkd runs`, `afkd
//! start`/`stop`/`restart`/`run`, `afkd reload`, `afkd queue`, and `@host doctor` and
//! `validate`. `afkd top` attaches, seeds its dashboard from the snapshot and the on-attach
//! backfill, and folds the stream that follows. The calls a run makes to a daemon go out
//! through [`Dialer`], which the binary hands the daemon and a script, and an installed file is
//! handed to a running daemon by [`install_file_live`]. `afkd cloud` ([`run_cloud`]) talks to
//! afkd's server: it joins this machine to an organization and leaves it, and switches a running
//! daemon to match. What these clients and the binary print on stdout goes through [`stdout`],
//! which never panics on a stdout that cannot be written.

#![deny(clippy::expect_used)]
#![deny(
    clippy::print_stdout,
    reason = "a print! panics on a stdout that cannot be written: print through afkd_client::stdout"
)]
#![cfg_attr(
    test,
    allow(
        clippy::expect_used,
        reason = "a failing test panics, so an expect is its assertion"
    )
)]

pub use cloud::{run_cloud, CloudAction, FileServices};
pub use control::run_control;
pub use daemoncall::Dialer;
pub use doctorclient::{query_doctor, DoctorAnswer};
pub use fileinstall::install_file_live;
pub use queueclient::run_queue;
pub use reloadclient::run_reload;
pub use runsclient::{query_runs, RunsAnswer};
pub use statusclient::{query_status, StatusAnswer};
pub use top::run_top;
pub use validateclient::{query_validate, ValidateAnswer};

mod backfill;

mod cloud;

mod control;

mod daemoncall;

mod dial;

mod doctorclient;

mod fileinstall;

mod queueclient;

mod reloadclient;

mod runsclient;

mod statusclient;

pub mod stdout;

mod top;

mod validateclient;

// The cross-surface parity guardrails: peek↔tree labels and backfill↔live trees.
#[cfg(test)]
mod parity;

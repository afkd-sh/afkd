//! afkd's network walls for a sandbox (ADR-0084): what makes a sandbox reach only the
//! `name:port` entries its `network` lists, on the machine's own network.
//!
//! - [`launch()`] is `afkd sandbox-net`, the launcher the bwrap confiner puts in front of
//!   `bwrap`. It raises Landlock's TCP port rules and abstract-socket scope and a seccomp
//!   filter on the confined tree, and under a list serves the sandbox's proxy and the
//!   supervisor that checks and makes every `connect`, `bind` and `listen` of it.
//! - [`connect()`] is `afkd sandbox-connect`, the bridge a confined `ssh` reaches a listed name
//!   through.
//!
//! Linux only: Landlock ABI 6 (Linux 6.12), and under a list seccomp notifications and a
//! pidfd for one thread. Where they are missing the launcher fails closed, saying what is
//! missing.

#![deny(clippy::expect_used)]
#![cfg_attr(
    test,
    allow(
        clippy::expect_used,
        clippy::unwrap_used,
        reason = "a failing test panics, so an expect is its assertion"
    )
)]

pub use afkd_sandbox::{NET_CONNECTOR, NET_LAUNCHER};
pub use connect::connect;
pub use launch::launch;
pub use walls::check_floor;

mod admit;
mod connect;
mod decide;
mod filter;
mod launch;
mod proxy;
mod supervise;
mod walls;

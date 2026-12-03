//! The `afk` binary: every command a person types, over [`afkd_cli`]. The daemon is the
//! separate `afkd` binary, which `afk` re-executes into the helper modes a jail needs.

use std::process::ExitCode;

fn main() -> ExitCode {
    afkd_cli::afk_main()
}

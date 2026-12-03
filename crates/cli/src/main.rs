//! The `afkd` binary: the daemon alone, over [`afkd_cli`]. A bare `afkd` supervises the
//! services headlessly; every command a person types is the `afk` binary's.

use std::process::ExitCode;

fn main() -> ExitCode {
    afkd_cli::afkd_main()
}

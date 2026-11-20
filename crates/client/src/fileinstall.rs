//! `afkd --install FILE`'s hand-off to a running daemon: once the file is in the config folder
//! and the config validates with it (`afkd_app::install_file`), the daemon reloads, which starts
//! the file's services that start with the daemon, and the client reports each one's arm.

use std::path::Path;

use afkd_wire::paths::{running_instance_pid, socket_path, DefaultConfigPathError};
use afkd_wire::Outcome;

use crate::control::armed_reports;
use crate::reloadclient::request_reload;
use crate::stdout;
use crate::top::Target;

/// Hands the file installed at `dest` to the daemon, when one runs: reloads it, which starts
/// each of its services in `arm`, the ones that start with the daemon, and reports each one's
/// arm. The `parked` ones, `autostart false`, stay stopped. Prints as `afkd reload` and `afkd
/// start` do. A refused reload, or a service that does not arm, keeps the file and fails.
///
/// # Errors
///
/// Returns [`DefaultConfigPathError`] when a daemon runs and the state directory that holds its
/// socket cannot be named. A refused reload or arm is a failed outcome, not an `Err`.
pub fn install_file_live(
    dest: &Path,
    arm: &[String],
    parked: &[String],
) -> Result<Outcome, DefaultConfigPathError> {
    if running_instance_pid().is_none() {
        stdout::line("no afkd daemon is running: the services start with it");
        return Ok(Outcome::Success);
    }
    let dest = dest.display();
    let mut target = Target::Uds(socket_path()?);
    let report = match request_reload(&mut target) {
        Ok(report) => report,
        Err(message) => {
            eprintln!("afkd --install: {message}; {dest} is installed");
            return Ok(Outcome::Failure);
        }
    };
    if !report.ok {
        eprintln!("{}", report.line);
        eprintln!("afkd --install: {dest} is installed, but the daemon did not take it");
        return Ok(Outcome::Failure);
    }
    stdout::line(&report.line);
    Ok(arm_services(&mut target, arm, parked))
}

/// Reports the arm of each service in `arm` on the daemon at `target`, once a reload ran: the
/// reload starts the services it adds, so each is read, not started, and only one the reload
/// did not add, found stopped, is started. Says the `parked` ones, `autostart false`, stay
/// stopped. Prints as `afkd start` does; a service that does not arm fails.
pub(crate) fn arm_services(target: &mut Target, arm: &[String], parked: &[String]) -> Outcome {
    let mut outcome = Outcome::Success;
    for name in arm {
        for report in armed_reports(name, target) {
            if report.ok {
                stdout::line(&report.line);
            } else {
                eprintln!("{}", report.line);
                outcome = Outcome::Failure;
            }
        }
    }
    for name in parked {
        stdout::line(format_args!(
            "{name} stays stopped (autostart false): afkd start {name} arms it"
        ));
    }
    outcome
}

//! A daemon call a run cannot serve in its own process (reference §14.6, §14.7): a script's,
//! which has no supervisor, and any call made with a `daemon`, so it reaches that daemon
//! over its control endpoint, as the CLI's verbs do. The interpreter says what to ask and of
//! which daemon, and the run's [`Reporter`](crate::report::Reporter) serves it, through a
//! [`DaemonDialer`] where it holds one.

use std::fmt;
use std::time::Duration;

use afkd_lang::{daemon_endpoint, LifecycleAction};
use serde::{Deserialize, Serialize};

use crate::sync::StopToken;

/// An `afkd.Daemon`, as `afkd.connect(endpoint, password=password)` names one (§14.7): the endpoint
/// as written, what it dials, and the password the call gave, if any. Making one dials
/// nothing and never fails: an endpoint that is not a `host[:port]` is the error of each call
/// made with it. Two are equal when they were named alike. Its `Debug` leaves the password
/// out.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Daemon {
    /// The endpoint as the call wrote it.
    written: String,
    /// The `host:port` it dials, or why it is not one.
    dialled: Result<String, String>,
    /// The password written, `None` to dial with none.
    password: Option<String>,
}

impl Daemon {
    /// The daemon at `endpoint`, reached with `password`, or with none for `None`.
    #[must_use]
    pub fn new(endpoint: String, password: Option<String>) -> Self {
        Self {
            dialled: daemon_endpoint(&endpoint),
            written: endpoint,
            password,
        }
    }

    /// The target a call named `call` (`afkd.stop`) reaches it at.
    ///
    /// # Errors
    ///
    /// The message of the call's `afkd.Daemon_Error` when the endpoint is not a
    /// `host[:port]`: `afkd.stop: "ci.example:http" is not a host[:port]: the port must be 1 to
    /// 65535`.
    pub fn target(&self, call: &str) -> Result<DaemonTarget<'_>, String> {
        match &self.dialled {
            Ok(addr) => Ok(DaemonTarget::Remote {
                addr,
                password: self.password.as_deref(),
            }),
            Err(why) => Err(format!(
                "{call}: \"{}\" is not a host[:port]: {why}",
                self.written
            )),
        }
    }
}

/// Writes the endpoint and whether a password was given, never the password.
impl fmt::Debug for Daemon {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Daemon")
            .field("written", &self.written)
            .field("dialled", &self.dialled)
            .field("has_password", &self.password.is_some())
            .finish_non_exhaustive()
    }
}

/// What a daemon call asks of the daemon it reaches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DaemonRequest {
    /// `afkd.start`, `stop`, `restart` or `run` of the service named `service`, every live copy
    /// of it for a family's base name. A call that waits reads the daemon's answer for at most
    /// `timeout`; one that does not returns once the command is sent.
    Lifecycle {
        /// What to do to the service.
        action: LifecycleAction,
        /// The service's name, as the call was given it.
        service: String,
        /// Whether the call waits for the daemon's answer.
        wait: bool,
        /// How long a wait may take.
        timeout: Duration,
    },
    /// `afkd.reload()`.
    Reload,
    /// `afkd.quit()`.
    Quit,
    /// `afkd.get_capacity(q)` of the lane named here.
    GetCapacity(String),
    /// `afkd.set_capacity(q, capacity)`.
    SetCapacity {
        /// The lane's name, as the call was given it.
        queue: String,
        /// The capacity to set, in `0..=MAX_QUEUE_CAPACITY`.
        capacity: i64,
    },
    /// `afkd.reset_capacity(q)` of the lane named here.
    ResetCapacity(String),
}

impl DaemonRequest {
    /// The call as the language names it, which opens each of its error messages:
    /// `afkd.stop`, `afkd.get_capacity`.
    #[must_use]
    pub fn call_name(&self) -> &'static str {
        match self {
            Self::Lifecycle { action, .. } => match action {
                LifecycleAction::Start => "afkd.start",
                LifecycleAction::Stop => "afkd.stop",
                LifecycleAction::Restart => "afkd.restart",
                LifecycleAction::Trigger => "afkd.run",
            },
            Self::Reload => "afkd.reload",
            Self::Quit => "afkd.quit",
            Self::GetCapacity(_) => "afkd.get_capacity",
            Self::SetCapacity { .. } => "afkd.set_capacity",
            Self::ResetCapacity(_) => "afkd.reset_capacity",
        }
    }
}

/// The daemon a call reaches. Its `Debug` leaves the password out.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DaemonTarget<'a> {
    /// The local daemon, over its control socket.
    Local,
    /// A daemon over TCP, as `afk @host` reaches one.
    Remote {
        /// The `host:port` to dial.
        addr: &'a str,
        /// The password the call gave, `None` to dial with none.
        password: Option<&'a str>,
    },
}

/// Writes where the call goes and whether a password was given, never the password.
impl fmt::Debug for DaemonTarget<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Local => f.write_str("Local"),
            Self::Remote { addr, password } => f
                .debug_struct("Remote")
                .field("addr", addr)
                .field("has_password", &password.is_some())
                .finish_non_exhaustive(),
        }
    }
}

/// What a daemon call came to: `Ok(None)` for `nil`, `Ok(Some(n))` for the capacity
/// `afkd.get_capacity` read, or `Err` of the `message` of the call's `afkd.Daemon_Error`,
/// `afkd.<call>: …`.
pub type DaemonReply = Result<Option<i64>, String>;

/// The client half of a daemon call: sends what a run asks of a daemon over that daemon's
/// control endpoint, as the CLI's verbs send it. A daemon's run reaches another daemon
/// through one, and a script, which has no daemon in its process, reaches the local one too.
/// The daemon holds it as a seam, since the daemon's crate never names the clients'.
pub trait DaemonDialer: Send + Sync {
    /// Serves `request` on the daemon `target` names.
    ///
    /// # Errors
    ///
    /// `Err(message)` is the `message` of the call's `afkd.Daemon_Error`, `afkd.<call>: …`,
    /// as [`Reporter::daemon_call`](crate::report::Reporter::daemon_call) returns it.
    fn call(
        &self,
        target: DaemonTarget<'_>,
        request: &DaemonRequest,
        stop: &StopToken,
    ) -> DaemonReply;

    /// Asks the local daemon to quit, as a script's `afkd.quit()` does.
    ///
    /// # Errors
    ///
    /// Why the local daemon was not reached, or did not take the quit.
    fn quit_local(&self) -> Result<(), String>;

    /// Asks the local daemon to reload, as a script's `afkd.reload()` does.
    ///
    /// # Errors
    ///
    /// The daemon's verdict on a refused reload, without the `afk reload: ` lead its CLI
    /// line has, or why the local daemon was not reached.
    fn reload_local(&self) -> Result<(), String>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_daemon_request_round_trips_through_serde_json() {
        let requests = [
            DaemonRequest::Lifecycle {
                action: LifecycleAction::Restart,
                service: "develop.1".to_owned(),
                wait: true,
                timeout: Duration::from_millis(2500),
            },
            DaemonRequest::Reload,
            DaemonRequest::Quit,
            DaemonRequest::GetCapacity("heavy".to_owned()),
            DaemonRequest::SetCapacity {
                queue: "heavy".to_owned(),
                capacity: 4,
            },
            DaemonRequest::ResetCapacity("heavy".to_owned()),
        ];
        for request in requests {
            let text = serde_json::to_string(&request).unwrap();
            let read: DaemonRequest = serde_json::from_str(&text).unwrap();
            assert_eq!(read, request, "{text}");
        }
    }

    #[test]
    fn a_daemon_dials_its_endpoint_and_never_shows_its_password() {
        let secret = "s3cret-秘密";
        let daemon = Daemon::new("orion".to_owned(), Some(secret.to_owned()));
        let target = daemon.target("afkd.stop").unwrap();
        assert_eq!(
            target,
            DaemonTarget::Remote {
                addr: "orion:8788",
                password: Some(secret),
            }
        );
        for shown in [format!("{daemon:?}"), format!("{target:?}")] {
            assert!(!shown.contains(secret), "{shown}");
            assert!(shown.contains("has_password: true"), "{shown}");
        }
        // Named alike, two are one daemon; another password is another.
        assert_eq!(
            daemon,
            Daemon::new("orion".to_owned(), Some(secret.to_owned()))
        );
        assert_ne!(daemon, Daemon::new("orion".to_owned(), None));
        assert_eq!(format!("{:?}", DaemonTarget::Local), "Local");
    }

    #[test]
    fn a_daemon_whose_endpoint_is_no_host_and_port_is_each_calls_error() {
        // Naming it never fails; a call made with it does, quoting it as written.
        let daemon = Daemon::new("東京:http".to_owned(), None);
        assert_eq!(
            daemon.target("afkd.reload"),
            Err(
                "afkd.reload: \"東京:http\" is not a host[:port]: a host name holds only \
                 ASCII letters, digits, hyphens and dots"
                    .to_owned()
            )
        );
    }

    #[test]
    fn every_request_is_named_as_the_language_calls_it() {
        let lifecycle = |action| DaemonRequest::Lifecycle {
            action,
            service: "lunchbox.develop".to_owned(),
            wait: true,
            timeout: Duration::from_mins(10),
        };
        let named: Vec<&str> = [
            lifecycle(LifecycleAction::Start),
            lifecycle(LifecycleAction::Stop),
            lifecycle(LifecycleAction::Restart),
            lifecycle(LifecycleAction::Trigger),
            DaemonRequest::Reload,
            DaemonRequest::Quit,
            DaemonRequest::GetCapacity("ops.重い".to_owned()),
            DaemonRequest::SetCapacity {
                queue: "ops.重い".to_owned(),
                capacity: 2,
            },
            DaemonRequest::ResetCapacity("ops.重い".to_owned()),
        ]
        .iter()
        .map(DaemonRequest::call_name)
        .collect();
        assert_eq!(
            named,
            [
                "afkd.start",
                "afkd.stop",
                "afkd.restart",
                "afkd.run",
                "afkd.reload",
                "afkd.quit",
                "afkd.get_capacity",
                "afkd.set_capacity",
                "afkd.reset_capacity",
            ]
        );
    }
}

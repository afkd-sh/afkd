//! The operator verbs a client sends a daemon about one service, and the wire command each
//! one is.

use crate::proto;

/// One of the five operator verbs the CLI exposes; `abandon` is spelled
/// `afkd stop --abandon`. Here rather than in the CLI, since the CLI and the control client
/// both name it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlVerb {
    /// Re-arms a stopped service (`afkd start <service>`).
    Start,
    /// Parks a running service, draining its in-flight run (`afkd stop <service>`).
    Stop,
    /// Drains and re-arms in one command (`afkd restart <service>`).
    Restart,
    /// Runs an armed service once, now (`afkd run <service>`).
    Run,
    /// Abandons a service wedged in a stop (`afkd stop --abandon <service>`).
    Abandon,
}

impl ControlVerb {
    /// The verb as one word, as diagnostics and the daemon transcript name it.
    #[must_use]
    pub fn word(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Stop => "stop",
            Self::Restart => "restart",
            Self::Run => "run",
            Self::Abandon => "abandon",
        }
    }

    /// What the operator types after `afkd` for this verb, which every quoting line prints.
    #[must_use]
    pub fn invocation(self) -> &'static str {
        match self {
            Self::Abandon => "stop --abandon",
            verb => verb.word(),
        }
    }

    /// What the service is once the verb settles: `<service>: <past>`.
    #[must_use]
    pub fn past(self) -> &'static str {
        match self {
            Self::Start => "armed",
            Self::Stop => "stopped",
            Self::Restart => "restarted",
            Self::Run => "run started",
            Self::Abandon => "abandoned",
        }
    }

    /// The wire command this verb sends for `service`.
    #[must_use]
    pub fn command(self, service: &str) -> proto::Command {
        let service = service.to_owned();
        match self {
            Self::Start => proto::Command::Start { service },
            Self::Stop => proto::Command::Stop { service },
            Self::Restart => proto::Command::Restart { service },
            Self::Run => proto::Command::Run { service },
            Self::Abandon => proto::Command::Abandon { service },
        }
    }
}

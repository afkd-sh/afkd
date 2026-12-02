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

    /// Whether a service in `state` is already where this verb would take it: a `start` of a
    /// live one, a `stop` of a stopped one. The other verbs act from any state.
    #[must_use]
    pub fn already_in(self, state: &str) -> bool {
        match self {
            Self::Start => reads_live(state),
            Self::Stop => reads_stopped(state),
            Self::Restart | Self::Run | Self::Abandon => false,
        }
    }

    /// The verb and the operand of `command`, or `None` for a command that is no operator
    /// verb. The inverse of [`command`](Self::command).
    #[must_use]
    pub fn of(command: &proto::Command) -> Option<(Self, &str)> {
        match command {
            proto::Command::Start { service } => Some((Self::Start, service)),
            proto::Command::Stop { service } => Some((Self::Stop, service)),
            proto::Command::Restart { service } => Some((Self::Restart, service)),
            proto::Command::Run { service } => Some((Self::Run, service)),
            proto::Command::Abandon { service } => Some((Self::Abandon, service)),
            _ => None,
        }
    }
}

/// Whether a service in an attach snapshot's `state` is live: the states a `stop` acts on and a
/// `start` declines.
#[must_use]
pub fn reads_live(state: &str) -> bool {
    matches!(state, "starting" | "armed" | "busy" | "queued" | "checking")
}

/// Whether a service in `state` is already stopped: what a `stop` has nothing left to do for.
#[must_use]
pub fn reads_stopped(state: &str) -> bool {
    matches!(state, "stopped" | "crashed")
}

#[cfg(test)]
mod tests {
    use super::*;

    const VERBS: [ControlVerb; 5] = [
        ControlVerb::Start,
        ControlVerb::Stop,
        ControlVerb::Restart,
        ControlVerb::Run,
        ControlVerb::Abandon,
    ];

    /// Every coarse badge label the daemon puts on a snapshot entry.
    const STATES: [&str; 8] = [
        "starting", "armed", "busy", "queued", "checking", "stopping", "stopped", "crashed",
    ];

    #[test]
    fn already_in_holds_for_every_state_and_verb() {
        for state in STATES {
            for verb in VERBS {
                let want = match verb {
                    ControlVerb::Start => {
                        ["starting", "armed", "busy", "queued", "checking"].contains(&state)
                    }
                    ControlVerb::Stop => ["stopped", "crashed"].contains(&state),
                    _ => false,
                };
                assert_eq!(verb.already_in(state), want, "{} from {state}", verb.word());
            }
        }
        // A label the daemon may grow is in no set.
        assert!(!reads_live("hovering") && !reads_stopped("hovering"));
    }

    #[test]
    fn of_reads_back_what_command_wrote() {
        for verb in VERBS {
            let command = verb.command("lunchbox.develop.1");
            assert_eq!(
                ControlVerb::of(&command),
                Some((verb, "lunchbox.develop.1"))
            );
        }
        for command in [
            proto::Command::Reload,
            proto::Command::Status,
            proto::Command::Lanes,
            proto::Command::Quit,
            proto::Command::Unknown,
        ] {
            assert_eq!(ControlVerb::of(&command), None, "{command:?}");
        }
    }
}

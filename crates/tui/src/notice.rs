//! The one owner of every line the status line can show. A [`Notice`] carries data and
//! [`Notice::text`] is the single renderer, so no caller can mint a raw status string. Three
//! classes, distinguishable at a glance: an ack (verb-first: `Starting deploy`), a report
//! (subject-first: `Queue ops · capacity set to 4`), and a refusal opening with `✕ `. The
//! `✕` is added here, never by the daemon, whose strings stay glyph-free for stderr and logs.

use crate::model::Badge;

/// One line for the status line, as data, rendered by [`Notice::text`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    /// The press reached the daemon.
    Ack(Ack),
    /// Nothing happened: a gate swallowed the key, or the daemon no-op'd it.
    Refused(Refusal),
    /// A lane's live capacity after a key moved it or a reload put it back: the daemon's
    /// answer after its clamp, so `0` is a declared pause.
    Lane {
        /// The lane's name.
        queue: String,
        /// The capacity it now holds; `0` is a pause.
        capacity: u32,
    },
    /// The daemon's own reload verdict, passed through. The client reads the failure from
    /// the frame's structured `ReloadOutcome`, never from the prose.
    Reload {
        /// The daemon's sentence, byte-identical to its stderr line.
        message: String,
        /// Whether the reload kept the previous config.
        failed: bool,
    },
    /// An error frame from the daemon, passed through behind the refusal glyph.
    DaemonError(String),
}

/// What a dispatched batch acknowledges.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ack {
    /// One service took the verb: `Starting deploy`.
    Service {
        /// The verb that was dispatched.
        verb: Verb,
        /// The one service it reached.
        service: String,
    },
    /// A fan-out took the verb: `Starting 3 services`, counting the dispatched, post-gate
    /// set, never the selected one.
    Fanout {
        /// The verb that was dispatched.
        verb: Verb,
        /// How many services it reached.
        count: usize,
    },
    /// The global reload: `Reloading config`; the verdict follows as a [`Notice::Reload`].
    Reload,
}

/// The five operator verbs, owning every word each is spelled with, so the footer ack and
/// the confirm modal read one table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verb {
    /// `s` — arm a stopped/crashed service.
    Start,
    /// `x` — drain a live one.
    Stop,
    /// The confirmed second `x` — SIGKILL a service wedged in `Stopping`.
    ForceStop,
    /// `t` — force one run of an idle service.
    Run,
    /// `r` — stop-and-re-arm.
    Restart,
}

impl Verb {
    /// The present participle the ack leads with (`Starting`, `Force-stopping`).
    pub fn participle(self) -> &'static str {
        match self {
            Verb::Start => "Starting",
            Verb::Stop => "Stopping",
            Verb::ForceStop => "Force-stopping",
            Verb::Run => "Running",
            Verb::Restart => "Restarting",
        }
    }

    /// The imperative the confirm modal titles with (`Start`, `Force-stop`); lowercased, the
    /// infinitive a refusal's tail takes.
    pub fn imperative(self) -> &'static str {
        match self {
            Verb::Start => "Start",
            Verb::Stop => "Stop",
            Verb::ForceStop => "Force-stop",
            Verb::Run => "Run",
            Verb::Restart => "Restart",
        }
    }

    /// The noun `count` services are called. Force-stop alone qualifies it: its blast radius
    /// is the wedged subset, not the selection.
    pub fn noun(self, count: usize) -> &'static str {
        match (self, count) {
            (Verb::ForceStop, 1) => "stuck service",
            (Verb::ForceStop, _) => "stuck services",
            (_, 1) => "service",
            (_, _) => "services",
        }
    }
}

/// Why nothing happened, minted by the gate that swallowed the key or the reducer that took
/// an optimistic edge back, never re-predicated at the flash site.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The badge refuses the verb: `deploy is stopped`.
    CardState {
        /// The card the key was pressed on.
        service: String,
        /// The badge it wears, whose label, lowercased, is the complement.
        badge: Badge,
    },
    /// A force-abandoned card refuses `s`/`r`: `deploy was force-abandoned`.
    Poisoned {
        /// The poisoned card.
        service: String,
    },
    /// A group fan-out found no eligible member: `Nothing in ops to start`.
    NothingInGroup {
        /// The selected group header's path.
        group: String,
        /// The verb that found nothing to do.
        verb: Verb,
    },
    /// A service verb on a queue-lane row: `ops is a queue, not a service`.
    LaneNotService {
        /// The lane the cursor is on.
        lane: String,
    },
    /// A lane verb on a card that names no lane: `deploy is not on a queue`.
    NotOnAQueue {
        /// The unlaned card.
        service: String,
    },
    /// A lane verb on a group header, which names no lane: `A group is not a queue`.
    GroupNotQueue,
    /// Any verb with no selection at all: `Nothing is selected`.
    NothingSelected,
    /// Any verb while the daemon drains: `The daemon is shutting down`. Refused before the
    /// wire, so the daemon's own sentence never arrives.
    Draining,
    /// The daemon no-op'd the command and the optimistic edge was taken back:
    /// `deploy is already stopped`. The `ControlNoOp` frame names only the service, so the
    /// line names the restored badge.
    AlreadyInState {
        /// The card that was put back.
        service: String,
        /// The badge that came back.
        badge: Badge,
    },
    /// The daemon no-op'd a command that minted no optimistic edge: `deploy has nothing to do`.
    NothingToDo {
        /// The card the daemon found nothing to do for.
        service: String,
    },
}

/// The class glyph every refusal opens with. It is also [`Badge::Crashed`]'s, which is fine:
/// no badge is drawn in the footer and a flash carries no hue.
const REFUSED: &str = "✕ ";

impl Notice {
    /// Renders the line; the class glyph is prepended here and nowhere else.
    pub fn text(&self) -> String {
        match self {
            Notice::Ack(ack) => ack.text(),
            Notice::Refused(refusal) => format!("{REFUSED}{}", refusal.text()),
            // `0` is a declared pause in the engine's lane, not a capacity, so it is named.
            Notice::Lane { queue, capacity: 0 } => format!("Queue {queue} paused"),
            Notice::Lane { queue, capacity } => {
                format!("Queue {queue} · capacity set to {capacity}")
            }
            // The daemon owns this sentence, the same bytes `afkd reload` prints.
            Notice::Reload {
                message,
                failed: true,
            } => format!("{REFUSED}{message}"),
            Notice::Reload {
                message,
                failed: false,
            } => message.clone(),
            Notice::DaemonError(message) => format!("{REFUSED}{message}"),
        }
    }
}

impl Ack {
    /// `{participle} {service}` for one, `{participle} {count} {noun}` for a fan-out.
    fn text(&self) -> String {
        match self {
            Ack::Service { verb, service } => format!("{} {service}", verb.participle()),
            Ack::Fanout { verb, count } => {
                format!("{} {count} {}", verb.participle(), verb.noun(*count))
            }
            Ack::Reload => "Reloading config".to_string(),
        }
    }
}

impl Refusal {
    /// The refusal's clause, without the class glyph.
    fn text(&self) -> String {
        match self {
            Refusal::CardState { service, badge } => format!("{service} is {}", state(*badge)),
            Refusal::Poisoned { service } => format!("{service} was force-abandoned"),
            Refusal::NothingInGroup { group, verb } => {
                format!("Nothing in {group} to {}", verb.imperative().to_lowercase())
            }
            Refusal::LaneNotService { lane } => format!("{lane} is a queue, not a service"),
            Refusal::NotOnAQueue { service } => format!("{service} is not on a queue"),
            Refusal::GroupNotQueue => "A group is not a queue".to_string(),
            Refusal::NothingSelected => "Nothing is selected".to_string(),
            Refusal::Draining => "The daemon is shutting down".to_string(),
            Refusal::AlreadyInState { service, badge } => {
                format!("{service} is already {}", state(*badge))
            }
            Refusal::NothingToDo { service } => format!("{service} has nothing to do"),
        }
    }

    /// The data name (service or lane) this clause opens on, exempt from the sentence-case
    /// lead; `None` for afkd's own prose. Exhaustive, so a new refusal must say which.
    #[cfg(test)]
    fn data_lead(&self) -> Option<&str> {
        match self {
            Refusal::CardState { service, .. }
            | Refusal::Poisoned { service }
            | Refusal::NotOnAQueue { service }
            | Refusal::AlreadyInState { service, .. }
            | Refusal::NothingToDo { service } => Some(service),
            Refusal::LaneNotService { lane } => Some(lane),
            Refusal::NothingInGroup { .. }
            | Refusal::GroupNotQueue
            | Refusal::NothingSelected
            | Refusal::Draining => None,
        }
    }
}

/// A badge's state word inside a refusal sentence, lowercased: there it is the sentence's
/// complement, not a status value in a cell.
fn state(badge: Badge) -> String {
    badge.label().to_lowercase()
}

/// One entry per line shape the status line can show, for the grammar guard. [`sample`] is
/// an exhaustive match over this enum, so a kind reaches the census by construction.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NoticeKind {
    /// `Starting deploy`.
    AckService,
    /// `Force-stopping 2 stuck services`.
    AckFanout,
    /// `Reloading config`.
    AckReload,
    /// `Queue ops · capacity set to 4`.
    Lane,
    /// `Queue ops paused` — the same variant, the other line shape.
    LanePaused,
    /// `Config reloaded · 1 added, 2 changed`.
    Reload,
    /// `✕ Reload failed · … · previous config still active` — ditto.
    ReloadFailed,
    /// `✕ Queue ops does not exist`.
    DaemonError,
    /// One of the ten [`Refusal`]s.
    Refused(RefusalKind),
}

/// One entry per [`Refusal`] variant, so the census carries every refusal line.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RefusalKind {
    /// [`Refusal::CardState`].
    CardState,
    /// [`Refusal::Poisoned`].
    Poisoned,
    /// [`Refusal::NothingInGroup`].
    NothingInGroup,
    /// [`Refusal::LaneNotService`].
    LaneNotService,
    /// [`Refusal::NotOnAQueue`].
    NotOnAQueue,
    /// [`Refusal::GroupNotQueue`].
    GroupNotQueue,
    /// [`Refusal::NothingSelected`].
    NothingSelected,
    /// [`Refusal::Draining`].
    Draining,
    /// [`Refusal::AlreadyInState`].
    AlreadyInState,
    /// [`Refusal::NothingToDo`].
    NothingToDo,
}

/// Which of the three grammars a line belongs to.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Class {
    /// Verb-first, present participle.
    Ack,
    /// Subject-first, Title case.
    Report,
    /// `✕ ` then the clause.
    Refusal,
}

#[cfg(test)]
impl NoticeKind {
    /// Every line shape the status line can show.
    pub(crate) const ALL: &'static [NoticeKind] = &[
        NoticeKind::AckService,
        NoticeKind::AckFanout,
        NoticeKind::AckReload,
        NoticeKind::Lane,
        NoticeKind::LanePaused,
        NoticeKind::Reload,
        NoticeKind::ReloadFailed,
        NoticeKind::DaemonError,
        NoticeKind::Refused(RefusalKind::CardState),
        NoticeKind::Refused(RefusalKind::Poisoned),
        NoticeKind::Refused(RefusalKind::NothingInGroup),
        NoticeKind::Refused(RefusalKind::LaneNotService),
        NoticeKind::Refused(RefusalKind::NotOnAQueue),
        NoticeKind::Refused(RefusalKind::GroupNotQueue),
        NoticeKind::Refused(RefusalKind::NothingSelected),
        NoticeKind::Refused(RefusalKind::Draining),
        NoticeKind::Refused(RefusalKind::AlreadyInState),
        NoticeKind::Refused(RefusalKind::NothingToDo),
    ];

    /// The grammar this line has to obey.
    fn class(self) -> Class {
        match self {
            NoticeKind::AckService | NoticeKind::AckFanout | NoticeKind::AckReload => Class::Ack,
            NoticeKind::Lane | NoticeKind::LanePaused | NoticeKind::Reload => Class::Report,
            NoticeKind::ReloadFailed | NoticeKind::DaemonError | NoticeKind::Refused(_) => {
                Class::Refusal
            }
        }
    }
}

#[cfg(test)]
impl Notice {
    /// Which line shape this notice is; exhaustive, so a new variant must earn a kind.
    fn kind(&self) -> NoticeKind {
        match self {
            Notice::Ack(Ack::Service { .. }) => NoticeKind::AckService,
            Notice::Ack(Ack::Fanout { .. }) => NoticeKind::AckFanout,
            Notice::Ack(Ack::Reload) => NoticeKind::AckReload,
            Notice::Lane { capacity: 0, .. } => NoticeKind::LanePaused,
            Notice::Lane { .. } => NoticeKind::Lane,
            Notice::Reload { failed: true, .. } => NoticeKind::ReloadFailed,
            Notice::Reload { failed: false, .. } => NoticeKind::Reload,
            Notice::DaemonError(_) => NoticeKind::DaemonError,
            Notice::Refused(refusal) => NoticeKind::Refused(match refusal {
                Refusal::CardState { .. } => RefusalKind::CardState,
                Refusal::Poisoned { .. } => RefusalKind::Poisoned,
                Refusal::NothingInGroup { .. } => RefusalKind::NothingInGroup,
                Refusal::LaneNotService { .. } => RefusalKind::LaneNotService,
                Refusal::NotOnAQueue { .. } => RefusalKind::NotOnAQueue,
                Refusal::GroupNotQueue => RefusalKind::GroupNotQueue,
                Refusal::NothingSelected => RefusalKind::NothingSelected,
                Refusal::Draining => RefusalKind::Draining,
                Refusal::AlreadyInState { .. } => RefusalKind::AlreadyInState,
                Refusal::NothingToDo { .. } => RefusalKind::NothingToDo,
            }),
        }
    }
}

/// A realistic notice of each shape: wide-glyph and combining-mark names, and multi-clause
/// daemon prose.
#[cfg(test)]
fn sample(kind: NoticeKind) -> Notice {
    /// The namespaced, wide-glyph service the layout fixtures use.
    const WIDE: &str = "lunchbox.デプロイ";
    /// A combining-mark name, the other half of the adversarial pair.
    const MARKS: &str = "café_wörker";
    match kind {
        NoticeKind::AckService => Notice::Ack(Ack::Service {
            verb: Verb::Start,
            service: WIDE.to_string(),
        }),
        // Force-stop: the one verb whose noun is qualified, the richest fan-out shape.
        NoticeKind::AckFanout => Notice::Ack(Ack::Fanout {
            verb: Verb::ForceStop,
            count: 2,
        }),
        NoticeKind::AckReload => Notice::Ack(Ack::Reload),
        NoticeKind::Lane => Notice::Lane {
            queue: "ops.heavy".to_string(),
            capacity: 4,
        },
        NoticeKind::LanePaused => Notice::Lane {
            queue: "ops.heavy".to_string(),
            capacity: 0,
        },
        NoticeKind::Reload => Notice::Reload {
            message: "Config reloaded · 1 added, 2 changed · 1 queue restored to declared \
                      capacity"
                .to_string(),
            failed: false,
        },
        NoticeKind::ReloadFailed => Notice::Reload {
            message: "Reload failed · unclosed block opened at line 1 · previous config still \
                      active"
                .to_string(),
            failed: true,
        },
        NoticeKind::DaemonError => Notice::DaemonError("Queue ops does not exist".to_string()),
        NoticeKind::Refused(refusal) => Notice::Refused(match refusal {
            RefusalKind::CardState => Refusal::CardState {
                service: WIDE.to_string(),
                badge: Badge::Idle,
            },
            RefusalKind::Poisoned => Refusal::Poisoned {
                service: MARKS.to_string(),
            },
            RefusalKind::NothingInGroup => Refusal::NothingInGroup {
                group: "lunchbox".to_string(),
                verb: Verb::Start,
            },
            RefusalKind::LaneNotService => Refusal::LaneNotService {
                lane: "ops.heavy".to_string(),
            },
            RefusalKind::NotOnAQueue => Refusal::NotOnAQueue {
                service: WIDE.to_string(),
            },
            RefusalKind::GroupNotQueue => Refusal::GroupNotQueue,
            RefusalKind::NothingSelected => Refusal::NothingSelected,
            RefusalKind::Draining => Refusal::Draining,
            RefusalKind::AlreadyInState => Refusal::AlreadyInState {
                service: MARKS.to_string(),
                badge: Badge::Stopped,
            },
            RefusalKind::NothingToDo => Refusal::NothingToDo {
                service: WIDE.to_string(),
            },
        }),
    }
}

/// Every line the status line can show, one per shape: the grammar guard's and the flash
/// footer parity test's one list.
#[cfg(test)]
pub(crate) fn census() -> Vec<Notice> {
    NoticeKind::ALL.iter().copied().map(sample).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The residual hole `act::ALL` itself has, closed: a kind added to the enum but never
    /// listed reaches no sample and no guard, so the length is pinned. And anti-vacuity: a
    /// `sample` arm that builds the wrong shape (a `LanePaused` sample with `capacity: 4`, say)
    /// would silently render the *other* line and leave its own unguarded, so the census's
    /// kinds must equal `ALL`, in order.
    #[test]
    fn the_census_is_every_kind_once_in_order() {
        assert_eq!(
            NoticeKind::ALL.len(),
            18,
            "a new NoticeKind must be listed in ALL, or the grammar guard never sees its line"
        );
        let kinds: Vec<NoticeKind> = census().iter().map(Notice::kind).collect();
        assert_eq!(kinds, NoticeKind::ALL.to_vec());
    }

    /// The grammar, walked over every line shape: the class prefix, the casing, no trailing
    /// period, no parenthetical aside and no ` - ` separator. The daemon-minted lines are held
    /// to it too — their samples are the shapes `headless::reload_summary` and the keep-last-
    /// good arms mint today, and that summary carries its own guard at the source.
    #[test]
    fn the_grammar_holds_for_every_notice() {
        let lead = |s: &str| s.chars().next().unwrap_or(' ');
        for notice in census() {
            let kind = notice.kind();
            let text = notice.text();

            match kind.class() {
                Class::Refusal => assert!(
                    text.starts_with(REFUSED),
                    "{kind:?}: a refusal opens with the class glyph — {text:?}"
                ),
                Class::Ack | Class::Report => {
                    assert!(
                        !text.contains('✕'),
                        "{kind:?}: only a refusal wears ✕ — {text:?}"
                    );
                    assert!(
                        lead(&text).is_uppercase(),
                        "{kind:?}: an ack/report leads with its verb or subject — {text:?}"
                    );
                }
            }
            assert!(
                !text.ends_with('.'),
                "{kind:?}: no status line ends in a period — {text:?}"
            );
            assert!(
                !text.contains('('),
                "{kind:?}: no status line carries a parenthetical — {text:?}"
            );
            assert!(
                !text.contains(" - "),
                "{kind:?}: ` · ` is the one separator — {text:?}"
            );
            assert!(!text.contains('\n'), "{kind:?}: one line — {text:?}");
            // A refusal's clause is sentence case after the glyph — except when it opens on
            // a service or lane name, which is config data and stays verbatim whatever its
            // casing.
            if let Notice::Refused(refusal) = &notice {
                let clause = text.strip_prefix(REFUSED).unwrap_or_default();
                match refusal.data_lead() {
                    Some(name) => assert!(
                        clause.starts_with(name),
                        "{kind:?}: a data-led refusal opens on the name verbatim — {clause:?}"
                    ),
                    None => assert!(
                        lead(clause).is_uppercase(),
                        "{kind:?}: a refusal that opens on afkd's own prose is sentence \
                         case — {clause:?}"
                    ),
                }
            }
        }
    }

    /// Every line in the approved list, pinned literally. The grammar guard says the shapes
    /// agree; this says they are the sentences that were signed off.
    #[test]
    fn every_notice_renders_its_line() {
        let svc = |name: &str| name.to_string();
        let ack = |verb, service: &str| {
            Notice::Ack(Ack::Service {
                verb,
                service: svc(service),
            })
        };
        let fanout = |verb, count| Notice::Ack(Ack::Fanout { verb, count });
        let card = |badge| {
            Notice::Refused(Refusal::CardState {
                service: svc("deploy"),
                badge,
            })
        };
        let already = |badge| {
            Notice::Refused(Refusal::AlreadyInState {
                service: svc("deploy"),
                badge,
            })
        };
        let reload = |message: &str, failed| Notice::Reload {
            message: svc(message),
            failed,
        };
        let cases: &[(Notice, &str)] = &[
            // --- Acks ---
            (ack(Verb::Start, "deploy"), "Starting deploy"),
            (fanout(Verb::Start, 3), "Starting 3 services"),
            (ack(Verb::Stop, "deploy"), "Stopping deploy"),
            (fanout(Verb::Stop, 3), "Stopping 3 services"),
            (ack(Verb::ForceStop, "deploy"), "Force-stopping deploy"),
            (
                fanout(Verb::ForceStop, 2),
                "Force-stopping 2 stuck services",
            ),
            (ack(Verb::Run, "deploy"), "Running deploy"),
            (fanout(Verb::Run, 3), "Running 3 services"),
            (ack(Verb::Restart, "deploy"), "Restarting deploy"),
            (fanout(Verb::Restart, 3), "Restarting 3 services"),
            (Notice::Ack(Ack::Reload), "Reloading config"),
            // --- Reports ---
            (
                Notice::Lane {
                    queue: svc("ops"),
                    capacity: 4,
                },
                "Queue ops · capacity set to 4",
            ),
            (
                Notice::Lane {
                    queue: svc("ops"),
                    capacity: 0,
                },
                "Queue ops paused",
            ),
            (
                reload("Config reloaded · 1 added, 2 changed", false),
                "Config reloaded · 1 added, 2 changed",
            ),
            (
                reload("Config reloaded · no changes", false),
                "Config reloaded · no changes",
            ),
            // --- Refusals, command rejected ---
            (card(Badge::Idle), "✕ deploy is idle"),
            (card(Badge::Stopped), "✕ deploy is stopped"),
            (card(Badge::Busy), "✕ deploy is busy"),
            (card(Badge::Stopping), "✕ deploy is stopping"),
            (
                Notice::Refused(Refusal::Poisoned {
                    service: svc("deploy"),
                }),
                "✕ deploy was force-abandoned",
            ),
            (
                Notice::Refused(Refusal::NothingInGroup {
                    group: svc("ops"),
                    verb: Verb::Start,
                }),
                "✕ Nothing in ops to start",
            ),
            (
                Notice::Refused(Refusal::LaneNotService { lane: svc("ops") }),
                "✕ ops is a queue, not a service",
            ),
            (
                Notice::Refused(Refusal::NotOnAQueue {
                    service: svc("deploy"),
                }),
                "✕ deploy is not on a queue",
            ),
            (
                Notice::Refused(Refusal::GroupNotQueue),
                "✕ A group is not a queue",
            ),
            (
                Notice::Refused(Refusal::NothingSelected),
                "✕ Nothing is selected",
            ),
            (
                Notice::Refused(Refusal::Draining),
                "✕ The daemon is shutting down",
            ),
            // --- Refusals, no-op ---
            (already(Badge::Idle), "✕ deploy is already idle"),
            (already(Badge::Busy), "✕ deploy is already busy"),
            (already(Badge::Stopped), "✕ deploy is already stopped"),
            (
                Notice::Refused(Refusal::NothingToDo {
                    service: svc("deploy"),
                }),
                "✕ deploy has nothing to do",
            ),
            // --- Refusals, daemon errors passed through ---
            (
                Notice::DaemonError("Queue ops does not exist".into()),
                "✕ Queue ops does not exist",
            ),
            (
                reload(
                    "Reload failed · unclosed block opened at line 1 · previous config still \
                     active",
                    true,
                ),
                "✕ Reload failed · unclosed block opened at line 1 · previous config still active",
            ),
            // --- A unicode name reaches the line verbatim: the status line is the last place a
            // service's own spelling should change ---
            (
                ack(Verb::Restart, "lunchbox.デプロイ"),
                "Restarting lunchbox.デプロイ",
            ),
            (
                Notice::Refused(Refusal::NothingToDo {
                    service: svc("café_wörker"),
                }),
                "✕ café_wörker has nothing to do",
            ),
            (
                Notice::Lane {
                    queue: svc("München.清理"),
                    capacity: 0,
                },
                "Queue München.清理 paused",
            ),
        ];
        for (notice, want) in cases {
            assert_eq!(&notice.text(), want, "{notice:?}");
        }
    }

    /// Every badge word reads lowercase inside a refusal, so a badge the table above does
    /// not list (`queued`, `checking`, `crashed`, `starting`) still makes a sentence.
    #[test]
    fn every_badge_reads_lowercase_inside_a_refusal() {
        for badge in [
            Badge::Starting,
            Badge::Idle,
            Badge::Queued,
            Badge::Checking,
            Badge::Busy,
            Badge::Stopping,
            Badge::Stopped,
            Badge::Crashed,
        ] {
            let word = badge.label().to_lowercase();
            let line = Notice::Refused(Refusal::CardState {
                service: "deploy".into(),
                badge,
            })
            .text();
            assert_eq!(line, format!("✕ deploy is {word}"));
            assert_ne!(word, badge.label(), "{badge:?}: the label is Title case");
        }
    }
}

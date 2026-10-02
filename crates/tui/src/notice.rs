//! The **one owner** of every line the status line can show (ADR-0025's footer, precedence
//! 2). A [`Notice`] carries *data* — a verb, a count, a badge, a lane's width, the daemon's
//! own prose — and [`Notice::text`] is the single renderer that turns it into the line;
//! [`DashboardModel::flash`](crate::model::DashboardModel::flash) takes nothing else, so no
//! caller anywhere in the tree can mint a raw status string.
//!
//! **Three classes, distinguishable at a glance** (`docs/tui-style.md` §1):
//!
//! - **Ack** — the press reached the daemon. Verb-first, present participle, the confirm
//!   modal's `{Verb} {count} {noun}` shape off the same [`Verb`] table, with the count being
//!   the dispatched (post-gate) set: `Starting deploy`, `Force-stopping 2 stuck services`.
//! - **Report** — a fact about the daemon, not about a press. Subject-first, Title case:
//!   `Queue ops · parallelism set to 4`, `Config reloaded · 1 added, 2 changed`.
//! - **Refusal** — nothing happened. Opens with `✕ ` (the glyph the poisoned-card footer
//!   note already opens a line with), then a sentence-case clause — or the service / lane
//!   name it opens on, verbatim (ADR-0032's lowercase-data exemption). A state word inside
//!   the clause is the badge's word lowercased (`deploy is stopped`): it is prose in a
//!   sentence there, not a status value in a cell. Daemon-minted prose is passed through
//!   behind the glyph exactly as it arrives.
//!
//! No line ends in a period, none carries a parenthetical aside, and `·` is the one
//! separator. The `✕` is added **here** and never by the daemon: the daemon's strings stay
//! glyph-free for stderr, the daemon log and the one-shot CLI, and the client already has
//! the structured outcome beside the prose to know a reload failed without reading it.
//!
//! A long line still wraps through the flat `legend::wrap_hints` fallback, exactly as a
//! flash always has; nothing is clipped.

use crate::model::Badge;

/// One line for the status line, as data. Rendered by [`Notice::text`] — the only place a
/// status string is composed, and an exhaustive match, so a new variant fails to compile in
/// production before any test is considered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    /// The press reached the daemon (class **Ack**).
    Ack(Ack),
    /// Nothing happened (class **Refusal**) — a gate swallowed the key, or the daemon
    /// no-op'd it after all.
    Refused(Refusal),
    /// A lane's live width, after any key that moved it or a reload that put it back
    /// (class **Report**). `parallelism` is the width the lane *holds* — the daemon's
    /// answer after its clamp — so `0` is a declared pause and reads as one.
    Lane {
        /// The lane's name.
        queue: String,
        /// The width it now holds; `0` is a pause.
        parallelism: u32,
    },
    /// The daemon's own reload verdict, passed through (class **Report**, or **Refusal**
    /// when `failed`). The client reads the failure from the frame's structured
    /// `ReloadOutcome`, never from the prose.
    Reload {
        /// The daemon's sentence, byte-identical to its stderr and daemon-log line.
        message: String,
        /// Whether the reload kept the previous config — the `✕ ` class glyph.
        failed: bool,
    },
    /// An error frame from the daemon, passed through behind the class glyph
    /// (class **Refusal**): nothing the operator asked for happened.
    DaemonError(String),
}

/// What a dispatched batch acknowledges. The singular names the service; the fan-out states
/// the count that reached the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ack {
    /// One service took the verb: `Starting deploy`.
    Service {
        /// The verb that was dispatched.
        verb: Verb,
        /// The one service it reached.
        service: String,
    },
    /// A fan-out took the verb: `Starting 3 services`. `count` is the **dispatched**,
    /// post-gate set, never the selected one.
    Fanout {
        /// The verb that was dispatched.
        verb: Verb,
        /// How many services it reached (>1 in practice; the singular noun still renders).
        count: usize,
    },
    /// The global reload: `Reloading config`. The daemon's verdict follows in its own
    /// [`Notice::Reload`] once it lands.
    Reload,
}

/// The five operator verbs, owning the four words each of them is ever spelled with — so the
/// footer ack and the confirm modal read one table and cannot drift (`docs/tui-style.md` §8).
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
    /// The **present participle** the ack leads with (`Starting`, `Force-stopping`). Present
    /// tense throughout: the run has not happened yet either, so a past tense on one verb
    /// and a participle on its four siblings would be the inconsistency, not a nuance.
    pub fn participle(self) -> &'static str {
        match self {
            Verb::Start => "Starting",
            Verb::Stop => "Stopping",
            Verb::ForceStop => "Force-stopping",
            Verb::Run => "Running",
            Verb::Restart => "Restarting",
        }
    }

    /// The sentence-cased **imperative** the confirm modal titles with (`Start`,
    /// `Force-stop`) — the gate is asking, so it names the act, not its progress.
    pub fn imperative(self) -> &'static str {
        match self {
            Verb::Start => "Start",
            Verb::Stop => "Stop",
            Verb::ForceStop => "Force-stop",
            Verb::Run => "Run",
            Verb::Restart => "Restart",
        }
    }

    /// The lowercase **infinitive** a refusal's tail takes (`Nothing in ops to start`).
    pub fn infinitive(self) -> &'static str {
        match self {
            Verb::Start => "start",
            Verb::Stop => "stop",
            Verb::ForceStop => "force-stop",
            Verb::Run => "run",
            Verb::Restart => "restart",
        }
    }

    /// The noun `count` services are called in this verb's sentence. Force-stop names its
    /// blast radius — the wedged subset, not the selection — so it alone qualifies the noun.
    pub fn noun(self, count: usize) -> &'static str {
        match (self, count) {
            (Verb::ForceStop, 1) => "stuck service",
            (Verb::ForceStop, _) => "stuck services",
            (_, 1) => "service",
            (_, _) => "services",
        }
    }
}

/// Why nothing happened. Minted by the gate that swallowed the key (`top_command`'s refusal)
/// or by the reducer that took an optimistic edge back — never re-predicated at the flash
/// site, which is what keeps the line and the gate from drifting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The badge refuses the verb: `deploy is idle` (an `s` on a running card), `deploy is
    /// stopped`, `deploy is busy`, `deploy is stopping`.
    CardState {
        /// The card the key was pressed on.
        service: String,
        /// The badge it wears, whose [`Badge::label`] word, lowercased, is the complement.
        badge: Badge,
    },
    /// A force-abandoned card refuses `s`/`r` on the poison flag rather than on its badge:
    /// `deploy was force-abandoned`.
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
    /// Any verb, the global reload included, while the daemon drains:
    /// `The daemon is shutting down`. Client-minted — the batch is refused *before* the
    /// wire, so the daemon's own sentence (the same words) never gets the chance to arrive.
    Draining,
    /// The daemon no-op'd the command after all and the optimistic edge was taken back:
    /// `deploy is already stopped`. The **restored** badge is what the line names, since
    /// the `ControlNoOp` frame carries only the service name (ADR-0079 §2a) — it is the one
    /// fact the reducer holds, and it is a true statement of the card as it now stands.
    AlreadyInState {
        /// The card that was put back.
        service: String,
        /// The badge that came back.
        badge: Badge,
    },
    /// The daemon no-op'd a command that minted no optimistic edge (a run, a force, a
    /// restart of a terminal card), so there is no badge to name: `deploy has nothing to do`.
    NothingToDo {
        /// The card the daemon found nothing to do for.
        service: String,
    },
}

/// The class glyph every refusal opens with — `✕` (U+2715), the one the poisoned-card footer
/// note already leads with. Also [`Badge::Crashed`]'s glyph, and that is fine here: no badge
/// is ever drawn in the footer and a flash carries no hue, so the glyph reads as the class
/// marker it is.
const REFUSED: &str = "✕ ";

impl Notice {
    /// Render the line. The **one** place a status string is composed: the class glyph is
    /// prepended here and nowhere else, and the match is exhaustive, so a new variant
    /// cannot reach the screen unrendered.
    pub fn text(&self) -> String {
        match self {
            Notice::Ack(ack) => ack.text(),
            Notice::Refused(refusal) => format!("{REFUSED}{}", refusal.text()),
            // `0` is a *declared pause* with its own semantics in the engine's lane
            // (`queue.rs`), not a width of zero — so it is named, not printed.
            Notice::Lane {
                queue,
                parallelism: 0,
            } => format!("Queue {queue} paused"),
            Notice::Lane { queue, parallelism } => {
                format!("Queue {queue} · parallelism set to {parallelism}")
            }
            // Passed through verbatim: the daemon owns this sentence, and it is the same
            // bytes a scripted `afkd reload` reads off stderr. Only the class glyph is ours.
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
    /// The ack's line — `{participle} {service}` for one, `{participle} {count} {noun}` for a
    /// fan-out, off the same [`Verb`] table the confirm modal titles with.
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
    /// The refusal's clause, **without** the class glyph — [`Notice::text`] owns that.
    fn text(&self) -> String {
        match self {
            Refusal::CardState { service, badge } => format!("{service} is {}", state(*badge)),
            Refusal::Poisoned { service } => format!("{service} was force-abandoned"),
            Refusal::NothingInGroup { group, verb } => {
                format!("Nothing in {group} to {}", verb.infinitive())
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

    /// The **data** name this clause opens on, if it opens on one — a service or a lane,
    /// echoed verbatim from config and therefore exempt from the sentence-case lead
    /// (ADR-0032's lowercase-data exemption, the same one the info view's trigger values
    /// take). `None` means the clause is afkd's own prose and leads with a capital.
    ///
    /// Test-only, and exhaustive: a new refusal has to say which side of that line it falls
    /// on before the grammar guard will compile.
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

/// A badge's state word as it reads *inside* a refusal sentence: [`Badge::label`]
/// lowercased. The one documented exception to "state words are Title case"
/// (`docs/tui-style.md` §1) — in `deploy is stopped` the word is the sentence's complement,
/// not a status value standing in a cell, so it takes the sentence's casing.
fn state(badge: Badge) -> String {
    badge.label().to_lowercase()
}

/// The test-only **census**: one entry per *line shape* the status line can show, which is
/// what the grammar guard has to walk to be complete. The `act::ALL` pattern
/// ([`crate::keys`]), tightened — the variants carry `String`s so they cannot be a
/// `const [Notice]`, but their kinds can, and [`sample`] is an exhaustive match over this
/// enum, so a kind reaches the census **by construction** rather than by a second hand-kept
/// list.
///
/// The chain of gates a new [`Notice`] variant walks into:
///
/// | Gate | Fails at | Catches |
/// |---|---|---|
/// | [`Notice::text`] | compile (production) | an unrendered variant |
/// | [`Notice::kind`] | compile (test) | a variant with no kind |
/// | [`sample`] | compile (test) | a kind with no sample, i.e. a census hole |
/// | [`NoticeKind::class`] | compile (test) | a kind with no class |
/// | `NoticeKind::ALL.len()` | run (test) | a kind added to the enum but not to `ALL` |
/// | `the_census_covers_every_kind` | run (test) | a `sample` arm built with the wrong shape, which would make the guard vacuous for that line |
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NoticeKind {
    /// `Starting deploy`.
    AckService,
    /// `Force-stopping 2 stuck services`.
    AckFanout,
    /// `Reloading config`.
    AckReload,
    /// `Queue ops · parallelism set to 4`.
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
    /// Which line shape this notice is — exhaustive over [`Notice`] *and* [`Refusal`], so a
    /// new variant either earns a kind or fails to compile.
    fn kind(&self) -> NoticeKind {
        match self {
            Notice::Ack(Ack::Service { .. }) => NoticeKind::AckService,
            Notice::Ack(Ack::Fanout { .. }) => NoticeKind::AckFanout,
            Notice::Ack(Ack::Reload) => NoticeKind::AckReload,
            Notice::Lane { parallelism: 0, .. } => NoticeKind::LanePaused,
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

/// A **realistic** notice of each shape. The names are the ones that break renderers — a
/// namespaced wide-glyph service, a combining-mark one, a real lane — and the daemon prose is
/// a multi-clause fault, not a placeholder.
#[cfg(test)]
fn sample(kind: NoticeKind) -> Notice {
    /// The namespaced, wide-glyph service the layout fixtures use.
    const WIDE: &str = "lunchbox::デプロイ";
    /// A combining-mark name, the other half of the adversarial pair.
    const MARKS: &str = "café_wörker";
    match kind {
        NoticeKind::AckService => Notice::Ack(Ack::Service {
            verb: Verb::Start,
            service: WIDE.to_string(),
        }),
        // Force-stop on purpose: it is the one verb whose noun is qualified, so the census
        // walks the richest fan-out shape rather than the plainest.
        NoticeKind::AckFanout => Notice::Ack(Ack::Fanout {
            verb: Verb::ForceStop,
            count: 2,
        }),
        NoticeKind::AckReload => Notice::Ack(Ack::Reload),
        NoticeKind::Lane => Notice::Lane {
            queue: "ops::heavy".to_string(),
            parallelism: 4,
        },
        NoticeKind::LanePaused => Notice::Lane {
            queue: "ops::heavy".to_string(),
            parallelism: 0,
        },
        NoticeKind::Reload => Notice::Reload {
            message: "Config reloaded · 1 added, 2 changed · 1 queue restored to declared \
                      parallelism"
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
                lane: "ops::heavy".to_string(),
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

/// Every line the status line can show, one per shape — the fixture the grammar guard walks
/// and the one the three views' flash-footer parity test iterates, so the two read one list.
#[cfg(test)]
pub(crate) fn census() -> Vec<Notice> {
    NoticeKind::ALL.iter().copied().map(sample).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The residual hole `act::ALL` itself has, closed: a kind added to the enum but never
    /// listed reaches no sample and no guard, so the length is pinned.
    #[test]
    fn the_census_is_the_whole_enum() {
        assert_eq!(
            NoticeKind::ALL.len(),
            18,
            "a new NoticeKind must be listed in ALL, or the grammar guard never sees its line"
        );
    }

    /// Anti-vacuity: a `sample` arm that builds the wrong shape (a `LanePaused` sample with
    /// `parallelism: 4`, say) would silently render the *other* line and leave its own
    /// unguarded. The census's kinds must equal `ALL`, in order, with no duplicates.
    #[test]
    fn the_census_covers_every_kind() {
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
                    parallelism: 4,
                },
                "Queue ops · parallelism set to 4",
            ),
            (
                Notice::Lane {
                    queue: svc("ops"),
                    parallelism: 0,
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

    /// The ack and the confirm modal spell one verb table: the participle the footer leads
    /// with, the imperative the modal titles with, the infinitive a refusal tails with, and
    /// one noun per count.
    #[test]
    fn every_verb_owns_its_four_words() {
        let all = [
            Verb::Start,
            Verb::Stop,
            Verb::ForceStop,
            Verb::Run,
            Verb::Restart,
        ];
        for verb in all {
            assert!(verb.participle().ends_with("ing"), "{verb:?}");
            assert_eq!(
                verb.imperative().to_lowercase(),
                verb.infinitive(),
                "{verb:?}: the modal's title word and the refusal's tail are one verb"
            );
            assert!(
                verb.imperative().starts_with(|c: char| c.is_uppercase()),
                "{verb:?}: the modal title is sentence case"
            );
            assert_eq!(format!("{}s", verb.noun(1)), verb.noun(2), "{verb:?}");
        }
        // The one qualified noun, so a plain plural rename cannot silently swallow it.
        assert_eq!(Verb::ForceStop.noun(2), "stuck services");
    }

    /// A unicode name reaches the line verbatim — the status line is the last place a
    /// service's own spelling should change.
    #[test]
    fn a_wide_or_combining_name_survives_verbatim() {
        for name in ["lunchbox::デプロイ", "café_wörker", "München::清理"] {
            let ack = Notice::Ack(Ack::Service {
                verb: Verb::Restart,
                service: name.to_string(),
            });
            assert_eq!(ack.text(), format!("Restarting {name}"));
            let refused = Notice::Refused(Refusal::NothingToDo {
                service: name.to_string(),
            });
            assert_eq!(refused.text(), format!("✕ {name} has nothing to do"));
            let lane = Notice::Lane {
                queue: name.to_string(),
                parallelism: 0,
            };
            assert_eq!(lane.text(), format!("Queue {name} paused"));
        }
    }
}

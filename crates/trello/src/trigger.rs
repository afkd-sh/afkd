//! The card-board trigger's **vendor half**: the Trello-specific side of the
//! forge's shared unit-drive spine ([`UnitTrigger`]).
//!
//! The drive shape — poll, claim, mint a scratch, run up to `max_attempts`
//! attempts, dispatch the terminal lifecycle, journal and release the claim, pace
//! the next beat — is [`afkd_forge::drive`]'s, written once and shared with the six
//! forge triggers. What lives here is what only a board can answer: the
//! comment-based claim lock, the eligibility gates, the brief, the attempt markers
//! and the lifecycle actions. It reaches the board through the mockable
//! [`BoardClient`] seam, so that logic is unit-tested with no network by driving it
//! against an in-memory mock board (`board::MockBoard`) and a fake clock.
//!
//! Work is only ever *claimed from the source list*; a card already in the
//! in-progress list is never picked up. That card may be a human's work, or one
//! a crashed run left mid-flight — either way this process must not seize it in
//! its `on_claim` destination list.
//!
//! A card *this* daemon claimed and then crashed on is recovered without a human:
//! the spine journals the claim (ADR-0059) once [`try_claim_next`] returns — and so
//! after its `on_claim` moved the card — and the next start reads the frozen victim
//! set, prunes the stale claim comment, and moves the card back to the source list
//! where the poll loop finds it again. The window that placement leaves open is a
//! crash *between* the `on_claim` move and the journal write, which strands the
//! card exactly as it does for the three forge vendors. Only a claim this daemon
//! never journaled — another host's, or a crash in that window — still needs a
//! human to move it back.
//!
//! The claim win is the *commit point*. Before it — abandon: delete the claim
//! comment, claim nothing, let `drive` break, and post to no further candidate
//! either (the scan walks on from a *lost* race, but never from an abandoned one).
//! After it — drain: run the claimed
//! unit to completion, fire the terminal lifecycle, release the lease (finishing
//! a started body under a tripped token is deliberate — "finish what you
//! started"). Because a stop can always land one instruction after any check,
//! the guarantee is "we never *begin* a unit after *observing* a stop," not "a
//! stop never starts a unit."
//!
//! SoC: the *board protocol* lives behind [`BoardClient`]; the *drive* and
//! *running the steps* live behind the spine; this module owns only the vendor
//! decisions. The pure decision helpers (claim tie-break, task-text assembly,
//! marker formatting) sit at the bottom of the file, free of any seam.
//!
//! [`try_claim_next`]: ForgeUnits::try_claim_next

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use afkd_config::instance_base;
use afkd_engine::clock::{Clock, WaitOutcome};
use afkd_engine::run_ref;
use afkd_engine::signal::Signal;
use afkd_engine::step::RunFacts;
use afkd_engine::sync::StopToken;
use afkd_forge::claim::{
    claim_renewal_text, claim_text, is_claim, won_claim, ClaimMarker, CLAIM_LIFETIME, CLAIM_SETTLE,
};
use afkd_forge::watch::{ClaimMemory, WatchSpec};
use afkd_forge::{
    lock, ClaimFault, Diagnostics, ForgeUnits, SpineSettings, UnitOutcome, UnitTrigger,
};

use crate::board::{BoardClient, BoardError, Card, Checklist, Comment};
use crate::settings::{BoardConfig, DiscussWith, LifecycleAction, ListPosition, MemberRef};

/// Marker prefix on a failed-attempt comment.
const ATTEMPT_MARKER: &str = "[afkd-attempt]";

/// How many beats an owed terminal lifecycle is retried before the card is handed
/// back to `pick_from` for a human. A constant, like [`CLAIM_LIFETIME`] — no config
/// surface (ADR-0069: nothing migrates).
const PENDING_FINISH_TRIES: u32 = 5;

/// The bound on remembered undelivered lifecycles. Empty in the steady state — the
/// reap drains each entry — so this only ever bites where nothing drains it: an
/// interactive/`validate` build, which wires no claim journal.
const PENDING_MAX: usize = 64;

/// Marker prefix on the durable high-water-mark comment posted at run end.
const RAN_MARKER: &str = "[afkd-ran]";

/// Marker prefix on the **park owner** comment: posted when a run parks a card,
/// naming the configured service that parked it, so [`scan_parked`] hands the card
/// back to that service alone rather than to whichever service sweeps first.
/// Present only while the card is parked — the re-claim deletes it
/// ([`attempt_claim`]).
///
/// A comment of its own rather than a field on the [`RAN_MARKER`] watermark: the
/// `discuss_with` grooming path posts no watermark at all (afkd's own last comment
/// is its tail boundary), and a discuss service parks just as a dev service does.
/// The park arm is common to both paths, so one marker covers both.
///
/// [`scan_parked`]: TrelloCardUnits::scan_parked
/// [`attempt_claim`]: TrelloCardUnits::attempt_claim
const PARK_MARKER: &str = "[afkd-park]";

/// The label the trigger adds when a run **parks** a card awaiting a human reply
/// (the clarification gate), and takes off again on the next claim. Trello's
/// analogue of gitea's `afkd/awaiting-reply`, but **not** a slug: a board label is
/// furniture a person reads next to `Problem`, so it is spelled in title case.
///
/// It also does the finding. Trello claims strictly from `pick_from`, so a parked
/// card sitting anywhere else is somewhere nothing looks; the badge rides the card
/// record, which makes "which cards are parked?" one small board read a beat
/// ([`BoardClient::board_cards`]) instead of every card's whole thread.
const AWAITING_LABEL: &str = "Awaiting Reply";

/// How many badged cards one beat reads in full, from a rotating cursor. A bound,
/// not a limit on how many cards may be parked: a hundred unanswered questions
/// must not turn a ten-second poll into a hundred card reads, and the cursor still
/// reaches every one of them within a few beats.
const PARK_SCAN_MAX: usize = 16;

// --- Scratch-directory layout (internal spellings, referenced
// by these constants, never spelled inline). ---

/// The Markdown brief written at the scratch directory's root. The shared
/// spelling: `run.log` and `trace.jsonl` land beside it under the same two forge
/// constants, minted by the spine rather than named here.
pub use afkd_forge::TASK_FILE;

/// The park marker an agent's ask writes into the attempt's scratch dir — the
/// shared spelling, so agent (`skills/trello/ask.py`), workflow gate and
/// [`classify`](ForgeUnits::classify) all name one file.
pub use afkd_forge::PARK_FILE;

// --- Environment merged into the worker child (credential + locator names are
// internal). ---

/// Env var carrying the board API key to the worker child.
pub(crate) const ENV_API_KEY: &str = "TRELLO_API_KEY";
/// Env var carrying the board token to the worker child.
pub const ENV_TOKEN: &str = "TRELLO_TOKEN";
/// Env var carrying the board id to the worker child.
pub(crate) const ENV_BOARD_ID: &str = "TRELLO_BOARD_ID";
/// Env var carrying the active card id to the worker child.
pub(crate) const ENV_CARD_ID: &str = "TRELLO_CARD_ID";

/// One card taken on as a unit of work.
pub struct Unit {
    card: Card,
    /// Our claim comment id, to delete on lease release.
    claim_id: String,
    /// The full claim-read comment set (the read used to judge the claim). The
    /// brief renders the whole thread from this; the new/prior split and the
    /// delivery boundary are derived from it via `feedback_comments`/
    /// `watermark_of`.
    comments: Vec<Comment>,
    /// The delivery boundary stamped onto this run's `[afkd-ran]` watermark:
    /// the newest comment time this run has accounted for (prior watermark or
    /// newest delivered comment). Fixed at the claim read, so a comment that
    /// arrives mid-run falls strictly after it and reaches the next run rather
    /// than being silently swallowed by a run-end timestamp.
    delivered_upto: SystemTime,
    /// afkd's own member id, taken from the posted claim's author. It is the self
    /// identity the brief and the feedback delta key on ([`is_afkd`]) on **both**
    /// paths; on the `discuss_with` path it is additionally what the backstop's
    /// "did afkd speak this turn?" diff matches a new comment's author against.
    self_author: String,
}

/// One card's terminal lifecycle that never reached the board (ADR-0059): what is
/// still owed, so the next beat's reap finishes it rather than re-running the agent.
struct PendingFinish {
    /// The journal key the reap arrives with, `<card_id>#<claim_id>`.
    key: String,
    /// The card itself: its title for the log lines, its id for every call.
    card: Card,
    /// The moment's actions that never ran — the suffix `apply_actions` stopped at,
    /// so an action that already landed (a posted `comment`) is never repeated.
    actions: Vec<LifecycleAction>,
    /// The finishing run's facts, for a `comment`'s `@{run:…}` interpolation.
    facts: RunFacts,
    /// Whether the [`AWAITING_LABEL`] **badge** a park owes is still unwritten. The
    /// badge is what the next beat's scan re-finds the card by, so a park whose
    /// label write failed is *not* delivered: without this the reap would release
    /// the claim and call the park done with no badge on the board, and the card —
    /// question and all — would sit unparked in a list nothing polls.
    park: bool,
    /// Whether the [`PARK_MARKER`] **owner marker** a park owes is still unposted. A
    /// badged card naming no owner is anyone's (the orphan branch), so a park that
    /// stopped there is not delivered either: the claim comment stays on the card,
    /// and a live claim is something every sweep and every list scan already steps
    /// over — the card is locked for the whole retry with no new mechanism.
    park_marker: bool,
    /// The prior [`PARK_MARKER`] comments the owed marker's post still has to prune,
    /// trimmed to the ids the board has not already dropped. Carried rather than
    /// re-read: the claim-read snapshot `finish` prunes from is gone with the
    /// [`Unit`] by the time a reap runs, and deleting an id twice is a 404 that would
    /// redden the service over routine bookkeeping.
    park_priors: Vec<String>,
    /// Whether the claim comment is still on the card, so the lease is still owed.
    release: bool,
    /// How many reaps have tried this entry, bounded by [`PENDING_FINISH_TRIES`].
    tries: u32,
}

/// The `discuss_with` gate resolved for one poll: afkd's own member id (the tail
/// boundary), whether any author is allowed, and — when not — the allow-list of
/// member ids. Resolved once and reused across the candidate scan.
struct DiscussGate {
    self_id: String,
    anyone: bool,
    allowed: HashSet<String>,
}

/// What one claim attempt on one candidate decided — the board's spelling of the
/// forge vendors' `Claimed` (`afkd-github`'s `common.rs`), and read by the candidate
/// scan in exactly the same three ways.
///
/// Three outcomes, not two, because the scan must tell them apart: a **lost** race
/// means "this card is someone else's, try the next candidate", while an
/// **abandoned** attempt means a stop landed before the claim committed, so the poll
/// must claim nothing further — posting and deleting a marker on every remaining
/// candidate during a drain is exactly what the commit-point contract forbids.
enum ClaimRound {
    /// We hold the sole live claim, `on_claim` has run, and the unit is built from
    /// the very comment read that judged the race. Boxed because a bare `Unit` is
    /// several hundred bytes against two empty variants (`clippy::large_enum_variant`),
    /// and one allocation per *won* claim — once per run — is nothing beside the board
    /// round-trips either side of it.
    Won(Box<Unit>),
    /// A rival's claim out-orders ours. Our claim comment is gone; the next candidate
    /// may be tried.
    Lost,
    /// A stop arrived during the settle or at the commit point. Our claim comment is
    /// gone and nothing is claimed — including any candidate after this one.
    Abandoned,
}

/// What the parked-card scan decided for the whole badged set — the aggregate of
/// its per-card [`ClaimRound`]s, and deliberately not that type: reusing it would
/// make `Lost` mean "there was nothing parked to do", which is a different thing
/// from "a rival took this one, try the next".
enum ParkScan {
    /// A parked card was answered and re-claimed; this is the beat's unit and
    /// `pick_from` is not read at all.
    Claimed(Box<Unit>),
    /// A stop landed before a claim committed, so the poll claims nothing further —
    /// the commit-point contract, reaching out of the scan.
    Abandoned,
    /// Nothing parked, or nothing answered: fall through to the ordinary
    /// `pick_from` scan.
    Nothing,
}

/// Who this trigger is: on the **board** (`owner`, the per-process string the claim
/// comment carries) and in the **config** (`service`, plus `roster` — every service
/// this daemon runs, so a [`PARK_MARKER`] naming a service that is gone reads as
/// orphaned rather than as someone else's live work).
///
/// Two identities and not one because they answer different questions. `owner`
/// distinguishes *processes* racing for one card's comment lock and is deliberately
/// per-construction; `service` distinguishes *services* sharing one board, is stable
/// across restarts, and is what a parked card is handed back to. Both config names
/// are [`instance_base`]-stripped, so `afkd::develop` and `afkd::develop+1` are one
/// owner (ADR-0047 decision #8).
#[derive(Clone, Debug)]
pub struct TriggerIdentity {
    /// This process's claim owner identity, carried on the claim and watermark
    /// comments.
    pub owner: String,
    /// The configured service this trigger belongs to, instance suffix stripped.
    pub service: String,
    /// Every service this daemon runs, instance suffixes stripped and de-duplicated.
    pub roster: Vec<String>,
}

/// The card-board trigger's **constructor namespace**.
///
/// Deliberately not a `pub type TrelloTrigger = UnitTrigger<TrelloCardUnits>` alias
/// like the six forge vendors': [`UnitTrigger::new`] takes four arguments and this
/// one takes five — the trailing [`TriggerIdentity`] is who this trigger is, which is
/// genuinely per-construction — and Rust forbids an inherent impl on the foreign
/// [`UnitTrigger`]. So the fifth argument is folded into the vendor half's client
/// seam here, and everything downstream (the `.with_sink(…)…` chain, `Arc::new`) is
/// [`UnitTrigger`]'s, unchanged.
pub struct TrelloTrigger;

impl TrelloTrigger {
    /// Build a trigger for `cfg`, talking to the board through `board`.
    ///
    /// `working_dir` is the service root each run uses; `scratch_root` is where
    /// per-card-attempt scratch directories are created; `id` is who this trigger is
    /// — see [`TriggerIdentity`].
    #[allow(clippy::new_ret_no_self)] // a constructor namespace: `Self` is a unit struct
    pub fn new(
        board: Box<dyn BoardClient>,
        cfg: &BoardConfig,
        working_dir: impl Into<PathBuf>,
        scratch_root: impl Into<PathBuf>,
        id: TriggerIdentity,
    ) -> UnitTrigger<TrelloCardUnits> {
        UnitTrigger::new((board, id), cfg, working_dir, scratch_root)
    }
}

/// The card-board trigger's vendor half: the board seam, the intake gates, the
/// comment-lock claim, the brief, and the three lifecycle action lists.
pub struct TrelloCardUnits {
    /// `Arc`, not `Box`: the mid-run watch polls the same board from its own thread
    /// for the extent of a run, so the client is shared rather than owned outright.
    board: Arc<dyn BoardClient>,
    board_id: String,
    /// Source list new work is claimed from.
    pick_from: String,
    /// The intake gate: when set, only cards this member is already on are eligible
    /// to be claimed, and the first eligible card is taken rather than the head one.
    require_member: Option<MemberRef>,
    /// The label intake gate (the label mirror of `require_member`): when set, only
    /// cards carrying a label of this exact name are eligible to claim. Matched by
    /// name against `Card.labels` directly — no board resolve. Unset applies no
    /// label filter.
    require_label: Option<String>,
    /// The negative label intake gate (the deny mirror of `require_label`): when
    /// non-empty, a card carrying a label whose name equals *any* of these is never
    /// claimed. Matched by name against `Card.labels` directly — no board resolve.
    /// Empty applies no exclusion, and deny wins over `require_label`.
    without_label: Vec<String>,
    /// The comment-driven grooming gate: when set, a card is claimed only if its
    /// tail (the comments after afkd's own last comment) carries a comment from an
    /// allowed author, and every turn ends with afkd as the last speaker (the
    /// backstop). Unset leaves the claim path byte-for-byte as it was.
    discuss_with: Option<DiscussWith>,
    /// The age intake gate: a card younger than this is not yet settled and is
    /// skipped this poll, so a card still being written is left alone. Measured from
    /// the card's creation only. `Duration::ZERO` applies no filter.
    min_age: Duration,
    settle: Duration,
    claim_lifetime: Duration,
    on_claim: Vec<LifecycleAction>,
    on_done: Vec<LifecycleAction>,
    on_fail: Vec<LifecycleAction>,
    /// Optional extras for the park moment; the [`AWAITING_LABEL`] badge itself is
    /// the trigger's, so an empty list still parks.
    on_park: Vec<LifecycleAction>,
    /// This process's claim owner identity.
    owner: String,
    /// The configured service this trigger belongs to ([`TriggerIdentity::service`]):
    /// the name written onto a parked card's [`PARK_MARKER`], and the one the parked
    /// sweep compares a marker against.
    service: String,
    /// Every service this daemon runs ([`TriggerIdentity::roster`]): the sweep's test
    /// for "is the service that parked this card still here?", which is what tells a
    /// card owned by a live sibling from one orphaned by a rename.
    roster: Vec<String>,
    /// Where the next beat's badged-card sweep resumes, so a badged set larger than
    /// [`PARK_SCAN_MAX`] is covered across consecutive beats rather than the same
    /// prefix being read forever. Taken modulo the set's length each beat, so cards
    /// leaving or joining it can never index out of range.
    park_cursor: Mutex<usize>,
    /// Terminal lifecycles this process could not deliver, drained by
    /// [`release_stale`](ForgeUnits::release_stale). A `Vec`, not a map: empty in the
    /// steady state, and its insertion order is what bounds it — past [`PENDING_MAX`]
    /// the oldest goes, so an interactive session with no journal wired (nothing
    /// drains it) cannot grow it without limit.
    pending: Mutex<Vec<PendingFinish>>,
}

impl TrelloCardUnits {
    /// Resolve the `discuss_with` gate's identities once per poll: afkd's own member
    /// id (the tail boundary), and — for a member allow-list — each named member
    /// resolved to an id, with self always removed. `None` when the gate is unset (no
    /// resolves, no comment reads: the default path is untouched). A member that does
    /// not resolve propagates as a `BoardError`, logged and "claims nothing" exactly
    /// like `require_member`'s unknown-username path.
    fn resolve_discuss_gate(&self) -> Result<Option<DiscussGate>, BoardError> {
        let Some(dw) = &self.discuss_with else {
            return Ok(None);
        };
        let self_id = self
            .board
            .resolve_member(&self.board_id, &MemberRef::SelfMember)?;
        let (anyone, mut allowed) = match dw {
            DiscussWith::Anyone => (true, HashSet::new()),
            DiscussWith::Members(refs) => {
                let mut set = HashSet::new();
                for who in refs {
                    set.insert(self.board.resolve_member(&self.board_id, who)?);
                }
                (false, set)
            }
        };
        // Self is never an allowed author, however it was named — afkd must not
        // answer itself.
        allowed.remove(&self_id);
        Ok(Some(DiscussGate {
            self_id,
            anyone,
            allowed,
        }))
    }

    /// The parked-card sweep, run **ahead of** the `pick_from` resolve on every
    /// beat: ask the board which of its open cards carry [`AWAITING_LABEL`], and
    /// re-claim the first one a human has answered — wherever on the board it sits.
    ///
    /// This is the whole reason the park is a *label*. Trello claims strictly from
    /// one list, so a card parked where the run left it is somewhere the ordinary
    /// scan never looks; the badge rides the card record, which makes finding it one
    /// small request. On the idle beat — nothing badged, the normal case — that
    /// request is the entire cost: no card is read and no member is resolved.
    ///
    /// The reply test is the delta the trigger already computes
    /// ([`feedback_comments`] against [`watermark_of`]), so afkd's own tail comments
    /// cannot re-arm a card, and it is right on both paths: the `discuss_with` path
    /// posts no `[afkd-ran]` watermark, and that function then falls back to afkd's
    /// newest conversational comment — which, for a parked card, is the agent's
    /// question.
    ///
    /// Only the deny gate is re-applied. `require_label`, `require_member` and
    /// `min_age` are not: the card passed them at its first claim, and re-testing
    /// them would strand a card whose `on_claim` moved it out from under them.
    /// `without_label` is different — it is a human's live veto, so badging a parked
    /// card excluded is how you take it off afkd's hands.
    ///
    /// Those gates are all about the *card*. One gate here is about the *service*: a
    /// card's [`PARK_MARKER`] names who parked it, and on a board where two services
    /// each run a `trigger trello` block only that service resumes it — otherwise the
    /// one whose beat lands first takes the card, and a discusser ends up grooming a
    /// question the builder asked. Ownership is at the granularity of the configured
    /// service, so a pool copy resumes its base's card and vice versa. The badge is a
    /// **lock**, not merely findability, so the rule is not confined to this sweep:
    /// [`try_claim_next`](Self::try_claim_next) applies the same
    /// [`parked_elsewhere`](Self::parked_elsewhere) test to a badged card sitting in
    /// another service's `pick_from`.
    fn scan_parked(
        &self,
        diag: &Diagnostics,
        clock: &dyn Clock,
        stop: &StopToken,
    ) -> Result<ParkScan, BoardError> {
        let badged: Vec<String> = self
            .board
            .board_cards(&self.board_id)?
            .into_iter()
            .filter(|c| c.labels.iter().any(|l| l == AWAITING_LABEL))
            .map(|c| c.id)
            .collect();
        if badged.is_empty() {
            return Ok(ParkScan::Nothing);
        }
        // afkd's own member id, resolved **lazily** — only once something is badged,
        // which is what keeps the idle beat at exactly one added request. The claim
        // that usually supplies this identity has not been posted yet here, and
        // without it `is_afkd` would degrade to control-markers-only: the agent's own
        // question, posted mid-run and therefore after the `[afkd-ran]` boundary,
        // would read as a human reply and re-arm the card against itself at once.
        let me = self
            .board
            .resolve_member(&self.board_id, &MemberRef::SelfMember)?;
        // A rotating window over the badged set, so a hundred unanswered questions
        // cost a bounded number of card reads per beat and are still all reached
        // across consecutive beats.
        let take = badged.len().min(PARK_SCAN_MAX);
        let start = {
            let mut cursor = lock(&self.park_cursor);
            let start = *cursor % badged.len();
            *cursor = start + take;
            start
        };
        for step in 0..take {
            let card_id = &badged[(start + step) % badged.len()];
            let full = match self.board.read_card(card_id) {
                Ok(Some(card)) => card,
                // Archived or deleted between the board read and this one. The board
                // read lists only open cards, so a parked card simply stops appearing
                // — there is no ledger entry to clean up.
                Ok(None) => continue,
                // One card's read failing is not the poll failing: it stays badged and
                // is retried on a later beat.
                Err(e) => {
                    diag.err(&e);
                    continue;
                }
            };
            if self.without_label.iter().any(|l| full.labels.contains(l)) {
                continue;
            }
            {
                let comments = full.comments.as_deref().unwrap_or_default();
                // Someone already has this card in hand — including a park whose badge
                // outlived its own claim release.
                if has_live_claim(comments, self.claim_lifetime) {
                    continue;
                }
                // Nobody has answered yet: leave it alone.
                if feedback_comments(comments, &me).is_empty() {
                    continue;
                }
            }
            // Ownership: a parked card belongs to the service that parked it; its
            // instance copies are interchangeable, another service is not. Tested here
            // and not earlier so an unanswered card narrates nothing, and so the orphan
            // line is written only on the beat the card is actually taken over.
            {
                let comments = full.comments.as_deref().unwrap_or_default();
                // Theirs, and they are still here: sweep past it, silently. A line per
                // beat per card would flood the scrollback for as long as the sibling
                // takes to get to it.
                if self.parked_elsewhere(comments) {
                    continue;
                }
                // What is left is ours, unmarked, or orphaned — and the last of those
                // narrates. The handover line is per *attempt*, not per handover: a
                // claim lost to a rival below leaves the marker standing, so the next
                // beat narrates it again. Benign, and the alternative — narrating after
                // the claim — would tie the line to a card the service is already
                // working, which reads later than the handover it reports.
                if let Some(line) = self.orphan_takeover(&full, comments) {
                    diag.narrate(&line);
                }
            }
            // Routed through the ordinary claim, which re-runs `on_claim` (the card is
            // being worked again, so it re-asserts the in-progress state it already
            // had), takes the badge off, and hands back an ordinary fresh unit — so a
            // resumed card gets a full `max_attempts` and can park, be answered and
            // park again, one attempt per exchange.
            match self.attempt_claim(full, diag, clock, stop)? {
                ClaimRound::Won(unit) => return Ok(ParkScan::Claimed(unit)),
                ClaimRound::Lost => continue,
                ClaimRound::Abandoned => return Ok(ParkScan::Abandoned),
            }
        }
        Ok(ParkScan::Nothing)
    }

    /// Whether a parked card is **another live service's**: its newest
    /// [`PARK_MARKER`] names a configured service this daemon runs that is not us.
    /// The board's one ownership question, asked by both routes into a card — the
    /// sweep above and the ordinary list scan — so the badge is a lock in every list
    /// rather than only where afkd goes looking for parked cards.
    ///
    /// `false` for three cards that are anyone's. An **unmarked** card: parked by a
    /// build older than the marker, or by a run whose marker never landed. **Our
    /// own**, at the granularity of the configured service — `afkd::develop` and
    /// `afkd::develop+1` are one owner (ADR-0047 decision #8), so a pool copy resumes
    /// what its base asked. And one naming a service **absent from the roster**: a
    /// rename must not strand every card the old name parked, so that card is
    /// orphaned rather than owned — the branch the caller narrates through
    /// [`orphan_takeover`](Self::orphan_takeover). The first and the last sharing an
    /// answer is why ADR-0069 owes no migration here.
    fn parked_elsewhere(&self, comments: &[Comment]) -> bool {
        let Some(owner) = park_owner(comments) else {
            return false;
        };
        let owner = instance_base(owner).unwrap_or(owner);
        owner != self.service && self.roster.iter().any(|s| s == owner)
    }

    /// The handover line owed for a parked card this service is about to take over
    /// from a parker the config no longer runs — `None` when nothing is owed.
    ///
    /// The complement of [`parked_elsewhere`](Self::parked_elsewhere), and called
    /// only where that one answered `false`: what reaches here is unmarked (nobody
    /// let go of it, so nothing to say), ours (likewise), or orphaned — the one case
    /// that narrates. Shared by both routes, so a takeover reads identically whether
    /// the sweep or the list scan found the card.
    fn orphan_takeover(&self, card: &Card, comments: &[Comment]) -> Option<String> {
        let owner = park_owner(comments)?;
        let owner = instance_base(owner).unwrap_or(owner);
        (owner != self.service).then(|| orphan_line(card, owner))
    }

    /// Race one candidate for the comment lock: post a claim, settle so a rival's
    /// earlier claim has time to be seen, re-read the thread, and win only as the
    /// single earliest still-live claim ([`won_claim`]). Nothing concludes "I won"
    /// from its own write — the decision is a pure function of the re-read set, which
    /// both contenders compute identically.
    ///
    /// [`ClaimRound::Won`] carries the whole [`Unit`] rather than the forge vendors'
    /// bare marker id: building it needs the very comment read the race just made
    /// (the feedback delta and the delivery boundary come off it), and re-deriving it
    /// in the caller would cost a second `card_comments`. The win narrates and runs
    /// `on_claim` **here**, before returning — that ordering is load-bearing for
    /// ADR-0059, which journals the claim only once `try_claim_next` comes back, so
    /// the entry lands after the move.
    ///
    /// A failed `card_comments` re-read is a board fault, not a lost round: our claim
    /// is released and the error propagates, so the poll ends rather than marching
    /// down the list on a board that is not answering.
    fn attempt_claim(
        &self,
        card: Card,
        diag: &Diagnostics,
        clock: &dyn Clock,
        stop: &StopToken,
    ) -> Result<ClaimRound, BoardError> {
        let claim = self
            .board
            .post_comment(&card.id, &claim_text(&self.owner))?;
        // afkd's own member id: the identity the feedback delta and the brief key
        // on, and the backstop's last-speaker diff off the `discuss_with` path. The
        // claim is one afkd authored, so its author is exactly the self identity,
        // with no extra `/members/me` round-trip.
        let self_author = claim.author.clone();
        // Settle so a rival's earlier claim has time to be seen; a stop here
        // abandons the attempt and releases our claim.
        if clock.wait(self.settle, stop) == WaitOutcome::Interrupted {
            self.drop_claim(&card.id, &claim.id, diag);
            return Ok(ClaimRound::Abandoned);
        }
        let mut comments = match self.board.card_comments(&card.id) {
            Ok(c) => c,
            Err(e) => {
                self.drop_claim(&card.id, &claim.id, diag);
                return Err(e);
            }
        };
        if !won_claim(&claim_markers(&comments), &claim.id, self.claim_lifetime) {
            self.drop_claim(&card.id, &claim.id, diag);
            return Ok(ClaimRound::Lost);
        }
        // Commit point: we hold the sole live claim. But a stop observed here — a
        // realistic landing spot, since the `card_comments` read above is a real HTTP
        // round-trip — means we must not *begin* a unit. Abandon: delete our claim so
        // the card is left unclaimed, and claim nothing so `drive` breaks (see the
        // commit-point contract in the module doc).
        if stop.is_stopped() {
            self.drop_claim(&card.id, &claim.id, diag);
            return Ok(ClaimRound::Abandoned);
        }
        // First claim of this card: narrate the win, then the on_claim lifecycle runs
        // now (its own success lines follow this one).
        diag.narrate(&claimed_line(&card));
        // The card is being worked, so it is no longer waiting on anyone: take the
        // badge off. Here rather than in the parked scan, so the ordinary path is
        // covered by the same rule — a human who drags a badged card into `pick_from`
        // gets it claimed and unbadged with no second rule.
        //
        // Guarded by the card's own labels, which both read routes populate, so an
        // ordinary claim of an unbadged card costs exactly what it always did.
        // Best-effort: the claim is won either way, and a badge left standing is read
        // by the next scan as a card under a live claim, which it steps over.
        if card.labels.iter().any(|l| l == AWAITING_LABEL) {
            if let Err(e) = self
                .board
                .remove_label(&self.board_id, &card.id, AWAITING_LABEL)
            {
                diag.err(&e);
            }
            // And the park owner marker with it: it names who the card goes back to
            // *while parked*, and the card is no longer parked. Holding that invariant
            // — a marker exists only while the badge does — is what makes the sweep's
            // ownership rule one readable comparison instead of a staleness question.
            // Best-effort, like the badge: a marker left standing names this very
            // service on the next park anyway (it is pruned by the post below), and it
            // is inert to every other gate.
            let mut removed = Vec::new();
            for prior in comments.iter().filter(|c| is_park(&c.text)) {
                match self.board.delete_comment(&card.id, &prior.id) {
                    Ok(()) => removed.push(prior.id.clone()),
                    Err(e) => diag.err(&e),
                }
            }
            // Keep the snapshot honest: it is moved verbatim into `Unit.comments`,
            // and `finish`'s park prune walks that set. A marker left in it after
            // the board no longer carries it would be deleted a second time on a
            // re-park — a dead id, which the real route answers 404 to and which
            // would then redden the service over routine bookkeeping.
            comments.retain(|c| !removed.contains(&c.id));
        }
        // on_claim runs before any fire, so neutral facts.
        self.apply_actions(&self.on_claim, &card, &RunFacts::none(), diag);
        // The human-feedback delta for this run, computed once from the comment read
        // that judged the claim (no extra board read). Our just-posted claim is
        // present but dropped by `is_afkd` (it is self-authored); this run's own
        // `[afkd-ran]` does not exist yet (posted at release), so it cannot pollute
        // the watermark. The delivery boundary is fixed here, at the read, so comments
        // arriving during the run land strictly after it and are delivered next run
        // (never swallowed).
        let feedback = feedback_comments(&comments, &self_author);
        let delivered = delivered_upto(&comments, &feedback);
        Ok(ClaimRound::Won(Box::new(Unit {
            card,
            claim_id: claim.id,
            comments,
            delivered_upto: delivered,
            self_author,
        })))
    }

    /// Release a claim comment this poll posted but will not keep — every exit from
    /// [`attempt_claim`] that is not a win. Best-effort but not silent: a failed
    /// cleanup surfaces a board diagnostic rather than vanishing and leaving the card
    /// unclaimable until [`CLAIM_LIFETIME`] ages the claim out.
    fn drop_claim(&self, card_id: &str, claim_id: &str, diag: &Diagnostics) {
        if let Err(e) = self.board.delete_comment(card_id, claim_id) {
            diag.err(&e);
        }
    }

    /// On the `discuss_with` path, guarantee afkd is the last speaker after a turn.
    /// Re-read the card's comments (the "after") and compare against the claim-time
    /// snapshot (the "before"): if no comment authored by afkd this turn is new, the
    /// agent said nothing, so post one backstop comment to reclaim last-speaker. The
    /// diff keys on comment id + author (never timestamp/newest), so an attempt
    /// marker afkd posted *does* count as speaking and a human straggler that landed
    /// during the run does *not*. If the after-read fails, post anyway — a rare
    /// redundant comment beats risking the re-fire loop.
    fn post_backstop_if_silent(
        &self,
        unit: &Unit,
        outcome: UnitOutcome,
        facts: &RunFacts,
        diag: &Diagnostics,
    ) {
        let spoke = match self.board.card_comments(&unit.card.id) {
            Ok(after) => {
                let before_ids: HashSet<&str> =
                    unit.comments.iter().map(|c| c.id.as_str()).collect();
                after
                    .iter()
                    .any(|c| c.author == unit.self_author && !before_ids.contains(c.id.as_str()))
            }
            Err(e) => {
                diag.err(&e);
                false
            }
        };
        if !spoke {
            if let Err(e) = self
                .board
                .post_comment(&unit.card.id, &backstop_text(outcome, facts))
            {
                diag.err(&e);
            }
        }
    }

    /// Run a lifecycle moment's actions in order, surfacing and stopping on the
    /// first failure. Returns **how many** succeeded — so a caller comparing against
    /// `actions.len()` reads "the moment fully applied", and a caller retrying a
    /// partial moment finds the outstanding set at `actions[done..]`, exactly, with a
    /// `comment` that already posted never posted twice.
    ///
    /// `facts` are the [`RunFacts`] the run that just finished produced (duration,
    /// cost, turns, tokens, outcome) — the terminal `on_done`/`on_fail` dispatch
    /// hands them in so an action can read what the run actually did. The pre-run
    /// `on_claim` dispatch (no run yet) passes [`RunFacts::none`]. A `comment` action
    /// interpolates its `@{run:…}` references against them in [`Self::do_action`]
    /// (ADR-0064).
    pub(crate) fn apply_actions(
        &self,
        actions: &[LifecycleAction],
        card: &Card,
        facts: &RunFacts,
        diag: &Diagnostics,
    ) -> usize {
        for (done, action) in actions.iter().enumerate() {
            if let Err(e) = self.do_action(action, card, facts, diag) {
                diag.err(&e);
                return done;
            }
        }
        actions.len()
    }

    /// Remember a terminal lifecycle this process could not deliver, for
    /// [`release_stale`](ForgeUnits::release_stale) to replay on the next beat.
    /// Past [`PENDING_MAX`] the oldest goes: an interactive session wires no journal,
    /// so nothing ever drains the list there and its insertion order is its bound.
    fn remember_pending(&self, owed: PendingFinish) {
        let mut pending = lock(&self.pending);
        pending.push(owed);
        if pending.len() > PENDING_MAX {
            pending.remove(0);
        }
    }

    /// Take the outstanding terminal lifecycle recorded for `key`, if any.
    fn take_pending(&self, key: &str) -> Option<PendingFinish> {
        let mut pending = lock(&self.pending);
        let at = pending.iter().position(|p| p.key == key)?;
        Some(pending.remove(at))
    }

    /// One beat's attempt at an owed terminal lifecycle: the park badge, then the
    /// actions that never ran, then the owner marker, then the lease release — the
    /// same order `finish` runs them in, so a partial delivery resumes rather than
    /// restarts. `Some(true)` when everything landed (the journal entry is cleared),
    /// `Some(false)` when something is still owed and this beat's remainder was kept
    /// for the next one, and `None` once [`PENDING_FINISH_TRIES`] beats have failed —
    /// the entry is dropped and the caller falls through to the crash-victim reversal.
    fn retry_pending(
        &self,
        mut owed: PendingFinish,
        claim_id: &str,
        diag: &Diagnostics,
    ) -> Option<bool> {
        owed.tries += 1;
        if owed.park {
            match self
                .board
                .add_label(&self.board_id, &owed.card.id, AWAITING_LABEL)
            {
                Ok(()) => {
                    diag.narrate(&parked_line(&owed.card));
                    owed.park = false;
                }
                Err(e) => diag.err(&e),
            }
        }
        if !owed.park {
            let done = self.apply_actions(&owed.actions, &owed.card, &owed.facts, diag);
            owed.actions.drain(..done);
        }
        // The owner marker, before the release and not gated on the badge — `finish`'s
        // order exactly. A card whose badge is still owed carries a marker nothing
        // reads, which is inert; a card whose marker is still owed is ownerless, which
        // is not.
        if owed.park_marker {
            match self
                .board
                .post_comment(&owed.card.id, &park_text(&self.service))
            {
                Ok(_) => {
                    owed.park_marker = false;
                    self.prune_park_priors(&owed.card.id, &mut owed.park_priors, diag);
                }
                Err(e) => diag.err(&e),
            }
        }
        let owed_before_release = owed.park || !owed.actions.is_empty() || owed.park_marker;
        if !owed_before_release && owed.release {
            match self.board.delete_comment(&owed.card.id, claim_id) {
                Ok(()) => {
                    diag.narrate(&released_line(&owed.card));
                    owed.release = false;
                }
                Err(e) => diag.err(&e),
            }
        }
        if !owed_before_release && !owed.release {
            return Some(true);
        }
        if owed.tries >= PENDING_FINISH_TRIES {
            diag.diagnose(&format!(
                "afkd: giving up on the terminal lifecycle for card \"{}\" after \
                 {PENDING_FINISH_TRIES} tries; returning it to \"{}\"",
                owed.card.title, self.pick_from
            ));
            return None;
        }
        self.remember_pending(owed);
        Some(false)
    }

    /// Delete the prior [`PARK_MARKER`] comments a just-posted marker supersedes,
    /// leaving in `priors` exactly the ids the board still carries.
    ///
    /// Best-effort, like the watermark's own prune: a delete that fails leaves an
    /// extra stale marker, which is harmless because [`park_owner`] reads the newest
    /// and the fresh one always is. Keeping the id is what lets a reap try again —
    /// and *dropping* a deleted one is what keeps it from being deleted twice, which
    /// the real route answers 404 to and which would then redden the service over
    /// routine bookkeeping.
    fn prune_park_priors(&self, card_id: &str, priors: &mut Vec<String>, diag: &Diagnostics) {
        priors.retain(|id| match self.board.delete_comment(card_id, id) {
            Ok(()) => false,
            Err(e) => {
                diag.err(&e);
                true
            }
        });
    }

    /// Carry out one (already-flattened) lifecycle action against a card, and on
    /// success narrate it into the service log. Each fallible board call is
    /// `?`-propagated *before* the narration, so a failing action returns `Err`
    /// and emits no success line — the error path stays the caller's `diag.err`.
    ///
    /// `facts` are the finishing run's [`RunFacts`], read by a `comment`'s `@{run:…}`
    /// interpolation (ADR-0064); `on_claim`'s dispatch passes [`RunFacts::none`].
    fn do_action(
        &self,
        action: &LifecycleAction,
        card: &Card,
        facts: &RunFacts,
        diag: &Diagnostics,
    ) -> Result<(), BoardError> {
        match action {
            LifecycleAction::MarkComplete => self.board.complete_card(&card.id)?,
            LifecycleAction::Archive => self.board.archive_card(&card.id)?,
            LifecycleAction::MoveTo { list, position } => {
                let list_id = self.board.resolve_list(&self.board_id, list)?;
                self.board.move_card(&card.id, &list_id, *position)?;
            }
            LifecycleAction::AddLabel { name } => {
                self.board.add_label(&self.board_id, &card.id, name)?;
            }
            LifecycleAction::RemoveLabel { name } => {
                self.board.remove_label(&self.board_id, &card.id, name)?;
            }
            LifecycleAction::AddMember(member) => {
                self.board.add_member(&self.board_id, &card.id, member)?;
            }
            LifecycleAction::RemoveMember(member) => {
                self.board.remove_member(&self.board_id, &card.id, member)?;
            }
            LifecycleAction::Comment(text) => {
                // A comment beside afkd's own `[afkd-ran]` watermark, with `@{run:…}`
                // interpolated against the run's facts (ADR-0064); the settings parser
                // proved every reference legal for this moment. The created comment is
                // discarded (nothing downstream reads it).
                self.board
                    .post_comment(&card.id, &run_ref::substitute(text, facts))?;
            }
        }
        diag.narrate(&action_line(action, card));
        Ok(())
    }
}

impl ForgeUnits for TrelloCardUnits {
    /// The board seam plus this trigger's [`TriggerIdentity`]: who it is on the board
    /// and in the config is per-construction, not per-config, so it rides in beside
    /// the client.
    type Client = (Box<dyn BoardClient>, TriggerIdentity);
    type Config = BoardConfig;
    /// Trello resolves **no** drive-scoped identity: afkd's own member id comes free
    /// as the author of the claim it just posted, and each gate's identities are
    /// resolved inside the poll only when that gate is set. A drive-start resolve
    /// would add a `/members/me` round-trip to the default path.
    type Identity = ();
    type Unit = Unit;
    type Error = BoardError;

    /// The kind label this trigger stamps into a run name (ADR-0050 §5).
    const RUN_KIND: &'static str = "card";
    const VENDOR: &'static str = "trello";

    fn new((board, id): Self::Client, cfg: &BoardConfig) -> Self {
        Self {
            board: Arc::from(board),
            board_id: cfg.board_id.clone(),
            pick_from: cfg.pick_from.clone(),
            require_member: cfg.require_member.clone(),
            require_label: cfg.require_label.clone(),
            without_label: cfg.without_label.clone(),
            discuss_with: cfg.discuss_with.clone(),
            min_age: cfg.min_age,
            settle: CLAIM_SETTLE,
            claim_lifetime: CLAIM_LIFETIME,
            on_claim: cfg.on_claim.clone(),
            on_done: cfg.on_done.clone(),
            on_fail: cfg.on_fail.clone(),
            on_park: cfg.on_park.clone(),
            owner: id.owner,
            service: id.service,
            roster: id.roster,
            park_cursor: Mutex::new(0),
            pending: Mutex::new(Vec::new()),
        }
    }

    fn spine(cfg: &BoardConfig) -> SpineSettings {
        SpineSettings {
            poll_interval: cfg.poll_interval,
            max_attempts: cfg.max_attempts,
            creds_env: BTreeMap::from([
                (ENV_API_KEY.to_string(), cfg.api_key.clone()),
                (ENV_TOKEN.to_string(), cfg.token.clone()),
                (ENV_BOARD_ID.to_string(), cfg.board_id.clone()),
            ]),
            watch_interval: cfg.follow_comments,
        }
    }

    /// Nothing to resolve: see [`Identity`](Self::Identity).
    fn resolve_me(&self) -> Result<(), BoardError> {
        Ok(())
    }

    /// Claim the next source card via the comment lock: post a claim, settle,
    /// re-read, and win only as the single earliest still-live claim.
    ///
    /// Which card is "next" depends on the intake gate. Unset, it is the head of
    /// the source list, and nothing is resolved. Set, the configured member is
    /// resolved once (not once per card) and the *first eligible* card is taken —
    /// scanning rather than testing only the head, so one ineligible card at the
    /// top of the list cannot block every card under it. The gate runs strictly
    /// before the claim comment is posted, so a skipped card is never commented on.
    ///
    /// `min_age` joins that scan as the one gate about *time* rather than card
    /// content: a card younger than it is skipped (not blocking the older cards
    /// under it) until a later poll finds it old enough. It never delays the
    /// `discuss_with` tail — an old card fires on a two-second-old reply.
    ///
    /// Two gates are about *ownership* rather than card content. A card carrying a
    /// still-live `[afkd-claim]` ([`has_live_claim`]) is someone's work in flight, so
    /// it is stepped over before anything is written to it. Without it a service that
    /// never moves a card — grooming declares no `on_claim` — leaves the busy card at
    /// the head of `pick_from` for its whole run, and a second pool copy re-picks it
    /// every beat, losing the race and never reaching the card beneath.
    ///
    /// And a card carrying the [`AWAITING_LABEL`] badge is parked, so it belongs to
    /// the service that parked it ([`parked_elsewhere`](Self::parked_elsewhere)) —
    /// here as well as in the sweep. The badge is a lock, so dragging a badged card
    /// into another service's `pick_from` does **not** hand it over: only the asking
    /// service takes the badge off, or a human does it by hand. Gated on the badge,
    /// which rides every list record for free, so an ordinary unbadged card asks the
    /// board nothing it did not ask before.
    ///
    /// A race lost despite that gate (the list was read before the rival posted) does
    /// **not** end the poll: the scan resumes at the next candidate, exactly as the
    /// three forge vendors' loops do. Only an abandon — a stop before the commit
    /// point — claims nothing and posts to no further candidate.
    fn try_claim_next(
        &self,
        _me: &(),
        diag: &Diagnostics,
        clock: &dyn Clock,
        stop: &StopToken,
    ) -> Result<Option<Unit>, ClaimFault<BoardError>> {
        // Parked work first: a card whose question a human has answered is more due
        // than anything queued behind it, and it is claimed from wherever it sits
        // rather than from `pick_from`. Nothing badged (the normal case) falls
        // straight through, one board read the poorer.
        match self.scan_parked(diag, clock, stop)? {
            ParkScan::Claimed(unit) => return Ok(Some(*unit)),
            ParkScan::Abandoned => return Ok(None),
            ParkScan::Nothing => {}
        }
        let list_id = self.board.resolve_list(&self.board_id, &self.pick_from)?;
        let cards = self.board.list_cards(&list_id)?;
        // Resolve each gate's identities once per poll (never per card), exactly as
        // `require_member` did: an unset gate resolves nothing and reads no comments,
        // keeping the default path byte-for-byte unchanged.
        let required_member = match &self.require_member {
            None => None,
            Some(who) => Some(self.board.resolve_member(&self.board_id, who)?),
        };
        let discuss = self.resolve_discuss_gate()?;
        // Selection is a compound filter: the first card that passes every gate and
        // then wins its claim race. Because grooming does no list moves, gating only
        // the head card would let one quiet — or one busy — card starve every card
        // under it, so the gates scan rather than test the head, and a lost race
        // scans on rather than ending the beat.
        for card in cards {
            if let Some(member_id) = &required_member {
                if !card.members.contains(member_id) {
                    continue;
                }
            }
            // The negative label gate reads `card.labels` directly (no board resolve),
            // like `require_label`. Deny first: a card carrying any excluded label is
            // skipped regardless of the other gates — so deny wins over `require_label`
            // falls out of the shared continue-on-miss, with no explicit precedence branch.
            if self.without_label.iter().any(|l| card.labels.contains(l)) {
                continue;
            }
            // The label gate is matched by name against the card's labels directly —
            // no board resolve (labels are already carried by name), so it adds no
            // board traffic. Composes with the member gate by the same continue-on-miss.
            if let Some(label) = &self.require_label {
                if !card.labels.contains(label) {
                    continue;
                }
            }
            // Is this card parked? Read off the same free `card.labels`, and the gate
            // on everything the ownership rule below costs — so an unbadged card, the
            // normal case, pays for none of it.
            let badged = card.labels.iter().any(|l| l == AWAITING_LABEL);
            // The only gate that reads a clock: a card younger than `min_age` is not
            // yet settled, so it is skipped this poll. Card age only — a comment
            // arriving on an old card does not reset it. The board usually dates the
            // card for free (`Card::created_at`); when it did not, ask it outright,
            // which costs a request for that card alone and only while this gate is
            // on. Placed above the `discuss_with` arm because that one costs a
            // `card_comments` round-trip per card, so a card held back by age here
            // never pays for one.
            if !self.min_age.is_zero() {
                let created_at = match card.created_at {
                    Some(t) => t,
                    None => self.board.card_created_at(&card.id)?,
                };
                if age_of(created_at) < self.min_age {
                    continue;
                }
            }
            // The comments the remaining gates read. Free when the board nested them
            // — `list_cards` asks for them unconditionally — and otherwise fetched
            // only for a gate that needs the whole thread: `discuss_with`, and the
            // ownership rule on a *badged* card, whose owner marker lives in the
            // thread. A non-nesting board on the default path therefore keeps today's
            // traffic exactly, and simply falls through to the claim race as it did.
            //
            // `?`-propagated like the `discuss_with` fetch it joins: a badged card
            // whose thread cannot be read must not fall through *unowned*, which is
            // the rule failing open under exactly the conditions it exists for.
            let fetched;
            let comments: Option<&[Comment]> = match (&card.comments, discuss.is_some() || badged) {
                (Some(nested), _) => Some(nested.as_slice()),
                (None, true) => {
                    fetched = self.board.card_comments(&card.id)?;
                    Some(&fetched)
                }
                (None, false) => None,
            };
            // Someone holds this card's lease: step over it. The claim race would only
            // tell us the same thing, one round trip and one posted-then-removed
            // comment later — and because the scan takes the first card that passes,
            // that lost round used to cost this beat every card underneath as well.
            if comments.is_some_and(|cs| has_live_claim(cs, self.claim_lifetime)) {
                continue;
            }
            // This card is parked, and it is somebody else's: leave the badge on it.
            // The service that parked it is the only one that takes it off, wherever
            // the card sits — a drag into this list is not a handoff. Silent, exactly
            // as the sweep's own skip is: the card is stepped over on every beat until
            // its owner gets to it, and a line apiece would flood the scrollback.
            if badged && comments.is_some_and(|cs| self.parked_elsewhere(cs)) {
                continue;
            }
            if let (Some(gate), Some(cs)) = (&discuss, comments) {
                if !discuss_tail_passes(cs, gate) {
                    continue;
                }
            }
            // A parked card whose parker this config no longer runs falls free here
            // too, so the takeover narrates here too — the sweep's line, from the
            // sweep's formatter, immediately before the claim it reports.
            if badged {
                if let Some(line) = comments.and_then(|cs| self.orphan_takeover(&card, cs)) {
                    diag.narrate(&line);
                }
            }
            match self.attempt_claim(card, diag, clock, stop)? {
                ClaimRound::Won(unit) => return Ok(Some(*unit)),
                // Someone else won this card; try the next candidate rather than burn
                // the whole beat on one lost round trip.
                ClaimRound::Lost => continue,
                // A stop landed before the claim committed: claim nothing, and post to
                // no further candidate (the commit-point contract in the module doc).
                ClaimRound::Abandoned => return Ok(None),
            }
        }
        Ok(None)
    }

    /// Finish, or reverse, a claim the poll loop arrives at holding (ADR-0059).
    ///
    /// **The lifecycle is still owed.** A key this process abandoned because its
    /// terminal moment never reached the board is replayed here, on the next beat and
    /// ahead of any new claim: an owed park badge, then the outstanding actions, then
    /// the lease release. Full success drops the entry and clears the journal;
    /// anything left is kept for the next beat, up to [`PENDING_FINISH_TRIES`] —
    /// after which the card takes the reversal below, where a human will see it.
    ///
    /// **Otherwise it is a crash victim** — a previous process's, or a unit whose run
    /// panicked before `finish` ran, so nothing was ever recorded as owed. Prune the
    /// stale `[afkd-claim]` comment — while it is still within [`CLAIM_LIFETIME`] it
    /// out-orders the next process's claim and blocks re-claim — and move the card
    /// back to `pick_from`, the list the trigger polls, since a config's `on_claim`
    /// typically moved it into a list the trigger never polls. It lands at the
    /// **bottom**, so a repeatedly-crashing card cannot starve the queue head.
    ///
    /// The whole-key override rather than the halves seam: a trello journal key is
    /// `<card_id>#<claim_comment_id>`, two opaque ObjectIds, so the spine's default
    /// `<location>#<number>` split would drop every entry unparsed.
    ///
    /// The reversal itself is best-effort per the ADR-0059 contract: a board failure is
    /// logged and the entry still cleared (`Some(true)`), matching the forge's
    /// `release_claim` — avoiding a reap-retry loop on a persistently-failing board at
    /// the cost of that card's automatic recovery. The owed-lifecycle arm is the one
    /// place a retry loop *is* wanted, and `PENDING_FINISH_TRIES` is what bounds it.
    fn release_stale(&self, key: &str, _me: &(), diag: &Diagnostics) -> Option<bool> {
        let (card_id, claim_id) = split_card_key(key)?;
        if let Some(owed) = self.take_pending(key) {
            // `None` is "out of tries": fall through to the reversal below, which puts
            // the card back where the trigger polls so a human sees it.
            if let Some(verdict) = self.retry_pending(owed, claim_id, diag) {
                return Some(verdict);
            }
        }
        if let Err(e) = self.board.delete_comment(card_id, claim_id) {
            diag.err(&e);
        }
        match self.board.resolve_list(&self.board_id, &self.pick_from) {
            Ok(list_id) => {
                if let Err(e) = self
                    .board
                    .move_card(card_id, &list_id, ListPosition::Bottom)
                {
                    diag.err(&e);
                }
            }
            Err(e) => diag.err(&e),
        }
        Some(true)
    }

    /// Never called: [`release_stale`](Self::release_stale) is overridden, because a
    /// trello journal key has no `<location>#<number>` halves to hand here.
    fn release_stale_claim(&self, _location: &str, _number: u64, _me: &()) -> bool {
        false
    }

    /// Keep this card's claim comment alive for as long as the fire holds it, so a
    /// run outliving [`CLAIM_LIFETIME`] is not double-claimed by a sibling instance.
    /// Inline rather than a helper, as the lease release beside it already is.
    /// Best-effort: a failed edit is diagnosed, the fire is untouched, and the next
    /// renewal is a few minutes away.
    fn renew_claim(&self, unit: &Unit, renewal: u64, diag: &Diagnostics) {
        if let Err(e) = self.board.edit_comment(
            &unit.card.id,
            &unit.claim_id,
            &claim_renewal_text(&self.owner, renewal),
        ) {
            diag.err(&e);
        }
    }

    fn unit_key(&self, unit: &Unit) -> String {
        card_key(&unit.card.id, &unit.claim_id)
    }

    /// The card's human-legible short link (ADR-0067, decision 6): stable across
    /// every fire of this card, distinct across cards. Deliberately **not** the
    /// [`unit_key`](Self::unit_key), which carries the per-claim comment id and so
    /// changes on every claim.
    fn unit_thread(&self, unit: &Unit) -> String {
        unit.card.short_link.clone()
    }

    /// The card's short link — the id in its `trello.com/c/<…>` URL, not the
    /// internal one — slugified for a filesystem-safe path component.
    fn unit_id(&self, unit: &Unit) -> String {
        sanitize(&unit.card.short_link)
    }

    fn unit_env(&self, unit: &Unit) -> BTreeMap<String, String> {
        BTreeMap::from([(ENV_CARD_ID.to_string(), unit.card.id.clone())])
    }

    /// The brief alone: the card id travels via [`ENV_CARD_ID`], so no `card/id`
    /// file is written.
    fn scratch_layout(&self, unit: &Unit) -> Vec<(PathBuf, String)> {
        vec![(
            PathBuf::from(TASK_FILE),
            brief_text(&unit.card, &unit.comments, &unit.self_author),
        )]
    }

    /// The clarification gate's read: a [`PARK_FILE`] marker under the attempt's
    /// scratch root means the agent asked for human input (`skills/trello/ask.py`
    /// wrote it after its comment landed, and the workflow gate then `fail`ed to stop
    /// the run), so that attempt **parks** the card rather than failing it.
    ///
    /// The marker is read **before** the signal, and is authoritative: an ask that
    /// ends in `fail`, in `break`, or cleanly parks alike, because what the run asked
    /// for is not a property of how the workflow chose to stop. `scratch` is the
    /// attempt's own run dir — the one exported as `AFKD_SCRATCH_DIR` — so agent,
    /// gate and trigger name one file, and no marker can speak for another attempt.
    fn classify(&self, _unit: &Unit, scratch: &Path, facts: &RunFacts) -> UnitOutcome {
        if scratch.join(PARK_FILE).is_file() {
            return UnitOutcome::Park;
        }
        UnitOutcome::from_facts(facts)
    }

    /// A faulting attempt leaves a marked comment on the card, so the budget spent
    /// on it is legible from the board itself.
    fn attempt_failed(&self, unit: &Unit, n: u32, max: u32, facts: &RunFacts, diag: &Diagnostics) {
        let Signal::Fault(reason) = &facts.outcome else {
            return;
        };
        if let Err(e) = self
            .board
            .post_comment(&unit.card.id, &attempt_text(n, max, reason))
        {
            diag.err(&e);
        }
    }

    /// Open the mid-run watch over this claimed card (`crate::watch_card`).
    /// The spine calls this only when `follow_comments` is set, so there is no
    /// gate here: a vendor answers whether it *can* watch, never whether it should.
    fn watch_unit(
        &self,
        unit: &Unit,
        scratch: &Path,
        memory: ClaimMemory,
    ) -> Option<Box<dyn afkd_forge::watch::UnitWatcher>> {
        Some(Box::new(crate::watch_card::watcher(
            Arc::clone(&self.board),
            unit.card.id.clone(),
            unit.comments.iter().map(|c| c.id.clone()).collect(),
            WatchSpec {
                me: unit.self_author.clone(),
                scratch,
                memory,
                noun: "this card",
            },
        )))
    }

    /// The terminal lifecycle: the moment's actions, then either the durable
    /// `[afkd-ran]` watermark (the default path) or the last-speaker backstop (the
    /// `discuss_with` grooming path), and the lease release last of all.
    ///
    /// Three moments, not two: [`classify`](Self::classify) can hand back a
    /// [`Park`](UnitOutcome::Park), whose arm adds the [`AWAITING_LABEL`] badge
    /// itself before any configured `on_park` extras run. The watermark is posted on
    /// that arm exactly as on a clean run — it is the boundary the human's reply is
    /// measured against, and so the thing that lets the parked scan re-arm the card.
    /// That arm also posts the [`PARK_MARKER`] naming this service, which is what
    /// decides *who* may re-arm it; it goes up after the branch below and **before**
    /// the release, so the card is never badged, unclaimed and ownerless at once.
    fn finish(
        &self,
        unit: &Unit,
        _me: &(),
        outcome: UnitOutcome,
        facts: &RunFacts,
        diag: &Diagnostics,
    ) -> bool {
        // Terminal lifecycle: run the moment's actions; release the lease only
        // if they all succeeded. A card whose terminal state has not landed keeps its
        // claim comment, so no second worker takes it while the lifecycle is owed.
        let actions = match outcome {
            UnitOutcome::Clean => &self.on_done,
            UnitOutcome::Park => &self.on_park,
            UnitOutcome::Failed => &self.on_fail,
        };
        // The badge, before any user extras and owned by the trigger itself — as
        // gitea's `park_issue` is — so the gate holds with an empty `on_park`. It is
        // also the *finding* half: with no badge on the board the card is parked
        // nowhere anything looks, so it joins the delivery verdict below rather than
        // being best-effort like the watermark.
        let mut park_owed = matches!(outcome, UnitOutcome::Park);
        if park_owed {
            match self
                .board
                .add_label(&self.board_id, &unit.card.id, AWAITING_LABEL)
            {
                Ok(()) => {
                    diag.narrate(&parked_line(&unit.card));
                    park_owed = false;
                }
                Err(e) => diag.err(&e),
            }
        }
        // An owed badge stops the moment where a failed action would: the extras are
        // the badge's supplement, so running them over a card that is not parked would
        // announce a state the board does not hold.
        let done = if park_owed {
            0
        } else {
            self.apply_actions(actions, &unit.card, facts, diag)
        };
        match &self.discuss_with {
            // Default path: post the durable high-water mark (clean or exhausted).
            // It draws the line the next run's feedback delta is measured from.
            // Crucially it carries `delivered_upto` — the boundary fixed at the claim
            // read — not its own post time, so comments added *during this run* (after
            // the read, before now) sit strictly after the line and are delivered next
            // run. Best-effort — a post failure is logged and swallowed; the next run
            // then re-delivers the same comments, which is safe.
            //
            // Post new, then prune priors: at most one `[afkd-ran]` survives on a card,
            // always the newest. The priors come from `unit.comments` (the claim-read
            // snapshot) — since `[afkd-ran]` is posted only here, under the claim lock,
            // every pre-existing marker is in that set and the just-posted one is not,
            // so we never delete our own fresh marker. Pruning is gated on the post
            // succeeding (never zero markers at any instant) and is itself best-effort:
            // a failed delete leaves an extra stale marker, which is harmless because
            // `watermark_of` maxes over whatever markers remain and the newest always
            // carries the highest boundary.
            None => {
                match self
                    .board
                    .post_comment(&unit.card.id, &ran_text(&self.owner, unit.delivered_upto))
                {
                    Ok(_) => {
                        for prior in unit.comments.iter().filter(|c| is_ran(&c.text)) {
                            if let Err(e) = self.board.delete_comment(&unit.card.id, &prior.id) {
                                diag.err(&e);
                            }
                        }
                    }
                    Err(e) => diag.err(&e),
                }
            }
            // Grooming path: no `[afkd-ran]` watermark — afkd's own last comment IS
            // the tail boundary. The backstop instead guarantees afkd is the last
            // speaker, so a silent turn cannot leave an allowed comment unanswered and
            // re-fire every poll.
            Some(_) => self.post_backstop_if_silent(unit, outcome, facts, diag),
        }
        // The park owner marker: AFTER the watermark/backstop branch above, and BEFORE
        // the release below. Both halves of that sandwich are load-bearing.
        //
        // After the branch, because `post_backstop_if_silent` decides "did afkd speak
        // this turn?" by diffing new comment ids against the claim-read snapshot on
        // `c.author == unit.self_author` alone, with no marker exemption — on purpose,
        // since an `[afkd-attempt]` marker counting as speech is what stops a faulted
        // grooming turn re-firing forever. A park marker posted before it would
        // therefore suppress the backstop and break the discuss path's last-speaker
        // guarantee.
        //
        // Before the release, because the marker is what says *whose* card this is: a
        // badged card naming no owner is anyone's (the orphan branch in
        // `parked_elsewhere`). So the marker joins the delivery verdict as the badge
        // does. A run whose marker did not land keeps its claim comment, and a live
        // claim is something every sweep and every list scan already steps over — the
        // card is protected for the whole retry with no new lock, and `retry_pending`
        // posts the marker in this same order.
        //
        // Posted whether or not the badge landed: a card whose badge is still owed
        // carries a marker nothing reads, which is inert, while the converse is not.
        //
        // Post new, then prune priors out of the claim-read snapshot — the watermark's
        // own pattern, and for the same reasons: the just-posted marker is not in that
        // set, so we never delete our own, and the prune is gated on the post so the
        // card is never markerless at any instant. The prune itself stays best-effort,
        // and what it could not delete rides the pending entry to the next beat.
        let mut marker_owed = matches!(outcome, UnitOutcome::Park);
        let mut park_priors: Vec<String> = if marker_owed {
            unit.comments
                .iter()
                .filter(|c| is_park(&c.text))
                .map(|c| c.id.clone())
                .collect()
        } else {
            Vec::new()
        };
        if marker_owed {
            match self
                .board
                .post_comment(&unit.card.id, &park_text(&self.service))
            {
                Ok(_) => {
                    marker_owed = false;
                    self.prune_park_priors(&unit.card.id, &mut park_priors, diag);
                }
                Err(e) => diag.err(&e),
            }
        }
        let mut release_owed = true;
        if !park_owed && done == actions.len() && !marker_owed {
            // Release the lease; narrate it only when the delete actually
            // succeeds (mirroring the success-only contract of the action lines).
            match self.board.delete_comment(&unit.card.id, &unit.claim_id) {
                Ok(()) => {
                    diag.narrate(&released_line(&unit.card));
                    release_owed = false;
                }
                Err(e) => diag.err(&e),
            }
        }
        // Anything short of "every action landed, the owner marker is up AND the claim
        // comment is gone" is an undelivered terminal state: remember the remainder so
        // the next beat's reap finishes it, and tell the spine to hold the journal
        // entry (ADR-0059). The claim comment is still on the card in every such arm,
        // so the lease is owed too — and an owed badge or marker is one of them, since
        // the release above is gated on both.
        let delivered = !release_owed;
        if !delivered {
            self.remember_pending(PendingFinish {
                key: card_key(&unit.card.id, &unit.claim_id),
                card: unit.card.clone(),
                actions: actions[done..].to_vec(),
                facts: facts.clone(),
                park: park_owed,
                park_marker: marker_owed,
                park_priors,
                release: true,
                tries: 0,
            });
        }
        // The watermark and the backstop remain best-effort wind-down steps, so neither
        // enters the verdict: a re-delivered comment is safe, and a missing backstop
        // costs one extra grooming turn. The marker is not one of them — an ownerless
        // badged card is a card any service can take.
        delivered
    }
}

/// Reduce a card id to a slug safe for a scratch dir / run token name.
fn sanitize(id: &str) -> String {
    let slug: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    if slug.is_empty() {
        "card".to_string()
    } else {
        slug
    }
}

// --- Pure helpers (no seam): claim/marker logic, task text, action flattening.

/// The claim-journal key for a card's in-flight claim (ADR-0059): the card id
/// (the move-back subject at reap) and the claim comment id (the prune target),
/// joined by `#`. Both are Trello ObjectIds (`[0-9a-f]{24}`), so `#` is an
/// unambiguous separator and the Trello-local mirror of the forge's `unit_key`.
fn card_key(card_id: &str, claim_id: &str) -> String {
    format!("{card_id}#{claim_id}")
}

/// Split a [`card_key`] back into its `(card_id, claim_id)`. `None` if the key
/// carries no `#`. Splits on the *first* `#` (a card id has none), so a claim id
/// carrying a stray `#` would stay whole — safe for the hex ObjectIds in play.
/// The Trello analogue of `split_unit_key`, which instead parses a trailing `u64`.
fn split_card_key(key: &str) -> Option<(&str, &str)> {
    key.split_once('#')
}

/// Map a card's comments into the vendor-blind view the shared claim decision
/// reads ([`won_claim`]): the comment id ties are broken on, both of the comment's
/// times, and the text the marker predicate reads. The two have one reader each —
/// the **post** time orders (an edit must not reshuffle who spoke first) and the
/// **last edit** judges liveness (a claim its holder is still renewing is live
/// however old it is). The claim analogue of the `FeedbackItem` mapping the forge
/// vendors do — the whole list is handed over, unfiltered, because the marker
/// predicate lives inside the decision.
fn claim_markers(comments: &[Comment]) -> Vec<ClaimMarker<String>> {
    comments
        .iter()
        .map(|c| ClaimMarker {
            id: c.id.clone(),
            posted_at: c.posted_at,
            renewed_at: c.renewed_at,
            text: c.text.clone(),
        })
        .collect()
}

/// The text of a failed-attempt marker comment (`n/max: reason`).
fn attempt_text(n: u32, max: u32, reason: &str) -> String {
    format!("{ATTEMPT_MARKER} {n}/{max}: {reason}")
}

/// The tag every trigger success line wears, naming the vendor family. Visually
/// distinct from child output (which carries the per-service `[name]` prefix) and
/// from `diagnose`'s `afkd:`-framed error lines.
const ACTION_TAG: &str = "[trello]";

/// The human-readable success line for a completed lifecycle `action` on `card`.
/// Names the card's title (never its id) and, for a move, the *configured* list
/// name and the effective placement — the names that mean something to a person
/// reading the log.
fn action_line(action: &LifecycleAction, card: &Card) -> String {
    let title = &card.title;
    match action {
        LifecycleAction::MarkComplete => format!("{ACTION_TAG} marking card \"{title}\" complete"),
        LifecycleAction::Archive => format!("{ACTION_TAG} archiving card \"{title}\""),
        LifecycleAction::MoveTo { list, position } => {
            let pos = position_word(*position);
            format!("{ACTION_TAG} moving card \"{title}\" to list \"{list}\" (at {pos})")
        }
        LifecycleAction::AddLabel { name } => {
            format!("{ACTION_TAG} adding label \"{name}\" to card \"{title}\"")
        }
        LifecycleAction::RemoveLabel { name } => {
            format!("{ACTION_TAG} removing label \"{name}\" from card \"{title}\"")
        }
        LifecycleAction::AddMember(member) => {
            let who = member_word(member);
            format!("{ACTION_TAG} adding member \"{who}\" to card \"{title}\"")
        }
        LifecycleAction::RemoveMember(member) => {
            let who = member_word(member);
            format!("{ACTION_TAG} removing member \"{who}\" from card \"{title}\"")
        }
        LifecycleAction::Comment(_) => {
            // Name the card, never the comment body: bodies can be long/multi-line,
            // so echoing arbitrary text into the log would be noise.
            format!("{ACTION_TAG} commenting on card \"{title}\"")
        }
    }
}

/// The placement word logged for a move's [`ListPosition`].
fn position_word(position: ListPosition) -> &'static str {
    match position {
        ListPosition::Top => "top",
        ListPosition::Bottom => "bottom",
    }
}

/// The member word logged for an add-member's [`MemberRef`]: the **configured**
/// operand, never the board id or username it resolves to — the same doctrine
/// [`action_line`] follows for a move's list name.
fn member_word(member: &MemberRef) -> &str {
    match member {
        MemberRef::SelfMember => "self",
        MemberRef::Username(username) => username,
    }
}

/// The success line for a won claim, naming the card's title.
fn claimed_line(card: &Card) -> String {
    format!("{ACTION_TAG} claimed card \"{}\"", card.title)
}

/// The success line for a released lease, naming the card's title.
fn released_line(card: &Card) -> String {
    format!("{ACTION_TAG} released claim on card \"{}\"", card.title)
}

/// The handover line for a parked card whose owner marker names a service this
/// config no longer runs — renamed, deleted, or moved to another config. Narrated
/// once, on the beat the card is actually taken over, so the operator sees who let
/// go of it. [`Diagnostics::narrate`], not `diagnose`: a handover is not a fault and
/// must not redden the service's dashboard card.
fn orphan_line(card: &Card, gone: &str) -> String {
    format!(
        "{ACTION_TAG} resuming card \"{}\", parked by service \"{gone}\" which this config no longer runs",
        card.title
    )
}

/// The success line for a parked card, naming the card's title and the badge a
/// person will see on the board — the state that says "waiting on you".
fn parked_line(card: &Card) -> String {
    format!(
        "{ACTION_TAG} parked card \"{}\" awaiting a reply (label \"{AWAITING_LABEL}\")",
        card.title
    )
}

/// Build the task text: the title, or the title, a blank line, then the body.
fn task_text(card: &Card) -> String {
    if card.description.trim().is_empty() {
        card.title.clone()
    } else {
        format!("{}\n\n{}", card.title, card.description)
    }
}

/// Each checklist is a `### <name> (<done>/<total>)` header — `done`/`total`
/// computed locally from the parsed items — followed by one line per item: `- [x]
/// <text> · id: <id>` when complete, `- [ ]` when not. The `·` is U+00B7; the `·
/// id: <id>` is load-bearing (the handle the tick skill needs) and appears on
/// every item line. An empty checklist still emits its `(0/0)` header with no
/// item lines. Item text is rendered verbatim (checkItem names are short
/// single-line strings).
fn render_checklists(card: &Card) -> String {
    if card.checklists.is_empty() {
        return String::new();
    }
    let mut s = String::from("## Checklists");
    for list in &card.checklists {
        s.push_str(&render_checklist(list));
    }
    s
}

/// One checklist rendered as its blank-line-separated `### <name> (done/total)`
/// header and item lines (leading `\n\n` so checklists are separated).
fn render_checklist(list: &Checklist) -> String {
    let done = list.items.iter().filter(|i| i.complete).count();
    let total = list.items.len();
    let mut s = format!("\n\n### {} ({done}/{total})", list.name);
    for item in &list.items {
        let box_glyph = if item.complete { "[x]" } else { "[ ]" };
        s.push_str(&format!("\n- {box_glyph} {} · id: {}", item.name, item.id));
    }
    s
}

/// Text of the run-end watermark comment: the marker, `owner` (for
/// debuggability; only the prefix is matched), and the delivery boundary
/// `upto=<epoch-seconds>` the next run measures its delta from. The boundary is
/// the run's *delivered* line, not its post time, so it never advances past a
/// comment the run never delivered.
fn ran_text(owner: &str, upto: SystemTime) -> String {
    let secs = upto.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    format!("{RAN_MARKER} owner={owner} upto={secs}")
}

/// The backstop comment posted at the end of a silent `discuss_with` turn. It
/// carries no marker: afkd posts it, so it is author=self, which is what both the
/// tail boundary and the feedback/brief machinery key on ([`is_afkd`]) — it is
/// counted as afkd speaking and rendered as afkd's own reply rather than mistaken
/// for human feedback. A clean-but-silent turn states there was nothing to add;
/// an exhausted run states why it did not finish.
fn backstop_text(outcome: UnitOutcome, facts: &RunFacts) -> String {
    match outcome {
        UnitOutcome::Clean => "reviewed, nothing to add".to_string(),
        // A parked turn that said nothing still has to leave afkd last-speaker, or the
        // reply gate re-fires it every poll. Gitea's wording, so one park reads the
        // same whichever vendor posted it.
        UnitOutcome::Park => "awaiting a human reply".to_string(),
        UnitOutcome::Failed => {
            // The deciding attempt is the last failed one, so its fault reason is the
            // exhaustion reason. A `Failed` paired with a non-fault signal cannot arise
            // from `UnitOutcome::from_facts`; it states the outcome with no reason
            // rather than inventing one.
            let reason = match &facts.outcome {
                Signal::Fault(reason) => reason.as_str(),
                Signal::Proceed | Signal::Break => "",
            };
            format!("run did not complete: {reason}")
        }
    }
}

/// Whether a comment is the run-end watermark marker.
fn is_ran(text: &str) -> bool {
    text.trim_start().starts_with(RAN_MARKER)
}

/// Text of the park owner comment: the marker and the **configured service** that
/// parked the card. Not the claim owner ([`ran_text`]'s `owner=`), which is a
/// per-process pid string: it is shared by every service in one daemon and changes
/// on every restart, so it can name nobody.
fn park_text(service: &str) -> String {
    format!("{PARK_MARKER} service={service}")
}

/// Whether a comment is the park owner marker. The prefix test — the half that
/// drives the prune, the delete and [`is_control_marker`] — so a marker whose
/// `service=` is missing or garbled is still pruned, still deleted and still hidden
/// from the brief. That totality is what holds the invariant *a park marker exists
/// only while the card is parked*.
fn is_park(text: &str) -> bool {
    text.trim_start().starts_with(PARK_MARKER)
}

/// The service named on an `[afkd-park]` marker, if any. Service names are bare-word
/// tokens, so the value never contains whitespace. `None` for a non-marker, or a
/// marker carrying no `service=` — which reads to the sweep as *no owner*, the same
/// branch an unmarked card takes.
fn park_service(text: &str) -> Option<&str> {
    let t = text.trim_start();
    if !t.starts_with(PARK_MARKER) {
        return None;
    }
    t.split_whitespace()
        .find_map(|w| w.strip_prefix("service="))
        // `service=` with nothing after it names nobody, so it reads as *no owner*
        // rather than as a service called the empty string.
        .filter(|name| !name.is_empty())
}

/// The service named on the card's **newest** `[afkd-park]` marker, if any.
/// Newest, not first-seen: the prune that should leave exactly one marker is
/// best-effort, so a survivor from an earlier park must not out-rank the live one.
/// A tie on `posted_at` resolves arbitrarily — markers are minted one per park under
/// the claim lock, so two sharing a timestamp is not a board state afkd produces.
///
/// Decided on [`is_park`] — the prefix test — and only then read for `service=`, so
/// a newest marker whose value is garbled names *nobody* rather than deferring to an
/// older one. That is the same totality the prune and the delete already rely on.
fn park_owner(comments: &[Comment]) -> Option<&str> {
    comments
        .iter()
        .filter(|c| is_park(&c.text))
        .max_by_key(|c| c.posted_at)
        .and_then(|c| park_service(&c.text))
}

/// The delivery boundary stamped on an `[afkd-ran]` marker's text, if present.
/// `None` for a non-marker, or a marker whose `upto=` field is missing or
/// unparseable (a garbled or truncated marker).
fn ran_upto(text: &str) -> Option<SystemTime> {
    let t = text.trim_start();
    if !t.starts_with(RAN_MARKER) {
        return None;
    }
    t.split_whitespace()
        .find_map(|w| w.strip_prefix("upto="))
        .and_then(|s| s.parse::<u64>().ok())
        .map(|secs| UNIX_EPOCH + Duration::from_secs(secs))
}

/// The high-water mark set by prior `[afkd-ran]` markers: the newest delivery
/// boundary they carry. A marker whose `upto=` cannot be parsed contributes
/// nothing (ADR-0069): every marker afkd writes is minted by [`ran_text`], which
/// always stamps one, so a marker without it was written by no afkd — and a post
/// time is no delivery boundary. `None` when no marker carries a boundary: the
/// first run, or a card holding only a garbled one, which then falls through to
/// the newest-afkd-comment tier in [`feedback_comments`].
fn watermark_of(comments: &[Comment]) -> Option<SystemTime> {
    comments.iter().filter_map(|c| ran_upto(&c.text)).max()
}

/// The delivery boundary to stamp on this run's watermark: the latest comment
/// time the run has accounted for — the prior watermark or the newest delivered
/// comment, whichever is later. Anchored to `Comment.posted_at` (never the local
/// clock) and drawn from the claim-read set, so it never advances past a comment
/// that arrived after the read; such mid-run comments sit strictly after it and
/// are delivered by the next run instead of being silently swallowed.
fn delivered_upto(comments: &[Comment], feedback: &[Comment]) -> SystemTime {
    let prior = watermark_of(comments);
    let newest_delivered = feedback.iter().map(|c| c.posted_at).max();
    [prior, newest_delivered]
        .into_iter()
        .flatten()
        .max()
        .unwrap_or(UNIX_EPOCH)
}

/// Whether a comment is one of afkd's bookkeeping **control markers** (claim /
/// attempt / ran / park). These are dropped from the brief entirely — they are
/// bookkeeping, not conversation.
fn is_control_marker(text: &str) -> bool {
    let t = text.trim_start();
    is_claim(text) || t.starts_with(ATTEMPT_MARKER) || t.starts_with(RAN_MARKER) || is_park(text)
}

/// Whether a comment is afkd's own. Identity is the **member id**: afkd's own id
/// (`self_id`, taken from the claim it posted) against [`Comment::author`], so a
/// comment afkd posted any way at all — through the skill, hand-rolled around it,
/// or by the engine backstop — is recognized as its own and never handed back as
/// human feedback. The [`is_control_marker`] leg is the evidence path for a board
/// action carrying no `idMemberCreator` (`self_id` empty ⇒ the author is not
/// evidence, so only the marker is); a claim/attempt/ran/park comment is afkd's by
/// construction, since nothing else writes those.
fn is_afkd(c: &Comment, self_id: &str) -> bool {
    (!self_id.is_empty() && c.author == self_id) || is_control_marker(&c.text)
}

/// The human-feedback delta to deliver this run: comments posted strictly after
/// the run's boundary, with afkd's own comments dropped ([`is_afkd`] — so a reply
/// from round N never re-enters round N+1 as fresh feedback), returned
/// oldest-first so a multi-comment review thread reads chronologically in the
/// brief (the real board returns comment actions newest-first).
///
/// The boundary is two-tier. When a prior `[afkd-ran]` watermark exists it wins
/// (the dev path's during-run-straggler pin). When it does not — the
/// `discuss_with` grooming path posts no `[afkd-ran]`, and a groomed card
/// promoted to the dev list has none yet either — the boundary falls back to
/// afkd's newest **conversational** comment, so a groomed thread's settled Q&A
/// reads as earlier conversation and only what a human added after afkd's last
/// reply is new. Control markers are excluded from that fallback on purpose: the
/// claim/attempt/ran/park markers (including *this* run's own claim, already posted,
/// self-authored, and read back into `comments` by the time this is called) are
/// per-run bookkeeping and must not move the line — anchoring to them would mask
/// every real human comment. The park marker is the sharpest case: `finish` writes
/// it *after* the turn's last word, so counting it would bury the very reply the
/// parked sweep exists to notice. With neither a watermark nor an afkd reply, all
/// human comments are kept (true first sight).
///
/// Driven solely by `Comment.posted_at` and comment identity — no local clock.
fn feedback_comments(comments: &[Comment], self_id: &str) -> Vec<Comment> {
    let boundary = watermark_of(comments).or_else(|| {
        comments
            .iter()
            .filter(|c| is_afkd(c, self_id) && !is_control_marker(&c.text))
            .map(|c| c.posted_at)
            .max()
    });
    let mut kept: Vec<Comment> = comments
        .iter()
        .filter(|c| !is_afkd(c, self_id))
        .filter(|c| boundary.is_none_or(|b| c.posted_at > b))
        .cloned()
        .collect();
    kept.sort_by_key(|c| c.posted_at);
    kept
}

/// One comment rendered for the brief: `**<speaker>:** <body>`, where `body` is the
/// comment text with its surrounding whitespace trimmed (control markers are dropped
/// wholesale, so nothing reaching display carries one) and `speaker` is the literal
/// `afkd` for the agent's own reply ([`is_afkd`] — so afkd's own display name is
/// never mistaken for a human's), else the commenter's
/// [`author_name`](Comment::author_name) — so a thread with two people disagreeing
/// reads with its speakers named rather than as an undifferentiated stream. The name
/// is the display half resolved at parse time
/// (`client.rs::action_to_comment`); `Comment.author` stays the opaque
/// `idMemberCreator` the claim and `discuss_with` paths match on.
fn render_comment(c: &Comment, self_id: &str) -> String {
    let speaker = if is_afkd(c, self_id) {
        "afkd"
    } else {
        &c.author_name
    };
    format!("**{speaker}:** {}", c.text.trim())
}

/// The brief written to `task.md`: the standing brief (title/description), then
/// the **full comment thread** as context — prior conversation and the new,
/// actionable comments, each in its own clearly-headed section. Control markers
/// are dropped (bookkeeping, not conversation); the agent's own replies are shown
/// as prior conversation so a terse follow-up reads with its antecedents. The new
/// set is exactly `feedback_comments` (the post-watermark delta); everything else
/// shown falls under prior. Both sections are oldest-first so the back-and-forth
/// reads chronologically.
fn brief_text(card: &Card, comments: &[Comment], self_id: &str) -> String {
    let mut s = task_text(card);
    // The checklist section (if any) sits between the task text and the comment
    // thread. The empty-string return + guarded push keeps the no-checklist brief
    // byte-for-byte unchanged.
    let checklists = render_checklists(card);
    if !checklists.is_empty() {
        s.push_str("\n\n");
        s.push_str(&checklists);
    }
    let new = feedback_comments(comments, self_id);
    let new_ids: HashSet<&str> = new.iter().map(|c| c.id.as_str()).collect();
    let mut prior: Vec<&Comment> = comments
        .iter()
        .filter(|c| !is_control_marker(&c.text))
        .filter(|c| !new_ids.contains(c.id.as_str()))
        .collect();
    prior.sort_by_key(|c| c.posted_at);

    if !prior.is_empty() {
        s.push_str("\n\n## Earlier conversation\n");
        for c in &prior {
            s.push('\n');
            s.push_str(&render_comment(c, self_id));
            s.push('\n');
        }
    }
    if !new.is_empty() {
        s.push_str("\n\n## New comments\n");
        for c in &new {
            s.push('\n');
            s.push_str(&render_comment(c, self_id));
            s.push('\n');
        }
    }
    s
}

/// How old a card is right now, saturating at zero for a creation time in the
/// future (a board/host clock skew, never a negative age).
///
/// The one place this trigger reads a wall clock, and it reads
/// [`SystemTime::now`] directly: the engine's `Clock` is monotonic (`Instant`) and
/// `LogClock` yields civil time, so neither answers "what epoch second is it", and
/// a fourth clock seam for one comparison is not worth it. Host-vs-Trello clock
/// skew is real and unfixable from here; against a `min_age` measured in minutes it
/// is noise.
fn age_of(created_at: SystemTime) -> Duration {
    SystemTime::now()
        .duration_since(created_at)
        .unwrap_or_default()
}

/// Whether `comments` carry a still-live `[afkd-claim]` — someone's lease on this
/// card, so the scan must step over it rather than offer it a second worker.
///
/// [`won_claim`] measures a rival's age against *our own* claim's post time, which
/// does not exist yet at scan time, so this reads the wall clock through
/// [`age_of`] instead — the same second-granular board times `min_age` already
/// accepts skew on, and the same inclusive `<= lifetime` boundary, so the
/// pre-filter and the race cannot disagree at the edge by more than the settle.
///
/// Liveness is the *only* bound, deliberately. A leftover claim of afkd's own is
/// not special-cased — the scan cannot tell it from a rival's lease, and must not,
/// since the process holding it may still be alive — so an orphan costs its card at
/// most [`CLAIM_LIFETIME`] past its last renewal, never forever.
///
/// The age is taken on the **renewal**, matching [`won_claim`] beneath it. On the
/// post time the outcome would still be *correct* — the race below loses properly
/// either way — but every poll would post and delete a marker on a card it should
/// have stepped over in silence.
fn has_live_claim(comments: &[Comment], lifetime: Duration) -> bool {
    comments
        .iter()
        .any(|c| is_claim(&c.text) && age_of(c.renewed_at) <= lifetime)
}

/// Whether a card's `comments` pass the `discuss_with` claim gate. The boundary is
/// afkd's own last comment (keyed on `Comment.author`, so a reply, the backstop or
/// an `[afkd-attempt]` marker all bound it, independent of marker text) — with
/// one exemption: a `[afkd-claim]` marker. It is the lease, not speech, and an
/// orphaned one (a run whose lease release never reached the board) would
/// otherwise become the boundary and silently stop the card being picked forever.
/// [`feedback_comments`] draws its own fallback boundary the same way and for the
/// same reason. Ownership was never this gate's job and still is not: it is
/// [`has_live_claim`], running strictly before this, that reads the marker *as* a
/// lease — so a live claim has already cost the card its turn by the time the tail
/// is looked at, and only a lease past its hour reaches here.
///
/// The `[afkd-park]` owner marker is exempt for the same reason: it is bookkeeping
/// naming which service parked the card, posted *after* the turn's last word, so
/// letting it become the boundary would bury the human reply it was written beside
/// and stop the card being picked up ever again.
///
/// Those two, and no others. A faulted grooming turn posts an `[afkd-attempt]`
/// marker and *no* backstop, so exempting that one too would re-fire the card on the
/// same unanswered comment every poll — the loop the backstop exists to prevent.
///
/// On first sight (afkd never commented) the card
/// fires unconditionally: assignment is the opt-in, so a freshly-assigned card
/// grooms on the next poll even with a description and no comments — and even if
/// the only comment is from a disallowed author. Once afkd has spoken, fire iff
/// a comment posted after that boundary is from an allowed, non-self author. The
/// whole tail is scanned, not just the newest comment, so a disallowed author
/// commenting after an allowed one cannot mask the still-unanswered allowed one.
fn discuss_tail_passes(comments: &[Comment], gate: &DiscussGate) -> bool {
    let spoke = |c: &&Comment| c.author == gate.self_id && !is_claim(&c.text) && !is_park(&c.text);
    let Some(boundary) = comments.iter().filter(spoke).map(|c| c.posted_at).max() else {
        // First sight: afkd has never commented, so the card is freshly assigned
        // and never groomed — fire regardless of the allow-list. A leftover claim
        // marker does not count as having spoken here either.
        return true;
    };
    comments.iter().any(|c| {
        c.posted_at > boundary
            && c.author != gate.self_id
            && (gate.anyone || gate.allowed.contains(&c.author))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::{Action, MockBoard, SELF_ID};
    use crate::settings::ListPosition;
    use afkd_config::DurationSpec;
    use afkd_engine::claimjournal::ClaimTracker;
    use afkd_engine::context::RunContext;
    use afkd_engine::log::{LogSink, LogStream};
    use afkd_engine::step::StepsRunner;
    use afkd_engine::testutil::{FakeClock, RecordingReporter, RecordingSink, ScriptRunner, Tick};
    use afkd_engine::trigger::Trigger;
    use afkd_forge::brief::framed;
    // The marker prefix itself is only named by the brief tests (it must never leak
    // into a brief); the production path reaches it through `is_claim`/`claim_text`.
    use afkd_forge::claim::CLAIM_MARKER;
    use afkd_forge::lock;
    use std::sync::{Arc, Mutex};
    use std::time::UNIX_EPOCH;
    use tempfile::TempDir;

    fn move_to(list: &str) -> LifecycleAction {
        LifecycleAction::MoveTo {
            list: list.to_string(),
            position: ListPosition::Top,
        }
    }

    fn move_to_at(list: &str, position: ListPosition) -> LifecycleAction {
        LifecycleAction::MoveTo {
            list: list.to_string(),
            position,
        }
    }

    fn add_label(name: &str) -> LifecycleAction {
        LifecycleAction::AddLabel {
            name: name.to_string(),
        }
    }

    fn remove_label(name: &str) -> LifecycleAction {
        LifecycleAction::RemoveLabel {
            name: name.to_string(),
        }
    }

    fn comment_action(text: &str) -> LifecycleAction {
        LifecycleAction::Comment(text.to_string())
    }

    fn add_member_named(username: &str) -> LifecycleAction {
        LifecycleAction::AddMember(MemberRef::Username(username.to_string()))
    }

    fn remove_member_named(username: &str) -> LifecycleAction {
        LifecycleAction::RemoveMember(MemberRef::Username(username.to_string()))
    }

    fn cfg(
        max_attempts: u32,
        on_claim: Vec<LifecycleAction>,
        on_done: Vec<LifecycleAction>,
        on_fail: Vec<LifecycleAction>,
    ) -> BoardConfig {
        BoardConfig {
            board_address: "https://trello.com/b/BID/x".into(),
            board_id: "BID".into(),
            base_url: crate::client::TRELLO_BASE.into(),
            api_key: "k".into(),
            token: "t".into(),
            pick_from: "Up for Grabs".into(),
            require_member: None,
            require_label: None,
            without_label: Vec::new(),
            discuss_with: None,
            min_age: Duration::ZERO,
            max_attempts,
            poll_interval: DurationSpec::Fixed(Duration::from_secs(10)),
            on_claim,
            on_done,
            on_fail,
            // The park moment's extras are optional and rare, so the shared helper
            // leaves them empty; the tests that want them set `.on_park` on the
            // returned config.
            on_park: Vec::new(),
            follow_comments: None,
        }
    }

    /// A trigger over a shared [`MockBoard`], with a settle of zero ticks unless
    /// the test scripts one via the clock. `diag` is the spine's own diagnostics
    /// destination, for the vendor-half seams a test drives directly (the trigger
    /// keeps its own copy, wired the same way).
    struct Harness {
        _tmp: TempDir,
        board: Arc<MockBoard>,
        diag: Diagnostics,
        trigger: UnitTrigger<TrelloCardUnits>,
    }
    impl Harness {
        /// The ordinary single-service harness: a fresh board, and an identity naming
        /// [`TEST_SERVICE`] on a roster holding only itself — a service that owns every
        /// card it parks, which is what every test outside the ownership ones assumes.
        fn new(cfg: BoardConfig, owner: &str) -> Self {
            Self::on_board(
                Arc::new(MockBoard::new()),
                cfg,
                owner,
                TEST_SERVICE,
                &[TEST_SERVICE],
            )
        }

        /// A trigger over an **existing** board, under a named service and roster: the
        /// shape the park-ownership tests need, where two services poll one board and
        /// only one of them owns the parked card.
        fn on_board(
            board: Arc<MockBoard>,
            cfg: BoardConfig,
            owner: &str,
            service: &str,
            roster: &[&str],
        ) -> Self {
            let tmp = TempDir::new().unwrap();
            let trigger = TrelloTrigger::new(
                Box::new(Arc::clone(&board)),
                &cfg,
                tmp.path().join("work"),
                tmp.path().join("scratch"),
                TriggerIdentity {
                    owner: owner.to_string(),
                    service: service.to_string(),
                    roster: roster.iter().map(|s| s.to_string()).collect(),
                },
            );
            Self {
                _tmp: tmp,
                board,
                diag: Diagnostics::new(),
                trigger,
            }
        }
    }

    /// The configured service every harness runs as unless a test names another. A
    /// fully-qualified name, since that is what `ServiceCtx` carries and what a real
    /// board's markers therefore hold.
    const TEST_SERVICE: &str = "afkd::develop";

    /// The other service on the board in the ownership tests: a real second service
    /// with its own `pick_from`, not a copy of the first.
    const OTHER_SERVICE: &str = "afkd::discuss";

    /// A test identity for the seams driven without a harness.
    fn identity(owner: &str) -> TriggerIdentity {
        TriggerIdentity {
            owner: owner.to_string(),
            service: TEST_SERVICE.to_string(),
            roster: vec![TEST_SERVICE.to_string()],
        }
    }

    // --- Pure helpers ---

    #[test]
    fn task_text_is_title_or_title_blank_line_body() {
        let titled = Card {
            id: "1".into(),
            short_link: "sl-1".into(),
            title: "Fix".into(),
            description: "  ".into(),
            checklists: Vec::new(),
            members: Vec::new(),
            labels: Vec::new(),
            created_at: Some(UNIX_EPOCH),
            comments: None,
        };
        assert_eq!(task_text(&titled), "Fix");
        let full = Card {
            id: "1".into(),
            short_link: "sl-1".into(),
            title: "Fix".into(),
            description: "do x".into(),
            checklists: Vec::new(),
            members: Vec::new(),
            labels: Vec::new(),
            created_at: Some(UNIX_EPOCH),
            comments: None,
        };
        assert_eq!(task_text(&full), "Fix\n\ndo x");
    }

    #[test]
    fn sanitize_folds_unsafe_chars_and_falls_back_on_empty() {
        // Alphanumerics, `_`, and `-` pass through; every other char folds to `-` so the
        // slug is a safe scratch-dir / run-token name. An id that reduces to nothing (an
        // empty id) falls back to the literal `"card"` so the name is never empty.
        assert_eq!(sanitize("Card_9-x"), "Card_9-x");
        assert_eq!(sanitize("a/b c!"), "a-b-c-");
        assert_eq!(sanitize(""), "card");
    }

    fn comment(id: &str, text: &str, secs: u64) -> Comment {
        Comment {
            id: id.into(),
            text: text.into(),
            // The two halves kept deliberately distinct: `author` is the member id
            // the claim/`discuss_with` paths key on, `author_name` the display name
            // the brief attributes with.
            author: "x".into(),
            author_name: "Dana Rivera".into(),
            posted_at: UNIX_EPOCH + Duration::from_secs(secs),
            // Unedited, so the liveness half agrees with the order half.
            renewed_at: UNIX_EPOCH + Duration::from_secs(secs),
        }
    }

    /// An `[afkd-ran]` watermark whose delivery boundary is `upto_secs` and
    /// which was itself posted at `posted_secs` (the two differ whenever the run
    /// took time: the boundary is the read line, the post time is run end).
    fn ran(id: &str, upto_secs: u64, posted_secs: u64) -> Comment {
        comment(
            id,
            &ran_text("me", UNIX_EPOCH + Duration::from_secs(upto_secs)),
            posted_secs,
        )
    }

    /// A comment afkd itself posted carrying NO marker — the shape an agent that
    /// bypassed the skill leaves on the board, and the shape everything afkd posts
    /// has today. The display name is deliberately human-looking, so a test that
    /// passes can only have keyed on the member id.
    fn self_comment(id: &str, text: &str, secs: u64) -> Comment {
        Comment {
            author: SELF_ID.into(),
            author_name: "Robin Vale".into(),
            ..comment(id, text, secs)
        }
    }

    // --- Feedback delta + brief (pure helpers, no seam) ---

    #[test]
    fn feedback_first_run_includes_all_human_comments() {
        // No prior `[afkd-ran]` watermark: every non-afkd comment is kept,
        // in board order.
        let comments = [
            comment("h1", "please also fix the typo", 100),
            comment("h2", "and add a test", 200),
        ];
        let fb = feedback_comments(&comments, SELF_ID);
        let got: Vec<&str> = fb.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(got, vec!["please also fix the typo", "and add a test"]);
    }

    #[test]
    fn feedback_rerun_with_no_new_comment_is_empty() {
        // A prior run delivered the only human comment (boundary upto=100) and
        // posted its watermark later (t=200), so a re-run with nothing new
        // delivers an empty delta ("exactly once").
        let comments = [comment("h1", "do the thing", 100), ran("ran1", 100, 200)];
        assert!(feedback_comments(&comments, SELF_ID).is_empty());
    }

    #[test]
    fn feedback_keeps_only_comments_after_the_watermark() {
        // human@t1, ran(boundary=t1)@t2, human@t3 ⇒ only the t3 comment is
        // delivered (h1 was delivered by the run the watermark records).
        let comments = [
            comment("h1", "old note", 100),
            ran("ran1", 100, 200),
            comment("h2", "new note", 300),
        ];
        let fb = feedback_comments(&comments, SELF_ID);
        let got: Vec<&str> = fb.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(got, vec!["new note"]);
    }

    #[test]
    fn feedback_drops_afkd_own_comments() {
        // The claim/attempt/ran control markers are afkd-originated by their TEXT
        // alone — nothing else writes them — and are never echoed back into the
        // delta, even when newer than the watermark.
        assert!(is_control_marker(&claim_text("me")));
        // …including a claim the fire holding the card has **renewed**, whose body
        // changes every few minutes and would otherwise read as somebody speaking.
        assert!(is_control_marker(&claim_renewal_text("me", 132)));
        assert!(is_control_marker(&attempt_text(1, 3, "boom")));
        assert!(is_control_marker(&ran_text("me", UNIX_EPOCH)));
        assert!(!is_control_marker("a human comment"));
        assert!(is_ran(&ran_text("me", UNIX_EPOCH)));
        assert!(!is_ran(&claim_text("me")));

        let comments = [
            ran("ran0", 50, 100),
            comment("claim1", &claim_text("me"), 200),
            comment("att1", &attempt_text(1, 3, "boom"), 300),
            comment("h1", "real feedback", 400),
            // Newest of all, as a renewal on a long-running fire is.
            comment("claim2", &claim_renewal_text("me", 132), 500),
        ];
        let fb = feedback_comments(&comments, SELF_ID);
        let got: Vec<&str> = fb.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(got, vec!["real feedback"]);
    }

    #[test]
    fn a_legacy_note_prefixed_comment_now_reads_as_human() {
        // A deliberate behaviour change (ADR-0069): the `[afkd-note]` read path is
        // gone, so the dead prefix is inert text. A comment still carrying it is
        // whoever authored it — here a human — so it arrives as feedback and the
        // brief attributes it by name with the prefix rendered verbatim, rather than
        // being labelled `**afkd:**` with the marker stripped as it once was. The
        // literal marker is spelled here (and only here, in `crates/trello`) for the
        // same reason the CLI write-side assertions spell it: to pin its inertness.
        let card = Card {
            id: "1".into(),
            short_link: "sl-1".into(),
            title: "Fix".into(),
            description: "do x".into(),
            checklists: Vec::new(),
            members: Vec::new(),
            labels: Vec::new(),
            created_at: Some(UNIX_EPOCH),
            comments: None,
        };
        // The realistic shape such a comment carries on a board in flight: the
        // prefix, then a multi-paragraph body around a fenced block, non-ASCII, and
        // trailing whitespace the renderer trims.
        let body = "[afkd-note] here is my read:\n\n```\nboundary = max(watermark, last reply)\n```\n\n— 陳 prefers approach B 🙂  \n";
        let comments = [ran("ran0", 100, 100), comment("n1", body, 150)];
        // It postdates the watermark, so it is feedback — text untouched.
        let fb = feedback_comments(&comments, SELF_ID);
        let got: Vec<&str> = fb.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(got, vec![body]);

        let brief = brief_text(&card, &comments, SELF_ID);
        assert_eq!(
            brief,
            "Fix\n\ndo x\n\n## New comments\n\
             \n**Dana Rivera:** [afkd-note] here is my read:\
             \n\n```\nboundary = max(watermark, last reply)\n```\
             \n\n— 陳 prefers approach B 🙂\n"
        );
        // A silent re-strip, or a re-labelling as afkd's own, would show up here.
        assert!(!brief.contains("**afkd:**"), "not afkd's own: {brief:?}");
    }

    #[test]
    fn an_action_with_no_member_creator_keys_afkd_on_the_control_marker() {
        // The one thing the marker path still earns. A board action carrying no
        // `idMemberCreator` leaves `self_author` empty (it is `claim.author`), so the
        // author is no evidence at all and the control marker is the only thing that
        // says "afkd wrote this". Claim, attempt and ran markers are still afkd's own
        // — all three are seeded with a NON-self author, so only the marker can
        // rescue them — and none is handed back as feedback; the human comment is.
        let claim = comment("claim1", &claim_text("me"), 100);
        let attempt = comment("att1", &attempt_text(1, 3, "boom"), 110);
        let watermark = ran("ran1", 120, 120);
        let human = comment("h1", "one more thing before you start", 300);
        for marked in [&claim, &attempt, &watermark] {
            assert_ne!(marked.author, SELF_ID, "the author is not evidence");
            assert!(is_afkd(marked, ""), "marker is the evidence: {marked:?}");
        }
        assert!(!is_afkd(&human, ""), "a human comment is not afkd's own");

        let comments = [claim, attempt, watermark, human];
        let fb = feedback_comments(&comments, "");
        let got: Vec<&str> = fb.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(got, vec!["one more thing before you start"]);
    }

    #[test]
    fn feedback_drops_an_unmarked_self_authored_comment() {
        // Regression: an agent that reached the board around the
        // skill posts a reply carrying NO marker. Keyed on text it reads as fresh
        // human feedback and is handed back next poll as something to answer; keyed
        // on the member id it is afkd's own and never re-enters the delta.
        let comments = [
            comment("h1", "two questions, then: what is the boundary?", 100),
            self_comment("self1", "q2 restated, plainly: the watermark wins", 150),
            comment("h2", "got it — go ahead", 200),
        ];
        let fb = feedback_comments(&comments, SELF_ID);
        let got: Vec<&str> = fb.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(got, vec!["got it — go ahead"]);

        // With nothing after afkd's own reply the delta is EMPTY — the precise
        // failure the card describes (afkd's reply handed back to itself) is what
        // this arm would show.
        let settled = [comments[0].clone(), comments[1].clone()];
        assert!(feedback_comments(&settled, SELF_ID).is_empty());
    }

    #[test]
    fn feedback_no_watermark_boundary_ignores_this_runs_own_control_markers() {
        // The trap to avoid. With no `[afkd-ran]` the boundary is
        // afkd's newest CONVERSATIONAL comment. This run posts its own claim (and,
        // on a retry, an attempt marker) before reading the thread back, so both sit
        // in `comments` — self-authored and newer than every human comment. A naive
        // `author == self_id` fallback would anchor the line at 1001 and empty the
        // delta on every grooming poll; excluding control markers keeps it at 150.
        let comments = [
            comment("h1", "grooming question", 100),
            self_comment("self1", "grooming answer", 150),
            comment("h2", "promoted, one tweak", 200),
            Comment {
                author: SELF_ID.into(),
                ..comment("claim1", &claim_text("me"), 1000)
            },
            Comment {
                author: SELF_ID.into(),
                ..comment("att1", &attempt_text(1, 3, "boom"), 1001)
            },
        ];
        let fb = feedback_comments(&comments, SELF_ID);
        let got: Vec<&str> = fb.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(got, vec!["promoted, one tweak"]);

        // And the settled case still empties, so this cannot pass by never filtering.
        let settled = [
            comments[0].clone(),
            comments[1].clone(),
            comments[3].clone(),
        ];
        assert!(feedback_comments(&settled, SELF_ID).is_empty());
    }

    #[test]
    fn feedback_uses_only_prior_ran_marker() {
        // The watermark is the prior run's `[afkd-ran]`; a later human comment
        // is kept. The run's own marker is, by construction, absent at delta time
        // (posted only at release), so the line is drawn from the prior marker.
        let comments = [
            ran("ran1", 100, 100),
            comment("h1", "added after the last run", 200),
        ];
        let fb = feedback_comments(&comments, SELF_ID);
        let got: Vec<&str> = fb.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(got, vec!["added after the last run"]);
    }

    #[test]
    fn feedback_orders_comments_oldest_first_regardless_of_input_order() {
        // The real board returns comment actions newest-first; the delta must
        // still read chronologically so a review thread isn't reversed in the
        // brief. Feed reversed input and expect oldest-first output.
        let comments = [
            comment("h2", "second note", 200),
            comment("h1", "first note", 100),
        ];
        let fb = feedback_comments(&comments, SELF_ID);
        let got: Vec<&str> = fb.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(got, vec!["first note", "second note"]);
    }

    #[test]
    fn brief_no_watermark_puts_grooming_qa_in_earlier() {
        // A groomed-then-promoted card (a human ask, an
        // afkd reply, this run's claim, then one post-reply human) with no
        // `[afkd-ran]`. The grooming Q&A renders under `## Earlier conversation`
        // and only the post-reply human under `## New comments`.
        let card = Card {
            id: "1".into(),
            short_link: "sl-1".into(),
            title: "Fix".into(),
            description: "do x".into(),
            checklists: Vec::new(),
            members: Vec::new(),
            labels: Vec::new(),
            created_at: Some(UNIX_EPOCH),
            comments: None,
        };
        let comments = [
            comment("h1", "please use approach B", 100),
            self_comment("self1", "sounds good, going with B", 150),
            comment("claim1", &claim_text("me"), 180),
            comment("h2", "one more thing before you start", 200),
        ];
        let brief = brief_text(&card, &comments, SELF_ID);
        let earlier = brief
            .find("## Earlier conversation")
            .expect("prior heading");
        let new = brief.find("## New comments").expect("new heading");
        assert!(earlier < new, "earlier precedes new: {brief:?}");
        // The grooming Q&A (human ask + afkd reply) is earlier conversation.
        let ask_at = brief.find("please use approach B").expect("ask shown");
        let reply_at = brief
            .find("sounds good, going with B")
            .expect("reply shown");
        assert!(
            earlier < ask_at && ask_at < new && earlier < reply_at && reply_at < new,
            "grooming Q&A is earlier: {brief:?}"
        );
        // Only the post-reply human is new.
        let fresh_at = brief
            .find("one more thing before you start")
            .expect("post-reply human shown");
        assert!(new < fresh_at, "post-reply human is new: {brief:?}");
        // The claim control marker is bookkeeping, never rendered.
        assert!(!brief.contains(CLAIM_MARKER), "no claim marker: {brief:?}");
    }

    #[test]
    fn watermark_records_delivered_line_so_mid_run_comments_are_not_lost() {
        // Regression for the silent mid-run loss: the watermark a run posts at
        // *release* must carry the boundary fixed at the *claim read*, not its
        // own post time, or comments added while the run was in flight fall under
        // a too-new line and never reach any run.
        //
        // Run A reads at the claim: a prior boundary at t=100 and a human comment
        // delivered at t=150. The boundary A will stamp is the delivered line.
        let read_set = [ran("ran0", 100, 100), comment("h1", "delivered now", 150)];
        let feedback = feedback_comments(&read_set, SELF_ID);
        let boundary = delivered_upto(&read_set, &feedback);
        assert_eq!(boundary, UNIX_EPOCH + Duration::from_secs(150));

        // Run A posts its watermark at run *end* (t=400) carrying upto=150. A
        // human comment landed mid-run at t=300 — earlier than the post time but
        // later than the delivered line. The next run must deliver it.
        let next_read = [
            ran("ranA", 150, 400),
            comment("h2", "added while A was running", 300),
        ];
        let next_fb = feedback_comments(&next_read, SELF_ID);
        let got: Vec<&str> = next_fb.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(got, vec!["added while A was running"]);
    }

    #[test]
    fn an_unparseable_ran_marker_contributes_no_watermark() {
        // A `[afkd-ran]` whose `upto=` will not parse was written by no afkd —
        // `ran_text` always stamps one — so it is not a delivery boundary at all
        // (ADR-0069). It contributes no watermark, and the card falls through to the
        // newest-afkd-comment tier rather than trusting the marker's post time.
        //
        // Arm A: the boundary is missing outright (`upto=` with no value) and the
        // garbled marker is the card's only afkd comment, so BOTH humans around it
        // are delivered — the post time (200) would have dropped "old".
        let comments = [
            comment("h1", "old", 100),
            comment("ranX", &format!("{RAN_MARKER} owner=afkd-1 upto="), 200),
            comment("h2", "new", 300),
        ];
        assert_eq!(watermark_of(&comments), None, "no boundary to read");
        let fb = feedback_comments(&comments, SELF_ID);
        let got: Vec<&str> = fb.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(got, vec!["old", "new"]);

        // Arm B: no `upto=` token at all, and afkd replied conversationally at 150 —
        // strictly before the human at 180, which is itself before the garbled
        // marker's post time (200). So the two candidate boundaries disagree: the
        // second tier (150) delivers both later humans, the post time (200) only the
        // last. The delta must be the former.
        let comments = [
            comment("h1", "old", 100),
            self_comment("self1", "reply", 150),
            comment("hmid", "mid", 180),
            comment("ranY", &format!("{RAN_MARKER} owner=afkd-1"), 200),
            comment("h2", "new", 300),
        ];
        assert_eq!(watermark_of(&comments), None, "no boundary to read");
        let fb = feedback_comments(&comments, SELF_ID);
        let got: Vec<&str> = fb.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(got, vec!["mid", "new"]);
    }

    #[test]
    fn brief_text_appends_feedback_after_description() {
        let card = Card {
            id: "1".into(),
            short_link: "sl-1".into(),
            title: "Fix".into(),
            description: "do x".into(),
            checklists: Vec::new(),
            members: Vec::new(),
            labels: Vec::new(),
            created_at: Some(UNIX_EPOCH),
            comments: None,
        };
        // With no comments the brief is exactly the task text — no section.
        assert_eq!(brief_text(&card, &[], SELF_ID), task_text(&card));
        // With only new comments (no prior watermark), the section follows the
        // standing brief, each comment role-labelled under `## New comments`.
        let comments = [
            comment("h1", "also handle empty input", 100),
            comment("h2", "rename the flag", 200),
        ];
        assert_eq!(
            brief_text(&card, &comments, SELF_ID),
            "Fix\n\ndo x\n\n## New comments\n\n**Dana Rivera:** also handle empty input\n\n**Dana Rivera:** rename the flag\n"
        );
    }

    #[test]
    fn brief_text_renders_checklists_section() {
        // A card carrying two checklists (via MockBoard, proving the
        // mock path too) renders a `## Checklists` section — grouped, `(done/total)`
        // counts, `[x]`/`[ ]` states, `· id:` on every item line — placed after the
        // description and before the comment thread. An empty checklist keeps its
        // `(0/0)` header with no item lines.
        let board = MockBoard::new();
        board.add_list("src");
        board.add_card("src", "c1", "Fix", "do x");
        board.seed_checklist(
            "c1",
            "Acceptance",
            &[("i1", "done thing", true), ("i2", "todo thing", false)],
        );
        board.seed_checklist("c1", "Empty", &[]);
        let card = board
            .list_cards("src")
            .unwrap()
            .pop()
            .expect("the seeded card");

        let comments = [comment("h1", "a note", 100)];
        let brief = brief_text(&card, &comments, SELF_ID);

        // The exact section shape (grouping, counts, glyphs, `· id:` on each line).
        let section = "## Checklists\n\n### Acceptance (1/2)\n- [x] done thing · id: i1\n- [ ] todo thing · id: i2\n\n### Empty (0/0)";
        assert!(brief.contains(section), "section shape: {brief:?}");
        // Placement: after the description, before the comment thread.
        let desc = brief.find("do x").expect("description shown");
        let checklists = brief.find("## Checklists").expect("checklist heading");
        let comments_at = brief.find("## New comments").expect("comments heading");
        assert!(
            desc < checklists && checklists < comments_at,
            "checklists sit between the description and the thread: {brief:?}"
        );
    }

    #[test]
    fn brief_text_without_checklists_is_unchanged() {
        // A card with no checklists renders byte-for-byte
        // as before — no `## Checklists` header, no extra blank line (reusing the
        // exact literal from `brief_text_appends_feedback_after_description`).
        let card = Card {
            id: "1".into(),
            short_link: "sl-1".into(),
            title: "Fix".into(),
            description: "do x".into(),
            checklists: Vec::new(),
            members: Vec::new(),
            labels: Vec::new(),
            created_at: Some(UNIX_EPOCH),
            comments: None,
        };
        let comments = [
            comment("h1", "also handle empty input", 100),
            comment("h2", "rename the flag", 200),
        ];
        let brief = brief_text(&card, &comments, SELF_ID);
        assert_eq!(
            brief,
            "Fix\n\ndo x\n\n## New comments\n\n**Dana Rivera:** also handle empty input\n\n**Dana Rivera:** rename the flag\n"
        );
        assert!(
            !brief.contains("## Checklists"),
            "no checklist section for a checklist-free card: {brief:?}"
        );
        // With no comments either, the brief is exactly the task text.
        assert_eq!(brief_text(&card, &[], SELF_ID), task_text(&card));
    }

    #[test]
    fn brief_text_shows_prior_and_new() {
        // The brief carries the FULL thread — a delivered human
        // comment (before the watermark) under `## Earlier conversation`, and a
        // fresh human comment (after it) under `## New comments`. The `ran`
        // marker itself is dropped, and the fresh comment is NOT under the prior
        // heading. The "new" set is exactly `feedback_comments`.
        let card = Card {
            id: "1".into(),
            short_link: "sl-1".into(),
            title: "Fix".into(),
            description: "do x".into(),
            checklists: Vec::new(),
            members: Vec::new(),
            labels: Vec::new(),
            created_at: Some(UNIX_EPOCH),
            comments: None,
        };
        let comments = [
            comment("h1", "old note", 100),
            ran("ran1", 100, 200),
            comment("h2", "new note", 300),
            // The park owner marker of a card this run is resuming: bookkeeping, so it
            // is dropped exactly as the watermark is.
            self_comment("park1", &park_text("afkd::develop"), 310),
        ];
        let brief = brief_text(&card, &comments, SELF_ID);
        let earlier = brief
            .find("## Earlier conversation")
            .expect("prior heading");
        let new = brief.find("## New comments").expect("new heading");
        // Prior section precedes the new section.
        assert!(earlier < new, "earlier precedes new: {brief:?}");
        // The delivered comment is under the prior heading; the fresh one is new.
        let old_at = brief.find("old note").expect("old note shown");
        let new_at = brief.find("new note").expect("new note shown");
        assert!(
            earlier < old_at && old_at < new,
            "old note is prior: {brief:?}"
        );
        assert!(new < new_at, "new note is under the new heading: {brief:?}");
        // The `ran` watermark is never shown, nor is the park owner marker.
        assert!(!brief.contains(RAN_MARKER), "no raw ran marker: {brief:?}");
        assert!(
            !brief.contains(PARK_MARKER),
            "no raw park marker: {brief:?}"
        );
    }

    #[test]
    fn brief_labels_an_unmarked_self_authored_comment_as_afkd() {
        // An unmarked reply afkd posted around the skill is still labelled `afkd`,
        // never by the display name the board records for it — the label is keyed on
        // the member id. The body is the realistic shape such a reply carries: two
        // paragraphs around a fenced block, non-ASCII, and trailing whitespace the
        // renderer trims.
        let card = Card {
            id: "1".into(),
            short_link: "sl-1".into(),
            title: "Fix".into(),
            description: "do x".into(),
            checklists: Vec::new(),
            members: Vec::new(),
            labels: Vec::new(),
            created_at: Some(UNIX_EPOCH),
            comments: None,
        };
        let comments = [
            comment("h1", "please use approach B", 100),
            self_comment(
                "self1",
                "q2 restated, plainly:\n\n```\nboundary = max(watermark, last reply)\n```\n\n— 陳 asked the same 🙂  \n",
                150,
            ),
            comment("h2", "ship it, then", 200),
        ];
        let brief = brief_text(&card, &comments, SELF_ID);
        assert_eq!(
            brief,
            "Fix\n\ndo x\n\n## Earlier conversation\n\
             \n**Dana Rivera:** please use approach B\n\
             \n**afkd:** q2 restated, plainly:\
             \n\n```\nboundary = max(watermark, last reply)\n```\
             \n\n— 陳 asked the same 🙂\n\
             \n\n## New comments\n\
             \n**Dana Rivera:** ship it, then\n"
        );
        // The board's display name for afkd never reaches the brief — a reader
        // (and the agent) would otherwise take afkd's own reply for a human's.
        assert!(
            !brief.contains("Robin Vale"),
            "afkd is not named: {brief:?}"
        );
    }

    #[test]
    fn brief_drops_control_markers() {
        // Claim/attempt/ran control markers are bookkeeping, never shown.
        let card = Card {
            id: "1".into(),
            short_link: "sl-1".into(),
            title: "Fix".into(),
            description: "do x".into(),
            checklists: Vec::new(),
            members: Vec::new(),
            labels: Vec::new(),
            created_at: Some(UNIX_EPOCH),
            comments: None,
        };
        let comments = [
            comment("claim1", &claim_text("me"), 100),
            comment("att1", &attempt_text(1, 3, "boom"), 150),
            ran("ran1", 150, 200),
            comment("h1", "keep going", 300),
        ];
        let brief = brief_text(&card, &comments, SELF_ID);
        assert!(!brief.contains(CLAIM_MARKER), "no claim marker: {brief:?}");
        assert!(
            !brief.contains(ATTEMPT_MARKER),
            "no attempt marker: {brief:?}"
        );
        assert!(!brief.contains(RAN_MARKER), "no ran marker: {brief:?}");
        assert!(
            brief.contains("**Dana Rivera:** keep going"),
            "human shown: {brief:?}"
        );
    }

    #[test]
    fn new_set_stays_human_only_across_rounds() {
        // Across 3 back-and-forth rounds the "new" set is always exactly
        // that round's fresh HUMAN comment — the agent's own reply from round N
        // never resurfaces as "new" in round N+1.
        let mut comments: Vec<Comment> = Vec::new();

        // Round 1: a human asks, the agent replies + stamps its watermark.
        comments.push(comment("h1", "do the first thing", 100));
        let r1 = feedback_comments(&comments, SELF_ID);
        assert_eq!(
            r1.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(),
            vec!["do the first thing"]
        );
        comments.push(self_comment("n1", "first thing done", 150));
        comments.push(ran("ran1", 150, 160));

        // Round 2: a fresh human comment. The round-1 reply must NOT be "new".
        comments.push(comment("h2", "now the second thing", 200));
        let r2 = feedback_comments(&comments, SELF_ID);
        assert_eq!(
            r2.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(),
            vec!["now the second thing"]
        );
        comments.push(self_comment("n2", "second thing done", 250));
        comments.push(ran("ran2", 250, 260));

        // Round 3: another fresh human comment; neither prior reply resurfaces.
        comments.push(comment("h3", "finally the third thing", 300));
        let r3 = feedback_comments(&comments, SELF_ID);
        assert_eq!(
            r3.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(),
            vec!["finally the third thing"]
        );

        // The final brief shows both replies as prior `**afkd:** …`, the last human
        // comment as new and attributed by name, and none of the raw markers.
        let card = Card {
            id: "1".into(),
            short_link: "sl-1".into(),
            title: "Fix".into(),
            description: "do x".into(),
            checklists: Vec::new(),
            members: Vec::new(),
            labels: Vec::new(),
            created_at: Some(UNIX_EPOCH),
            comments: None,
        };
        let brief = brief_text(&card, &comments, SELF_ID);
        assert!(
            brief.contains("**afkd:** first thing done"),
            "reply 1 prior: {brief:?}"
        );
        assert!(
            brief.contains("**afkd:** second thing done"),
            "reply 2 prior: {brief:?}"
        );
        let new = brief.find("## New comments").expect("new heading");
        let third = brief.find("finally the third thing").expect("third shown");
        assert!(new < third, "the last human comment is new: {brief:?}");
        assert!(!brief.contains(RAN_MARKER), "no raw ran marker: {brief:?}");
        assert!(
            !brief.contains(CLAIM_MARKER),
            "no raw claim marker: {brief:?}"
        );
    }

    // --- Claim protocol ---

    fn seed_source_card(board: &MockBoard, id: &str) {
        board.add_list("Up for Grabs");
        board.add_list("In Progress");
        board.add_list("Review");
        board.add_card("Up for Grabs", id, "Title", "Body");
    }

    #[test]
    fn claim_wins_runs_on_claim() {
        let h = Harness::new(cfg(1, vec![move_to("In Progress")], vec![], vec![]), "me");
        seed_source_card(&h.board, "card1");
        h.board.set_clock(1000);
        let clock = FakeClock::interrupting([Tick::Elapsed]); // the settle wait
        let stop = StopToken::new();

        let unit = h
            .trigger
            .poll(&(), &clock, &stop)
            .expect("no fatal claim verdict")
            .expect("claimed");
        assert_eq!(unit.card.id, "card1");
        assert!(!unit.claim_id.is_empty());
        // on_claim moved the card into In Progress.
        assert!(h
            .board
            .actions()
            .iter()
            .any(|a| matches!(a, Action::Move { list, .. } if list == "In Progress")));
    }

    // --- The `require_member` intake gate ---

    /// The base config with the intake gate set to `who`.
    fn gated_cfg(who: MemberRef) -> BoardConfig {
        BoardConfig {
            require_member: Some(who),
            ..cfg(1, vec![], vec![], vec![])
        }
    }

    /// A source list whose head card carries no member and whose second card is
    /// `SELF_ID`'s — the head-of-line-blocking shape the gate has to scan past.
    fn seed_two_cards_second_is_ours(board: &MockBoard) {
        seed_source_card(board, "card1");
        board.add_card("Up for Grabs", "card2", "Second", "Body");
        board.seed_card_member("card2", SELF_ID);
    }

    #[test]
    fn require_member_skips_ineligible_head_and_claims_the_next() {
        // Selection is *first eligible*, not *head*: the unassigned head card is
        // scanned past rather than blocking the list forever.
        let h = Harness::new(gated_cfg(MemberRef::SelfMember), "me");
        seed_two_cards_second_is_ours(&h.board);
        h.board.set_clock(1000);
        let clock = FakeClock::interrupting([Tick::Elapsed]); // the settle wait

        let unit = h
            .trigger
            .poll(&(), &clock, &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("claimed");
        assert_eq!(unit.card.id, "card2");
        // The gate runs strictly before the claim is posted, so the skipped card
        // never receives — and so never has to have deleted — a claim comment.
        assert!(h.board.comments_on("card1").is_empty());
    }

    #[test]
    fn require_member_with_no_eligible_card_claims_nothing() {
        // Nothing eligible is nothing to do this poll, not a board error.
        // Kept alongside `require_label_with_no_labelled_card_claims_nothing`, whose
        // assertions are the same: the gate under test here is `require_member`, and
        // each gate needs its own proof that an empty eligible set is not an error.
        let h = Harness::new(gated_cfg(MemberRef::SelfMember), "me");
        seed_source_card(&h.board, "card1");
        h.board.add_card("Up for Grabs", "card2", "Second", "Body");
        h.board.set_clock(1000);
        let clock = FakeClock::interrupting([Tick::Elapsed]);

        let claimed = h
            .trigger
            .units()
            .try_claim_next(&(), &h.diag, &clock, &StopToken::new())
            .expect("an empty eligible set is not an error");
        assert!(claimed.is_none());
        assert!(h.board.comments_on("card1").is_empty());
        assert!(h.board.comments_on("card2").is_empty());
    }

    #[test]
    fn without_require_member_the_head_card_is_claimed_and_no_member_resolved() {
        // The default path is byte-for-byte what it was: the head card, and zero
        // added board traffic — nothing is resolved, even though a later card would
        // have been eligible had a gate been configured.
        let h = Harness::new(cfg(1, vec![], vec![], vec![]), "me");
        seed_two_cards_second_is_ours(&h.board);
        h.board.set_clock(1000);
        let clock = FakeClock::interrupting([Tick::Elapsed]);

        let unit = h
            .trigger
            .poll(&(), &clock, &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("claimed");
        assert_eq!(unit.card.id, "card1");
        assert_eq!(h.board.resolve_count(), 0);
    }

    #[test]
    fn require_member_resolves_once_per_poll() {
        // The trigger-side half of the memo claim (the memo itself lives in
        // `TrelloClient`, and is proven there): the resolve is hoisted out of the
        // scan. The head card is ineligible, so resolving per *card* would have cost
        // six calls across these three polls rather than three.
        let h = Harness::new(gated_cfg(MemberRef::SelfMember), "me");
        seed_two_cards_second_is_ours(&h.board);
        h.board.set_clock(1000);
        let clock = FakeClock::interrupting([Tick::Elapsed; 3]);
        let stop = StopToken::new();

        for _ in 0..3 {
            let _ = h
                .trigger
                .poll(&(), &clock, &stop)
                .expect("no fatal claim verdict");
        }
        assert_eq!(h.board.resolve_count(), 3);
    }

    #[test]
    fn require_member_unknown_username_is_logged_and_claims_nothing() {
        // A resolution failure cannot be caught earlier (`board_config` is pure and
        // `validate` is static), so it surfaces at poll time as an ordinary board
        // error: logged once per poll through `log_board`, no card claimed, and the
        // poll loop still running.
        let h = DiagHarness::new(gated_cfg(MemberRef::Username("ghost".into())), "me");
        seed_source_card(&h.board, "card1");
        h.board.set_clock(1000);
        let clock = FakeClock::interrupting([Tick::Elapsed; 2]);
        let stop = StopToken::new();

        assert!(h
            .trigger
            .poll(&(), &clock, &stop)
            .expect("no fatal claim verdict")
            .is_none());
        assert!(h
            .trigger
            .poll(&(), &clock, &stop)
            .expect("no fatal claim verdict")
            .is_none());

        assert_eq!(
            stderr_lines(&h),
            ["afkd: trello resolve member: no member named 'ghost'"; 2]
        );
        assert!(h.board.comments_on("card1").is_empty());
    }

    // --- The claim journal + stale-claim reaper (ADR-0059) ---

    /// An in-memory [`ClaimJournal`](afkd_engine::claimjournal::ClaimJournal) double:
    /// records every `claim`/`release`/`abandon` call (with its owner + key) in order,
    /// and hands `in_flight` a scripted victim set — the frozen crash snapshot a
    /// previous run left behind, plus whatever this run abandoned into it. A straight
    /// read, not a drain: the reap runs every beat now, and an entry only leaves the
    /// set when a `release` clears it, exactly as the file-backed journal behaves.
    /// The engine's own file-backed journal is private to its crate, so tests bring
    /// their own recorder.
    #[derive(Default)]
    struct MockJournal {
        calls: Mutex<Vec<String>>,
        victims: Mutex<Vec<String>>,
    }
    impl MockJournal {
        /// A journal with no crash victims (the steady-state: nothing to reap).
        fn empty() -> Self {
            Self::default()
        }
        /// A journal whose frozen startup snapshot is `victims` (a previous run's
        /// stranded claims), keyed exactly as [`card_key`] builds them.
        fn with_victims(victims: impl IntoIterator<Item = &'static str>) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                victims: Mutex::new(victims.into_iter().map(str::to_string).collect()),
            }
        }
        fn calls(&self) -> Vec<String> {
            lock(&self.calls).clone()
        }
    }
    impl afkd_engine::claimjournal::ClaimJournal for MockJournal {
        fn claim(&self, owner: &str, key: &str) {
            lock(&self.calls).push(format!("claim {owner} {key}"));
        }
        fn release(&self, owner: &str, key: &str) {
            lock(&self.calls).push(format!("release {owner} {key}"));
            lock(&self.victims).retain(|k| k != key);
        }
        fn abandon(&self, owner: &str, key: &str) {
            lock(&self.calls).push(format!("abandon {owner} {key}"));
            let mut victims = lock(&self.victims);
            if !victims.iter().any(|k| k == key) {
                victims.push(key.to_string());
            }
        }
        fn in_flight(&self, _owner: &str) -> Vec<String> {
            lock(&self.victims).clone()
        }
    }

    /// A harness whose trigger carries a claim-journal double, kept beside it so a
    /// test reads back the recorded claim/release calls (mirrors [`Harness`], plus the
    /// journal wiring the factory does in production).
    struct JournalHarness {
        _tmp: TempDir,
        board: Arc<MockBoard>,
        journal: Arc<MockJournal>,
        /// The trigger's own diagnostics, captured — the recovery paths announce
        /// themselves in lines, and a give-up is only observable here.
        capture: Arc<RecordingSink>,
        trigger: UnitTrigger<TrelloCardUnits>,
    }
    impl JournalHarness {
        fn new(cfg: BoardConfig, owner: &str, journal: MockJournal) -> Self {
            let tmp = TempDir::new().unwrap();
            let board = Arc::new(MockBoard::new());
            let journal = Arc::new(journal);
            let capture = RecordingSink::shared();
            let trigger = TrelloTrigger::new(
                Box::new(Arc::clone(&board)),
                &cfg,
                tmp.path().join("work"),
                tmp.path().join("scratch"),
                identity(owner),
            )
            .with_sink(Arc::clone(&capture) as Arc<dyn LogSink>)
            .with_claim_journal(Some(ClaimTracker::new(
                Arc::clone(&journal) as Arc<dyn afkd_engine::claimjournal::ClaimJournal>,
                owner,
            )));
            Self {
                _tmp: tmp,
                board,
                journal,
                capture,
                trigger,
            }
        }
        /// The captured lines, trailing newline trimmed.
        fn saw(&self) -> Vec<String> {
            self.capture
                .texts()
                .into_iter()
                .map(|l| l.trim_end_matches('\n').to_string())
                .collect()
        }
    }

    #[test]
    fn card_key_round_trips_through_split() {
        // The key joins the card id (move-back subject) and the claim comment id (prune
        // target) with `#`; the splitter recovers both halves. A key with no `#` (a
        // corrupt entry) has no card to release and splits to `None`.
        assert_eq!(card_key("card1", "claim1"), "card1#claim1");
        assert_eq!(split_card_key("card1#claim1"), Some(("card1", "claim1")));
        assert_eq!(split_card_key("garbage"), None);
    }

    #[test]
    fn journals_a_won_claim_and_releases_on_completion() {
        // The claim seam (ADR-0059): a won card is recorded in-flight BEFORE its run and
        // cleared after a clean finish. The key is `card#claim`, so both halves the reaper
        // needs (the card to move, the comment to prune) are captured.
        let h = JournalHarness::new(cfg(1, vec![], vec![], vec![]), "me", MockJournal::empty());
        seed_source_card(&h.board, "card1");
        h.board.set_clock(1000);
        let runner = ScriptRunner::new([Signal::Proceed]);
        let clock = FakeClock::interrupting([Tick::Elapsed, Tick::Elapsed, Tick::Interrupted]);
        h.trigger.drive(&runner, &clock, &StopToken::new());

        // The claim id is the posted claim comment's id (`c1000` at this clock).
        assert_eq!(
            h.journal.calls(),
            vec!["claim me card1#c1000", "release me card1#c1000"],
        );
    }

    #[test]
    fn releases_the_claim_even_when_the_run_is_exhausted() {
        // The release rides the outer `run_unit`, not the happy path: a `max_attempts=1`
        // + `Fault` run exhausts the card, yet the journal entry is still cleared so the
        // card is not treated as a crash victim on the next start.
        let h = JournalHarness::new(cfg(1, vec![], vec![], vec![]), "me", MockJournal::empty());
        seed_source_card(&h.board, "card1");
        h.board.set_clock(1000);
        let runner = ScriptRunner::new([Signal::Fault("boom".into())]);
        let clock = FakeClock::interrupting([Tick::Elapsed, Tick::Elapsed, Tick::Interrupted]);
        h.trigger.drive(&runner, &clock, &StopToken::new());

        assert_eq!(
            h.journal.calls(),
            vec!["claim me card1#c1000", "release me card1#c1000"],
        );
    }

    #[test]
    fn abandons_the_claim_when_the_run_panics() {
        // A caught panic (the `catch_unwind` arm) can land *before* `finish` ran, so the
        // card's terminal state may never have reached the board. The entry is therefore
        // held — abandoned, hence reapable by this same process — rather than cleared.
        let h = JournalHarness::new(cfg(1, vec![], vec![], vec![]), "me", MockJournal::empty());
        seed_source_card(&h.board, "card1");
        h.board.set_clock(1000);
        let runner = ScriptRunner::panicking("unit body blew up");
        let clock = FakeClock::interrupting([Tick::Elapsed, Tick::Elapsed, Tick::Interrupted]);
        h.trigger.drive(&runner, &clock, &StopToken::new());

        assert_eq!(
            h.journal.calls(),
            vec!["claim me card1#c1000", "abandon me card1#c1000"],
        );

        // A panic recorded no pending lifecycle (nothing reached `finish` to record
        // one), so the reap takes the crash-victim arm: prune the claim, move the card
        // back to the list the poll reads.
        h.board.clear_failure();
        let before = h.board.actions().len();
        h.trigger.reap_stale_claims(&());
        assert_eq!(
            h.board.actions()[before..],
            [
                Action::DeleteComment {
                    card: "card1".into(),
                    comment: "c1000".into(),
                },
                Action::Move {
                    card: "card1".into(),
                    list: "Up for Grabs".into(),
                    position: ListPosition::Bottom,
                },
            ],
        );
        assert_eq!(
            h.journal.calls().last().map(String::as_str),
            Some("release me card1#c1000"),
        );
    }

    #[test]
    fn reaps_a_stranded_card_by_pruning_the_claim_and_moving_it_back() {
        // The headline recovery: a previous run claimed `card1` (its `on_claim` moved it
        // into "In Progress", where this process never polls) and crashed. The frozen
        // victim set carries `card1#claim1`, so the reaper prunes the stale claim comment
        // and moves the card back to `pick_from`, landing it at the bottom — where the
        // poll loop finds it again.
        let h = JournalHarness::new(
            cfg(1, vec![], vec![], vec![]),
            "me",
            MockJournal::with_victims(["card1#claim1"]),
        );
        h.board.add_list("Up for Grabs");
        h.board.add_list("In Progress");
        h.board.add_card("In Progress", "card1", "Title", "Body");
        h.board
            .seed_comment("card1", "claim1", &claim_text("me"), 500);

        h.trigger.reap_stale_claims(&());

        // Exactly the two reversal ops, in order: prune the claim, then move the card back.
        assert_eq!(
            h.board.actions(),
            vec![
                Action::DeleteComment {
                    card: "card1".into(),
                    comment: "claim1".into(),
                },
                Action::Move {
                    card: "card1".into(),
                    list: "Up for Grabs".into(),
                    position: ListPosition::Bottom,
                },
            ],
        );
        // The card is back in the polled list, and the stale comment is gone.
        assert_eq!(
            h.board
                .list_cards("Up for Grabs")
                .unwrap()
                .iter()
                .map(|c| c.id.clone())
                .collect::<Vec<_>>(),
            vec!["card1"],
        );
        assert!(h.board.comments_on("card1").is_empty());
        // The journal entry is cleared so it is not reaped again.
        assert_eq!(h.journal.calls(), vec!["release me card1#claim1"]);
    }

    #[test]
    fn reap_delivers_before_the_poll_claims_anything() {
        // The reap runs at the top of every beat, ahead of the poll, so anything this
        // process still owes lands before it claims something new. The once-ness is not
        // a flag any more — it comes from the first successful reap clearing the entry,
        // which is also the direct guard on `in_flight` being a straight read of the
        // victim set rather than a drain. The `require_member` gate keeps the poll idle
        // (the reaped card carries no members) so the only board actions are the reap's.
        let h = JournalHarness::new(
            gated_cfg(MemberRef::SelfMember),
            "me",
            MockJournal::with_victims(["card1#claim1"]),
        );
        h.board.add_list("Up for Grabs");
        h.board.add_list("In Progress");
        h.board.add_card("In Progress", "card1", "Title", "Body");
        h.board
            .seed_comment("card1", "claim1", &claim_text("me"), 500);
        let runner = ScriptRunner::new([]);
        // Several idle poll ticks, then the loop-ending interrupt.
        let clock = FakeClock::interrupting([
            Tick::Elapsed,
            Tick::Elapsed,
            Tick::Elapsed,
            Tick::Interrupted,
        ]);
        h.trigger.drive(&runner, &clock, &StopToken::new());

        let moves = h
            .board
            .actions()
            .into_iter()
            .filter(|a| matches!(a, Action::Move { list, .. } if list == "Up for Grabs"))
            .count();
        assert_eq!(moves, 1, "reap should move the victim back exactly once");
        assert_eq!(
            h.journal.calls(),
            vec!["release me card1#claim1"],
            "the victim is released exactly once",
        );
    }

    #[test]
    fn reap_drops_an_unparseable_victim_key_without_a_board_call() {
        // A corrupt journal entry (no `#`, so no card to release) is dropped: no board
        // op is issued and the entry is cleared, mirroring the forge's drop-unparseable
        // arm — it must not wedge the reaper on a key it can never act on.
        let h = JournalHarness::new(
            cfg(1, vec![], vec![], vec![]),
            "me",
            MockJournal::with_victims(["garbage"]),
        );
        h.board.add_list("Up for Grabs");

        h.trigger.reap_stale_claims(&());

        assert!(
            h.board.actions().is_empty(),
            "an unparseable key names no card to touch",
        );
        assert_eq!(h.journal.calls(), vec!["release me garbage"]);
    }

    #[test]
    fn no_journal_wired_reaps_nothing() {
        // Off the headless run path no journal is installed; the reaper is an early-return
        // no-op, so the board is never touched (byte-for-byte the prior behaviour).
        let h = Harness::new(cfg(1, vec![], vec![], vec![]), "me");
        seed_source_card(&h.board, "card1");
        h.trigger.reap_stale_claims(&());
        assert!(h.board.actions().is_empty());
    }

    // --- An undelivered terminal lifecycle holds the claim (ADR-0059 amendment) ---

    /// The dead-board fixture: a card whose `on_fail` moment cannot reach the board —
    /// the webshop-48 shape, a move plus a label, both owed — driven through exactly
    /// **one** poll beat (the loop's wait, the claim's settle, then the loop-ending
    /// interrupt), so no in-drive reap runs before a test's own explicit one.
    fn a_run_whose_on_fail_cannot_land() -> JournalHarness {
        let h = JournalHarness::new(
            cfg(
                1,
                vec![],
                vec![],
                vec![move_to("Backlog"), add_label("Problem")],
            ),
            "me",
            MockJournal::empty(),
        );
        seed_source_card(&h.board, "card1");
        h.board.add_list("Backlog");
        h.board.set_clock(1000);
        h.board.fail("move card");
        let clock = FakeClock::interrupting([Tick::Elapsed, Tick::Elapsed, Tick::Interrupted]);
        h.trigger.drive(
            &ScriptRunner::new([Signal::Fault("cargo test: 3 failed".into())]),
            &clock,
            &StopToken::new(),
        );
        h
    }

    #[test]
    fn an_undelivered_lifecycle_abandons_the_claim_instead_of_releasing_it() {
        // The wedge's first half: the terminal moment never reached the board, so the
        // card is NOT finished. The journal entry is abandoned rather than released —
        // held, and exposed to this process's own reaper — and the claim comment stays,
        // so no second worker takes a card whose terminal state has not landed.
        let h = a_run_whose_on_fail_cannot_land();

        assert_eq!(
            h.journal.calls(),
            vec!["claim me card1#c1000", "abandon me card1#c1000"],
        );
        assert!(
            h.board
                .comments_on("card1")
                .iter()
                .any(|c| is_claim(&c.text)),
            "the lease is held while the lifecycle is owed: {:?}",
            h.board.comments_on("card1"),
        );
        assert!(
            h.saw().iter().any(|l| l
                == "afkd: could not deliver the terminal lifecycle for card1#c1000; \
                    holding the claim for the next poll"),
            "{:?}",
            h.saw(),
        );
    }

    #[test]
    fn the_next_reap_delivers_the_owed_on_fail_and_releases_the_key() {
        // The wedge's second half: the board is back, so the next beat's reap finishes
        // what was owed — the `on_fail` move and label reach the card, the claim comment
        // goes, and only then is the key released.
        let h = a_run_whose_on_fail_cannot_land();
        h.board.clear_failure();

        h.trigger.reap_stale_claims(&());

        // An exact, ordered list is sound here and must not be "fixed" into a filter:
        // `post_comment` records no `Action` (so neither the attempt marker nor the
        // `[afkd-ran]` watermark appears), and a *failed* `move_card` records none
        // either (so the run's own failed move left no entry). The `Move` is to
        // "Backlog", the configured `on_fail` destination — not the crash-victim
        // reversal's move to "Up for Grabs", which is what proves the pending arm ran
        // rather than the fall-through.
        assert_eq!(
            h.board.actions(),
            vec![
                Action::Move {
                    card: "card1".into(),
                    list: "Backlog".into(),
                    position: ListPosition::Top,
                },
                Action::AddLabel {
                    card: "card1".into(),
                    label: "Problem".into(),
                },
                Action::DeleteComment {
                    card: "card1".into(),
                    comment: "c1000".into(),
                },
            ],
        );
        assert_eq!(
            h.journal.calls().last().map(String::as_str),
            Some("release me card1#c1000"),
            "the entry is cleared only once the terminal state landed",
        );
        assert!(h
            .board
            .comments_on("card1")
            .iter()
            .all(|c| !is_claim(&c.text)));
    }

    #[test]
    fn a_release_only_failure_is_retried_with_no_card_move() {
        // The `afkd::discuss` shape (afkd card 794): no `on_done`/`on_fail` at all, so
        // the only thing that can fail is the lease release itself — and that alone is
        // enough to orphan the claim marker. The key is abandoned, and the next reap
        // prunes the comment WITHOUT moving the card: a grooming card must stay where
        // it is, not be shuffled back down the source list.
        let h = JournalHarness::new(discuss_cfg(DiscussWith::Anyone), "me", MockJournal::empty());
        seed_source_card(&h.board, "card1");
        h.board
            .seed_comment_by("card1", "h1", HUMAN_ASK, "human", 100);
        h.board.set_clock(1000);
        h.board.fail("delete comment");
        let clock = FakeClock::interrupting([Tick::Elapsed, Tick::Elapsed, Tick::Interrupted]);
        h.trigger.drive(
            &ScriptRunner::new([Signal::Proceed]),
            &clock,
            &StopToken::new(),
        );

        assert_eq!(
            h.journal.calls(),
            vec!["claim me card1#c1000", "abandon me card1#c1000"],
        );
        assert!(h
            .board
            .comments_on("card1")
            .iter()
            .any(|c| is_claim(&c.text)));

        h.board.clear_failure();
        h.trigger.reap_stale_claims(&());

        assert!(
            h.board
                .comments_on("card1")
                .iter()
                .all(|c| !is_claim(&c.text)),
            "the orphaned marker is pruned by the retry",
        );
        assert!(
            !h.board
                .actions()
                .iter()
                .any(|a| matches!(a, Action::Move { .. })),
            "a card with no lifecycle actions is never moved, saw {:?}",
            h.board.actions(),
        );
        assert_eq!(
            h.journal.calls().last().map(String::as_str),
            Some("release me card1#c1000"),
        );
    }

    #[test]
    fn a_partial_lifecycle_replays_only_the_outstanding_actions() {
        // The remainder is exact, so an action that already landed is never repeated:
        // a three-action `on_done` whose middle action fails leaves the posted comment
        // alone and replays only the move and the label. The comment carries `@{run:…}`
        // interpolation, so a re-post would be visible as a duplicate body.
        let body = "shipped in @{run:duration} — @{run:cost}, @{run:turns} turns";
        let posted = "shipped in 5.00s — $1.50, 3 turns";
        let h = JournalHarness::new(
            cfg(
                1,
                vec![],
                vec![
                    comment_action(body),
                    move_to("Review"),
                    add_label("Shipped"),
                ],
                vec![],
            ),
            "me",
            MockJournal::empty(),
        );
        seed_source_card(&h.board, "card1");
        h.board.set_clock(1000);
        h.board.fail("move card");
        let runner = ScriptRunner::with_facts(RunFacts {
            outcome: Signal::Proceed,
            duration: Duration::from_secs(5),
            cost: 1.5,
            turns: Some(3),
            tokens: None,
            run_name: Some("260826-153328-card-dpCCWvjd-1".into()),
        });
        let clock = FakeClock::interrupting([Tick::Elapsed, Tick::Elapsed, Tick::Interrupted]);
        h.trigger.drive(&runner, &clock, &StopToken::new());

        let posted_count = |h: &JournalHarness| {
            h.board
                .comments_on("card1")
                .iter()
                .filter(|c| c.text == posted)
                .count()
        };
        assert_eq!(
            posted_count(&h),
            1,
            "the first action landed during the run"
        );

        h.board.clear_failure();
        h.trigger.reap_stale_claims(&());

        assert_eq!(
            posted_count(&h),
            1,
            "a comment that already posted is never posted twice",
        );
        assert_eq!(
            h.board.actions(),
            vec![
                Action::Move {
                    card: "card1".into(),
                    list: "Review".into(),
                    position: ListPosition::Top,
                },
                Action::AddLabel {
                    card: "card1".into(),
                    label: "Shipped".into(),
                },
                Action::DeleteComment {
                    card: "card1".into(),
                    comment: "c1000".into(),
                },
            ],
            "only the outstanding suffix is replayed, then the lease",
        );
    }

    #[test]
    fn five_failed_deliveries_return_the_card_to_the_source_list() {
        // An unrecoverable terminal action — a label the board will never accept —
        // cannot be retried forever. After `PENDING_FINISH_TRIES` beats the entry is
        // dropped with one loud line and the card takes the crash-victim reversal, so
        // it ends up in the list the trigger polls where a human sees it.
        //
        // The fault is on `add label`, the one owed action: it is disjoint from the
        // reversal's own `delete comment` / `resolve list` / `move card`, so the
        // give-up's promise ("returning it to …") is actually reachable. A fixture
        // faulting one of those three would assert green over a card that never moved.
        let h = JournalHarness::new(
            cfg(1, vec![], vec![], vec![add_label("Problem")]),
            "me",
            MockJournal::empty(),
        );
        seed_source_card(&h.board, "card1");
        h.board.set_clock(1000);
        h.board.fail("add label"); // held for the whole test
        let clock = FakeClock::interrupting([Tick::Elapsed, Tick::Elapsed, Tick::Interrupted]);
        h.trigger.drive(
            &ScriptRunner::new([Signal::Fault("boom".into())]),
            &clock,
            &StopToken::new(),
        );
        assert_eq!(
            h.journal.calls(),
            vec!["claim me card1#c1000", "abandon me card1#c1000"],
        );

        for _ in 0..PENDING_FINISH_TRIES {
            h.trigger.reap_stale_claims(&());
        }

        let give_ups: Vec<String> = h
            .saw()
            .into_iter()
            .filter(|l| l.contains("giving up on the terminal lifecycle"))
            .collect();
        assert_eq!(
            give_ups,
            vec![
                "afkd: giving up on the terminal lifecycle for card \"Title\" after 5 tries; \
                 returning it to \"Up for Grabs\""
            ],
        );
        assert_eq!(
            h.board.actions().last(),
            Some(&Action::Move {
                card: "card1".into(),
                list: "Up for Grabs".into(),
                position: ListPosition::Bottom,
            }),
            "the give-up ends by handing the card back to the polled list",
        );
        assert_eq!(
            h.journal
                .calls()
                .iter()
                .filter(|c| *c == "release me card1#c1000")
                .count(),
            1,
        );
        assert!(h
            .board
            .comments_on("card1")
            .iter()
            .all(|c| !is_claim(&c.text)));

        // Nothing further is owed, so a sixth reap is silent. `MockBoard::calls()` is
        // cumulative and board-wide, not per key — this fixture's only card is that
        // one, so "no further traffic for that key" reads as "no further traffic".
        let before = h.board.calls();
        h.trigger.reap_stale_claims(&());
        assert_eq!(h.board.calls(), before);
    }

    #[test]
    fn a_second_undelivered_verdict_releases_rather_than_abandoning() {
        // The cross-claim cap. The recovery ends by returning the card to `pick_from`,
        // so the card *will* be re-claimed; without a cap an unrecoverable lifecycle
        // would re-run the whole agent every poll, forever. The two fires carry
        // DIFFERENT journal keys — a re-claim mints a fresh claim comment id — which is
        // exactly what proves the cap is keyed on the card (`unit_thread`) and not on
        // the key.
        let h = JournalHarness::new(
            cfg(1, vec![], vec![move_to("Review")], vec![]),
            "me",
            MockJournal::empty(),
        );
        seed_source_card(&h.board, "card1");
        h.board.seed_comment("card1", "c1", &claim_text("me"), 1);
        h.board.seed_comment("card1", "c2", &claim_text("me"), 2);
        h.board.fail("move card");
        let runner = ScriptRunner::new([Signal::Proceed, Signal::Proceed]);

        for claim_id in ["c1", "c2"] {
            h.trigger.run_unit(
                &runner,
                &StopToken::new(),
                &claimed_unit_with_claim("card1", claim_id),
                &(),
            );
        }

        assert_eq!(
            h.journal.calls(),
            vec!["abandon me card1#c1", "release me card1#c2"],
        );
        assert_eq!(
            h.saw()
                .into_iter()
                .filter(|l| l.contains("failed twice"))
                .collect::<Vec<_>>(),
            vec![
                "afkd: the terminal lifecycle for sl-card1 failed twice; \
                 leaving the claim in place for a human"
            ],
        );
    }

    #[test]
    fn no_journal_means_no_abandon_and_no_added_board_traffic() {
        // The hermetic `validate`/`doctor` build wires no claim journal. `finish` still
        // reports its verdict — the vendor half knows nothing about the journal — but
        // the spine's abandon/release gate is an early return, so nothing is recorded
        // anywhere and the board sees exactly the calls the failing lifecycle makes.
        let h = Harness::new(cfg(1, vec![], vec![move_to("Review")], vec![]), "me");
        seed_source_card(&h.board, "card1");
        h.board
            .seed_comment("card1", "myclaim", &claim_text("me"), 1);
        h.board.fail("move card");

        assert!(
            !h.trigger.units().finish(
                &claimed_unit("card1"),
                &(),
                UnitOutcome::Clean,
                &RunFacts::none(),
                &h.diag,
            ),
            "an undelivered terminal state is reported as such, journal or no journal",
        );

        let after_finish = h.board.calls();
        assert_eq!(
            after_finish,
            vec!["resolve list", "move card", "post comment"],
            "the failed move, then the best-effort watermark — nothing else",
        );
        // No tracker, so nothing to reap and no board call added.
        h.trigger.reap_stale_claims(&());
        assert_eq!(h.board.calls(), after_finish);
    }

    #[test]
    fn a_steady_state_poll_adds_no_board_traffic_per_beat() {
        // The reap runs every beat now instead of once per drive. With an empty victim
        // set that is one journal read and zero board calls, so an idle poll costs
        // three requests flat: the parked scan's whole-board read, then the list
        // resolve and the card read.
        //
        // The parked scan's floor is the point. Nothing is badged, so it stops at that
        // one small `fields=name,labels` read — no `read card`, and no `resolve member`
        // either (afkd's own id is resolved lazily, only once a badged card exists).
        // That is what a comment-based park would have cost every card's whole thread
        // for.
        let h = JournalHarness::new(cfg(1, vec![], vec![], vec![]), "me", MockJournal::empty());
        h.board.add_list("Up for Grabs");
        let clock = FakeClock::interrupting([
            Tick::Elapsed,
            Tick::Elapsed,
            Tick::Elapsed,
            Tick::Elapsed,
            Tick::Interrupted,
        ]);

        h.trigger
            .drive(&ScriptRunner::new([]), &clock, &StopToken::new());

        assert_eq!(
            h.board.calls(),
            ["board cards", "resolve list", "list cards"].repeat(4),
            "four idle beats, three calls each",
        );
        assert!(
            h.board.card_reads().is_empty(),
            "an idle beat reads no card in full"
        );
        assert!(
            h.journal.calls().is_empty(),
            "nothing claimed, nothing owed"
        );
    }

    // --- The `require_label` intake gate ---

    /// The base config with the label intake gate set to `label`.
    fn labelled_cfg(label: &str) -> BoardConfig {
        BoardConfig {
            require_label: Some(label.to_string()),
            ..cfg(1, vec![], vec![], vec![])
        }
    }

    #[test]
    fn require_label_claims_only_a_labelled_card() {
        // Selection is *first eligible* by label: the unlabelled head card is scanned
        // past and the first card carrying the named label is claimed — the label
        // mirror of `require_member`'s first-eligible scan.
        let h = Harness::new(labelled_cfg("Redo"), "me");
        seed_source_card(&h.board, "card1");
        h.board.add_card("Up for Grabs", "card2", "Second", "Body");
        h.board.seed_card_label("card2", "Redo");
        h.board.set_clock(1000);
        let clock = FakeClock::interrupting([Tick::Elapsed]); // the settle wait

        let unit = h
            .trigger
            .poll(&(), &clock, &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("claimed");
        assert_eq!(unit.card.id, "card2");
        // The gate runs strictly before the claim is posted, so the skipped card
        // never receives a claim comment.
        assert!(h.board.comments_on("card1").is_empty());
    }

    #[test]
    fn require_label_with_no_labelled_card_claims_nothing() {
        // No card carries the label ⇒ nothing eligible this poll, not a board error,
        // and no comment posted on any card.
        // Kept alongside `require_member_with_no_eligible_card_claims_nothing`, whose
        // assertions are the same: the gate under test here is `require_label`, and
        // each gate needs its own proof that an empty eligible set is not an error.
        let h = Harness::new(labelled_cfg("Redo"), "me");
        seed_source_card(&h.board, "card1");
        h.board.add_card("Up for Grabs", "card2", "Second", "Body");
        h.board.set_clock(1000);
        let clock = FakeClock::interrupting([Tick::Elapsed]);

        let claimed = h
            .trigger
            .units()
            .try_claim_next(&(), &h.diag, &clock, &StopToken::new())
            .expect("an empty eligible set is not an error");
        assert!(claimed.is_none());
        assert!(h.board.comments_on("card1").is_empty());
        assert!(h.board.comments_on("card2").is_empty());
    }

    #[test]
    fn require_label_and_require_member_both_must_hold() {
        // Both gates set ⇒ both must hold: a card with only the label and a card with
        // only the member are each scanned past; only the card carrying both is claimed.
        let both_cfg = BoardConfig {
            require_member: Some(MemberRef::SelfMember),
            require_label: Some("Redo".into()),
            ..cfg(1, vec![], vec![], vec![])
        };
        let h = Harness::new(both_cfg, "me");
        seed_source_card(&h.board, "label-only");
        h.board.seed_card_label("label-only", "Redo");
        h.board.add_card("Up for Grabs", "member-only", "M", "Body");
        h.board.seed_card_member("member-only", SELF_ID);
        h.board.add_card("Up for Grabs", "both", "B", "Body");
        h.board.seed_card_member("both", SELF_ID);
        h.board.seed_card_label("both", "Redo");
        h.board.set_clock(1000);
        let clock = FakeClock::interrupting([Tick::Elapsed]);

        let unit = h
            .trigger
            .poll(&(), &clock, &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("claimed");
        assert_eq!(unit.card.id, "both");
        assert!(h.board.comments_on("label-only").is_empty());
        assert!(h.board.comments_on("member-only").is_empty());
    }

    #[test]
    fn on_claim_remove_label_clears_the_gate_label() {
        // The headline round-trip: a service gated by `require_label "Redo"` whose
        // `on_claim { remove_label "Redo" }` clears the ready flag on pick, so the
        // card must be re-marked ready before it builds again. The claim lands on
        // the labelled card, the removal is recorded, and the label is gone from
        // the board's view of the card afterward.
        let cfg = BoardConfig {
            require_label: Some("Redo".into()),
            ..cfg(1, vec![remove_label("Redo")], vec![], vec![])
        };
        let h = Harness::new(cfg, "me");
        seed_source_card(&h.board, "card1");
        h.board.seed_card_label("card1", "Redo");
        h.board.set_clock(1000);
        let clock = FakeClock::interrupting([Tick::Elapsed]); // the settle wait

        let unit = h
            .trigger
            .poll(&(), &clock, &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("claimed");
        assert_eq!(unit.card.id, "card1");
        assert!(
            h.board.actions().iter().any(
                |a| matches!(a, Action::RemoveLabel { card, label } if card == "card1" && label == "Redo")
            ),
            "on_claim must remove the gate label, saw {:?}",
            h.board.actions(),
        );
        // The board no longer reports the card carrying the gate label.
        let cards = h.board.list_cards("Up for Grabs").unwrap();
        let card = cards
            .iter()
            .find(|c| c.id == "card1")
            .expect("card present");
        assert!(
            !card.labels.iter().any(|l| l == "Redo"),
            "the gate label should be cleared, saw {:?}",
            card.labels,
        );
    }

    // --- The `without_label` negative intake gate ---

    #[test]
    fn without_label_skips_a_carrying_card() {
        // The deny mirror of `require_label`: the head card carries the excluded label
        // and is scanned past; the first clean card under it is claimed. The skipped
        // card is never commented on (the gate runs before the claim post).
        let cfg = BoardConfig {
            without_label: vec!["Hold".into()],
            ..cfg(1, vec![], vec![], vec![])
        };
        let h = Harness::new(cfg, "me");
        seed_source_card(&h.board, "card1");
        h.board.seed_card_label("card1", "Hold");
        h.board.add_card("Up for Grabs", "card2", "Second", "Body");
        h.board.set_clock(1000);
        let clock = FakeClock::interrupting([Tick::Elapsed]); // the settle wait

        let unit = h
            .trigger
            .poll(&(), &clock, &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("claimed");
        assert_eq!(unit.card.id, "card2");
        assert!(h.board.comments_on("card1").is_empty());
    }

    #[test]
    fn without_label_wins_over_require_label() {
        let cfg = BoardConfig {
            require_label: Some("Redo".into()),
            without_label: vec!["Hold".into()],
            ..cfg(1, vec![], vec![], vec![])
        };
        let h = Harness::new(cfg, "me");
        seed_source_card(&h.board, "both");
        h.board.seed_card_label("both", "Redo");
        h.board.seed_card_label("both", "Hold");
        h.board.add_card("Up for Grabs", "redo-only", "R", "Body");
        h.board.seed_card_label("redo-only", "Redo");
        h.board.set_clock(1000);
        let clock = FakeClock::interrupting([Tick::Elapsed]);

        let unit = h
            .trigger
            .poll(&(), &clock, &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("claimed");
        assert_eq!(unit.card.id, "redo-only");
        assert!(h.board.comments_on("both").is_empty());
    }

    #[test]
    fn without_label_excludes_any_of_many() {
        // The gate accepts many labels and excludes a card carrying *any* of them: a
        // card labelled "WIP" is skipped, and the clean card under it is claimed.
        let cfg = BoardConfig {
            without_label: vec!["Hold".into(), "WIP".into()],
            ..cfg(1, vec![], vec![], vec![])
        };
        let h = Harness::new(cfg, "me");
        seed_source_card(&h.board, "wip");
        h.board.seed_card_label("wip", "WIP");
        h.board.add_card("Up for Grabs", "clean", "C", "Body");
        h.board.set_clock(1000);
        let clock = FakeClock::interrupting([Tick::Elapsed]);

        let unit = h
            .trigger
            .poll(&(), &clock, &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("claimed");
        assert_eq!(unit.card.id, "clean");
        assert!(h.board.comments_on("wip").is_empty());
    }

    // --- The `min_age` age intake gate ---

    /// The base config with the age gate set to `min_age`.
    fn min_age_cfg(min_age: Duration) -> BoardConfig {
        BoardConfig {
            min_age,
            ..cfg(1, vec![], vec![], vec![])
        }
    }

    /// A creation time `secs` seconds before real now. The gate reads the host
    /// clock directly (there is no seam for "what epoch second is it"), so the
    /// tests date their *cards* against that same clock rather than fake one:
    /// the margins are minutes against a test that runs in milliseconds, and
    /// nothing sleeps.
    fn born_ago(secs: u64) -> Option<SystemTime> {
        Some(SystemTime::now() - Duration::from_secs(secs))
    }

    /// The epoch second `ago` seconds before real now — a *comment* post time dated
    /// against the host clock, for the same reason `born_ago` dates a card against
    /// it: [`has_live_claim`] reads [`SystemTime::now`], so the usual
    /// `seed_comment(.., 500)` is ~56 years old to it and reads as stale. A claim
    /// that must be **live** to the gate has to be seeded off the real clock.
    fn live_secs(ago: u64) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            - ago
    }

    /// Ten minutes, the threshold every test below is judged against.
    const TEN_MINUTES: Duration = Duration::from_secs(600);

    #[test]
    fn min_age_unset_reads_no_creation_time() {
        // Omitting the key leaves the poll path exactly as it was: the head card is
        // claimed without the gate ever looking at a creation time — even for a card
        // the board dated with nothing, which is the one case that would otherwise
        // have to buy a `card_created_at` request.
        let h = Harness::new(cfg(1, vec![], vec![], vec![]), "me");
        seed_source_card(&h.board, "card1");
        h.board.seed_card_created_at("card1", None);
        h.board.seed_card_created_action("card1", SystemTime::now());
        h.board.set_clock(1000);
        let clock = FakeClock::interrupting([Tick::Elapsed]); // the settle wait

        let unit = h
            .trigger
            .poll(&(), &clock, &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("claimed");
        assert_eq!(unit.card.id, "card1");
        assert_eq!(h.board.created_at_calls(), 0);
    }

    #[test]
    fn a_card_younger_than_min_age_is_not_claimed_or_written_to() {
        // The headline: a card a minute old under `min_age 10m` is left completely
        // alone — no claim comment, no `on_claim` move, no board mutation at all,
        // because the gate runs strictly before the claim is posted. Once it crosses
        // the threshold the very next poll claims it, lifecycle and all.
        let cfg = BoardConfig {
            min_age: TEN_MINUTES,
            ..cfg(1, vec![move_to("In Progress")], vec![], vec![])
        };
        let h = Harness::new(cfg, "me");
        seed_source_card(&h.board, "card1");
        h.board.seed_card_created_at("card1", born_ago(60));
        h.board.set_clock(1000);
        let clock = FakeClock::interrupting([Tick::Elapsed]); // only the firing poll waits

        let claimed = h
            .trigger
            .units()
            .try_claim_next(&(), &h.diag, &clock, &StopToken::new())
            .expect("a card that is merely young is not an error");
        assert!(claimed.is_none());
        assert!(h.board.comments_on("card1").is_empty(), "no claim comment");
        assert_eq!(h.board.actions(), vec![], "no lifecycle action");
        // The board dated the card for free, so the gate bought no extra request.
        assert_eq!(h.board.created_at_calls(), 0);

        // The same card, now past the threshold.
        h.board.seed_card_created_at("card1", born_ago(660));
        let unit = h
            .trigger
            .poll(&(), &clock, &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("claimed");
        assert_eq!(unit.card.id, "card1");
        assert!(h
            .board
            .actions()
            .iter()
            .any(|a| matches!(a, Action::Move { list, .. } if list == "In Progress")));
    }

    #[test]
    fn a_card_dated_in_the_future_is_treated_as_newborn() {
        // Board/host clock skew can date a card ahead of now. `age_of` saturates at
        // zero rather than wrapping, so such a card reads as newborn (held back)
        // instead of as 584 billion years old (claimed at once).
        let h = Harness::new(min_age_cfg(TEN_MINUTES), "me");
        seed_source_card(&h.board, "card1");
        h.board
            .seed_card_created_at("card1", Some(SystemTime::now() + Duration::from_secs(3600)));
        h.board.set_clock(1000);
        let clock = FakeClock::interrupting([Tick::Elapsed]);

        assert!(h
            .trigger
            .units()
            .try_claim_next(&(), &h.diag, &clock, &StopToken::new())
            .expect("not an error")
            .is_none());
        assert!(h.board.comments_on("card1").is_empty());
    }

    #[test]
    fn a_young_head_card_does_not_block_an_older_one() {
        // The gate is a *skip*, not a stop: the freshly-typed card at the head of the
        // list is scanned past and the settled card under it is claimed in that same
        // poll — the head-of-line-blocking shape every other intake gate scans past.
        let h = Harness::new(min_age_cfg(TEN_MINUTES), "me");
        seed_source_card(&h.board, "fresh");
        h.board
            .add_card("Up for Grabs", "settled", "Second", "Body");
        h.board.seed_card_created_at("fresh", born_ago(5));
        h.board.seed_card_created_at("settled", born_ago(3600));
        h.board.set_clock(1000);
        let clock = FakeClock::interrupting([Tick::Elapsed]);

        let unit = h
            .trigger
            .poll(&(), &clock, &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("claimed");
        assert_eq!(unit.card.id, "settled");
        assert!(h.board.comments_on("fresh").is_empty());
    }

    #[test]
    fn an_old_card_with_a_fresh_comment_is_still_claimed() {
        // `min_age` is card age, not an activity debounce, and it never delays the
        // `discuss_with` tail: an hour-old grooming card whose newest comment landed
        // two seconds ago is claimed at once. Activity does not reset the age.
        let h = Harness::new(
            BoardConfig {
                min_age: TEN_MINUTES,
                ..discuss_cfg(DiscussWith::Anyone)
            },
            "me",
        );
        seed_source_card(&h.board, "card1");
        h.board.seed_card_created_at("card1", born_ago(3600));
        // afkd answered ten seconds ago; the human replied two seconds ago, so the
        // tail is open on a card whose newest activity is seconds old.
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        h.board
            .seed_comment_by("card1", "a1", "answered", SELF_ID, now_secs - 10);
        h.board
            .seed_comment_by("card1", "h1", "one more thing", "human", now_secs - 2);
        h.board.set_clock(now_secs);
        let clock = FakeClock::interrupting([Tick::Elapsed]);

        let unit = h
            .trigger
            .poll(&(), &clock, &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("claimed");
        assert_eq!(unit.card.id, "card1");
    }

    #[test]
    fn min_age_composes_with_the_other_gates() {
        // Every gate must pass. Four cards, each failing exactly one of them — young,
        // unlabelled, denied, unassigned — plus the one that passes all four; only
        // that last is claimed, and none of the others is commented on.
        let cfg = BoardConfig {
            require_member: Some(MemberRef::SelfMember),
            require_label: Some("ready".into()),
            without_label: vec!["blocked".into()],
            min_age: TEN_MINUTES,
            ..cfg(1, vec![], vec![], vec![])
        };
        let h = Harness::new(cfg, "me");
        h.board.add_list("Up for Grabs");
        for (id, age, labels, assigned) in [
            ("young", 30, vec!["ready"], true),
            ("unlabelled", 3600, vec![], true),
            ("denied", 3600, vec!["ready", "blocked"], true),
            ("unassigned", 3600, vec!["ready"], false),
            ("eligible", 3600, vec!["ready"], true),
        ] {
            h.board.add_card("Up for Grabs", id, "Title", "Body");
            h.board.seed_card_created_at(id, born_ago(age));
            for label in labels {
                h.board.seed_card_label(id, label);
            }
            if assigned {
                h.board.seed_card_member(id, SELF_ID);
            }
        }
        h.board.set_clock(1000);
        let clock = FakeClock::interrupting([Tick::Elapsed]);

        let unit = h
            .trigger
            .poll(&(), &clock, &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("claimed");
        assert_eq!(unit.card.id, "eligible");
        for skipped in ["young", "unlabelled", "denied", "unassigned"] {
            assert!(
                h.board.comments_on(skipped).is_empty(),
                "{skipped} must not be written to"
            );
        }
    }

    #[test]
    fn a_card_held_back_by_age_costs_no_comment_read() {
        // The gate sits above the `discuss_with` arm, which costs a `card_comments`
        // round-trip per card. Failing that read proves the ordering: had the age gate
        // run second, this poll would have errored instead of quietly claiming nothing.
        let h = Harness::new(
            BoardConfig {
                min_age: TEN_MINUTES,
                ..discuss_cfg(DiscussWith::Anyone)
            },
            "me",
        );
        seed_source_card(&h.board, "card1");
        h.board.seed_card_created_at("card1", born_ago(60));
        h.board.set_clock(1000);
        h.board.fail("read comments");
        let clock = FakeClock::interrupting([Tick::Elapsed]);

        let claimed = h
            .trigger
            .units()
            .try_claim_next(&(), &h.diag, &clock, &StopToken::new())
            .expect("the comment read must never happen");
        assert!(claimed.is_none());
    }

    #[test]
    fn an_undated_card_is_judged_by_asking_the_board() {
        // Route 2: a card whose id carried no creation time is judged from the board's
        // own record of the creation — one request, for that card, that poll — and it
        // decides young/old exactly the way the free route does.
        for (age, claimed) in [(60, false), (660, true)] {
            let h = Harness::new(min_age_cfg(TEN_MINUTES), "me");
            seed_source_card(&h.board, "card1");
            h.board.seed_card_created_at("card1", None);
            h.board
                .seed_card_created_action("card1", SystemTime::now() - Duration::from_secs(age));
            h.board.set_clock(1000);
            let clock = FakeClock::interrupting([Tick::Elapsed]);

            let picked = h
                .trigger
                .units()
                .try_claim_next(&(), &h.diag, &clock, &StopToken::new())
                .expect("not an error")
                .is_some();
            assert_eq!(picked, claimed, "a {age}s-old card");
            assert_eq!(h.board.created_at_calls(), 1, "asked once, for that card");
        }
    }

    #[test]
    fn a_failed_creation_read_surfaces_as_a_board_error() {
        // The board being unreachable is not the card being odd: the fallback read's
        // failure propagates like any other board fault — the poll logs it with its
        // stage and claims nothing, rather than the card failing open into a claim.
        let h = DiagHarness::new(min_age_cfg(TEN_MINUTES), "me");
        seed_source_card(&h.board, "card1");
        h.board.seed_card_created_at("card1", None);
        h.board.fail("read card created");
        let clock = FakeClock::interrupting([Tick::Elapsed]);
        let stop = StopToken::new();

        let Err(ClaimFault::Transient(err)) =
            h.trigger
                .units()
                .try_claim_next(&(), &h.diag, &clock, &stop)
        else {
            panic!("a board fault is a transient error, not an eligible card");
        };
        assert_eq!(err.stage(), "read card created");
        assert!(h
            .trigger
            .poll(&(), &clock, &stop)
            .expect("no fatal claim verdict")
            .is_none());
        assert_eq!(
            stderr_lines(&h),
            ["afkd: trello read card created: no response (mock failure)"]
        );
        assert!(h.board.comments_on("card1").is_empty());
    }

    // --- The `discuss_with` grooming gate ---

    /// The base config with the grooming gate set to `dw` (and no `require_member`).
    fn discuss_cfg(dw: DiscussWith) -> BoardConfig {
        BoardConfig {
            discuss_with: Some(dw),
            ..cfg(1, vec![], vec![], vec![])
        }
    }

    #[test]
    fn discuss_anyone_fires_on_first_sight() {
        // afkd has never commented, so the whole thread is the tail: a lone human
        // comment (author != self) makes the freshly-assigned card groomable at once.
        let h = Harness::new(discuss_cfg(DiscussWith::Anyone), "me");
        seed_source_card(&h.board, "card1");
        h.board
            .seed_comment_by("card1", "h1", "please groom this", "human", 100);
        h.board.set_clock(1000);
        let clock = FakeClock::interrupting([Tick::Elapsed]);

        let unit = h
            .trigger
            .poll(&(), &clock, &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("claimed");
        assert_eq!(unit.card.id, "card1");
    }

    #[test]
    fn discuss_anyone_stays_quiet_after_afkd_then_refires() {
        // With afkd's own comment newer than the human's, the tail is empty and the
        // card is not re-claimed across repeated polls; a newer human comment reopens
        // the tail and it fires again.
        let h = Harness::new(discuss_cfg(DiscussWith::Anyone), "me");
        seed_source_card(&h.board, "card1");
        h.board
            .seed_comment_by("card1", "h1", "first ask", "human", 100);
        h.board
            .seed_comment_by("card1", "a1", "answered", SELF_ID, 200);
        h.board.set_clock(1000);
        // Only the firing poll reaches the settle wait; a skipped poll returns before it.
        let clock = FakeClock::interrupting([Tick::Elapsed]);
        let stop = StopToken::new();

        assert!(
            h.trigger
                .poll(&(), &clock, &stop)
                .expect("no fatal claim verdict")
                .is_none(),
            "quiet poll 1"
        );
        assert!(
            h.trigger
                .poll(&(), &clock, &stop)
                .expect("no fatal claim verdict")
                .is_none(),
            "quiet poll 2"
        );
        // A newer allowed comment lands, after afkd's last word.
        h.board
            .seed_comment_by("card1", "h2", "one more thing", "human", 300);
        let unit = h
            .trigger
            .poll(&(), &clock, &stop)
            .expect("no fatal claim verdict")
            .expect("refires");
        assert_eq!(unit.card.id, "card1");
    }

    #[test]
    fn discuss_anyone_collapses_multiple_human_comments() {
        // Two human comments in one tail are a single turn: one poll claims the card
        // exactly once, and once afkd's claim (its own comment) bounds the tail the
        // card goes quiet rather than re-firing per human comment.
        let h = Harness::new(discuss_cfg(DiscussWith::Anyone), "me");
        seed_source_card(&h.board, "card1");
        h.board
            .seed_comment_by("card1", "h1", "point one", "human", 100);
        h.board
            .seed_comment_by("card1", "h2", "point two", "human", 200);
        h.board.set_clock(1000);
        let clock = FakeClock::interrupting([Tick::Elapsed]);
        let stop = StopToken::new();

        let unit = h
            .trigger
            .poll(&(), &clock, &stop)
            .expect("no fatal claim verdict")
            .expect("claims once");
        assert_eq!(unit.card.id, "card1");
        // The claim afkd just posted (author self, t=1000) now bounds the tail, so a
        // second poll collapses the two humans into the one turn already taken.
        assert!(
            h.trigger
                .poll(&(), &clock, &stop)
                .expect("no fatal claim verdict")
                .is_none(),
            "both human comments were the one turn"
        );
    }

    #[test]
    fn discuss_whitelist_only_named_author_fires_after_first_sight() {
        // `discuss_with alice`, once afkd has already spoken (a self-comment at t=50
        // bounds the tail, so this is the post-first-sight allow-list rule, not first
        // sight): only alice's later comment drives the card. bob's does not; alice's
        // does; and bob-after-alice still fires (the whole tail is scanned, not just
        // the newest comment). First sight is exercised separately below.
        let discuss_alice = || DiscussWith::Members(vec![MemberRef::Username("alice".into())]);
        let harness = || {
            let h = Harness::new(discuss_cfg(discuss_alice()), "me");
            h.board.seed_board_member("alice", "ma");
            h.board.seed_board_member("bob", "mb");
            seed_source_card(&h.board, "card1");
            // afkd's own earlier comment sets the tail boundary, so the allow-list —
            // not first sight — decides whether a later human comment re-fires.
            h.board
                .seed_comment_by("card1", "self1", "groomed", SELF_ID, 50);
            h.board.set_clock(1000);
            h
        };
        let clock = || FakeClock::interrupting([Tick::Elapsed]);

        // bob alone: disallowed author ⇒ no claim.
        let bob = harness();
        bob.board
            .seed_comment_by("card1", "b1", "bob says", "mb", 100);
        assert!(
            bob.trigger
                .poll(&(), &clock(), &StopToken::new())
                .expect("no fatal claim verdict")
                .is_none(),
            "a disallowed author does not fire the gate"
        );

        // alice alone: allowed author ⇒ claim.
        let alice = harness();
        alice
            .board
            .seed_comment_by("card1", "a1", "alice says", "ma", 100);
        assert_eq!(
            alice
                .trigger
                .poll(&(), &clock(), &StopToken::new())
                .expect("no fatal claim verdict")
                .expect("alice fires")
                .card
                .id,
            "card1"
        );

        // bob after alice: alice's still-unanswered comment is found by scanning the
        // whole tail, so bob's later comment does not mask it.
        let both = harness();
        both.board
            .seed_comment_by("card1", "a1", "alice says", "ma", 100);
        both.board
            .seed_comment_by("card1", "b1", "bob says", "mb", 200);
        assert_eq!(
            both.trigger
                .poll(&(), &clock(), &StopToken::new())
                .expect("no fatal claim verdict")
                .expect("bob-after-alice still fires")
                .card
                .id,
            "card1"
        );
    }

    #[test]
    fn discuss_anyone_fires_on_first_sight_with_zero_comments() {
        // Assignment is the opt-in: a freshly-assigned card with a description and no
        // comments at all is groomed on the next poll, without waiting for a human.
        let h = Harness::new(discuss_cfg(DiscussWith::Anyone), "me");
        seed_source_card(&h.board, "card1");
        h.board.set_clock(1000);
        let clock = FakeClock::interrupting([Tick::Elapsed]);

        let unit = h
            .trigger
            .poll(&(), &clock, &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("claimed");
        assert_eq!(unit.card.id, "card1");
    }

    #[test]
    fn discuss_named_list_fires_on_first_sight_with_zero_comments() {
        // A named `discuss_with` list behaves identically to `anyone` on first sight:
        // afkd has never commented, so the zero-comment card fires regardless of the
        // allow-list.
        let discuss_alice = DiscussWith::Members(vec![MemberRef::Username("alice".into())]);
        let h = Harness::new(discuss_cfg(discuss_alice), "me");
        h.board.seed_board_member("alice", "ma");
        seed_source_card(&h.board, "card1");
        h.board.set_clock(1000);
        let clock = FakeClock::interrupting([Tick::Elapsed]);

        let unit = h
            .trigger
            .poll(&(), &clock, &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("claimed");
        assert_eq!(unit.card.id, "card1");
    }

    #[test]
    fn discuss_named_list_fires_on_first_sight_despite_disallowed_comment() {
        // The allow-list is bypassed on first sight: with only a disallowed author's
        // comment and no afkd comment, the card is still freshly-assigned and fires.
        // This is the edge the first-sight arm introduces — a re-imposition of "named
        // lists still need an allowed comment on first sight" would break it.
        let discuss_alice = DiscussWith::Members(vec![MemberRef::Username("alice".into())]);
        let h = Harness::new(discuss_cfg(discuss_alice), "me");
        h.board.seed_board_member("alice", "ma");
        h.board.seed_board_member("bob", "mb");
        seed_source_card(&h.board, "card1");
        h.board
            .seed_comment_by("card1", "b1", "bob says", "mb", 100);
        h.board.set_clock(1000);
        let clock = FakeClock::interrupting([Tick::Elapsed]);

        let unit = h
            .trigger
            .poll(&(), &clock, &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("claimed");
        assert_eq!(unit.card.id, "card1");
    }

    #[test]
    fn discuss_self_authored_comment_does_not_refire() {
        // The tail boundary is decided by comment author, not marker text: a comment
        // posted as self (here carrying NO afkd marker) still bounds the tail, so an
        // older human comment behind it does not re-fire the card.
        let h = Harness::new(discuss_cfg(DiscussWith::Anyone), "me");
        seed_source_card(&h.board, "card1");
        h.board
            .seed_comment_by("card1", "h1", "earlier ask", "human", 100);
        h.board
            .seed_comment_by("card1", "self1", "a bare self comment", SELF_ID, 200);
        h.board.set_clock(1000);
        let clock = FakeClock::interrupting([Tick::Elapsed]);

        assert!(
            h.trigger
                .poll(&(), &clock, &StopToken::new())
                .expect("no fatal claim verdict")
                .is_none(),
            "a self-authored comment bounds the tail even without a marker"
        );
    }

    /// The grooming wedge's own comment shape (afkd card 794), with the tail comment
    /// left to the caller: afkd's earlier grooming reply at t=50 — which is what makes
    /// the *boundary* arm the one under test rather than first sight — the human's
    /// go-ahead at t=195, and one afkd-authored marker at t=200.
    ///
    /// `set_clock(5000)` is load-bearing, not decoration. It puts the marker ~56 years
    /// in the past to the wall clock, so it is stale to [`has_live_claim`] and the card
    /// is scanned through to the claim, which is the arm these tests are about. A
    /// marker still inside `CLAIM_LIFETIME` would instead be stepped over by that gate
    /// — silently, with nothing written to the card at all. Either way the wedge is
    /// the *stale* orphan, which held afkd card 794 for days, not seconds.
    fn wedged_grooming_card(tail: &str) -> Harness {
        let h = Harness::new(discuss_cfg(DiscussWith::Anyone), "me");
        seed_source_card(&h.board, "card1");
        h.board.seed_comment_by(
            "card1",
            "self1",
            "two questions, then:\n\n1. 看起来不对 — is §2's boundary the watermark?\n\
             2. or afkd's last reply? 🙂\n",
            SELF_ID,
            50,
        );
        h.board
            .seed_comment_by("card1", "h1", "ok finalize", "human", 195);
        h.board
            .seed_comment_by("card1", "orphan", tail, SELF_ID, 200);
        h.board.set_clock(5000);
        h
    }

    #[test]
    fn discuss_orphaned_claim_marker_does_not_bound_the_tail() {
        // The wedge itself: a run whose lease release never reached the board left its
        // `[afkd-claim]` comment behind. Keyed on author alone that orphan becomes the
        // tail boundary, so the human's "ok finalize" five seconds older sits behind it
        // and the card silently stops being picked — no label, no move, nothing logged.
        // Exempting the claim marker puts the boundary back at afkd's real last word
        // (t=50), and the comment at t=195 fires the card.
        let h = wedged_grooming_card(&claim_text("me"));
        let clock = FakeClock::interrupting([Tick::Elapsed]);

        let unit = h
            .trigger
            .poll(&(), &clock, &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("an aged-out orphan bounds nothing");
        assert_eq!(unit.card.id, "card1");
    }

    #[test]
    fn discuss_attempt_marker_still_bounds_the_tail() {
        // The negative that pins "only the claim marker is exempt". A faulted grooming
        // turn posts an `[afkd-attempt]` marker and NO backstop —
        // `post_backstop_if_silent` counts the marker as speech — so exempting that one
        // too would re-fire the card on the same unanswered comment every poll, which
        // is the loop the backstop exists to prevent. Same fixture, same clock: the
        // marker's text is the only difference.
        let h = wedged_grooming_card(&attempt_text(1, 1, "cargo test: 3 failed"));
        let clock = FakeClock::interrupting([Tick::Elapsed]);

        assert!(
            h.trigger
                .poll(&(), &clock, &StopToken::new())
                .expect("no fatal claim verdict")
                .is_none(),
            "an attempt marker is afkd speech and still bounds the tail",
        );
        assert!(
            h.board
                .comments_on("card1")
                .iter()
                .all(|c| !is_claim(&c.text)),
            "the gate runs before the claim, so a skipped card is never commented on",
        );
    }

    #[test]
    fn discuss_gate_reads_nothing_when_unset() {
        // Regression: with `discuss_with` unset the head card is still claimed and
        // nothing is resolved (no self lookup, no per-candidate comment read) — the
        // default path carries no added board traffic.
        let h = Harness::new(cfg(1, vec![], vec![], vec![]), "me");
        seed_source_card(&h.board, "card1");
        h.board.set_clock(1000);
        let clock = FakeClock::interrupting([Tick::Elapsed]);

        let unit = h
            .trigger
            .poll(&(), &clock, &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("claimed");
        assert_eq!(unit.card.id, "card1");
        assert_eq!(h.board.resolve_count(), 0);
    }

    // --- The nested-comment poll: `discuss_with` off the card list ---

    /// A groomed thread as it really reads: multi-line with a blank line and
    /// trailing spaces, CJK + an emoji + an em dash, and its own `**` markup.
    const HUMAN_ASK: &str =
        "please groom this\n\n  看起来不对 🚨 — the **bold** claim in §2 is wrong  ";

    /// The shared fixture: one grooming board, seeded identically whether or not
    /// the board nests each card's comments into the poll's own answer. Five cards
    /// in list order, covering every `discuss_with` verdict —
    ///
    /// - `quiet`: afkd spoke last ⇒ no fire;
    /// - `fresh`: no comments at all ⇒ first sight, fires;
    /// - `answered`: an allowed author after afkd's last ⇒ fires;
    /// - `stranger`: a *disallowed* author after afkd's last ⇒ no fire (its comment
    ///   is the empty string, the body a naive "did anyone speak" test would miss);
    /// - `tail`: allowed then disallowed after afkd's last ⇒ fires, because the whole
    ///   tail is scanned rather than only its newest comment.
    ///
    /// `nest` is the only difference between the two boards, which is what makes the
    /// parity assertion below about the nesting and nothing else.
    fn groomable_board(nest: bool) -> Harness {
        let discuss_alice = DiscussWith::Members(vec![MemberRef::Username("alice".into())]);
        let h = Harness::new(discuss_cfg(discuss_alice), "me");
        h.board.seed_board_member("alice", "ma");
        h.board.seed_board_member("bob", "mb");
        h.board.add_list("Up for Grabs");
        h.board.add_list("In Progress");
        h.board.add_list("Review");
        for id in ["quiet", "fresh", "answered", "stranger", "tail"] {
            h.board
                .add_card("Up for Grabs", id, "Fix \"the\" café — 修复", "Body");
            if nest {
                h.board.nest_comments(id);
            }
        }
        h.board
            .seed_comment_by("quiet", "q-h", HUMAN_ASK, "ma", 100);
        h.board
            .seed_comment_by("quiet", "q-a", "groomed, see above", SELF_ID, 200);
        h.board
            .seed_comment_by("answered", "an-a", "groomed once", SELF_ID, 100);
        h.board
            .seed_comment_by("answered", "an-h", HUMAN_ASK, "ma", 300);
        h.board
            .seed_comment_by("stranger", "st-a", "groomed once", SELF_ID, 100);
        h.board.seed_comment_by("stranger", "st-b", "", "mb", 300);
        h.board
            .seed_comment_by("tail", "t-a", "groomed once", SELF_ID, 100);
        h.board
            .seed_comment_by("tail", "t-alice", HUMAN_ASK, "ma", 200);
        h.board
            .seed_comment_by("tail", "t-bob", "+1 from me", "mb", 300);
        h.board.set_clock(1000);
        h
    }

    /// The cards `polls` successive polls claim, in order. Each claimed card's turn is
    /// then ended the way [`ForgeUnits::finish`] ends one on the grooming path — the
    /// lease released, and afkd left the last speaker by the backstop — so a card is
    /// claimed at most once and the sequence walks the eligible cards in list order.
    ///
    /// Both halves are load-bearing, and neither can be dropped for the other: the
    /// claim marker is *not* speech (an orphaned one must not bound a tail), so only
    /// the backstop stops a re-claim; and the marker outlives `CLAIM_LIFETIME` on the
    /// mock board, so only the release stops the next poll losing its own claim race.
    fn claim_sequence(h: &Harness, polls: usize) -> Vec<String> {
        let clock = FakeClock::interrupting([Tick::Elapsed; 8]);
        let stop = StopToken::new();
        (0..polls)
            .filter_map(|_| {
                let unit = h
                    .trigger
                    .poll(&(), &clock, &stop)
                    .expect("no fatal claim verdict")?;
                h.board
                    .delete_comment(&unit.card.id, &unit.claim_id)
                    .expect("the lease releases");
                h.board.seed_comment_by(
                    &unit.card.id,
                    &format!("bs-{}", unit.card.id),
                    "afkd: groomed, nothing further from me",
                    SELF_ID,
                    4000,
                );
                Some(unit.card.id)
            })
            .collect()
    }

    /// The board calls a poll made *before* it posted its claim — the scan's own
    /// traffic, without the claim/settle/re-read every claim path pays regardless.
    fn calls_before_the_claim(board: &MockBoard) -> Vec<&'static str> {
        let calls = board.calls();
        match calls.iter().position(|c| *c == "post comment") {
            Some(at) => calls[..at].to_vec(),
            None => calls,
        }
    }

    /// The `discuss_with anyone` shape over a five-card list with afkd last on
    /// every card, so the poll claims nothing and the call log is the scan's alone.
    fn all_quiet_board(nest: bool) -> Harness {
        let h = Harness::new(discuss_cfg(DiscussWith::Anyone), "me");
        h.board.add_list("Up for Grabs");
        for n in 1..=5 {
            let id = format!("card{n}");
            h.board.add_card("Up for Grabs", &id, "Fix 修复", "Body");
            h.board
                .seed_comment_by(&id, &format!("h{n}"), HUMAN_ASK, "human", 100);
            h.board
                .seed_comment_by(&id, &format!("a{n}"), "groomed", SELF_ID, 200);
            if nest {
                h.board.nest_comments(&id);
            }
        }
        h.board.set_clock(1000);
        h
    }

    #[test]
    fn a_discuss_poll_over_a_nested_list_reads_no_card_comments() {
        // The whole point of the nesting: a five-card `discuss_with` list costs the
        // poll two board calls, not seven. The delta is asserted rather than a bare
        // number — the same fixture without the nesting shows the five per-card
        // reads it replaces. The live-claim gate reads the same acquired list, so it
        // is free here too; its twin below pins that on the tail-*open* path, where
        // this fixture's cards never reach it.
        let nested = all_quiet_board(true);
        let plain = all_quiet_board(false);
        for board in [&nested, &plain] {
            assert!(
                claim_sequence(board, 1).is_empty(),
                "afkd spoke last on every card, so the poll claims nothing"
            );
        }

        // Three round trips on the wire, not seven: `discuss_with anyone` resolves
        // only afkd's own identity, and the real `TrelloClient` memoizes
        // `/members/me` in its `me` OnceLock — which the mock does not reproduce, so
        // `resolve member` shows in the log but is paid once per client, not per
        // poll. `board cards` is the parked scan's flat one request per beat, ahead
        // of everything: nothing here is badged, so it stops there.
        assert_eq!(
            nested.board.calls(),
            [
                "board cards",
                "resolve list",
                "list cards",
                "resolve member"
            ],
        );
        assert_eq!(
            plain.board.calls(),
            [
                "board cards",
                "resolve list",
                "list cards",
                "resolve member",
                "read comments",
                "read comments",
                "read comments",
                "read comments",
                "read comments",
            ],
            "without the nesting the tail gate pays one round trip per card"
        );
    }

    #[test]
    fn a_claim_gated_scan_over_a_nested_list_reads_no_card_comments() {
        // The twin above, on the path the gate actually decides: every card is
        // tail-open (a human asked at t=300, after afkd's reply at t=200) and would
        // be groomable but for the lease someone else holds on it. Five gate
        // evaluations, and the call log is the identical four the all-quiet nested
        // scan shows — the gate reads the list `list_cards` already carried, buys no
        // round trip, and never falls through to posting a claim.
        let h = all_quiet_board(true);
        for n in 1..=5 {
            let id = format!("card{n}");
            h.board
                .seed_comment_by(&id, &format!("h{n}-late"), HUMAN_ASK, "human", 300);
            h.board.seed_comment_by(
                &id,
                &format!("held{n}"),
                &claim_text("afkd::discuss"),
                SELF_ID,
                live_secs(5),
            );
        }

        assert!(
            claim_sequence(&h, 1).is_empty(),
            "every card is leased, so the poll claims nothing"
        );
        assert_eq!(
            h.board.calls(),
            [
                "board cards",
                "resolve list",
                "list cards",
                "resolve member"
            ],
        );
    }

    #[test]
    fn discuss_verdicts_are_identical_nested_and_unnested() {
        // The parity that makes the nesting a shortcut rather than a second gate:
        // both routes decode the same threads through the same parser, so the four
        // verdicts — first sight fires, afkd-last does not, an allowed comment after
        // afkd's last fires, a disallowed one does not — must land on the same cards
        // in the same order.
        let nested = claim_sequence(&groomable_board(true), 6);
        let plain = claim_sequence(&groomable_board(false), 6);
        assert_eq!(nested, plain, "the nesting must not change a verdict");
        // And not vacuously: the sequence really exercises all four verdicts, with
        // `quiet` and `stranger` never claimed.
        assert_eq!(nested, ["fresh", "answered", "tail"]);
    }

    #[test]
    fn a_card_without_nested_comments_still_pays_for_the_read() {
        // A mixed list is the realistic case, since the board decides per card what
        // it nests: only the card it named no comments for costs a round trip, and
        // the verdict is the one the all-unnested board reaches.
        let h = all_quiet_board(false);
        h.board.nest_comments("card1");
        // card2 stays unnested — the one read below is necessarily its.
        h.board.nest_comments("card3");
        h.board.nest_comments("card4");
        h.board.nest_comments("card5");
        h.board
            .seed_comment_by("card5", "h5-late", HUMAN_ASK, "human", 300);

        assert_eq!(claim_sequence(&h, 1), ["card5"]);
        assert_eq!(
            calls_before_the_claim(&h.board),
            [
                "board cards",
                "resolve list",
                "list cards",
                "resolve member",
                "read comments"
            ],
            "exactly one per-card read, for the one card the board did not nest"
        );

        // The same board with nothing nested claims the same card, off five reads.
        let unnested = all_quiet_board(false);
        unnested
            .board
            .seed_comment_by("card5", "h5-late", HUMAN_ASK, "human", 300);
        assert_eq!(claim_sequence(&unnested, 1), ["card5"]);
        assert_eq!(
            calls_before_the_claim(&unnested.board)
                .iter()
                .filter(|c| **c == "read comments")
                .count(),
            5
        );
    }

    #[test]
    fn an_empty_nested_array_reads_as_first_sight_with_no_read() {
        // The distinction the `Option` carries: a card the board nested *nothing*
        // for (`Some(vec![])`) is a card nobody has commented on, so it is first
        // sight — claimed, and without paying for a read to learn the thread is
        // empty. The same card unnested (`None`) reaches the same verdict, having
        // asked.
        let h = groomable_board(true);
        assert_eq!(claim_sequence(&h, 1), ["fresh"]);
        assert!(
            !calls_before_the_claim(&h.board).contains(&"read comments"),
            "an empty nested array costs no read: {:?}",
            h.board.calls()
        );
    }

    #[test]
    fn backstop_posts_when_agent_is_silent() {
        // On the `discuss_with` path a turn where the agent posts nothing ends with
        // exactly one engine backstop comment — authored by self, carrying NO marker
        // — and NO `[afkd-ran]` watermark (that machinery is off this path). The
        // filter is author + not-a-control-marker, which is how afkd's own replies
        // are identified everywhere now.
        let h = Harness::new(discuss_cfg(DiscussWith::Anyone), "me");
        seed_source_card(&h.board, "card1");
        h.board
            .seed_comment("card1", "myclaim", &claim_text("me"), 1);
        let runner = ScriptRunner::new([Signal::Proceed]);

        h.trigger
            .run_unit(&runner, &StopToken::new(), &claimed_unit("card1"), &());

        let comments = h.board.comments_on("card1");
        let replies: Vec<&Comment> = comments
            .iter()
            .filter(|c| c.author == SELF_ID && !is_control_marker(&c.text))
            .collect();
        assert_eq!(
            replies.len(),
            1,
            "exactly one backstop comment: {comments:?}"
        );
        assert_eq!(
            replies[0].text, "reviewed, nothing to add",
            "a clean silent turn's backstop, posted unmarked"
        );
        assert!(
            !comments.iter().any(|c| is_ran(&c.text)),
            "no watermark is posted on the discuss path: {comments:?}"
        );
    }

    /// A [`StepsRunner`] that posts, during the run, a self-authored (unmarked)
    /// reply AND a human straggler comment — the shape the backstop diff must read
    /// as "afkd spoke" (its own reply) without being fooled by the straggler. Local
    /// rather than the shared `ScriptRunner` because it mutates the board mid-fire;
    /// the shared runner records and returns, and is kept that way on purpose.
    struct PostingRunner {
        board: Arc<MockBoard>,
        card: String,
    }
    impl StepsRunner for PostingRunner {
        fn run_once(&self, _base: &RunContext) -> Signal {
            self.board
                .seed_comment_by(&self.card, "agent-note", "here is my reply", SELF_ID, 500);
            // A human comment lands mid-run — a straggler the diff must not count as
            // afkd speaking.
            self.board
                .seed_comment_by(&self.card, "straggler", "another thought", "human", 501);
            Signal::Proceed
        }
        fn run_body(&self, base: &RunContext, _body: &[afkd_config::Step]) -> Signal {
            self.run_once(base)
        }
    }

    #[test]
    fn no_backstop_when_agent_posted_even_with_a_straggler() {
        // The agent posted its own reply this turn, so no backstop is added — and a
        // human straggler that landed during the run neither counts as afkd speaking
        // nor draws a redundant backstop (the diff is id + author == self).
        let h = Harness::new(discuss_cfg(DiscussWith::Anyone), "me");
        seed_source_card(&h.board, "card1");
        h.board
            .seed_comment("card1", "myclaim", &claim_text("me"), 1);
        let runner = PostingRunner {
            board: Arc::clone(&h.board),
            card: "card1".into(),
        };

        h.trigger
            .run_unit(&runner, &StopToken::new(), &claimed_unit("card1"), &());

        let comments = h.board.comments_on("card1");
        let replies: Vec<&Comment> = comments
            .iter()
            .filter(|c| c.author == SELF_ID && !is_control_marker(&c.text))
            .collect();
        // Only the agent's own reply exists; the engine added none. The filter is
        // author-keyed, so an erroneously-added (unmarked) backstop is visible here.
        assert_eq!(
            replies.len(),
            1,
            "no engine backstop was added: {comments:?}"
        );
        assert!(
            replies[0].text.contains("here is my reply"),
            "the surviving reply is the agent's own: {}",
            replies[0].text
        );
        assert!(
            !comments.iter().any(|c| c.text.contains("nothing to add")),
            "no redundant backstop text: {comments:?}"
        );
    }

    // --- The run-end sweep: a comment landing after the last tick (`afkd_forge::watch`) ---

    /// An hour, as a `follow_comments` spec: the watch's polling thread provably cannot
    /// tick inside a test, so anything the run-end sweep turns up is the sweep's.
    fn hourly() -> Option<DurationSpec> {
        Some(DurationSpec::Fixed(Duration::from_secs(3600)))
    }

    /// The comment a human writes into the tail window — after the last tick, before the
    /// run ends — in the shape that actually breaks a renderer: multi-line, a fenced
    /// block, wide CJK, an emoji and trailing whitespace.
    const LATE_ON_CARD: &str = "别急着移走 🚨\n\nThe backoff has to come from the header:\n\n\
                                ```toml\n[retry]\nmax_backoff = \"30s\"\n```\n\nplease.   ";

    /// The claimed card whose claim **read the thread** — the real shape, since the
    /// claim path always re-reads the comments to judge the race. That snapshot is what
    /// seeds the watch's cursor, so a sweep reports rather than establishing a baseline.
    fn claimed_unit_having_read(id: &str, board: &MockBoard) -> Unit {
        Unit {
            comments: board.comments_on(id),
            ..claimed_unit(id)
        }
    }

    /// A [`StepsRunner`] whose **first** run is spoken to: a human comments on the card
    /// while the agent is working, past the last tick the hour-long watch will get.
    /// Later runs are quiet, so the fire settles after one follow-up round.
    ///
    /// It also records how many board mutations existed when each run started, which is
    /// what makes "nothing terminal happened before the last round" a direct reading.
    struct SpokenToRunner {
        board: Arc<MockBoard>,
        card: String,
        runs: Mutex<Vec<(PathBuf, usize)>>,
    }
    impl SpokenToRunner {
        fn new(board: &Arc<MockBoard>, card: &str) -> Self {
            Self {
                board: Arc::clone(board),
                card: card.into(),
                runs: Mutex::new(Vec::new()),
            }
        }
        /// Each run's scratch dir beside the board-mutation count it opened with.
        fn runs(&self) -> Vec<(PathBuf, usize)> {
            lock(&self.runs).clone()
        }
    }
    impl StepsRunner for SpokenToRunner {
        fn run_once(&self, base: &RunContext) -> Signal {
            let mut runs = lock(&self.runs);
            runs.push((base.scratch_dir.clone(), self.board.actions().len()));
            if runs.len() == 1 {
                self.board
                    .seed_comment_by(&self.card, "late", LATE_ON_CARD, "human", 500);
            }
            Signal::Proceed
        }
        fn run_body(&self, base: &RunContext, _body: &[afkd_config::Step]) -> Signal {
            self.run_once(base)
        }
    }

    #[test]
    fn a_comment_landing_after_the_last_poll_is_worked_before_the_card_moves() {
        // The dev path: `on_done move_to` takes the card out of `pick_from`, so a
        // comment written as the run finishes is addressed to a fire that would never
        // happen. The run-end sweep finds it, the card is worked a second time with the
        // comment in that round's brief, and only then is it moved and commented on.
        let h = Harness::new(
            BoardConfig {
                follow_comments: hourly(),
                ..cfg(
                    1,
                    vec![],
                    vec![move_to("Review"), comment_action("all done")],
                    vec![],
                )
            },
            "me",
        );
        seed_source_card(&h.board, "card1");
        h.board
            .seed_comment("card1", "myclaim", &claim_text("me"), 1);
        let unit = claimed_unit_having_read("card1", &h.board);
        let runner = SpokenToRunner::new(&h.board, "card1");

        h.trigger.run_unit(&runner, &StopToken::new(), &unit, &());

        let runs = runner.runs();
        assert_eq!(runs.len(), 2, "the swept comment earned a second round");
        assert_eq!(
            runs.iter().map(|(_, actions)| *actions).collect::<Vec<_>>(),
            vec![0, 0],
            "nothing terminal had touched the board when either round started"
        );
        // The comment nobody heard is in round 2's brief, before its agent reads it.
        let brief = std::fs::read_to_string(runs[1].0.join(TASK_FILE)).unwrap();
        assert!(
            brief.contains("after the previous round finished") && brief.contains("max_backoff"),
            "round 2's brief carries the swept comment:\n{brief}"
        );
        // The terminal moment still happens exactly once, after the last round.
        let actions = h.board.actions();
        assert_eq!(
            actions
                .iter()
                .filter(|a| matches!(a, Action::Move { .. }))
                .count(),
            1,
            "one move for the fire, not one per round: {actions:?}"
        );
        let comments = h.board.comments_on("card1");
        assert_eq!(
            comments.iter().filter(|c| c.text == "all done").count(),
            1,
            "one `on_done` comment, not one per round: {comments:?}"
        );
    }

    #[test]
    fn the_grooming_backstop_is_posted_once_after_the_last_round() {
        // The grooming path: afkd's own closing word becomes the tail boundary, so a
        // human comment landing seconds before it is sealed under it forever. The sweep
        // answers it in the same fire, and the backstop — the thing that would seal it —
        // is posted once, after the last round.
        let h = Harness::new(
            BoardConfig {
                follow_comments: hourly(),
                ..discuss_cfg(DiscussWith::Anyone)
            },
            "me",
        );
        seed_source_card(&h.board, "card1");
        h.board
            .seed_comment("card1", "myclaim", &claim_text("me"), 1);
        let unit = claimed_unit_having_read("card1", &h.board);
        let runner = SpokenToRunner::new(&h.board, "card1");

        h.trigger.run_unit(&runner, &StopToken::new(), &unit, &());

        assert_eq!(runner.runs().len(), 2, "the card was groomed twice");
        let comments = h.board.comments_on("card1");
        let replies: Vec<&Comment> = comments
            .iter()
            .filter(|c| c.author == SELF_ID && !is_control_marker(&c.text))
            .collect();
        assert_eq!(
            replies.len(),
            1,
            "one backstop for the fire, not one per round: {comments:?}"
        );
        assert!(
            !comments.iter().any(|c| is_ran(&c.text)),
            "no watermark is posted on the discuss path: {comments:?}"
        );
    }

    #[test]
    fn backstop_text_states_outcome() {
        // A clean-but-silent turn says there was nothing to add; an exhausted run
        // states the failure reason. Neither carries a marker: afkd posts them, so
        // author=self already tells the tail boundary and the brief they are afkd's.
        let clean = backstop_text(UnitOutcome::Clean, &RunFacts::none());
        assert!(!is_control_marker(&clean), "{clean}");
        assert!(clean.contains("reviewed, nothing to add"), "{clean}");
        let exhausted = backstop_text(
            UnitOutcome::Failed,
            &RunFacts {
                outcome: Signal::Fault("compile failed".into()),
                ..RunFacts::none()
            },
        );
        assert!(!is_control_marker(&exhausted), "{exhausted}");
        assert!(exhausted.contains("compile failed"), "{exhausted}");
    }

    #[test]
    fn a_stop_during_the_settle_wait_releases_the_claim_and_claims_nothing() {
        // The settle wait after posting a claim is stop-aware: a stop flipped while we wait
        // abandons the attempt — our just-posted claim comment is deleted so the card is left
        // unclaimed for the next run — and the poll claims nothing (no re-read, no on_claim).
        let h = Harness::new(cfg(1, vec![move_to("In Progress")], vec![], vec![]), "me");
        seed_source_card(&h.board, "card1");
        h.board.set_clock(1000);
        let clock = FakeClock::interrupting([Tick::Interrupted]); // the settle wait is cut short
        let stop = StopToken::new();

        assert!(
            h.trigger
                .poll(&(), &clock, &stop)
                .expect("no fatal claim verdict")
                .is_none(),
            "an interrupted settle claims nothing"
        );
        let acts = h.board.actions();
        assert!(
            acts.iter()
                .any(|a| matches!(a, Action::DeleteComment { .. })),
            "the abandoned claim released its own comment, got {acts:?}"
        );
        // The claim was never judged (no card_comments re-read), so on_claim never ran.
        assert!(
            !acts.iter().any(|a| matches!(a, Action::Move { .. })),
            "an abandoned claim runs no on_claim lifecycle"
        );
    }

    #[test]
    fn a_stop_observed_after_the_win_abandons_before_on_claim() {
        // The window *after* the settle elapses is the commit point's near side: the
        // `card_comments` read is a real round-trip, so a stop can land here. The settle
        // *elapses* (not Interrupted) so we reach and judge the claim, but the token is
        // really stopped — so the win is abandoned before `on_claim`: the claim comment is
        // deleted, the poll claims nothing, and no Move runs. This exercises the new
        // `stop.is_stopped()` guard, not the `Tick::Interrupted` settle branch.
        let h = Harness::new(cfg(1, vec![move_to("In Progress")], vec![], vec![]), "me");
        seed_source_card(&h.board, "card1");
        h.board.set_clock(1000);
        let clock = FakeClock::interrupting([Tick::Elapsed]); // the settle elapses; we judge the claim
        let stop = StopToken::new();
        stop.stop(); // but a stop was observed after the win

        assert!(
            h.trigger
                .poll(&(), &clock, &stop)
                .expect("no fatal claim verdict")
                .is_none(),
            "a stop observed at the commit point claims nothing"
        );
        let acts = h.board.actions();
        assert!(
            acts.iter()
                .any(|a| matches!(a, Action::DeleteComment { .. })),
            "the abandoned claim released its own comment, got {acts:?}"
        );
        assert!(
            !acts.iter().any(|a| matches!(a, Action::Move { .. })),
            "abandoning before the commit point runs no on_claim lifecycle"
        );
    }

    #[test]
    fn a_failing_claim_abandon_delete_is_logged() {
        // The claim-abandon deletes are best-effort but no longer silent: a failed cleanup
        // now surfaces a board diagnostic (mirroring the release path) instead of vanishing
        // and leaving the card unclaimable until CLAIM_LIFETIME ages the claim out.
        let h = DiagHarness::new(cfg(1, vec![move_to("In Progress")], vec![], vec![]), "me");
        seed_source_card(&h.board, "card1");
        h.board.set_clock(1000);
        h.board.fail("delete comment");
        let clock = FakeClock::interrupting([Tick::Elapsed]);
        let stop = StopToken::new();
        stop.stop();

        assert!(h
            .trigger
            .poll(&(), &clock, &stop)
            .expect("no fatal claim verdict")
            .is_none());
        assert!(
            stderr_lines(&h)
                .iter()
                .any(|l| l.contains("delete comment")),
            "a failing claim-abandon delete surfaces a board diagnostic, got {:?}",
            stderr_lines(&h)
        );
    }

    #[test]
    fn claim_captures_feedback_delta_on_the_unit() {
        // A human comment with no prior watermark is captured on the unit at
        // claim time; the just-posted claim comment is excluded from the delta.
        let h = Harness::new(cfg(1, vec![], vec![], vec![]), "me");
        seed_source_card(&h.board, "card1");
        h.board
            .seed_comment("card1", "h1", "please also fix the typo", 500);
        h.board.set_clock(1000);
        let clock = FakeClock::interrupting([Tick::Elapsed]);
        let stop = StopToken::new();

        let unit = h
            .trigger
            .poll(&(), &clock, &stop)
            .expect("no fatal claim verdict")
            .expect("claimed");
        // The unit carries the full claim-read set; the delta is derived from it.
        let delta = feedback_comments(&unit.comments, &unit.self_author);
        let texts: Vec<&str> = delta.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(texts, vec!["please also fix the typo"]);
        // The claim afkd posted IS in the full set but is not in the derived delta.
        assert!(unit.comments.iter().any(|c| is_claim(&c.text)));
        assert!(!delta.iter().any(|c| is_claim(&c.text)));
        // The delivery boundary is fixed at the read: the delivered comment's
        // own time (t=500), not the later claim/run-end time.
        assert_eq!(unit.delivered_upto, UNIX_EPOCH + Duration::from_secs(500));
    }

    #[test]
    fn claim_loses_to_earlier_live_claim_and_deletes_own() {
        let h = Harness::new(cfg(1, vec![], vec![], vec![]), "me");
        seed_source_card(&h.board, "card1");
        // A rival's earlier, still-live claim already sits on the card.
        h.board
            .seed_comment("card1", "rival1", &claim_text("rival"), 500);
        h.board.set_clock(1000); // our claim posts later than the rival's
        let clock = FakeClock::interrupting([Tick::Elapsed]);
        let stop = StopToken::new();

        assert!(h
            .trigger
            .poll(&(), &clock, &stop)
            .expect("no fatal claim verdict")
            .is_none());
        // Our own claim comment was deleted; the rival's remains.
        let ids: Vec<String> = h
            .board
            .comments_on("card1")
            .into_iter()
            .map(|c| c.id)
            .collect();
        assert_eq!(ids, vec!["rival1".to_string()]);
    }

    #[test]
    fn stale_rival_claim_lets_us_win() {
        let h = Harness::new(cfg(1, vec![], vec![], vec![]), "me");
        seed_source_card(&h.board, "card1");
        h.board
            .seed_comment("card1", "rival1", &claim_text("rival"), 10);
        h.board.set_clock(10 + 7200); // 2h later: rival aged out
        let clock = FakeClock::interrupting([Tick::Elapsed]);
        let stop = StopToken::new();

        assert!(h
            .trigger
            .poll(&(), &clock, &stop)
            .expect("no fatal claim verdict")
            .is_some());
    }

    // --- The live-claim intake gate ---

    /// Two source cards, both nested and both tail-open (a human asked, afkd has
    /// never spoken), with a live `[afkd-claim]` on the head card — the pool shape
    /// the gate exists for. `who` is the claim's author: [`SELF_ID`] reproduces the
    /// `afkd::discuss` pool exactly (every copy shares one board token, so the
    /// busy copy's lease is self-authored), a board member id a rival host's.
    fn two_cards_with_a_live_claim(cfg: BoardConfig, owner: &str, who: &str) -> Harness {
        let h = Harness::new(cfg, owner);
        h.board.add_list("Up for Grabs");
        h.board.add_list("In Progress");
        for id in ["card1", "card2"] {
            h.board
                .add_card("Up for Grabs", id, "Fix \"the\" café — 修复", "Body");
            h.board
                .seed_comment_by(id, &format!("h-{id}"), HUMAN_ASK, "human", live_secs(120));
            h.board.nest_comments(id);
        }
        h.board.seed_comment_by(
            "card1",
            "held",
            &claim_text("afkd::discuss"),
            who,
            live_secs(5),
        );
        h.board.set_clock(live_secs(0));
        h
    }

    #[test]
    fn a_live_claim_on_the_head_card_is_stepped_over() {
        // The headline regression (afkd card 799). `afkd::discuss` runs as an
        // `instances auto` pool: while the base copy grooms the head card of
        // "Discussion", the `+1` copy polls the same list and must take the card
        // *under* it. Grooming declares no `on_claim`, so the busy card never leaves
        // `pick_from` — before the gate, `+1` re-picked it every beat, posted a claim,
        // lost the race, deleted its own comment, and never reached card2.
        let h = two_cards_with_a_live_claim(
            discuss_cfg(DiscussWith::Anyone),
            "afkd::discuss+1",
            SELF_ID,
        );
        let clock = FakeClock::interrupting([Tick::Elapsed]); // the settle wait

        let unit = h
            .trigger
            .poll(&(), &clock, &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("the second card is claimed");
        assert_eq!(unit.card.id, "card2");
        // Nothing at all was written to the busy card. The id set alone would pass
        // vacuously — the old path posted a claim and then deleted it, leaving the
        // set identical — so the absence of a delete is the load-bearing half.
        let ids: Vec<String> = h
            .board
            .comments_on("card1")
            .into_iter()
            .map(|c| c.id)
            .collect();
        assert_eq!(ids, ["h-card1", "held"]);
        assert!(
            !h.board
                .actions()
                .iter()
                .any(|a| matches!(a, Action::DeleteComment { .. })),
            "a stepped-over card is never posted to, so nothing is removed from it: {:?}",
            h.board.actions()
        );
        assert_eq!(
            h.board
                .calls()
                .iter()
                .filter(|c| **c == "post comment")
                .count(),
            1,
            "one claim posted, on card2 alone: {:?}",
            h.board.calls()
        );
    }

    #[test]
    fn a_live_claim_is_stepped_over_with_no_discuss_gate() {
        // The `afkd::develop` shape: no `discuss_with`, an `on_claim` move. A card
        // still sits in `pick_from` between the claim win and that move, so the gate
        // has to bite off the grooming path too. The comments are nested because that
        // is what the real client always carries (`actions=commentCard`) and, with
        // the gate unset, the nested list is the only thread the scan sees.
        let h = two_cards_with_a_live_claim(
            cfg(1, vec![move_to("In Progress")], vec![], vec![]),
            "me",
            "rival-host",
        );
        let clock = FakeClock::interrupting([Tick::Elapsed]);

        let unit = h
            .trigger
            .poll(&(), &clock, &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("the second card is claimed");
        assert_eq!(unit.card.id, "card2");
        let ids: Vec<String> = h
            .board
            .comments_on("card1")
            .into_iter()
            .map(|c| c.id)
            .collect();
        assert_eq!(ids, ["h-card1", "held"], "the busy card is untouched");
        assert!(!h
            .board
            .actions()
            .iter()
            .any(|a| matches!(a, Action::DeleteComment { .. })),);
        // The gate resolves nothing: an unset `discuss_with` still reads no member.
        assert_eq!(h.board.resolve_count(), 0);
    }

    #[test]
    fn a_claim_past_its_lifetime_does_not_skip_the_card() {
        // The anti-wedge guard, and the reason the gate is time-bounded rather than
        // a plain "is there a marker" test. An orphaned claim — a run whose lease
        // release never reached the board — must cost its card an hour at most, not
        // forever; that permanent wedge is exactly what c2d08f8 removed and this fix
        // must not re-create. Two hours old is stale to `age_of` (so no skip) *and*
        // stale to `won_claim` (7200s > CLAIM_LIFETIME from our own post time), so
        // the card is claimed normally.
        let h = Harness::new(cfg(1, vec![], vec![], vec![]), "me");
        seed_source_card(&h.board, "card1");
        h.board.nest_comments("card1");
        h.board.seed_comment_by(
            "card1",
            "orphan",
            &claim_text("me"),
            SELF_ID,
            live_secs(7200),
        );
        h.board.set_clock(live_secs(0));
        let clock = FakeClock::interrupting([Tick::Elapsed]);

        let unit = h
            .trigger
            .poll(&(), &clock, &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("an aged-out claim holds nothing");
        assert_eq!(unit.card.id, "card1");
    }

    #[test]
    fn a_lost_claim_race_resumes_the_scan_at_the_next_card() {
        // The second half: the pre-filter reads the list before a rival posts, so a
        // genuine simultaneous race is still possible — and losing it must cost the
        // beat one candidate, not the whole list. The shape is
        // `claim_loses_to_earlier_live_claim_and_deletes_own`'s, reused rather than
        // faked with a mock hook: the rival sits at epoch second 500 and ours posts
        // at 1000, which is live to `won_claim` (500s from *our* post time) and stale
        // to `age_of`, so the gate cannot pre-empt it and the race really runs.
        let h = Harness::new(cfg(1, vec![], vec![], vec![]), "me");
        seed_source_card(&h.board, "card1");
        h.board.add_card("Up for Grabs", "card2", "Second", "Body");
        h.board.nest_comments("card1");
        h.board.nest_comments("card2");
        h.board
            .seed_comment("card1", "rival1", &claim_text("rival"), 500);
        h.board.set_clock(1000);
        // Two attempts, two settles: a dry `interrupting` script replies `Interrupted`
        // forever, which would read as an abandon on the second attempt.
        let clock = FakeClock::interrupting([Tick::Elapsed, Tick::Elapsed]);

        let unit = h
            .trigger
            .poll(&(), &clock, &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("the scan resumes at the next candidate");
        assert_eq!(unit.card.id, "card2");
        let card1: Vec<String> = h
            .board
            .comments_on("card1")
            .into_iter()
            .map(|c| c.id)
            .collect();
        assert_eq!(card1, ["rival1"], "our lost claim was removed");
        assert!(
            h.board
                .comments_on("card2")
                .iter()
                .any(|c| c.id == unit.claim_id && is_claim(&c.text)),
            "the winning claim sits on the second card"
        );
    }

    #[test]
    fn a_stop_mid_claim_posts_to_no_further_candidate() {
        // Abandon is not a loss. Both stop landing spots — the settle wait, and the
        // commit point after the re-read — must claim nothing *and* leave every
        // candidate below untouched, or a drain would walk the whole list posting and
        // deleting a marker on each card. That is the commit-point contract in the
        // module doc, and it is what separates `Abandoned` from `Lost`.
        for (label, clock, stop) in [
            (
                "the settle wait",
                FakeClock::interrupting([Tick::Interrupted]),
                StopToken::new(),
            ),
            (
                "the commit point",
                FakeClock::interrupting([Tick::Elapsed]),
                {
                    let stop = StopToken::new();
                    stop.stop();
                    stop
                },
            ),
        ] {
            let h = two_cards_with_a_live_claim(cfg(1, vec![], vec![], vec![]), "me", "rival-host");
            // No lease in the way: the abandon must be the only reason nothing is claimed.
            h.board
                .delete_comment("card1", "held")
                .expect("the lease is cleared");

            assert!(
                h.trigger
                    .poll(&(), &clock, &stop)
                    .expect("no fatal claim verdict")
                    .is_none(),
                "a stop during {label} claims nothing"
            );
            assert!(
                !h.board
                    .comments_on("card1")
                    .iter()
                    .any(|c| is_claim(&c.text)),
                "the abandoned claim released its own comment during {label}"
            );
            assert_eq!(
                h.board.comments_on("card2").len(),
                1,
                "no claim comment is left behind on card2 during {label}"
            );
            // The surviving comment set alone would pass vacuously: a continued scan
            // posts a claim on card2 and deletes it again on the next abandon, leaving
            // the set at its one human comment either way. The call log is what tells
            // `Abandoned` from `Lost`.
            assert_eq!(
                h.board
                    .calls()
                    .iter()
                    .filter(|c| **c == "post comment")
                    .count(),
                1,
                "only the abandoned candidate is posted to during {label}: {:?}",
                h.board.calls()
            );
        }
    }

    // --- A card already in progress is never picked up ---

    #[test]
    fn a_card_only_in_the_in_progress_list_is_never_picked_up() {
        // Regression: the trigger must only claim from the source list. A card
        // sitting in the in-progress list (a human's work, or one a crashed run
        // left mid-flight) must be left untouched — never resumed.
        let h = Harness::new(cfg(3, vec![move_to("In Progress")], vec![], vec![]), "me");
        h.board.add_list("Up for Grabs"); // source list: empty
        h.board.add_list("In Progress");
        h.board.add_card("In Progress", "card1", "T", "B");
        h.board.set_clock(1000);
        let clock = FakeClock::interrupting([Tick::Elapsed]);
        let stop = StopToken::new();

        // Nothing to claim from the source list, so the poll yields no unit and
        // the in-progress card stays put and unclaimed.
        assert!(h
            .trigger
            .poll(&(), &clock, &stop)
            .expect("no fatal claim verdict")
            .is_none());
        assert!(h.board.comments_on("card1").is_empty());
    }

    // --- Attempts + lifecycle (run_unit) ---

    /// The claimed [`Unit`] a card + its claim-read comment set makes, for the
    /// attempt-level seams that take one.
    fn unit_of(card: Card, comments: Vec<Comment>, self_id: &str) -> Unit {
        Unit {
            card,
            claim_id: "myclaim".into(),
            comments,
            delivered_upto: UNIX_EPOCH,
            self_author: self_id.into(),
        }
    }

    fn claimed_unit(id: &str) -> Unit {
        claimed_unit_with_claim(id, "myclaim")
    }

    /// The same claimed card under an explicit claim comment id — what a *re-claim*
    /// of one card looks like, since the journal key carries the per-claim id while
    /// the card's short link (the `unit_thread`) does not.
    fn claimed_unit_with_claim(id: &str, claim_id: &str) -> Unit {
        Unit {
            card: Card {
                id: id.into(),
                short_link: format!("sl-{id}"),
                title: "T".into(),
                description: "B".into(),
                checklists: Vec::new(),
                members: Vec::new(),
                labels: Vec::new(),
                created_at: Some(UNIX_EPOCH),
                comments: None,
            },
            claim_id: claim_id.into(),
            comments: vec![],
            delivered_upto: UNIX_EPOCH,
            self_author: SELF_ID.into(),
        }
    }

    #[test]
    fn attempts_stop_on_first_clean_and_post_markers_on_fault() {
        let h = Harness::new(cfg(3, vec![], vec![move_to("Review")], vec![]), "me");
        seed_source_card(&h.board, "card1");
        h.board
            .seed_comment("card1", "myclaim", &claim_text("me"), 1);
        let runner = ScriptRunner::new([Signal::Fault("boom".into()), Signal::Proceed]);

        h.trigger
            .run_unit(&runner, &StopToken::new(), &claimed_unit("card1"), &());

        // Two attempts ran (fault, then clean); one marked failure comment.
        assert_eq!(runner.seen().len(), 2);
        let markers = h
            .board
            .comments_on("card1")
            .iter()
            .filter(|c| c.text.trim_start().starts_with(ATTEMPT_MARKER))
            .count();
        assert_eq!(markers, 1);
        // on_done moved to Review, then the lease (claim comment) was released.
        let acts = h.board.actions();
        assert!(acts
            .iter()
            .any(|a| matches!(a, Action::Move { list, .. } if list == "Review")));
        assert!(acts
            .iter()
            .any(|a| matches!(a, Action::DeleteComment { comment, .. } if comment == "myclaim")));
    }

    #[test]
    fn all_attempts_failing_runs_on_fail_then_releases_lease() {
        let h = Harness::new(cfg(2, vec![], vec![], vec![move_to("Backlog")]), "me");
        seed_source_card(&h.board, "card1");
        h.board.add_list("Backlog");
        h.board
            .seed_comment("card1", "myclaim", &claim_text("me"), 1);
        let runner = ScriptRunner::new([Signal::Fault("a".into()), Signal::Fault("b".into())]);

        h.trigger
            .run_unit(&runner, &StopToken::new(), &claimed_unit("card1"), &());

        assert_eq!(runner.seen().len(), 2);
        let acts = h.board.actions();
        assert!(acts
            .iter()
            .any(|a| matches!(a, Action::Move { list, .. } if list == "Backlog")));
        assert!(acts
            .iter()
            .any(|a| matches!(a, Action::DeleteComment { comment, .. } if comment == "myclaim")));
    }

    #[test]
    fn on_fail_add_label_attaches_the_label() {
        // A card whose every attempt faults runs on_fail, whose `add_label` tags
        // the card via the board seam — asserted through the in-memory recorder —
        // and the lease is then released.
        let h = Harness::new(cfg(2, vec![], vec![], vec![add_label("Problem")]), "me");
        seed_source_card(&h.board, "card1");
        h.board
            .seed_comment("card1", "myclaim", &claim_text("me"), 1);
        let runner = ScriptRunner::new([Signal::Fault("a".into()), Signal::Fault("b".into())]);

        h.trigger
            .run_unit(&runner, &StopToken::new(), &claimed_unit("card1"), &());

        assert_eq!(runner.seen().len(), 2);
        let acts = h.board.actions();
        assert!(
            acts.iter().any(
                |a| matches!(a, Action::AddLabel { card, label } if card == "card1" && label == "Problem")
            ),
            "on_fail must add the label, saw {acts:?}",
        );
        assert!(acts
            .iter()
            .any(|a| matches!(a, Action::DeleteComment { comment, .. } if comment == "myclaim")));
    }

    #[test]
    fn on_done_move_to_applies_the_configured_list_position_to_the_board() {
        // The configured `position` on a card-lifecycle `move_to` is threaded through
        // to the board call, not just the list. A clean run's on_done moves the card
        // to a list at the BOTTOM, and the recorded board action carries
        // `position: Bottom`. Every other lifecycle test pins the destination list but
        // defaults the position to `Top`; this is the one that pins `position`.
        let h = Harness::new(
            cfg(
                1,
                vec![],
                vec![move_to_at("Review", ListPosition::Bottom)],
                vec![],
            ),
            "me",
        );
        seed_source_card(&h.board, "card1"); // seeds the "Review" list
        h.board
            .seed_comment("card1", "myclaim", &claim_text("me"), 1);
        let runner = ScriptRunner::new([Signal::Proceed]);

        h.trigger
            .run_unit(&runner, &StopToken::new(), &claimed_unit("card1"), &());

        // The clean run reached on_done and moved the card to Review at the bottom.
        assert!(
            h.board.actions().iter().any(|a| matches!(
                a,
                Action::Move { list, position: ListPosition::Bottom, .. } if list == "Review"
            )),
            "on_done must apply the configured list AND position, saw {:?}",
            h.board.actions(),
        );
    }

    #[test]
    fn on_done_comment_posts_the_literal_text_to_the_card() {
        // A clean run's on_done `comment` posts the literal text as an ordinary
        // comment on the card — beside, not replacing, afkd's own `[afkd-ran]`
        // watermark. The posted text survives verbatim (no substitution).
        let h = Harness::new(
            cfg(1, vec![], vec![comment_action("handled by afkd")], vec![]),
            "me",
        );
        seed_source_card(&h.board, "card1");
        h.board
            .seed_comment("card1", "myclaim", &claim_text("me"), 1);
        let runner = ScriptRunner::new([Signal::Proceed]);

        h.trigger
            .run_unit(&runner, &StopToken::new(), &claimed_unit("card1"), &());

        assert!(
            h.board
                .comments_on("card1")
                .iter()
                .any(|c| c.text == "handled by afkd"),
            "on_done must post the literal comment, saw {:?}",
            h.board.comments_on("card1"),
        );
    }

    #[test]
    fn on_done_comment_substitutes_run_facts_onto_the_card() {
        // The run-end proof, driven through `run_unit` (ADR-0064): a clean run's on_done
        // `comment` posts the rendered facts — `format_duration`, `$<2dp>`, bare turns —
        // interpolated from the attempt's own `RunFacts`, not the literal reference text.
        let h = Harness::new(
            cfg(
                1,
                vec![],
                vec![comment_action(
                    "done in @{run:duration} — @{run:cost}, @{run:turns} turns — \
                     log: .afkd/runs/afkd::selfdev/@{run:name}/run.log",
                )],
                vec![],
            ),
            "me",
        );
        seed_source_card(&h.board, "card1");
        h.board
            .seed_comment("card1", "myclaim", &claim_text("me"), 1);
        let runner = ScriptRunner::with_facts(RunFacts {
            outcome: Signal::Proceed,
            duration: std::time::Duration::from_secs(5),
            cost: 1.5,
            turns: Some(3),
            tokens: None,
            run_name: Some("260722-141802-card-IZBI0GeQ-1".into()),
        });

        h.trigger
            .run_unit(&runner, &StopToken::new(), &claimed_unit("card1"), &());

        assert!(
            h.board.comments_on("card1").iter().any(|c| c.text
                == "done in 5.00s — $1.50, 3 turns — \
                        log: .afkd/runs/afkd::selfdev/260722-141802-card-IZBI0GeQ-1/run.log"),
            "on_done must post the substituted comment, saw {:?}",
            h.board.comments_on("card1"),
        );
    }

    #[test]
    fn failed_terminal_action_holds_the_lease_for_the_pending_retry() {
        // The lease is *held*, not left to age out: with the terminal move undelivered
        // the claim comment stays on the card, so no second worker takes a card whose
        // terminal state has not landed — and the next beat's reap replays what is owed.
        let h = Harness::new(cfg(1, vec![], vec![move_to("Review")], vec![]), "me");
        seed_source_card(&h.board, "card1");
        h.board
            .seed_comment("card1", "myclaim", &claim_text("me"), 1);
        h.board.fail("move card"); // the on_done move fails
        let runner = ScriptRunner::new([Signal::Proceed]);

        h.trigger
            .run_unit(&runner, &StopToken::new(), &claimed_unit("card1"), &());

        // The terminal move failed first, so the claim comment is NOT deleted.
        assert!(h
            .board
            .comments_on("card1")
            .iter()
            .any(|c| c.id == "myclaim"));
        assert!(!h
            .board
            .actions()
            .iter()
            .any(|a| matches!(a, Action::DeleteComment { .. })));
    }

    #[test]
    fn run_unit_posts_ran_marker_on_release() {
        // At run end the durable `[afkd-ran]` watermark is posted and left in
        // place (the claim comment, by contrast, is deleted on lease release).
        let h = Harness::new(cfg(1, vec![], vec![move_to("Review")], vec![]), "me");
        seed_source_card(&h.board, "card1");
        h.board
            .seed_comment("card1", "myclaim", &claim_text("me"), 1);
        let runner = ScriptRunner::new([Signal::Proceed]);

        h.trigger
            .run_unit(&runner, &StopToken::new(), &claimed_unit("card1"), &());

        let comments = h.board.comments_on("card1");
        // The watermark is present and not removed; the claim is gone.
        assert!(comments.iter().any(|c| is_ran(&c.text)));
        assert!(!comments.iter().any(|c| c.id == "myclaim"));
        // The watermark carries a parseable delivery boundary (the `upto=` stamp).
        assert!(comments.iter().any(|c| ran_upto(&c.text).is_some()));
    }

    #[test]
    fn run_unit_keeps_single_ran_marker() {
        // Prior `[afkd-ran]` markers from earlier runs are pruned once the fresh
        // marker is posted: exactly one survives — the newest — and the delivery
        // boundary it carries is byte-for-byte what the full stack computed.
        let h = Harness::new(cfg(1, vec![], vec![move_to("Review")], vec![]), "me");
        seed_source_card(&h.board, "card1");
        h.board
            .seed_comment("card1", "myclaim", &claim_text("me"), 1);
        // Two prior watermarks from earlier runs, at ascending boundaries, seeded on
        // the board with the same ids they carry in the claim-read snapshot below.
        let prior0 = Comment {
            id: "ran-old0".into(),
            text: ran_text("me", UNIX_EPOCH + Duration::from_secs(10)),
            author: SELF_ID.into(),
            author_name: SELF_ID.into(),
            posted_at: UNIX_EPOCH + Duration::from_secs(10),
            renewed_at: UNIX_EPOCH + Duration::from_secs(10),
        };
        let prior1 = Comment {
            id: "ran-old1".into(),
            text: ran_text("me", UNIX_EPOCH + Duration::from_secs(20)),
            author: SELF_ID.into(),
            author_name: SELF_ID.into(),
            posted_at: UNIX_EPOCH + Duration::from_secs(20),
            renewed_at: UNIX_EPOCH + Duration::from_secs(20),
        };
        h.board.seed_comment("card1", &prior0.id, &prior0.text, 10);
        h.board.seed_comment("card1", &prior1.id, &prior1.text, 20);

        // A unit whose claim-read snapshot carries those priors; the boundary is the
        // max over them (what `delivered_upto` resolves to on a real read).
        let mut unit = claimed_unit("card1");
        unit.comments = vec![prior0, prior1];
        unit.delivered_upto = UNIX_EPOCH + Duration::from_secs(20);
        let runner = ScriptRunner::new([Signal::Proceed]);

        h.trigger.run_unit(&runner, &StopToken::new(), &unit, &());

        let comments = h.board.comments_on("card1");
        let survivors: Vec<Comment> = comments
            .iter()
            .filter(|c| is_ran(&c.text))
            .cloned()
            .collect();
        // Exactly one marker, and it is the freshly posted one — the priors are gone.
        assert_eq!(survivors.len(), 1);
        assert!(!comments
            .iter()
            .any(|c| c.id == "ran-old0" || c.id == "ran-old1"));
        assert_eq!(ran_upto(&survivors[0].text), Some(unit.delivered_upto));
        // The boundary the lone survivor computes equals the pre-prune stack's —
        // both the new marker's `upto` — so collapsing to one marker preserves it.
        assert_eq!(watermark_of(&survivors), Some(unit.delivered_upto));
    }

    #[test]
    fn ran_marker_prune_failure_leaves_boundary_correct() {
        // A failed prune leaves an extra stale marker, but the boundary still
        // resolves via `watermark_of`'s max over whatever markers remain.
        let h = Harness::new(cfg(1, vec![], vec![move_to("Review")], vec![]), "me");
        seed_source_card(&h.board, "card1");
        h.board
            .seed_comment("card1", "myclaim", &claim_text("me"), 1);
        let prior = Comment {
            id: "ran-old0".into(),
            text: ran_text("me", UNIX_EPOCH + Duration::from_secs(10)),
            author: SELF_ID.into(),
            author_name: SELF_ID.into(),
            posted_at: UNIX_EPOCH + Duration::from_secs(10),
            renewed_at: UNIX_EPOCH + Duration::from_secs(10),
        };
        h.board.seed_comment("card1", &prior.id, &prior.text, 10);

        let mut unit = claimed_unit("card1");
        unit.comments = vec![prior];
        unit.delivered_upto = UNIX_EPOCH + Duration::from_secs(20);
        // Fail every delete: the prune errors (and, sharing the stage, so does the
        // claim release — an incidental side effect of the coarse fault knob).
        h.board.fail("delete comment");
        let runner = ScriptRunner::new([Signal::Proceed]);

        // Best-effort swallow: the run returns normally despite the delete failures.
        h.trigger.run_unit(&runner, &StopToken::new(), &unit, &());

        let comments = h.board.comments_on("card1");
        // The prior survived the failed prune (>= 2 markers), yet the boundary
        // is still correct — the newest marker carries it and `watermark_of` maxes.
        assert!(comments.iter().filter(|c| is_ran(&c.text)).count() >= 2);
        assert_eq!(watermark_of(&comments), Some(unit.delivered_upto));
    }

    #[test]
    fn old_attempt_markers_do_not_reduce_budget() {
        // Guards criterion 4: attempt budgeting is purely in-memory. Pre-existing
        // `[afkd-attempt]` markers (e.g. from a card moved back for rework) do
        // not eat into the fresh budget — a fault then a clean run both fire.
        let h = Harness::new(cfg(2, vec![], vec![move_to("Review")], vec![]), "me");
        seed_source_card(&h.board, "card1");
        h.board
            .seed_comment("card1", "myclaim", &claim_text("me"), 1);
        for (i, secs) in [10u64, 20, 30].iter().enumerate() {
            h.board.seed_comment(
                "card1",
                &format!("old{i}"),
                &attempt_text(i as u32 + 1, 2, "stale"),
                *secs,
            );
        }
        let runner = ScriptRunner::new([Signal::Fault("boom".into()), Signal::Proceed]);

        h.trigger
            .run_unit(&runner, &StopToken::new(), &claimed_unit("card1"), &());

        // The full in-memory budget ran (fault, then clean) despite three stale
        // attempt markers on the card.
        assert_eq!(runner.seen().len(), 2);
        assert!(h
            .board
            .actions()
            .iter()
            .any(|a| matches!(a, Action::Move { list, .. } if list == "Review")));
    }

    #[test]
    fn attempt_writes_task_text_and_env() {
        let h = Harness::new(cfg(1, vec![], vec![], vec![]), "me");
        let runner = ScriptRunner::new([Signal::Proceed]);
        let card = Card {
            id: "card1".into(),
            short_link: "sl-card1".into(),
            title: "Fix".into(),
            description: "do x".into(),
            checklists: Vec::new(),
            members: Vec::new(),
            labels: Vec::new(),
            created_at: Some(UNIX_EPOCH),
            comments: None,
        };
        let unit = unit_of(card, vec![], SELF_ID);
        let (_, facts, _) = h.trigger.run_one_attempt(
            &runner,
            &StopToken::new(),
            &unit,
            1,
            &ClaimMemory::default(),
        );
        assert_eq!(facts.outcome, Signal::Proceed);

        let base = &runner.seen()[0];
        // Scratch dir holds the task text under the untrusted-text frame, named for
        // this card's own thread; the card id now travels only via env.
        assert_eq!(
            std::fs::read_to_string(base.scratch_dir.join(TASK_FILE)).unwrap(),
            framed("trello", "card", &unit.card.short_link, "Fix\n\ndo x")
        );
        // The two halves of the split: the run environment carries the canonical card
        // id (the one the API and the agent skills key on), while the run's name — and
        // so its scratch dir — carries the short link.
        assert_eq!(
            base.extra_env.get(ENV_CARD_ID).map(String::as_str),
            Some("card1")
        );
        let dir_name = base.scratch_dir.file_name().unwrap().to_str().unwrap();
        assert!(
            dir_name.contains("-card-sl-card1-"),
            "scratch dir {dir_name} is named from the short link"
        );
        // The pre-run thread (ADR-0067) is the card's short link — the human-legible
        // handle, NOT the internal card id nor the run token (which carries the attempt).
        assert_eq!(base.thread.as_deref(), Some("sl-card1"));
        assert_eq!(
            base.extra_env.get(ENV_API_KEY).map(String::as_str),
            Some("k")
        );
        assert_eq!(
            base.extra_env.get(ENV_BOARD_ID).map(String::as_str),
            Some("BID")
        );
        // `AFKD_SCRATCH_DIR` is no longer set by the vendor trigger — the recording
        // double bypasses `ServiceRunner::context_for`, which now owns that export for
        // every trigger kind (proven in `crates/system` unit tests + e2e).
        assert_eq!(base.working_dir, h._tmp.path().join("work"));
    }

    #[test]
    fn attempt_thread_is_stable_per_card_and_distinct_across_cards() {
        // The pre-run thread (ADR-0067) keys the same conversation across every fire of a
        // card and separates one card from another. It is NOT the run token: the two
        // fires below draw distinct attempt slots (n=1, n=2) yet the same thread.
        let h = Harness::new(cfg(1, vec![], vec![], vec![]), "me");
        let runner = ScriptRunner::new([Signal::Proceed, Signal::Proceed]);
        let card = Card {
            id: "card1".into(),
            short_link: "sl-card1".into(),
            title: "Fix".into(),
            description: "do x".into(),
            checklists: Vec::new(),
            members: Vec::new(),
            labels: Vec::new(),
            created_at: Some(UNIX_EPOCH),
            comments: None,
        };
        let other = Card {
            id: "card2".into(),
            short_link: "sl-card2".into(),
            ..card.clone()
        };
        let unit = unit_of(card, vec![], SELF_ID);
        let other = unit_of(other, vec![], SELF_ID);
        h.trigger.run_one_attempt(
            &runner,
            &StopToken::new(),
            &unit,
            1,
            &ClaimMemory::default(),
        );
        h.trigger.run_one_attempt(
            &runner,
            &StopToken::new(),
            &unit,
            2,
            &ClaimMemory::default(),
        );
        let runner2 = ScriptRunner::new([Signal::Proceed]);
        h.trigger.run_one_attempt(
            &runner2,
            &StopToken::new(),
            &other,
            1,
            &ClaimMemory::default(),
        );

        let seen = runner.seen();
        // Stable across the two same-card fires.
        assert_eq!(seen[0].thread.as_deref(), Some("sl-card1"));
        assert_eq!(seen[1].thread.as_deref(), Some("sl-card1"));
        // …even though the run tokens differ (they carry the attempt).
        assert_ne!(seen[0].run_token, seen[1].run_token);
        // Distinct across cards.
        assert_eq!(runner2.seen()[0].thread.as_deref(), Some("sl-card2"));
    }

    #[test]
    fn an_attempts_run_facts_reach_the_terminal_dispatch() {
        // The run's already-computed facts (cost/turns/tokens/run name/outcome) ride out of the
        // attempt into `run_attempts`, beside the `UnitOutcome`, so the `on_done`/`on_fail`
        // dispatch is handed what the run did — the `@{run:…}` seam's endpoint.
        // Compilation proves `apply_actions` receives them; this asserts they arrive
        // unmangled at that boundary.
        let h = Harness::new(cfg(2, vec![], vec![], vec![]), "me");
        let runner = ScriptRunner::with_facts(RunFacts {
            outcome: Signal::Proceed,
            duration: std::time::Duration::from_millis(0),
            cost: 0.42,
            turns: Some(3),
            tokens: Some(120),
            run_name: Some("260722-141802-card-IZBI0GeQ-1".into()),
        });
        let (outcome, facts) =
            h.trigger
                .run_attempts(&runner, &StopToken::new(), &claimed_unit("card1"));
        assert!(matches!(outcome, UnitOutcome::Clean));
        assert!((facts.cost - 0.42).abs() < 1e-9, "cost {}", facts.cost);
        assert_eq!(facts.turns, Some(3));
        assert_eq!(facts.tokens, Some(120));
        assert_eq!(
            facts.run_name.as_deref(),
            Some("260722-141802-card-IZBI0GeQ-1")
        );
    }

    #[test]
    fn a_units_name_key_and_thread_are_three_distinct_reads_of_one_card() {
        // The three names the spine takes off a card, over one card whose every pair
        // of them differs — the shape that catches a seam wired to the wrong one:
        //
        //   `unit_id`     the §5 run-name id: the SANITISED short link (never the
        //                 internal 24-hex `card.id`), so the scratch dir and the
        //                 worktree branch it names are filesystem-safe;
        //   `unit_key`    the ADR-0059 journal key: `<card_id>#<claim_comment_id>`,
        //                 both halves the reaper needs;
        //   `unit_thread` the ADR-0067 run thread: the RAW short link, stable across
        //                 every fire because it carries no per-claim component.
        //
        // The short link is deliberately adversarial — a slash, a space, a wide CJK
        // glyph and an emoji — so `unit_id` cannot pass by echoing it through.
        let h = Harness::new(cfg(1, vec![], vec![], vec![]), "me");
        let card = Card {
            id: "6a4dd5de1234abcd5678ef90".into(),
            short_link: "1Rk/el ydw 修 🚨".into(),
            ..claimed_unit("ignored").card
        };
        let unit = unit_of(card, vec![], SELF_ID);
        let units = h.trigger.units();

        // One `-` per unsafe CHAR, so the wide glyph and the emoji each fold to one.
        assert_eq!(units.unit_id(&unit), "1Rk-el-ydw----");
        assert_eq!(
            units.unit_key(&unit),
            "6a4dd5de1234abcd5678ef90#myclaim",
            "the journal key joins the card id and the claim comment id"
        );
        assert_eq!(
            units.unit_thread(&unit),
            "1Rk/el ydw 修 🚨",
            "the thread is the raw short link, not the per-claim journal key"
        );
        // Not a vacuous trio: no two of them agree, and none is the internal card id.
        assert_ne!(units.unit_id(&unit), units.unit_thread(&unit));
        assert_ne!(units.unit_key(&unit), units.unit_thread(&unit));
        assert!(!units.unit_id(&unit).contains("6a4dd5de"));
    }

    #[test]
    fn brief_file_contains_description_and_new_comment() {
        // A non-empty comment set surfaces in the written brief: the standing
        // description, then the `## New comments` section with the comment text
        // role-labelled (no prior watermark, so the comment is "new").
        let h = Harness::new(cfg(1, vec![], vec![], vec![]), "me");
        let runner = ScriptRunner::new([Signal::Proceed]);
        let card = Card {
            id: "card1".into(),
            short_link: "sl-card1".into(),
            title: "Fix".into(),
            description: "do x".into(),
            checklists: Vec::new(),
            members: Vec::new(),
            labels: Vec::new(),
            created_at: Some(UNIX_EPOCH),
            comments: None,
        };
        let comments = vec![comment("h1", "also handle empty input", 100)];
        let unit = unit_of(card, comments, SELF_ID);
        h.trigger.run_one_attempt(
            &runner,
            &StopToken::new(),
            &unit,
            1,
            &ClaimMemory::default(),
        );

        let base = &runner.seen()[0];
        assert_eq!(
            std::fs::read_to_string(base.scratch_dir.join(TASK_FILE)).unwrap(),
            framed(
                "trello",
                "card",
                &unit.card.short_link,
                "Fix\n\ndo x\n\n## New comments\n\n**Dana Rivera:** also handle empty input\n"
            )
        );
    }

    /// Two board members with distinct
    /// member ids **and** distinct display names comment on a card; the brief names
    /// each of them. Over the bodies that break a formatter — multi-line with a
    /// fenced block, non-ASCII with a wide glyph, trailing whitespace — and pinned
    /// against the two things the old renderer produced instead: the flat literal
    /// `human`, and the raw `idMemberCreator`.
    #[test]
    fn the_brief_names_each_commenter_and_leaks_no_member_id() {
        let h = Harness::new(cfg(1, vec![], vec![], vec![]), "me");
        seed_source_card(&h.board, "card1");
        h.board.seed_comment_named(
            "card1",
            "h1",
            "this breaks the retry path when the token expires:\n\n```\nGET /v1 401\n```\n  ",
            "5f4d1c2b9a0000000000aa01",
            "Alice Smith",
            400,
        );
        // Only the member id tells it apart from Alice's and Bob's comments.
        h.board.seed_comment_named(
            "card1",
            "self1",
            "q2 restated, plainly: which of the two boundaries wins?\n\n- the watermark\n- the last reply\n",
            SELF_ID,
            "Robin Vale",
            450,
        );
        h.board.seed_comment_named(
            "card1",
            "h2",
            "disagree — 陳's patch already handles that 🙂",
            "5f4d1c2b9a0000000000bb02",
            "Bob Jones",
            500,
        );
        h.board.set_clock(1000);
        let clock = FakeClock::interrupting([Tick::Elapsed]);
        let stop = StopToken::new();

        let unit = h
            .trigger
            .poll(&(), &clock, &stop)
            .expect("no fatal claim verdict")
            .expect("claimed");
        let runner = ScriptRunner::new([Signal::Proceed]);
        h.trigger
            .run_one_attempt(&runner, &stop, &unit, 1, &ClaimMemory::default());

        // The whole chain, end to end: `poll` resolves the self id off the claim it
        // posted, `Unit.self_author` carries it, and the brief keys on it — Alice and
        // afkd's own unmarked reply are earlier conversation (afkd's reply is the
        // no-watermark boundary), only Bob's post-reply comment is new, and the reply
        // is labelled `afkd` rather than `Robin Vale`.
        let brief = std::fs::read_to_string(runner.seen()[0].scratch_dir.join(TASK_FILE)).unwrap();
        assert_eq!(
            brief,
            framed(
                "trello",
                "card",
                &unit.card.short_link,
                "Title\n\nBody\n\n## Earlier conversation\n\
                 \n**Alice Smith:** this breaks the retry path when the token expires:\
                 \n\n```\nGET /v1 401\n```\n\
                 \n**afkd:** q2 restated, plainly: which of the two boundaries wins?\
                 \n\n- the watermark\n- the last reply\n\
                 \n\n## New comments\n\
                 \n**Bob Jones:** disagree — 陳's patch already handles that 🙂\n"
            )
        );
        // Neither of the two shapes this replaced survives anywhere in the brief.
        assert!(!brief.contains("**human:**"), "{brief}");
        assert!(!brief.contains("5f4d1c2b9a"), "no raw member id: {brief}");
        assert!(!brief.contains("Robin Vale"), "afkd is not named: {brief}");
        // The identity key is untouched, which is what `discuss_with` keys on.
        assert!(unit
            .comments
            .iter()
            .any(|c| c.author == "5f4d1c2b9a0000000000aa01"));
    }

    // --- Error swallowing + the drive loop ---

    #[test]
    fn a_poll_board_error_is_swallowed() {
        let h = Harness::new(cfg(1, vec![], vec![], vec![]), "me");
        seed_source_card(&h.board, "card1");
        h.board.set_clock(1000);
        h.board.fail("list cards");
        let clock = FakeClock::interrupting([Tick::Elapsed]);
        let stop = StopToken::new();
        // No panic, no card.
        assert!(h
            .trigger
            .poll(&(), &clock, &stop)
            .expect("no fatal claim verdict")
            .is_none());
        // After the transient failure clears, a later poll claims as normal.
        h.board.clear_failure();
        assert!(h
            .trigger
            .poll(&(), &clock, &stop)
            .expect("no fatal claim verdict")
            .is_some());
    }

    // --- The trigger's own diagnostics route to the sink + status signal -------

    /// A trigger whose own diagnostics route into a fresh capture sink + recorder,
    /// over a shared [`MockBoard`] — the seam-test analogue of [`Harness`].
    struct DiagHarness {
        _tmp: TempDir,
        board: Arc<MockBoard>,
        capture: Arc<RecordingSink>,
        recorder: Arc<RecordingReporter>,
        /// The same capture + recorder the trigger's own diagnostics reach, for the
        /// vendor-half seams a test drives directly.
        diag: Diagnostics,
        trigger: UnitTrigger<TrelloCardUnits>,
    }
    impl DiagHarness {
        fn new(cfg: BoardConfig, owner: &str) -> Self {
            Self::as_service(cfg, identity(owner))
        }

        /// The same harness under a named [`TriggerIdentity`]: the shape the orphan
        /// handover test needs, where the marker on the board names a service the
        /// roster does not hold.
        fn as_service(cfg: BoardConfig, id: TriggerIdentity) -> Self {
            let tmp = TempDir::new().unwrap();
            let board = Arc::new(MockBoard::new());
            let capture = RecordingSink::shared();
            let recorder = RecordingReporter::shared();
            let trigger = TrelloTrigger::new(
                Box::new(Arc::clone(&board)),
                &cfg,
                tmp.path().join("work"),
                tmp.path().join("scratch"),
                id,
            )
            .with_sink(Arc::clone(&capture) as Arc<dyn LogSink>)
            .with_report(recorder.handle("svc"));
            let mut diag = Diagnostics::new();
            diag.set_sink(Arc::clone(&capture) as Arc<dyn LogSink>);
            diag.set_report(recorder.handle("svc"));
            Self {
                _tmp: tmp,
                board,
                capture,
                recorder,
                diag,
                trigger,
            }
        }
        fn captured(&self) -> Vec<(LogStream, String)> {
            self.capture.stream_texts()
        }
        fn events(&self) -> Vec<String> {
            self.recorder.snapshot()
        }
    }

    /// The captured lines on a given stream, trimmed of their trailing newline.
    /// Filtering by stream keeps each assertion coupled only to the stream it is
    /// about, so additive narration on the other stream never perturbs it.
    fn lines_on(h: &DiagHarness, stream: LogStream) -> Vec<String> {
        h.captured()
            .into_iter()
            .filter(|(s, _)| *s == stream)
            .map(|(_, l)| l.trim_end_matches('\n').to_string())
            .collect()
    }

    /// The success narration the trigger writes on [`LogStream::Stdout`].
    fn stdout_lines(h: &DiagHarness) -> Vec<String> {
        lines_on(h, LogStream::Stdout)
    }

    /// The `afkd:`-framed diagnostics the trigger writes on [`LogStream::Stderr`].
    fn stderr_lines(h: &DiagHarness) -> Vec<String> {
        lines_on(h, LogStream::Stderr)
    }

    #[test]
    fn a_poll_board_error_routes_to_the_sink_and_raises_service_error() {
        // Interactive intent (criterion 2) + status signal (criterion 3): a swallowed
        // board poll error is delivered to the capturing sink as one `afkd:`-framed
        // Stderr line (never a raw terminal write — only the capture sees it) AND raises
        // exactly one non-fire `service_error`; no `fire_failed` is emitted.
        let h = DiagHarness::new(cfg(1, vec![], vec![], vec![]), "me");
        seed_source_card(&h.board, "card1");
        h.board.set_clock(1000);
        h.board.fail("list cards");
        let clock = FakeClock::interrupting([Tick::Elapsed]);
        let stop = StopToken::new();

        assert!(h
            .trigger
            .poll(&(), &clock, &stop)
            .expect("no fatal claim verdict")
            .is_none());

        let lines = h.captured();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].0, LogStream::Stderr);
        // The `afkd:` framing is preserved byte-for-byte, as one newline-terminated line
        // (criterion 1: identical to the prior `eprintln!`).
        assert!(lines[0].1.starts_with("afkd:"));
        assert!(lines[0].1.ends_with('\n'));

        let events = h.events();
        assert_eq!(events.len(), 1);
        assert!(events[0].starts_with("service_error:svc:afkd:"));
        assert!(!events.iter().any(|e| e.starts_with("fire_failed")));
    }

    // --- Successful lifecycle actions narrate themselves to the service log -----

    /// The card the narration tests render. Its title carries the very delimiter
    /// `action_line` wraps a title in (`"`), plus wide CJK, an emoji and an em-dash —
    /// the shapes a naive formatter mangles — rather than a `T` placeholder.
    const NARRATED_TITLE: &str = "Fix \"the\" café — 修复 🚨 déjà vu";

    fn narrated_card(title: &str) -> Card {
        Card {
            id: "card1".into(),
            short_link: "sl-card1".into(),
            title: title.into(),
            description: "B".into(),
            checklists: Vec::new(),
            members: Vec::new(),
            labels: Vec::new(),
            created_at: Some(UNIX_EPOCH),
            comments: None,
        }
    }

    /// Each [`LifecycleAction`] variant's narration key. This `match` is the
    /// exhaustiveness guard: a new variant stops compiling here until it is named, and
    /// the table below must then carry a row for it — a contract a family of
    /// one-test-per-variant cases cannot enforce.
    fn narration_key(action: &LifecycleAction) -> &'static str {
        match action {
            LifecycleAction::MarkComplete => "mark_complete",
            LifecycleAction::Archive => "archive",
            LifecycleAction::MoveTo { .. } => "move_to",
            LifecycleAction::AddLabel { .. } => "add_label",
            LifecycleAction::RemoveLabel { .. } => "remove_label",
            LifecycleAction::AddMember(_) => "add_member",
            LifecycleAction::RemoveMember(_) => "remove_member",
            LifecycleAction::Comment(_) => "comment",
        }
    }

    /// Every narratable action paired with the exact line it must produce for a card
    /// titled `title`: both `MoveTo` placements, both `MemberRef` spellings, and a
    /// deliberately long multi-line comment body.
    fn narration_table(title: &str) -> Vec<(LifecycleAction, String)> {
        vec![
            (
                LifecycleAction::MarkComplete,
                format!("{ACTION_TAG} marking card \"{title}\" complete"),
            ),
            (
                LifecycleAction::Archive,
                format!("{ACTION_TAG} archiving card \"{title}\""),
            ),
            (
                move_to_at("In Progress", ListPosition::Top),
                format!("{ACTION_TAG} moving card \"{title}\" to list \"In Progress\" (at top)"),
            ),
            (
                move_to_at("Review", ListPosition::Bottom),
                format!("{ACTION_TAG} moving card \"{title}\" to list \"Review\" (at bottom)"),
            ),
            (
                add_label("Problem"),
                format!("{ACTION_TAG} adding label \"Problem\" to card \"{title}\""),
            ),
            (
                remove_label("Redo"),
                format!("{ACTION_TAG} removing label \"Redo\" from card \"{title}\""),
            ),
            (
                LifecycleAction::AddMember(MemberRef::SelfMember),
                format!("{ACTION_TAG} adding member \"self\" to card \"{title}\""),
            ),
            (
                add_member_named("marisa"),
                format!("{ACTION_TAG} adding member \"marisa\" to card \"{title}\""),
            ),
            (
                remove_member_named("marisa"),
                format!("{ACTION_TAG} removing member \"marisa\" from card \"{title}\""),
            ),
            (
                comment_action(
                    "done in 5.00s — $1.50\n\nthe rest of this body is long, multi-line, and\n\
                     has no business in a service log line",
                ),
                format!("{ACTION_TAG} commenting on card \"{title}\""),
            ),
        ]
    }

    #[test]
    fn action_line_names_the_card_and_its_operand_for_every_action() {
        // The pure render, one row per action: the `[trello]` tag, the card's *title*
        // (never its id), and the action's **configured** operand — a move's list name
        // and effective placement, and `self` for `MemberRef::SelfMember` rather than
        // the board id it resolves to.
        let card = narrated_card(NARRATED_TITLE);
        let table = narration_table(NARRATED_TITLE);
        for (action, expected) in &table {
            assert_eq!(&action_line(action, &card), expected);
        }

        // Exhaustive by construction: every variant `narration_key` knows has a row.
        let mut covered: Vec<&str> = table.iter().map(|(a, _)| narration_key(a)).collect();
        covered.sort_unstable();
        covered.dedup();
        assert_eq!(
            covered,
            [
                "add_label",
                "add_member",
                "archive",
                "comment",
                "mark_complete",
                "move_to",
                "remove_label",
                "remove_member",
            ]
        );

        // The comment row above is the proof that a body is *never* echoed: a long
        // multi-line body still leaves one short line naming only the card.
        let commented = &table[table.len() - 1].1;
        assert!(!commented.contains('\n'), "{commented}");

        // A card the board handed back with an empty title still renders a well-formed
        // line — an empty quoted pair, not a truncated or operand-less line.
        assert_eq!(
            action_line(&LifecycleAction::Archive, &narrated_card("")),
            format!("{ACTION_TAG} archiving card \"\"")
        );
    }

    #[test]
    fn applying_every_action_narrates_one_tagged_line_each_and_raises_no_error() {
        // The wiring, in one `apply_actions` over **every** variant: each dispatch arm
        // reaches the board, each action narrates exactly one line, and the narrated
        // lines *equal* `action_line`'s own output — a parity assertion against the pure
        // renderer, so a cosmetic re-wording cannot red this while a mis-wired arm still
        // does. A success is informational: no `service_error` is raised.
        let h = DiagHarness::new(cfg(1, vec![], vec![], vec![]), "me");
        h.board.add_list("Up for Grabs");
        h.board.add_list("In Progress");
        h.board.add_list("Review");
        h.board
            .add_card("Up for Grabs", "card1", NARRATED_TITLE, "B");
        h.board.seed_card_label("card1", "Redo");
        let card = narrated_card(NARRATED_TITLE);
        let actions: Vec<LifecycleAction> = narration_table(NARRATED_TITLE)
            .into_iter()
            .map(|(action, _)| action)
            .collect();

        assert_eq!(
            h.trigger
                .units()
                .apply_actions(&actions, &card, &RunFacts::none(), &h.diag),
            actions.len(),
            "every action landed",
        );

        assert_eq!(
            stdout_lines(&h),
            actions
                .iter()
                .map(|a| action_line(a, &card))
                .collect::<Vec<_>>(),
            "one narrated line per action, each the pure renderer's own output"
        );
        assert!(h.events().is_empty(), "a success raises no service_error");

        // Every arm reached the board — the log line alone would not prove it.
        let recorded = h.board.actions();
        let saw = |pred: fn(&Action) -> bool| recorded.iter().any(pred);
        assert!(saw(|a| matches!(a, Action::Complete(c) if c == "card1")));
        assert!(saw(|a| matches!(a, Action::Archive(c) if c == "card1")));
        assert_eq!(
            recorded
                .iter()
                .filter(|a| matches!(a, Action::Move { .. }))
                .count(),
            2,
            "both moves reached the board"
        );
        assert!(saw(
            |a| matches!(a, Action::AddLabel { label, .. } if label == "Problem")
        ));
        assert!(saw(
            |a| matches!(a, Action::RemoveLabel { label, .. } if label == "Redo")
        ));
        assert!(saw(
            |a| matches!(a, Action::AddMember { member, .. } if *member == MemberRef::SelfMember)
        ));
        assert!(saw(|a| matches!(
            a,
            Action::AddMember { member, .. } if matches!(member, MemberRef::Username(u) if u == "marisa")
        )));
        assert!(saw(|a| matches!(
            a,
            Action::RemoveMember { member, .. } if matches!(member, MemberRef::Username(u) if u == "marisa")
        )));
        // `post_comment` records no `Action`; the posted body is its observable.
        assert!(
            h.board
                .comments_on("card1")
                .iter()
                .any(|c| c.text.contains("no business in a service log line")),
            "the comment arm posted the body verbatim"
        );
    }

    #[test]
    fn a_failed_add_member_emits_no_success_line_and_stops_the_moment() {
        // A failing add_member narrates nothing, routes through `log_board`, and stops
        // the moment: the `move_to` queued behind it never reaches the board.
        let h = DiagHarness::new(cfg(1, vec![], vec![], vec![]), "me");
        h.board.add_list("In Progress");
        h.board.fail("add member");
        let card = Card {
            id: "card1".into(),
            short_link: "sl-card1".into(),
            title: "T".into(),
            description: "B".into(),
            checklists: Vec::new(),
            members: Vec::new(),
            labels: Vec::new(),
            created_at: Some(UNIX_EPOCH),
            comments: None,
        };

        assert_eq!(
            h.trigger.units().apply_actions(
                &[add_member_named("marisa"), move_to("In Progress")],
                &card,
                &RunFacts::none(),
                &h.diag
            ),
            0,
            "the first action failed, so none succeeded",
        );

        assert!(stdout_lines(&h).is_empty());
        let errs = stderr_lines(&h);
        assert_eq!(errs.len(), 1);
        assert!(errs[0].starts_with("afkd:"));
        let events = h.events();
        assert_eq!(events.len(), 1);
        assert!(events[0].starts_with("service_error:svc:"));
        // The moment's remaining actions did not run.
        assert!(!h
            .board
            .actions()
            .iter()
            .any(|a| matches!(a, Action::Move { .. })));
    }

    #[test]
    fn a_failed_action_emits_no_success_line_and_keeps_the_error_path() {
        // When an action fails, no success line is emitted and the existing
        // failure diagnostic still routes through `diagnose`/`log_board`: one
        // `afkd:`-framed Stderr line and exactly one non-fire `service_error`.
        let h = DiagHarness::new(cfg(1, vec![], vec![], vec![]), "me");
        h.board.add_list("In Progress");
        h.board.fail("move card");
        let card = Card {
            id: "card1".into(),
            short_link: "sl-card1".into(),
            title: "T".into(),
            description: "B".into(),
            checklists: Vec::new(),
            members: Vec::new(),
            labels: Vec::new(),
            created_at: Some(UNIX_EPOCH),
            comments: None,
        };

        assert_eq!(
            h.trigger.units().apply_actions(
                &[move_to("In Progress")],
                &card,
                &RunFacts::none(),
                &h.diag
            ),
            0,
        );

        // No success narration on Stdout.
        assert!(stdout_lines(&h).is_empty());
        // The error path is intact: one `afkd:` Stderr diagnostic.
        let errs = stderr_lines(&h);
        assert_eq!(errs.len(), 1);
        assert!(errs[0].starts_with("afkd:"));
        // Exactly one non-fire `service_error`, no `fire_failed`.
        let events = h.events();
        assert_eq!(events.len(), 1);
        assert!(events[0].starts_with("service_error:svc:"));
        assert!(!events.iter().any(|e| e.starts_with("fire_failed")));
    }

    #[test]
    fn a_won_claim_logs_a_friendly_line() {
        // Stretch: a won claim narrates a tagged line naming the card title,
        // routed through the same sink, with no error signal. `on_claim` is empty
        // here so the claim line is the only narration.
        let h = DiagHarness::new(cfg(1, vec![], vec![], vec![]), "me");
        seed_source_card(&h.board, "card1"); // title "Title"
        h.board.set_clock(1000);
        let clock = FakeClock::interrupting([Tick::Elapsed]);
        let stop = StopToken::new();

        h.trigger
            .poll(&(), &clock, &stop)
            .expect("no fatal claim verdict")
            .expect("claimed");

        let outs = stdout_lines(&h);
        assert_eq!(outs, vec![format!("{ACTION_TAG} claimed card \"Title\"")]);
        assert!(h.events().is_empty());
    }

    #[test]
    fn releasing_the_lease_logs_a_friendly_line() {
        // Stretch: releasing the lease narrates a tagged line naming the card
        // title. `on_done` is empty, so the only narration is the release line.
        let h = DiagHarness::new(cfg(1, vec![], vec![], vec![]), "me");
        seed_source_card(&h.board, "card1");
        h.board
            .seed_comment("card1", "myclaim", &claim_text("me"), 1);
        let runner = ScriptRunner::new([Signal::Proceed]);
        let unit = Unit {
            card: Card {
                id: "card1".into(),
                short_link: "sl-card1".into(),
                title: "Ship it".into(),
                description: "B".into(),
                checklists: Vec::new(),
                members: Vec::new(),
                labels: Vec::new(),
                created_at: Some(UNIX_EPOCH),
                comments: None,
            },
            claim_id: "myclaim".into(),
            comments: vec![],
            delivered_upto: UNIX_EPOCH,
            self_author: SELF_ID.into(),
        };

        h.trigger.run_unit(&runner, &StopToken::new(), &unit, &());

        let outs = stdout_lines(&h);
        assert_eq!(
            outs,
            vec![format!("{ACTION_TAG} released claim on card \"Ship it\"")]
        );
        assert!(h.events().is_empty());
    }

    // --- The serial poll loop survives a unit's wind-down faults -----

    fn seed_second_source_card(board: &MockBoard, id: &str) {
        board.add_card("Up for Grabs", id, "Title", "Body");
    }

    #[test]
    fn a_unit_panic_in_wind_down_is_swallowed_and_the_loop_polls_on() {
        // `on_claim` moves the claimed card out of the pick list so the next poll
        // unambiguously claims `card2`.
        let h = DiagHarness::new(cfg(1, vec![move_to("In Progress")], vec![], vec![]), "me");
        seed_source_card(&h.board, "card1");
        seed_second_source_card(&h.board, "card2");
        h.board.set_clock(1000);
        let runner = ScriptRunner::new([Signal::Proceed]);
        let clock = FakeClock::interrupting([Tick::Elapsed, Tick::Elapsed]);
        let stop = StopToken::new();

        let unit = h
            .trigger
            .poll(&(), &clock, &stop)
            .expect("no fatal claim verdict")
            .expect("claimed card1");
        assert_eq!(unit.card.id, "card1");

        // A board call panics mid-wind-down, after the claim.
        h.board.panic_on("delete comment");
        // `run_unit` catches the panic; it must not propagate out here.
        h.trigger.run_unit(&runner, &stop, &unit, &());

        let next = h
            .trigger
            .poll(&(), &clock, &stop)
            .expect("no fatal claim verdict")
            .expect("claimed card2");
        assert_eq!(next.card.id, "card2");

        // Exactly one Stderr diagnostic + one non-fire `service_error` carrying the
        // panic message; no `fire_failed`. The on_claim success lines narrate on
        // Stdout, so we count only the Stderr stream this test exercises.
        let errs = stderr_lines(&h);
        assert_eq!(errs.len(), 1);
        assert!(errs[0].contains("panicked"));
        let events = h.events();
        assert_eq!(events.len(), 1);
        assert!(events[0].starts_with("service_error:svc:afkd:"));
        assert!(events[0].contains("panicked"));
        assert!(!events.iter().any(|e| e.starts_with("fire_failed")));
    }

    #[test]
    fn b_clean_completion_lets_the_next_card_be_claimed() {
        // A regression guard for the happy path.
        let h = DiagHarness::new(cfg(1, vec![move_to("In Progress")], vec![], vec![]), "me");
        seed_source_card(&h.board, "card1");
        seed_second_source_card(&h.board, "card2");
        h.board.set_clock(1000);
        let runner = ScriptRunner::new([Signal::Proceed]);
        let clock = FakeClock::interrupting([Tick::Elapsed, Tick::Elapsed]);
        let stop = StopToken::new();

        let unit = h
            .trigger
            .poll(&(), &clock, &stop)
            .expect("no fatal claim verdict")
            .expect("claimed card1");
        h.trigger.run_unit(&runner, &stop, &unit, &());

        let next = h
            .trigger
            .poll(&(), &clock, &stop)
            .expect("no fatal claim verdict")
            .expect("claimed card2");
        assert_eq!(next.card.id, "card2");
        // The clean path raises no diagnostics.
        assert!(h.events().is_empty());
    }

    #[test]
    fn c_wind_down_board_error_surfaces_a_service_error_and_the_loop_polls_on() {
        let h = DiagHarness::new(cfg(1, vec![move_to("In Progress")], vec![], vec![]), "me");
        seed_source_card(&h.board, "card1");
        seed_second_source_card(&h.board, "card2");
        h.board.set_clock(1000);
        let runner = ScriptRunner::new([Signal::Proceed]);
        let clock = FakeClock::interrupting([Tick::Elapsed, Tick::Elapsed]);
        let stop = StopToken::new();

        let unit = h
            .trigger
            .poll(&(), &clock, &stop)
            .expect("no fatal claim verdict")
            .expect("claimed card1");
        h.board.fail("delete comment");
        h.trigger.run_unit(&runner, &stop, &unit, &());
        h.board.clear_failure();

        let next = h
            .trigger
            .poll(&(), &clock, &stop)
            .expect("no fatal claim verdict")
            .expect("claimed card2");
        assert_eq!(next.card.id, "card2");

        // Filter to the diagnostic stream this test is about: the claimed/on_claim
        // success lines correctly narrate on Stdout (one per claim), so we count
        // only the single `afkd:` Stderr diagnostic the wind-down error produces.
        let errs = stderr_lines(&h);
        assert_eq!(errs.len(), 1);
        assert!(errs[0].starts_with("afkd:"));
        let events = h.events();
        assert_eq!(events.len(), 1);
        assert!(events[0].starts_with("service_error:svc:"));
        assert!(!events.iter().any(|e| e.starts_with("fire_failed")));
    }

    #[test]
    fn drive_loops_through_a_board_error_then_stops_on_interrupt() {
        let h = Harness::new(cfg(1, vec![], vec![], vec![]), "me");
        seed_source_card(&h.board, "card1");
        h.board.fail("resolve list");
        let runner = ScriptRunner::new([]);
        // poll (Elapsed, swallowed error), then a stop ends the loop.
        let clock = FakeClock::interrupting([Tick::Elapsed, Tick::Interrupted]);
        let stop = StopToken::new();
        h.trigger.drive(&runner, &clock, &stop);
        // Reaching here means the loop continued past the error and drained.
        assert_eq!(runner.seen().len(), 0);
    }

    // --- Bounded property tests ---

    use proptest::prelude::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(crate::DEFAULT_PROPTEST_CASES))]

        /// A sole claim always wins; adding strictly-later claims never turns a
        /// win into a loss (only earlier live claims can). Driven through
        /// [`claim_markers`], the exact mapping the claim path feeds the shared
        /// decision — so what this covers is Trello's half of it: a `Comment`
        /// reaches [`won_claim`] with its id, post time and text intact.
        #[test]
        fn prop_later_claims_never_unseat_us(laters in proptest::collection::vec(1u64..3600, 0..6)) {
            let base = 10_000u64;
            let mut comments = vec![comment("mine", &claim_text("me"), base)];
            for (i, dt) in laters.iter().enumerate() {
                comments.push(comment(&format!("r{i}"), &claim_text("rival"), base + dt));
            }
            prop_assert!(won_claim(&claim_markers(&comments), &"mine".to_string(), CLAIM_LIFETIME));
        }
    }

    #[test]
    fn drive_claims_runs_and_finishes_one_card_end_to_end() {
        let h = Harness::new(
            cfg(
                1,
                vec![move_to("In Progress")],
                vec![move_to("Review")],
                vec![],
            ),
            "me",
        );
        seed_source_card(&h.board, "card1");
        h.board.set_clock(1000);
        let runner = ScriptRunner::new([Signal::Proceed]);
        // poll (Elapsed) -> claim -> settle (Elapsed) -> run; next poll Interrupt.
        let clock = FakeClock::interrupting([Tick::Elapsed, Tick::Elapsed, Tick::Interrupted]);
        let stop = StopToken::new();

        h.trigger.drive(&runner, &clock, &stop);

        // Exactly one run happened; the card moved start -> finish and the lease
        // was released — all in-flight work drained before drive returned.
        assert_eq!(runner.seen().len(), 1);
        let acts = h.board.actions();
        assert!(acts
            .iter()
            .any(|a| matches!(a, Action::Move { list, .. } if list == "In Progress")));
        assert!(acts
            .iter()
            .any(|a| matches!(a, Action::Move { list, .. } if list == "Review")));
        assert!(acts
            .iter()
            .any(|a| matches!(a, Action::DeleteComment { .. })));
    }

    // --- The clarification gate: park the card, badge it, re-arm on a reply ---

    /// The agent's question, as `skills/trello/ask.py` posts it — multi-paragraph,
    /// fenced, non-ASCII, with the trailing whitespace the brief trims. Nothing here
    /// is a placeholder: the brief assertions below read this text back, so a naive
    /// single-line fixture would hide exactly the wrapping and attribution bugs a
    /// real question exposes.
    const PARK_QUESTION: &str = "I can't build this confidently — the card reads two ways:\n\n\
         1. `pick_from` names the **list** a card is claimed from, or\n\
         2. it names the label 名前 the card must carry\n\n\
         ```conf\ntrigger trello { pick_from \"Up for Grabs\" }\n```\n\n\
         which did you mean? 🙏   ";

    /// The human's answer, posted after afkd's last word — the comment that re-arms
    /// a badged card. Deliberately as rich as the question it answers.
    const PARK_REPLY: &str = "reading 1 — the **list**. 看 gallery/06:\n\n\
         ```conf\npick_from \"Up for Grabs\"\n```\n\n\
         drop the label idea entirely.  ";

    /// A runner standing in for `skills/trello/ask.py`: it posts the question on the
    /// card and *then* writes the [`PARK_FILE`] marker into the attempt's own scratch
    /// dir — the helper's own order, so a test can never observe a parked card with
    /// no question on it. Counts its runs, so "a park never burns the remaining
    /// attempts" is a direct reading.
    struct AskRunner {
        board: Arc<MockBoard>,
        card: String,
        /// The facts the attempt reports. Its `outcome` is how the workflow chose to
        /// stop at the ask — a `fail` gate, a `break`, or simply running out of steps
        /// — which the park is deliberately indifferent to.
        facts: RunFacts,
        runs: Mutex<u32>,
    }
    impl AskRunner {
        fn new(board: &Arc<MockBoard>, card: &str, outcome: Signal) -> Self {
            Self::with_facts(
                board,
                card,
                RunFacts {
                    outcome,
                    ..RunFacts::none()
                },
            )
        }
        fn with_facts(board: &Arc<MockBoard>, card: &str, facts: RunFacts) -> Self {
            Self {
                board: Arc::clone(board),
                card: card.to_string(),
                facts,
                runs: Mutex::new(0),
            }
        }
        fn runs(&self) -> u32 {
            *lock(&self.runs)
        }
    }
    impl StepsRunner for AskRunner {
        fn run_once(&self, base: &RunContext) -> Signal {
            self.run_once_facts(base).outcome
        }
        fn run_once_facts(&self, base: &RunContext) -> RunFacts {
            *lock(&self.runs) += 1;
            self.board
                .post_comment(&self.card, PARK_QUESTION)
                .expect("the question posts before anything parks");
            std::fs::write(base.scratch_dir.join(PARK_FILE), b"").unwrap();
            self.facts.clone()
        }
        fn run_body(&self, base: &RunContext, _body: &[afkd_config::Step]) -> Signal {
            self.run_once(base)
        }
    }

    /// The realistic service shape: two attempts allowed, `on_claim` moves the card
    /// into `In Progress`, `on_done` moves it to `Review`, and `on_fail` is the
    /// dead-end to avoid — `Backlog` under a red `Problem` label.
    fn park_cfg() -> BoardConfig {
        cfg(
            2,
            vec![move_to("In Progress")],
            vec![move_to("Review")],
            vec![move_to("Backlog"), add_label("Problem")],
        )
    }

    /// One card in `pick_from` with a human's opening comment, a second card queued
    /// behind it, and the `Backlog` list `on_fail` would use. The board every park
    /// test starts from.
    fn seed_park_board(board: &MockBoard) {
        seed_source_card(board, "card1");
        board.add_list("Backlog");
        board.add_card("Up for Grabs", "queued", "Next up", "Body");
        board.seed_comment_named(
            "card1",
            "h0",
            "the retry backoff is wrong — see the header",
            "mem-otto",
            "Otto Ek",
            100,
        );
        board.set_clock(1000);
    }

    /// Drive exactly one beat: the poll wait, the claim settle, then the loop-ending
    /// interrupt on the next wait.
    fn one_beat() -> FakeClock {
        FakeClock::interrupting([Tick::Elapsed, Tick::Elapsed, Tick::Interrupted])
    }

    /// Whether the card carries the awaiting badge, read back off the board.
    fn is_badged(board: &MockBoard, card: &str) -> bool {
        board
            .read_card(card)
            .unwrap()
            .is_some_and(|c| c.labels.iter().any(|l| l == AWAITING_LABEL))
    }

    #[test]
    fn a_park_marker_parks_the_card_whatever_signal_ended_the_run() {
        // The gate, end to end and over all three ways a workflow can stop at the ask:
        // the `if … { fail }` gate the docs prescribe, a `break`, and a run that simply
        // ends. `classify` reads the marker BEFORE the signal, so all three park —
        // which is the point, since how the workflow chose to stop says nothing about
        // what the agent asked for.
        //
        // With `max_attempts 2` and no `on_park` configured: one attempt runs, no
        // `[afkd-attempt]` marker goes up, `on_fail` never fires (no move to Backlog,
        // no `Problem` label), `on_done` never fires either, the card does not move
        // again, it gains `Awaiting Reply`, and the claim comment is released.
        for outcome in [
            Signal::Fault("parked: awaiting a human reply".into()),
            Signal::Break,
            Signal::Proceed,
        ] {
            let h = Harness::new(park_cfg(), "me");
            seed_park_board(&h.board);
            let runner = AskRunner::new(&h.board, "card1", outcome.clone());

            h.trigger.drive(&runner, &one_beat(), &StopToken::new());

            assert_eq!(
                runner.runs(),
                1,
                "a park is terminal, whatever ended it: {outcome:?}"
            );
            let comments = h.board.comments_on("card1");
            assert!(
                !comments.iter().any(|c| c.text.starts_with(ATTEMPT_MARKER)),
                "a park is not a failed attempt: {comments:?}"
            );
            assert!(
                comments.iter().all(|c| !is_claim(&c.text)),
                "the lease is released: {comments:?}"
            );
            assert!(
                comments.iter().any(|c| c.text == PARK_QUESTION),
                "the agent's question is on the card: {comments:?}"
            );
            let acts = h.board.actions();
            assert!(
                acts.iter().any(
                    |a| matches!(a, Action::AddLabel { card, label } if card == "card1" && label == AWAITING_LABEL)
                ),
                "the trigger badges the card itself, with no on_park block: {acts:?}"
            );
            assert!(
                !acts
                    .iter()
                    .any(|a| matches!(a, Action::AddLabel { label, .. } if label == "Problem")),
                "on_fail never ran: {acts:?}"
            );
            // The only move is `on_claim`'s: neither terminal moment fired, so the card
            // sits where the run left it, badged.
            let moves: Vec<&str> = acts
                .iter()
                .filter_map(|a| match a {
                    Action::Move { list, .. } => Some(list.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(moves, ["In Progress"], "the card does not move on a park");
            assert!(is_badged(&h.board, "card1"), "the badge is on the board");
        }
    }

    #[test]
    fn a_parked_card_is_re_armed_by_a_reply_ahead_of_pick_from() {
        // The whole mechanism in one run: park a card for real, answer it, and watch
        // the next beat pick it up — from `In Progress`, where its `on_claim` left it,
        // ahead of the card waiting at the head of `pick_from`. The badge the scan
        // finds is the one `finish` wrote; nothing here is hand-seeded.
        let h = Harness::new(park_cfg(), "me");
        seed_park_board(&h.board);
        let runner = AskRunner::new(&h.board, "card1", Signal::Fault("parked".into()));
        h.trigger.drive(&runner, &one_beat(), &StopToken::new());
        assert!(is_badged(&h.board, "card1"));

        // The human answers, after afkd's `[afkd-ran]` watermark.
        h.board
            .seed_comment_named("card1", "reply", PARK_REPLY, "mem-otto", "Otto Ek", 2000);

        let unit = h
            .trigger
            .poll(
                &(),
                &FakeClock::interrupting([Tick::Elapsed]),
                &StopToken::new(),
            )
            .expect("no fatal claim verdict")
            .expect("the answered card is claimed");

        assert_eq!(
            unit.card.id, "card1",
            "the parked card is claimed ahead of the head of pick_from"
        );
        assert!(
            h.board.actions().iter().any(
                |a| matches!(a, Action::RemoveLabel { card, label } if card == "card1" && label == AWAITING_LABEL)
            ),
            "the badge comes off on the re-claim: {:?}",
            h.board.actions()
        );
        assert!(!is_badged(&h.board, "card1"));

        // The fresh brief carries the reply as new, and the agent's own question as
        // prior conversation attributed to afkd — never fed back as human feedback.
        let layout = h.trigger.units().scratch_layout(&unit);
        let (path, brief) = &layout[0];
        assert_eq!(path, &PathBuf::from(TASK_FILE));
        let (earlier, new) = brief
            .split_once("## New comments")
            .expect("the brief has a new-comments section");
        assert!(
            new.contains("**Otto Ek:** reading 1 — the **list**. 看 gallery/06:"),
            "the reply is delivered under New comments: {new}"
        );
        assert!(
            new.contains("drop the label idea entirely."),
            "the reply's whole body is carried, trimmed: {new}"
        );
        assert!(
            !new.contains("which did you mean?"),
            "afkd's own question is not new feedback: {new}"
        );
        assert!(
            earlier.contains("**afkd:** I can't build this confidently"),
            "the question reads as afkd's prior turn: {earlier}"
        );
    }

    #[test]
    fn a_resumed_parked_card_gets_a_full_attempt_budget() {
        // A re-armed card is an ordinary fresh claim, so it starts with all of
        // `max_attempts` again — a card can park, be answered, and park again, one
        // attempt per exchange, rather than spending its budget on the asking.
        let h = Harness::new(park_cfg(), "me");
        seed_park_board(&h.board);
        h.trigger.drive(
            &AskRunner::new(&h.board, "card1", Signal::Fault("parked".into())),
            &one_beat(),
            &StopToken::new(),
        );
        h.board
            .seed_comment_named("card1", "reply", PARK_REPLY, "mem-otto", "Otto Ek", 2000);
        let unit = h
            .trigger
            .poll(
                &(),
                &FakeClock::interrupting([Tick::Elapsed]),
                &StopToken::new(),
            )
            .expect("no fatal claim verdict")
            .expect("claimed");

        let runner = ScriptRunner::new([
            Signal::Fault("cargo test: 3 failed".into()),
            Signal::Fault("cargo test: 1 failed".into()),
        ]);
        h.trigger.run_unit(&runner, &StopToken::new(), &unit, &());

        assert_eq!(runner.runs(), 2, "the resumed card gets both attempts");
    }

    #[test]
    fn a_discuss_service_re_arms_a_parked_card_from_its_own_last_word() {
        // The grooming path posts no `[afkd-ran]` watermark, so the boundary the reply
        // is measured against is afkd's newest conversational comment — which, on a
        // parked card, is the agent's question. A comment after it re-arms the card;
        // the question itself never does.
        let h = Harness::new(
            BoardConfig {
                on_claim: vec![move_to("In Progress")],
                ..discuss_cfg(DiscussWith::Anyone)
            },
            "me",
        );
        seed_park_board(&h.board);
        h.trigger.drive(
            &AskRunner::new(&h.board, "card1", Signal::Fault("parked".into())),
            &one_beat(),
            &StopToken::new(),
        );
        assert!(
            !h.board.comments_on("card1").iter().any(|c| is_ran(&c.text)),
            "the discuss path posts no watermark"
        );
        assert!(is_badged(&h.board, "card1"));

        // Unanswered, it is left alone however many beats pass.
        for _ in 0..2 {
            assert!(
                h.trigger
                    .poll(
                        &(),
                        &FakeClock::interrupting([Tick::Elapsed]),
                        &StopToken::new()
                    )
                    .expect("no fatal claim verdict")
                    .is_none_or(|u| u.card.id != "card1"),
                "an unanswered parked card is not re-claimed"
            );
        }

        h.board
            .seed_comment_named("card1", "reply", PARK_REPLY, "mem-otto", "Otto Ek", 3000);
        let unit = h
            .trigger
            .poll(
                &(),
                &FakeClock::interrupting([Tick::Elapsed]),
                &StopToken::new(),
            )
            .expect("no fatal claim verdict")
            .expect("claimed");
        assert_eq!(unit.card.id, "card1");
    }

    #[test]
    fn a_silent_parked_discuss_turn_backstops_awaiting_a_reply() {
        // A parked turn on the `discuss_with` path that said nothing still has to
        // leave afkd last-speaker, or the reply gate re-fires the card every poll.
        // Gitea's wording, so one park reads the same whichever vendor posted it.
        let clean = backstop_text(UnitOutcome::Clean, &RunFacts::none());
        let parked = backstop_text(UnitOutcome::Park, &RunFacts::none());
        assert_eq!(parked, "awaiting a human reply");
        assert_ne!(parked, clean, "a park is not a nothing-to-add turn");
        assert!(!is_control_marker(&parked), "{parked}");

        let h = Harness::new(discuss_cfg(DiscussWith::Anyone), "me");
        seed_source_card(&h.board, "card1");
        h.board
            .seed_comment("card1", "myclaim", &claim_text("me"), 1);
        // A runner that parks without posting anything: the marker alone.
        struct SilentAsk;
        impl StepsRunner for SilentAsk {
            fn run_once(&self, base: &RunContext) -> Signal {
                std::fs::write(base.scratch_dir.join(PARK_FILE), b"").unwrap();
                Signal::Fault("parked".into())
            }
            fn run_body(&self, base: &RunContext, _body: &[afkd_config::Step]) -> Signal {
                self.run_once(base)
            }
        }

        h.trigger
            .run_unit(&SilentAsk, &StopToken::new(), &claimed_unit("card1"), &());

        let comments = h.board.comments_on("card1");
        let replies: Vec<&Comment> = comments
            .iter()
            .filter(|c| c.author == SELF_ID && !is_control_marker(&c.text))
            .collect();
        assert_eq!(replies.len(), 1, "exactly one backstop: {comments:?}");
        assert_eq!(replies[0].text, "awaiting a human reply");
        // Both, and in that order: the park owner marker goes up LAST, after the
        // backstop decision. Posted first it would count as afkd speaking — the
        // last-speaker diff applies no marker exemption — and the backstop above would
        // never have been written at all.
        assert_eq!(
            comments
                .iter()
                .filter_map(|c| park_service(&c.text))
                .collect::<Vec<_>>(),
            [TEST_SERVICE],
            "the park still names its owner: {comments:?}"
        );
        let backstop_at = comments
            .iter()
            .position(|c| c.text == "awaiting a human reply")
            .expect("the backstop is on the card");
        let marker_at = comments
            .iter()
            .position(|c| is_park(&c.text))
            .expect("the marker is on the card");
        assert!(
            backstop_at < marker_at,
            "the marker is posted after the backstop: {comments:?}"
        );
    }

    // --- The parked scan: what it reads, what it skips, what it costs ---

    /// A board with one badged card parked in `In Progress` and one ordinary card at
    /// the head of `pick_from`, hand-seeded so a scan test starts from the state a
    /// park leaves behind without re-driving one. `reply` adds the human answer.
    ///
    /// The thread is the realistic one: the human's opening ask, afkd's question, and
    /// the run's `[afkd-ran]` watermark drawing the line the reply is measured from.
    ///
    /// Ownerless, as a card parked by a build older than [`PARK_MARKER`] is: the tests
    /// that are about ownership seed one with [`parked_board_owned_by`].
    fn parked_board(h: &Harness, reply: bool) {
        parked_board_owned_by(h, reply, None);
    }

    /// [`parked_board`] with `marker` posted as afkd's own comment between the
    /// watermark and the human's reply — where a real park writes it, since `finish`
    /// posts it last. `None` leaves the card ownerless.
    fn parked_board_owned_by(h: &Harness, reply: bool, marker: Option<&str>) {
        h.board.add_list("Up for Grabs");
        h.board.add_list("In Progress");
        h.board
            .add_card("In Progress", "parked", "Fix the retry backoff", "Body");
        h.board.seed_card_label("parked", AWAITING_LABEL);
        h.board
            .add_card("Up for Grabs", "queued", "Next up", "Body");
        h.board.seed_comment_named(
            "parked",
            "h0",
            "the retry backoff is wrong",
            "mem-otto",
            "Otto Ek",
            100,
        );
        h.board
            .seed_comment_by("parked", "ask", PARK_QUESTION, SELF_ID, 200);
        h.board.seed_comment(
            "parked",
            "ran",
            &ran_text("me", UNIX_EPOCH + Duration::from_secs(200)),
            210,
        );
        if let Some(marker) = marker {
            h.board
                .seed_comment_by("parked", "park", marker, SELF_ID, 220);
        }
        if reply {
            h.board
                .seed_comment_named("parked", "reply", PARK_REPLY, "mem-otto", "Otto Ek", 300);
        }
        h.board.set_clock(1000);
    }

    /// One poll over `h`, returning the claimed card's id (if any).
    fn poll_claim(h: &Harness) -> Option<String> {
        h.trigger
            .poll(
                &(),
                &FakeClock::interrupting([Tick::Elapsed]),
                &StopToken::new(),
            )
            .expect("no fatal claim verdict")
            .map(|u| u.card.id)
    }

    #[test]
    fn a_badged_card_with_no_reply_is_left_alone_and_the_beat_claims_on() {
        // The steady state while a question waits: the scan reads the badged card,
        // finds no reply, leaves it exactly as it is — no claim, no badge change, no
        // move — and the same beat goes on to claim the card waiting in `pick_from`.
        // A scan that stalled the beat would starve the queue behind one question.
        let h = Harness::new(cfg(1, vec![move_to("In Progress")], vec![], vec![]), "me");
        parked_board(&h, false);

        assert_eq!(poll_claim(&h).as_deref(), Some("queued"));
        assert_eq!(h.board.card_reads(), ["parked"], "one full read, no more");
        assert!(is_badged(&h.board, "parked"), "the badge stays on");
        assert!(
            !h.board
                .actions()
                .iter()
                .any(|a| matches!(a, Action::RemoveLabel { card, .. } if card == "parked")),
            "nothing is taken off an unanswered card: {:?}",
            h.board.actions()
        );
        assert!(
            h.board
                .comments_on("parked")
                .iter()
                .all(|c| !is_claim(&c.text)),
            "an unanswered card is never even claimed"
        );
    }

    #[test]
    fn an_archived_badged_card_is_never_scanned() {
        // `GET /boards/{id}/cards` answers with the board's OPEN cards, so archiving a
        // parked card is all it takes to retire it — no ledger entry to prune, and not
        // even a read spent on it.
        let h = Harness::new(cfg(1, vec![], vec![], vec![]), "me");
        parked_board(&h, true);
        h.board.archive_card("parked").unwrap();

        assert_eq!(poll_claim(&h).as_deref(), Some("queued"));
        assert!(
            h.board.card_reads().is_empty(),
            "an archived card costs no read: {:?}",
            h.board.card_reads()
        );
    }

    #[test]
    fn a_card_gone_between_the_two_reads_is_skipped() {
        // The narrow race the `Ok(None)` arm exists for: the board listed the card,
        // and by the time its own read went out it had been archived. That is a state
        // to step over, not an error — and the beat carries on into `pick_from`.
        let h = Harness::new(cfg(1, vec![], vec![], vec![]), "me");
        parked_board(&h, true);
        h.board.vanish_on_read("parked");

        assert_eq!(poll_claim(&h).as_deref(), Some("queued"));
        assert_eq!(h.board.card_reads(), ["parked"]);
        assert!(
            h.board
                .comments_on("parked")
                .iter()
                .all(|c| !is_claim(&c.text)),
            "a vanished card is never claimed"
        );
    }

    #[test]
    fn a_badged_card_whose_read_fails_stays_badged_and_the_beat_polls_on() {
        // A board fault on ONE card is not the poll failing: it is surfaced, the card
        // keeps its badge so a later beat retries it, and `pick_from` is still read.
        let h = DiagHarness::new(cfg(1, vec![], vec![], vec![]), "me");
        h.board.add_list("Up for Grabs");
        h.board.add_list("In Progress");
        h.board
            .add_card("In Progress", "parked", "Fix the retry backoff", "Body");
        h.board.seed_card_label("parked", AWAITING_LABEL);
        h.board
            .add_card("Up for Grabs", "queued", "Next up", "Body");
        h.board.set_clock(1000);
        h.board.fail("read card");

        let claimed = h
            .trigger
            .poll(
                &(),
                &FakeClock::interrupting([Tick::Elapsed]),
                &StopToken::new(),
            )
            .expect("no fatal claim verdict")
            .map(|u| u.card.id);

        assert_eq!(claimed.as_deref(), Some("queued"), "the beat polls on");
        let errs = stderr_lines(&h);
        assert_eq!(errs.len(), 1, "the fault is surfaced once: {errs:?}");
        assert!(errs[0].contains("read card"), "{errs:?}");
        h.board.clear_failure();
        assert!(
            is_badged(&h.board, "parked"),
            "it stays badged, to be retried"
        );
    }

    #[test]
    fn a_badged_card_carrying_a_denied_label_is_skipped() {
        // `without_label` is the human's live veto, and the one intake gate the scan
        // re-applies: badge a parked card excluded and afkd takes its hands off it,
        // however new the reply. The gates it does NOT re-apply (`require_label`,
        // `require_member`, `min_age`) were all passed at the first claim.
        let h = Harness::new(
            BoardConfig {
                without_label: vec!["Hold".into()],
                require_label: Some("Ready".into()),
                ..cfg(1, vec![], vec![], vec![])
            },
            "me",
        );
        parked_board(&h, true);
        h.board.seed_card_label("parked", "Hold");
        // The queued card has to pass `require_label` to be the fall-through claim.
        h.board.seed_card_label("queued", "Ready");

        assert_eq!(poll_claim(&h).as_deref(), Some("queued"));
        assert_eq!(h.board.card_reads(), ["parked"], "read, then vetoed");
        assert!(
            h.board
                .comments_on("parked")
                .iter()
                .all(|c| !is_claim(&c.text)),
            "a vetoed card is never claimed"
        );
        // And the gate it does not re-apply: the parked card carries no `Ready`, yet
        // it was only the veto that stopped it — drop the veto and it claims.
        let h2 = Harness::new(
            BoardConfig {
                require_label: Some("Ready".into()),
                ..cfg(1, vec![], vec![], vec![])
            },
            "me",
        );
        parked_board(&h2, true);
        h2.board.seed_card_label("queued", "Ready");
        assert_eq!(
            poll_claim(&h2).as_deref(),
            Some("parked"),
            "require_label is not re-applied to a card that already passed it"
        );
    }

    #[test]
    fn a_badged_card_under_a_live_claim_is_stepped_over() {
        // Someone has it in hand — another process, or this one on a beat where the
        // badge outlived the release. The claim race would only say the same thing,
        // one round trip and one posted-then-deleted comment later.
        let h = Harness::new(cfg(1, vec![], vec![], vec![]), "me");
        parked_board(&h, true);
        h.board.seed_comment_by(
            "parked",
            "rival",
            &claim_text("other-host"),
            "mem-other",
            live_secs(5),
        );

        assert_eq!(poll_claim(&h).as_deref(), Some("queued"));
        assert_eq!(h.board.card_reads(), ["parked"]);
    }

    #[test]
    fn a_badged_card_dragged_into_pick_from_is_claimed_once_and_unbadged() {
        // The badge is a lock, but this card names no holder — it carries no owner
        // marker, so it is anyone's — and this service is the only one configured
        // anyway. It is claimed by the ordinary scan and unbadged there, with no
        // second rule. Exactly one claim comment is posted, so the two scans cannot
        // both take it.
        let h = Harness::new(cfg(1, vec![], vec![], vec![]), "me");
        h.board.add_list("Up for Grabs");
        h.board
            .add_card("Up for Grabs", "parked", "Fix the retry backoff", "Body");
        h.board.seed_card_label("parked", AWAITING_LABEL);
        h.board
            .seed_comment_by("parked", "ask", PARK_QUESTION, SELF_ID, 200);
        h.board.set_clock(1000);

        assert_eq!(poll_claim(&h).as_deref(), Some("parked"));
        assert_eq!(
            h.board
                .comments_on("parked")
                .iter()
                .filter(|c| is_claim(&c.text))
                .count(),
            1,
            "claimed once, by one scan or the other — never both"
        );
        assert_eq!(
            h.board
                .actions()
                .iter()
                .filter(
                    |a| matches!(a, Action::RemoveLabel { label, .. } if label == AWAITING_LABEL)
                )
                .count(),
            1,
            "and unbadged once: {:?}",
            h.board.actions()
        );
        assert!(!is_badged(&h.board, "parked"));
    }

    // --- Park ownership: a parked card goes back to the service that parked it ---

    #[test]
    fn a_parked_card_is_resumed_only_by_the_service_that_parked_it() {
        // The collision the ownership rule exists to stop. Two services each run a
        // `trigger trello` block over one board; `afkd::develop` parks a card asking a
        // question and the owner answers it. The sweep runs ahead of the `pick_from`
        // resolve on every beat, so without a rule the service whose beat lands first
        // takes the card — and a discusser ends up running its grooming workflow
        // against a question the *builder* asked, while the builder's `max_attempts`
        // budget for that card goes unspent.
        let board = Arc::new(MockBoard::new());
        let roster = [TEST_SERVICE, OTHER_SERVICE];
        let dev = Harness::on_board(Arc::clone(&board), park_cfg(), "me", TEST_SERVICE, &roster);
        seed_park_board(&board);
        // The discusser's own source list — "grooming happens here and only here" —
        // left empty, so anything it claims can only have come from the sweep.
        board.add_list("Discussion");
        let discuss = Harness::on_board(
            Arc::clone(&board),
            BoardConfig {
                pick_from: "Discussion".into(),
                ..park_cfg()
            },
            "me",
            OTHER_SERVICE,
            &roster,
        );

        // A real park, driven through `finish`: the marker on the card is the one the
        // production path wrote, not a hand-seeded stand-in.
        dev.trigger.drive(
            &AskRunner::new(&board, "card1", Signal::Fault("parked".into())),
            &one_beat(),
            &StopToken::new(),
        );
        assert_eq!(
            board
                .comments_on("card1")
                .iter()
                .filter_map(|c| park_service(&c.text).map(str::to_string))
                .collect::<Vec<_>>(),
            [TEST_SERVICE],
            "the park names the service that parked it: {:?}",
            board.comments_on("card1")
        );
        // The owner answers, after afkd's `[afkd-ran]` watermark — so the card really
        // is re-armed, and only ownership can be what holds the discusser off.
        board.seed_comment_named("card1", "reply", PARK_REPLY, "mem-otto", "Otto Ek", 2000);

        // The discusser's beat lands first. It reads the card — the marker lives in the
        // thread, so it must — and steps over it in silence.
        let before_comments = board.comments_on("card1");
        let before_actions = board.actions();
        assert_eq!(poll_claim(&discuss), None, "the discusser claims nothing");
        assert_eq!(
            board.comments_on("card1"),
            before_comments,
            "and writes nothing to the card — not even a claim it would take back"
        );
        assert_eq!(
            board.actions(),
            before_actions,
            "no label, no move, nothing: {:?}",
            board.actions()
        );
        assert!(
            is_badged(&board, "card1"),
            "the card is still parked, waiting for its owner"
        );

        // And the service that parked it does claim it, on its own next beat — so the
        // assertions above are not green because the card was unclaimable.
        assert_eq!(poll_claim(&dev).as_deref(), Some("card1"));
    }

    #[test]
    fn without_the_owner_marker_the_rival_service_takes_the_card() {
        // The control leg for the test above: the identical board, the identical
        // discusser, the identical answered card — with the owner marker stripped off.
        // It claims. So "the discusser wrote nothing" is the ownership rule holding,
        // not the discusser failing to reach the card at all.
        let board = Arc::new(MockBoard::new());
        let roster = [TEST_SERVICE, OTHER_SERVICE];
        let dev = Harness::on_board(Arc::clone(&board), park_cfg(), "me", TEST_SERVICE, &roster);
        seed_park_board(&board);
        board.add_list("Discussion");
        let discuss = Harness::on_board(
            Arc::clone(&board),
            BoardConfig {
                pick_from: "Discussion".into(),
                ..park_cfg()
            },
            "me",
            OTHER_SERVICE,
            &roster,
        );
        dev.trigger.drive(
            &AskRunner::new(&board, "card1", Signal::Fault("parked".into())),
            &one_beat(),
            &StopToken::new(),
        );
        board.seed_comment_named("card1", "reply", PARK_REPLY, "mem-otto", "Otto Ek", 2000);

        let marker = board
            .comments_on("card1")
            .into_iter()
            .find(|c| is_park(&c.text))
            .expect("the park wrote a marker");
        board.delete_comment("card1", &marker.id).unwrap();

        assert_eq!(
            poll_claim(&discuss).as_deref(),
            Some("card1"),
            "an ownerless answered card is anyone's"
        );
    }

    #[test]
    fn instance_copies_of_one_service_are_one_park_owner() {
        // Ownership is at the granularity of the *configured service*, not the
        // instance: a pool copy resumes what its base parked and vice versa, since
        // `afkd::develop` and `afkd::develop+1` are one service wearing different index
        // suffixes (ADR-0047 decision #8). Anything stricter would strand a card
        // whenever the pool that parked it scaled down between the ask and the answer.
        // The resumer's own name arrives already stripped (`trello_identity` does it);
        // the marker's is stripped here, on the read side.
        for (parked_by, resumer) in [
            ("afkd::develop", "afkd::develop+1"),
            ("afkd::develop+1", "afkd::develop"),
            ("afkd::develop+1", "afkd::develop+2"),
        ] {
            let h = Harness::on_board(
                Arc::new(MockBoard::new()),
                cfg(1, vec![], vec![], vec![]),
                "me",
                instance_base(resumer).unwrap_or(resumer),
                &[TEST_SERVICE, OTHER_SERVICE],
            );
            parked_board_owned_by(&h, true, Some(&park_text(parked_by)));

            assert_eq!(
                poll_claim(&h).as_deref(),
                Some("parked"),
                "{resumer} must resume what {parked_by} parked"
            );
        }
    }

    #[test]
    fn a_parked_card_naming_no_owner_is_claimed_by_any_service() {
        // Three ways a badged, answered card can name nobody: no marker at all (parked
        // by a build older than the marker, or one whose post failed), a bare marker,
        // and a marker whose `service=` carries no value. All three read as ownerless
        // and are claimed by whichever service sweeps them — today's behaviour, and the
        // same branch the orphan case takes, which is why ADR-0069 owes no migration.
        for marker in [
            None,
            Some(PARK_MARKER.to_string()),
            Some(format!("{PARK_MARKER} service=")),
        ] {
            let h = Harness::on_board(
                Arc::new(MockBoard::new()),
                cfg(1, vec![], vec![], vec![]),
                "me",
                OTHER_SERVICE,
                &[TEST_SERVICE, OTHER_SERVICE],
            );
            parked_board_owned_by(&h, true, marker.as_deref());

            assert_eq!(
                poll_claim(&h).as_deref(),
                Some("parked"),
                "an ownerless card is anyone's: {marker:?}"
            );
        }
    }

    #[test]
    fn a_park_marker_naming_a_vanished_service_is_taken_over_with_one_line() {
        // A rename must not strand a card. The marker names `afkd::groom`, which this
        // config no longer runs, so the card is orphaned and whoever sweeps it takes it
        // — with one line in the scrollback naming the card and the service that let go
        // of it, so the handover is not silent. A handover is not a fault, so it goes
        // out on stdout and raises no `service_error`.
        let h = DiagHarness::as_service(
            cfg(1, vec![], vec![], vec![]),
            TriggerIdentity {
                owner: "me".into(),
                service: TEST_SERVICE.into(),
                roster: vec![TEST_SERVICE.into(), OTHER_SERVICE.into()],
            },
        );
        h.board.add_list("Up for Grabs");
        h.board.add_list("In Progress");
        // A hostile title — the delimiter the line wraps it in, wide CJK, an emoji and
        // an em-dash — rather than a placeholder.
        h.board
            .add_card("In Progress", "parked", NARRATED_TITLE, "Body");
        h.board.seed_card_label("parked", AWAITING_LABEL);
        h.board
            .seed_comment_by("parked", "ask", PARK_QUESTION, SELF_ID, 200);
        h.board.seed_comment(
            "parked",
            "ran",
            &ran_text("me", UNIX_EPOCH + Duration::from_secs(200)),
            210,
        );
        h.board
            .seed_comment_by("parked", "park", &park_text("afkd::groom"), SELF_ID, 220);
        h.board
            .seed_comment_named("parked", "reply", PARK_REPLY, "mem-otto", "Otto Ek", 300);
        h.board.set_clock(1000);

        let claimed = h
            .trigger
            .poll(
                &(),
                &FakeClock::interrupting([Tick::Elapsed]),
                &StopToken::new(),
            )
            .expect("no fatal claim verdict")
            .map(|u| u.card.id);
        assert_eq!(
            claimed.as_deref(),
            Some("parked"),
            "an orphaned card falls free"
        );

        let stdout = stdout_lines(&h);
        let handovers: Vec<&String> = stdout
            .iter()
            .filter(|l| l.contains("no longer runs"))
            .collect();
        assert_eq!(handovers.len(), 1, "narrated exactly once: {stdout:?}");
        assert_eq!(
            handovers[0],
            &orphan_line(&narrated_card(NARRATED_TITLE), "afkd::groom"),
            "the shared formatter's line, over the real card"
        );
        assert!(
            handovers[0].contains(NARRATED_TITLE) && handovers[0].contains("afkd::groom"),
            "it names both the card and the service that let go: {}",
            handovers[0]
        );
        assert!(
            stderr_lines(&h).is_empty(),
            "a handover is not a diagnostic: {:?}",
            stderr_lines(&h)
        );
        assert!(
            !h.events().iter().any(|e| e.starts_with("service_error")),
            "and reddens nothing on the dashboard: {:?}",
            h.events()
        );
    }

    #[test]
    fn a_card_owned_by_a_live_sibling_is_swept_past_in_silence() {
        // The skip is silent on purpose: a card another service owns is swept past on
        // every beat for as long as that service takes to get to it, and a line per
        // beat would flood the scrollback. Only the orphan handover narrates, once.
        let h = DiagHarness::as_service(
            cfg(1, vec![], vec![], vec![]),
            TriggerIdentity {
                owner: "me".into(),
                service: OTHER_SERVICE.into(),
                roster: vec![TEST_SERVICE.into(), OTHER_SERVICE.into()],
            },
        );
        h.board.add_list("Up for Grabs");
        h.board.add_list("In Progress");
        h.board
            .add_card("In Progress", "parked", NARRATED_TITLE, "Body");
        h.board.seed_card_label("parked", AWAITING_LABEL);
        h.board
            .seed_comment_by("parked", "ask", PARK_QUESTION, SELF_ID, 200);
        h.board.seed_comment(
            "parked",
            "ran",
            &ran_text("me", UNIX_EPOCH + Duration::from_secs(200)),
            210,
        );
        h.board
            .seed_comment_by("parked", "park", &park_text(TEST_SERVICE), SELF_ID, 220);
        h.board
            .seed_comment_named("parked", "reply", PARK_REPLY, "mem-otto", "Otto Ek", 300);
        h.board.set_clock(1000);

        for _ in 0..3 {
            assert!(h
                .trigger
                .poll(
                    &(),
                    &FakeClock::interrupting([Tick::Elapsed]),
                    &StopToken::new(),
                )
                .expect("no fatal claim verdict")
                .is_none());
        }
        assert!(
            stdout_lines(&h).is_empty(),
            "three beats, not one line: {:?}",
            stdout_lines(&h)
        );
        assert!(stderr_lines(&h).is_empty(), "{:?}", stderr_lines(&h));
        assert!(h.events().is_empty(), "{:?}", h.events());
    }

    #[test]
    fn a_park_leaves_exactly_one_owner_marker_and_the_reclaim_removes_it() {
        // The invariant that keeps the sweep's rule one readable comparison instead of
        // a staleness question: a marker exists exactly while the card is parked. A
        // leftover from an earlier park — one whose delete never reached the board — is
        // pruned when the new one goes up, so a card never carries two; and the
        // re-claim strips the live one, so an unbadged card never carries any.
        let h = Harness::new(park_cfg(), "me");
        seed_park_board(&h.board);
        h.board
            .seed_comment_by("card1", "stale-park", &park_text("afkd::old"), SELF_ID, 150);

        h.trigger.drive(
            &AskRunner::new(&h.board, "card1", Signal::Fault("parked".into())),
            &one_beat(),
            &StopToken::new(),
        );

        let markers: Vec<Comment> = h
            .board
            .comments_on("card1")
            .into_iter()
            .filter(|c| is_park(&c.text))
            .collect();
        assert_eq!(
            markers.iter().map(|c| c.text.clone()).collect::<Vec<_>>(),
            [park_text(TEST_SERVICE)],
            "exactly one marker, and it is this service's"
        );
        assert!(
            h.board.actions().iter().any(|a| matches!(
                a,
                Action::DeleteComment { card, comment } if card == "card1" && comment == "stale-park"
            )),
            "the prior marker is deleted: {:?}",
            h.board.actions()
        );

        // Answered and re-claimed: the badge and the marker come off together.
        let live = markers[0].id.clone();
        h.board
            .seed_comment_named("card1", "reply", PARK_REPLY, "mem-otto", "Otto Ek", 2000);
        assert_eq!(poll_claim(&h).as_deref(), Some("card1"));
        assert!(!is_badged(&h.board, "card1"));
        assert!(
            h.board.actions().iter().any(|a| matches!(
                a,
                Action::DeleteComment { card, comment } if card == "card1" && *comment == live
            )),
            "the live marker is deleted on the re-claim: {:?}",
            h.board.actions()
        );
        assert!(
            h.board
                .comments_on("card1")
                .iter()
                .all(|c| !is_park(&c.text)),
            "an unbadged card carries no marker: {:?}",
            h.board.comments_on("card1")
        );
    }

    #[test]
    fn a_re_park_deletes_each_marker_exactly_once() {
        // The flow — park, answer, resume, park again —
        // walks two markers past two removal sites: `attempt_claim` strips the live one
        // off the badged card, and `finish` prunes priors when the next one goes up.
        // Both read the same claim-read snapshot, so unless the claim keeps that
        // snapshot honest the second park deletes an id the first resume already took
        // off the board. That is one wasted request against a dead comment, and the
        // real route answers it 404 — a `BoardError` that reddens the service over
        // routine bookkeeping (`MockBoard::delete_comment` models exactly that).
        // A `DiagHarness`, so the "and nothing reddened" half is a real reading of the
        // trigger's own sink and status signal rather than an inference.
        let h = DiagHarness::new(park_cfg(), "me");
        seed_park_board(&h.board);

        // Park, answer, resume-and-park-again: two beats, one exchange each.
        h.trigger.drive(
            &AskRunner::new(&h.board, "card1", Signal::Fault("parked".into())),
            &one_beat(),
            &StopToken::new(),
        );
        let first = h
            .board
            .comments_on("card1")
            .into_iter()
            .find(|c| is_park(&c.text))
            .expect("the park wrote a marker");
        h.board
            .seed_comment_named("card1", "reply", PARK_REPLY, "mem-otto", "Otto Ek", 2000);
        h.trigger.drive(
            &AskRunner::new(&h.board, "card1", Signal::Fault("parked".into())),
            &one_beat(),
            &StopToken::new(),
        );

        // The card is parked again, under exactly one marker, and it is a new one.
        let markers: Vec<Comment> = h
            .board
            .comments_on("card1")
            .into_iter()
            .filter(|c| is_park(&c.text))
            .collect();
        assert_eq!(
            markers.iter().map(|c| c.text.clone()).collect::<Vec<_>>(),
            [park_text(TEST_SERVICE)],
            "re-parked under one marker: {:?}",
            h.board.comments_on("card1")
        );
        assert_ne!(markers[0].id, first.id, "the second park posts its own");

        let deletes: Vec<String> = h
            .board
            .actions()
            .into_iter()
            .filter_map(|a| match a {
                Action::DeleteComment { card, comment } if card == "card1" => Some(comment),
                _ => None,
            })
            .collect();
        assert_eq!(
            deletes.iter().filter(|c| **c == first.id).count(),
            1,
            "marker {} removed once, not twice: {deletes:?}",
            first.id
        );
        let mut once = deletes.clone();
        once.sort();
        once.dedup();
        assert_eq!(
            once.len(),
            deletes.len(),
            "no id deleted twice: {deletes:?}"
        );
        // And nothing about the re-park is a fault: no `afkd:`-framed diagnostic and no
        // `service_error` among the ordinary fire events the two beats raise.
        assert!(stderr_lines(&h).is_empty(), "{:?}", stderr_lines(&h));
        assert!(
            !h.events().iter().any(|e| e.starts_with("service_error")),
            "{:?}",
            h.events()
        );
    }

    #[test]
    fn the_park_marker_never_reaches_a_brief_or_the_feedback_delta() {
        // The marker is bookkeeping, so it is invisible to everything but the sweep.
        // Both halves over the shape that actually breaks: the `discuss_with` path,
        // which posts no `[afkd-ran]` watermark and so draws its boundary from afkd's
        // newest conversational comment. Without the `is_control_marker` leg the
        // marker — posted *after* the human's reply, since `finish` writes it last —
        // would become that boundary and bury the reply forever.
        let thread = vec![
            self_comment("ask", PARK_QUESTION, 200),
            comment("reply", PARK_REPLY, 300),
            self_comment("park", &park_text(TEST_SERVICE), 310),
        ];

        let delta = feedback_comments(&thread, SELF_ID);
        assert_eq!(
            delta.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
            ["reply"],
            "the reply is still the delta, and the marker is never in it: {delta:?}"
        );

        let brief = brief_text(&narrated_card(NARRATED_TITLE), &thread, SELF_ID);
        assert!(
            !brief.contains(PARK_MARKER),
            "no marker in the brief: {brief}"
        );
        assert!(
            brief.contains("drop the label idea entirely."),
            "the human's reply still is: {brief}"
        );
    }

    #[test]
    fn the_park_marker_is_not_the_discuss_tail_boundary() {
        // The `discuss_with` re-fire gate measures a human reply against afkd's last
        // word. The marker is posted after it, so exempting it is what lets a parked,
        // answered card fire again — and the negative leg proves the exemption is
        // load-bearing rather than decorative: strip it (by asking the same question of
        // afkd's own *conversational* tail) and the card would never re-fire.
        let gate = DiscussGate {
            self_id: SELF_ID.to_string(),
            anyone: true,
            allowed: HashSet::new(),
        };
        let answered = vec![
            self_comment("ask", PARK_QUESTION, 200),
            comment("reply", PARK_REPLY, 300),
            self_comment("park", &park_text(TEST_SERVICE), 310),
        ];
        assert!(
            discuss_tail_passes(&answered, &gate),
            "the marker does not bury the reply it was posted beside"
        );
        // Counter-check: were the marker counted as speech, its 310 would sit past the
        // reply's 300 and nothing would ever be newer than afkd's last word.
        let spoke_incl_marker = answered
            .iter()
            .filter(|c| c.author == SELF_ID)
            .map(|c| c.posted_at)
            .max()
            .unwrap();
        assert!(
            !answered
                .iter()
                .any(|c| c.posted_at > spoke_incl_marker && c.author != SELF_ID),
            "…which is exactly the stuck card the exemption prevents"
        );
        // And an unanswered park still does not fire: the exemption widens nothing.
        let unanswered = vec![
            self_comment("ask", PARK_QUESTION, 200),
            self_comment("park", &park_text(TEST_SERVICE), 210),
        ];
        assert!(!discuss_tail_passes(&unanswered, &gate));
    }

    /// A badged card sitting at the head of `pick_from`, carrying the agent's
    /// question and — when `marker` says so — an owner marker naming another service.
    /// Unanswered on purpose: with no reply the parked sweep stops at its feedback
    /// gate, so the **list scan** is the only route that can reach the card, which is
    /// what these tests are about.
    fn badged_card_in_pick_from(board: &MockBoard, marker: Option<&str>) {
        board.add_list("Up for Grabs");
        board.add_list("In Progress");
        board.add_card("Up for Grabs", "parked", NARRATED_TITLE, "Body");
        board.seed_card_label("parked", AWAITING_LABEL);
        board.seed_comment_by("parked", "ask", PARK_QUESTION, SELF_ID, 200);
        if let Some(marker) = marker {
            board.seed_comment_by("parked", "park", marker, SELF_ID, 220);
        }
        board.set_clock(1000);
    }

    #[test]
    fn a_badged_card_in_another_services_pick_from_is_left_for_its_owner() {
        // The badge is a **lock**, in every list. A parked card that has ended up in
        // another service's `pick_from` — dragged by a human, or moved there by its
        // parker's own `on_claim` — still belongs to the service that asked the
        // question, so the list scan steps over it exactly as the sweep does. Nothing
        // is written to the card at all: not a claim it would take back, not the
        // badge, not the marker.
        let h = Harness::on_board(
            Arc::new(MockBoard::new()),
            cfg(1, vec![], vec![], vec![]),
            "me",
            OTHER_SERVICE,
            &[TEST_SERVICE, OTHER_SERVICE],
        );
        badged_card_in_pick_from(&h.board, Some(&park_text(TEST_SERVICE)));
        let before = h.board.comments_on("parked");

        assert_eq!(poll_claim(&h), None, "the rival service claims nothing");
        assert_eq!(
            h.board.comments_on("parked"),
            before,
            "and posts nothing — not even a claim comment it would take back"
        );
        assert!(
            !h.board.actions().iter().any(|a| matches!(
                a,
                Action::RemoveLabel { label, .. } if label == AWAITING_LABEL
            )),
            "the badge is not taken off: {:?}",
            h.board.actions()
        );
        assert!(
            !h.board
                .actions()
                .iter()
                .any(|a| matches!(a, Action::DeleteComment { .. })),
            "and the marker is not stripped: {:?}",
            h.board.actions()
        );
        assert!(is_badged(&h.board, "parked"), "still parked, still waiting");
        assert_eq!(
            park_owner(&h.board.comments_on("parked")),
            Some(TEST_SERVICE),
            "and still named for its owner"
        );
    }

    #[test]
    fn the_parking_service_claims_its_own_badged_card_from_its_own_pick_from() {
        // The other half of the rule above: it is a lock held by *someone*, not a card
        // nobody can take. The parker resumes its own badged card out of its own
        // `pick_from` — the case a service whose `on_claim` does not move cards hits on
        // the very next beat — and both directions of the instance family count as the
        // parker, since `afkd::develop` and `afkd::develop+1` are one service wearing
        // different index suffixes (ADR-0047 decision #8).
        for parked_by in [
            TEST_SERVICE,
            &format!("{TEST_SERVICE}+1"),
            &format!("{TEST_SERVICE}+12"),
        ] {
            let h = Harness::on_board(
                Arc::new(MockBoard::new()),
                cfg(1, vec![], vec![], vec![]),
                "me",
                TEST_SERVICE,
                &[TEST_SERVICE, OTHER_SERVICE],
            );
            badged_card_in_pick_from(&h.board, Some(&park_text(parked_by)));

            assert_eq!(
                poll_claim(&h).as_deref(),
                Some("parked"),
                "{TEST_SERVICE} must resume what {parked_by} parked"
            );
            assert!(!is_badged(&h.board, "parked"), "{parked_by}");
            assert!(
                h.board
                    .comments_on("parked")
                    .iter()
                    .all(|c| !is_park(&c.text)),
                "and the marker goes with the badge: {:?}",
                h.board.comments_on("parked")
            );
        }
    }

    #[test]
    fn an_unmarked_badged_card_in_another_services_pick_from_is_still_claimed() {
        // The pre-`8edce93e` card, which nothing migrates (ADR-0069): a badge with no
        // marker under it names nobody, so the lock has no holder and any service's
        // list scan takes it. The negative control for the two tests above — the rival
        // reaches this card, so "it claimed nothing" there is the rule, not the reach.
        let h = Harness::on_board(
            Arc::new(MockBoard::new()),
            cfg(1, vec![], vec![], vec![]),
            "me",
            OTHER_SERVICE,
            &[TEST_SERVICE, OTHER_SERVICE],
        );
        badged_card_in_pick_from(&h.board, None);

        assert_eq!(poll_claim(&h).as_deref(), Some("parked"));
        assert!(!is_badged(&h.board, "parked"));
    }

    #[test]
    fn the_newest_park_marker_decides_ownership_whatever_order_the_board_returns() {
        // A card carrying two markers is the state the best-effort prune is supposed to
        // prevent and cannot promise: a delete that never reached the board leaves an
        // older marker beside the live one. The **newest** decides, so a stale survivor
        // can neither strand the card under a name nobody runs nor unlock one its owner
        // is still waiting on — and the board's own ordering has no say, since a thread
        // read is not sorted by anything the rule may depend on.
        for (newest, claimed) in [(TEST_SERVICE, false), ("afkd::gone", true)] {
            for newest_first in [false, true] {
                let stale = if newest == TEST_SERVICE {
                    "afkd::gone"
                } else {
                    TEST_SERVICE
                };
                let h = Harness::on_board(
                    Arc::new(MockBoard::new()),
                    cfg(1, vec![], vec![], vec![]),
                    "me",
                    OTHER_SERVICE,
                    &[TEST_SERVICE, OTHER_SERVICE],
                );
                badged_card_in_pick_from(&h.board, None);
                // Seeded in the order the thread comes back in, timed in the order they
                // were posted — the two are independent, which is the point.
                let (first, second) = if newest_first {
                    (("new", newest, 300), ("old", stale, 220))
                } else {
                    (("old", stale, 220), ("new", newest, 300))
                };
                for (id, service, at) in [first, second] {
                    h.board
                        .seed_comment_by("parked", id, &park_text(service), SELF_ID, at);
                }

                let label = format!("newest {newest}, board order first={}", first.1);
                assert_eq!(
                    park_owner(&h.board.comments_on("parked")),
                    Some(newest),
                    "{label}"
                );
                assert_eq!(
                    poll_claim(&h).is_some(),
                    claimed,
                    "{label}: only the newest marker locks the card"
                );
            }
        }
    }

    #[test]
    fn an_orphaned_parked_card_narrates_the_same_takeover_from_either_route() {
        // Both routes into a card can now take one over from a parker this config no
        // longer runs, so both owe the operator the same line — and they get it from
        // one formatter (`orphan_takeover`) rather than from two hand-written strings.
        // The sweep's route reaches the card by its reply, from a list nothing polls;
        // the list scan's reaches an *unanswered* one sitting in `pick_from`. Same
        // card, same vanished owner, same line.
        //
        // The card is the hostile one: the delimiter the line wraps its title in, wide
        // CJK, an emoji and an em-dash.
        let gone = "afkd::groom";
        let ident = || TriggerIdentity {
            owner: "me".into(),
            service: TEST_SERVICE.into(),
            roster: vec![TEST_SERVICE.into(), OTHER_SERVICE.into()],
        };

        // Route 1 — the parked sweep: answered, and sitting in `In Progress` where its
        // parker's `on_claim` left it.
        let swept = DiagHarness::as_service(cfg(1, vec![], vec![], vec![]), ident());
        badged_card_in_pick_from(&swept.board, Some(&park_text(gone)));
        swept
            .board
            .move_card("parked", "In Progress", ListPosition::Top)
            .unwrap();
        swept.board.seed_comment(
            "parked",
            "ran",
            &ran_text("me", UNIX_EPOCH + Duration::from_secs(200)),
            210,
        );
        swept
            .board
            .seed_comment_named("parked", "reply", PARK_REPLY, "mem-otto", "Otto Ek", 300);

        // Route 2 — the ordinary list scan: unanswered, sitting in `pick_from`, which
        // is where the sweep's feedback gate stops and only the list scan reaches.
        let scanned = DiagHarness::as_service(cfg(1, vec![], vec![], vec![]), ident());
        badged_card_in_pick_from(&scanned.board, Some(&park_text(gone)));

        let mut lines = Vec::new();
        for h in [&swept, &scanned] {
            let claimed = h
                .trigger
                .poll(
                    &(),
                    &FakeClock::interrupting([Tick::Elapsed]),
                    &StopToken::new(),
                )
                .expect("no fatal claim verdict")
                .map(|u| u.card.id);
            assert_eq!(
                claimed.as_deref(),
                Some("parked"),
                "an orphaned card falls free on this route too"
            );
            let handovers: Vec<String> = stdout_lines(h)
                .into_iter()
                .filter(|l| l.contains("no longer runs"))
                .collect();
            assert_eq!(
                handovers.len(),
                1,
                "narrated exactly once: {:?}",
                stdout_lines(h)
            );
            assert!(
                stderr_lines(h).is_empty()
                    && !h.events().iter().any(|e| e.starts_with("service_error")),
                "a handover is not a fault: {:?} {:?}",
                stderr_lines(h),
                h.events()
            );
            lines.push(handovers.into_iter().next().unwrap());
        }
        assert_eq!(
            lines[0], lines[1],
            "the sweep and the list scan narrate one line, not two spellings"
        );
        assert_eq!(
            lines[0],
            orphan_line(&narrated_card(NARRATED_TITLE), gone),
            "and it is the shared formatter's, over the real card"
        );
    }

    #[test]
    fn an_unbadged_poll_asks_the_board_exactly_what_it_asked_before() {
        // The cost rule the lock rides on. `card.labels` is already on every list
        // record, so "is this card parked?" is free and gates everything the ownership
        // test costs — an unbadged card must therefore pay for none of it. Asserted as
        // the whole recorded call list, so a stray read shows up as a diff rather than
        // slipping under a count.
        let plain = Harness::new(cfg(1, vec![], vec![], vec![]), "me");
        seed_source_card(&plain.board, "card1");
        plain
            .board
            .add_card("Up for Grabs", "card2", "Next up", "Body");
        plain.board.set_clock(1000);
        assert_eq!(poll_claim(&plain).as_deref(), Some("card1"));
        assert_eq!(
            plain.board.calls(),
            [
                "board cards",
                "resolve list",
                "list cards",
                "post comment",
                "read comments",
            ],
            "no thread is read before the claim's own re-read"
        );

        // The paired leg, so the assertion above cannot be green because nothing looks
        // at comments at all: badge the head card, and the scan does read its thread —
        // once, to find out whose card it is.
        let badged = Harness::new(cfg(1, vec![], vec![], vec![]), "me");
        seed_source_card(&badged.board, "card1");
        badged
            .board
            .add_card("Up for Grabs", "card2", "Next up", "Body");
        badged.board.seed_card_label("card1", AWAITING_LABEL);
        badged
            .board
            .seed_comment_by("card1", "park", &park_text(TEST_SERVICE), SELF_ID, 200);
        badged.board.set_clock(1000);
        assert_eq!(poll_claim(&badged).as_deref(), Some("card1"));
        assert_eq!(
            badged
                .board
                .calls()
                .iter()
                .filter(|c| **c == "read comments")
                .count(),
            2,
            "the ownership read, then the claim's re-read: {:?}",
            badged.board.calls()
        );
    }

    #[test]
    fn forty_badged_cards_are_read_sixteen_a_beat_and_all_within_three() {
        // The bound, and the thing the bound must not cost. A hundred unanswered
        // questions cannot turn a ten-second poll into a hundred card reads, so one
        // beat reads at most `PARK_SCAN_MAX`; the cursor rotates, so no card is
        // starved — three consecutive beats reach all forty.
        let h = Harness::new(cfg(1, vec![], vec![], vec![]), "me");
        h.board.add_list("Up for Grabs");
        h.board.add_list("In Progress");
        for n in 0..40 {
            let id = format!("p{n:02}");
            h.board.add_card("In Progress", &id, "Parked", "Body");
            h.board.seed_card_label(&id, AWAITING_LABEL);
            // Answered by nobody: afkd asked last, so none of them re-arms.
            h.board
                .seed_comment_by(&id, &format!("ask-{id}"), PARK_QUESTION, SELF_ID, 200);
        }
        h.board.set_clock(1000);

        assert_eq!(poll_claim(&h), None, "nothing answered, nothing claimed");
        assert_eq!(
            h.board.card_reads().len(),
            PARK_SCAN_MAX,
            "one beat reads at most the cap"
        );
        assert_eq!(
            h.board.card_reads(),
            (0..16).map(|n| format!("p{n:02}")).collect::<Vec<_>>(),
            "and it starts at the top of the badged set"
        );

        assert_eq!(poll_claim(&h), None);
        assert_eq!(poll_claim(&h), None);
        let reached: HashSet<String> = h.board.card_reads().into_iter().collect();
        assert_eq!(
            reached.len(),
            40,
            "three beats reach every badged card: {reached:?}"
        );
        assert_eq!(
            h.board.card_reads().len(),
            3 * PARK_SCAN_MAX,
            "and never more than the cap per beat"
        );
    }

    // --- `on_park` extras, and the park's own delivery verdict ---

    #[test]
    fn on_park_actions_run_after_the_badge() {
        // The badge is the trigger's and lands first; `on_park` only adds to it. So a
        // board that wants its parked cards gathered somewhere gets the move *after*
        // the state a scan reads — and the extras receive the run's facts, since a park
        // has a run behind it (ADR-0064).
        let h = Harness::new(
            BoardConfig {
                on_park: vec![
                    move_to("Discussion"),
                    comment_action("parked after @{run:duration} — @{run:turns} turns"),
                ],
                ..park_cfg()
            },
            "me",
        );
        seed_park_board(&h.board);
        h.board.add_list("Discussion");
        let runner = AskRunner::with_facts(
            &h.board,
            "card1",
            RunFacts {
                outcome: Signal::Fault("parked: awaiting a human reply".into()),
                duration: Duration::from_secs(5),
                cost: 1.5,
                turns: Some(3),
                tokens: None,
                run_name: Some("260906-085008-card-K3IuJQiy-1".into()),
            },
        );

        h.trigger.drive(&runner, &one_beat(), &StopToken::new());

        // The badge, then the extras' move — in that order, and after `on_claim`'s.
        let ordered: Vec<String> = h
            .board
            .actions()
            .iter()
            .filter_map(|a| match a {
                Action::Move { list, .. } => Some(format!("move {list}")),
                Action::AddLabel { label, .. } => Some(format!("label {label}")),
                _ => None,
            })
            .collect();
        assert_eq!(
            ordered,
            [
                "move In Progress".to_string(),
                format!("label {AWAITING_LABEL}"),
                "move Discussion".to_string()
            ]
        );
        assert!(
            h.board
                .comments_on("card1")
                .iter()
                .any(|c| c.text == "parked after 5.00s — 3 turns"),
            "the extras' comment interpolated the run's facts: {:?}",
            h.board.comments_on("card1")
        );
    }

    /// The park whose badge cannot reach the board, driven through exactly one beat —
    /// the `add label` stage failing is the one thing that makes a park undelivered.
    /// `extras` are the `on_park` block, because *empty* is the case that matters most:
    /// with nothing else owed, only the badge stands between a released claim and a
    /// card parked nowhere anything looks.
    fn a_park_whose_badge_cannot_land_with(extras: Vec<LifecycleAction>) -> JournalHarness {
        let h = JournalHarness::new(
            BoardConfig {
                on_park: extras,
                ..park_cfg()
            },
            "me",
            MockJournal::empty(),
        );
        seed_park_board(&h.board);
        h.board.add_list("Discussion");
        h.board.fail("add label");
        h.trigger.drive(
            &AskRunner::new(&h.board, "card1", Signal::Fault("parked".into())),
            &one_beat(),
            &StopToken::new(),
        );
        h
    }

    /// The realistic shape: an `on_park` block a board added to gather parked cards.
    fn a_park_whose_badge_cannot_land() -> JournalHarness {
        a_park_whose_badge_cannot_land_with(vec![move_to("Discussion")])
    }

    #[test]
    fn a_park_with_no_extras_whose_badge_fails_still_holds_the_claim() {
        // The default configuration, and the one the badge alone has to carry: with an
        // empty `on_park` there is nothing else for the delivery verdict to fail on, so
        // a release gated only on "every action landed" would count zero actions as a
        // finished park — freeing the claim over a card with no badge on it, which the
        // next beat's scan can no longer find and the poll will not re-pick either.
        let h = a_park_whose_badge_cannot_land_with(Vec::new());

        assert_eq!(
            h.journal.calls(),
            vec!["claim me card1#c1000", "abandon me card1#c1000"],
            "the park is undelivered, so the entry is held"
        );
        assert!(
            h.board
                .comments_on("card1")
                .iter()
                .any(|c| is_claim(&c.text)),
            "the lease is held while the badge is owed: {:?}",
            h.board.comments_on("card1"),
        );

        // And the reap finishes it once the board is back: the badge lands, THEN the
        // claim goes — the same order `finish` runs them in.
        h.board.clear_failure();
        h.trigger.reap_stale_claims(&());
        assert_eq!(
            h.board
                .actions()
                .iter()
                .filter_map(|a| match a {
                    Action::AddLabel { label, .. } => Some(format!("label {label}")),
                    Action::DeleteComment { .. } => Some("release".to_string()),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            [format!("label {AWAITING_LABEL}"), "release".to_string()],
        );
        assert!(is_badged(&h.board, "card1"));
        assert_eq!(
            h.journal.calls().last().map(String::as_str),
            Some("release me card1#c1000"),
        );
    }

    #[test]
    fn a_park_whose_badge_fails_is_undelivered_and_holds_the_claim() {
        // Both halves of a park enter the delivery verdict, and the badge is the half
        // that matters most: without it the card is parked nowhere anything looks. So
        // a failed label write holds the lease rather than reporting the park done —
        // and the extras do not run either, since they would announce a state the
        // board does not hold.
        let h = a_park_whose_badge_cannot_land();

        assert_eq!(
            h.journal.calls(),
            vec!["claim me card1#c1000", "abandon me card1#c1000"],
        );
        assert!(
            h.board
                .comments_on("card1")
                .iter()
                .any(|c| is_claim(&c.text)),
            "the lease is held while the badge is owed: {:?}",
            h.board.comments_on("card1"),
        );
        assert!(
            !h.board
                .actions()
                .iter()
                .any(|a| matches!(a, Action::Move { list, .. } if list == "Discussion")),
            "the extras wait for the badge: {:?}",
            h.board.actions()
        );
        // The question is on the card either way — it was posted before the marker.
        assert!(h
            .board
            .comments_on("card1")
            .iter()
            .any(|c| c.text == PARK_QUESTION));
    }

    #[test]
    fn a_recovered_board_delivers_the_owed_badge_then_the_extras() {
        // The ordinary recovery: the board comes back, so the next beat's reap
        // finishes what was owed in the same order `finish` runs it — badge, extras,
        // release — and only then is the key cleared.
        let h = a_park_whose_badge_cannot_land();
        h.board.clear_failure();

        h.trigger.reap_stale_claims(&());

        assert_eq!(
            h.board
                .actions()
                .iter()
                .filter_map(|a| match a {
                    Action::Move { list, .. } => Some(format!("move {list}")),
                    Action::AddLabel { label, .. } => Some(format!("label {label}")),
                    Action::DeleteComment { .. } => Some("release".to_string()),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            [
                "move In Progress".to_string(),
                format!("label {AWAITING_LABEL}"),
                "move Discussion".to_string(),
                "release".to_string(),
            ],
        );
        assert_eq!(
            h.journal.calls().last().map(String::as_str),
            Some("release me card1#c1000"),
        );
    }

    #[test]
    fn a_park_posts_the_owner_marker_before_it_releases_the_claim() {
        // The window this card closes. The marker is what says whose card a badged one
        // is; until it is up the card is badged and ownerless, which the orphan branch
        // reads as anyone's. So the release goes LAST — a real park, driven through
        // `drive`, must reach the board in the order claim, question, watermark,
        // marker, release.
        let h = Harness::new(park_cfg(), "me");
        seed_park_board(&h.board);

        h.trigger.drive(
            &AskRunner::new(&h.board, "card1", Signal::Fault("parked".into())),
            &one_beat(),
            &StopToken::new(),
        );

        // A comment post leaves no `Action`, so the post-vs-removal order is read off
        // the board's own call log. `seed_park_board` seeds no `[afkd-ran]` and no
        // `[afkd-park]`, so nothing is pruned and the release is the beat's only
        // removal — asserted as the whole filtered sequence, so a fixture that grows a
        // prior fails here with a readable diff instead of quietly asserting less.
        assert_eq!(
            h.board
                .calls()
                .into_iter()
                .filter(|c| matches!(*c, "post comment" | "delete comment"))
                .collect::<Vec<_>>(),
            [
                "post comment",   // the claim
                "post comment",   // the agent's question
                "post comment",   // the `[afkd-ran]` watermark
                "post comment",   // the `[afkd-park]` owner marker
                "delete comment"  // …and only then the lease
            ],
            "the claim outlives every post a park owes: {:?}",
            h.board.calls()
        );
        // And among the posts, the marker still follows the watermark — the ordering
        // `post_backstop_if_silent` depends on, unchanged by the release moving past
        // both of them.
        let markers: Vec<String> = h
            .board
            .comments_on("card1")
            .into_iter()
            .filter(|c| is_ran(&c.text) || is_park(&c.text))
            .map(|c| c.text)
            .collect();
        assert_eq!(
            markers,
            [
                ran_text("me", UNIX_EPOCH + Duration::from_secs(100)),
                park_text(TEST_SERVICE)
            ],
            "watermark then marker: {:?}",
            h.board.comments_on("card1")
        );
        assert!(
            h.board
                .comments_on("card1")
                .iter()
                .all(|c| !is_claim(&c.text)),
            "and the lease is gone once both are up: {:?}",
            h.board.comments_on("card1")
        );
        assert!(is_badged(&h.board, "card1"));
    }

    #[test]
    fn a_park_whose_marker_cannot_land_holds_the_claim_until_the_reap_posts_it() {
        // The failure the marker's place in the verdict exists for: one refused post
        // used to leave the card badged, unclaimed and ownerless for ever — `finish`
        // never retried it and `PendingFinish` carried no field for it. Now the claim
        // comment stays on the card instead, and a live claim is something every sweep
        // and every list scan already steps over, so the card is locked for the whole
        // retry with no new mechanism.
        //
        // Failed by text, not by stage: the claim, the agent's question, the watermark
        // and the marker all post through the single `"post comment"` stage, so
        // `fail("post comment")` would stop anything ever being claimed. The needle
        // leaves this beat with exactly one failure.
        let h = JournalHarness::new(park_cfg(), "me", MockJournal::empty());
        seed_park_board(&h.board);
        h.board.fail_post_matching(PARK_MARKER);

        h.trigger.drive(
            &AskRunner::new(&h.board, "card1", Signal::Fault("parked".into())),
            &one_beat(),
            &StopToken::new(),
        );

        assert_eq!(
            h.journal.calls(),
            vec!["claim me card1#c1000", "abandon me card1#c1000"],
            "the park is undelivered, so the entry is held"
        );
        assert!(
            h.board
                .comments_on("card1")
                .iter()
                .any(|c| is_claim(&c.text)),
            "the lease is held while the marker is owed: {:?}",
            h.board.comments_on("card1")
        );
        assert!(
            h.board
                .comments_on("card1")
                .iter()
                .all(|c| !is_park(&c.text)),
            "…which is the point: the card is badged with no owner on it: {:?}",
            h.board.comments_on("card1")
        );
        // Everything else about the park did land — the badge, the question and the
        // watermark — so only the marker is owed.
        assert!(is_badged(&h.board, "card1"));
        let posted = h.board.comments_on("card1");
        assert!(
            posted.iter().any(|c| c.text == PARK_QUESTION)
                && posted.iter().any(|c| is_ran(&c.text)),
            "the question and the watermark landed; only the marker did not: {posted:?}"
        );

        // The board comes back: the next beat's reap posts the marker and only THEN
        // releases — `finish`'s order, replayed.
        let before = h.board.calls().len();
        h.board.clear_failure();
        h.trigger.reap_stale_claims(&());

        assert_eq!(
            h.board.calls()[before..]
                .iter()
                .copied()
                .filter(|c| matches!(*c, "post comment" | "delete comment"))
                .collect::<Vec<_>>(),
            ["post comment", "delete comment"],
            "the marker, then the lease: {:?}",
            &h.board.calls()[before..]
        );
        assert_eq!(
            h.board
                .comments_on("card1")
                .into_iter()
                .filter(|c| is_park(&c.text))
                .map(|c| c.text)
                .collect::<Vec<_>>(),
            [park_text(TEST_SERVICE)],
            "one marker, naming this service"
        );
        assert!(
            h.board
                .comments_on("card1")
                .iter()
                .all(|c| !is_claim(&c.text)),
            "and the lease is finally free: {:?}",
            h.board.comments_on("card1")
        );
        assert_eq!(
            h.journal.calls().last().map(String::as_str),
            Some("release me card1#c1000"),
        );
    }

    #[test]
    fn a_park_owed_five_beats_returns_the_card_to_pick_from_with_the_question_on_it() {
        // The give-up path, unchanged and shared: after `PENDING_FINISH_TRIES` beats
        // the crash-victim reversal prunes the claim comment and drops the card at the
        // BOTTOM of `pick_from`, so a human finds it where work is picked up — with
        // the agent's question already on it. Retried, never lost.
        let h = a_park_whose_badge_cannot_land();
        for _ in 0..PENDING_FINISH_TRIES {
            h.trigger.reap_stale_claims(&());
        }

        assert!(
            h.saw()
                .iter()
                .any(|l| l.contains("giving up on the terminal lifecycle")),
            "{:?}",
            h.saw()
        );
        assert!(
            h.board.actions().iter().any(|a| matches!(
                a,
                Action::Move { card, list, position }
                    if card == "card1" && list == "Up for Grabs" && *position == ListPosition::Bottom
            )),
            "the card lands at the bottom of pick_from: {:?}",
            h.board.actions()
        );
        let comments = h.board.comments_on("card1");
        assert!(
            comments.iter().all(|c| !is_claim(&c.text)),
            "the stale claim is pruned: {comments:?}"
        );
        assert!(
            comments.iter().any(|c| c.text == PARK_QUESTION),
            "and the question is still on it: {comments:?}"
        );
    }

    // --- Keeping the claim alive for the life of the run ---

    // Regression: a claim marker only counted for an hour from its own post time, so
    // a run past that hour read as free and a sibling instance double-claimed the
    // unit. The marker is now renewed — edited — for the life of the fire, and both
    // of Trello's readers age it against that edit.

    /// The cheap pre-scan half: a card whose claim was posted ten hours ago but
    /// edited a minute ago is somebody's live lease, so the scan steps over it in
    /// **silence** — no marker posted, nothing deleted. Seeded against the wall
    /// clock, which is the only clock `has_live_claim` has (an epoch-relative
    /// fixture is ~56 years old to it and would prove nothing).
    #[test]
    fn a_card_with_an_edited_claim_is_stepped_over() {
        let h = Harness::new(cfg(1, vec![], vec![], vec![]), "me");
        seed_source_card(&h.board, "card1");
        h.board.nest_comments("card1");
        h.board.seed_comment_renewed(
            "card1",
            "rival1",
            &claim_text("other"),
            live_secs(36_000),
            live_secs(60),
        );
        h.board.set_clock(live_secs(0));
        let clock = FakeClock::interrupting([Tick::Elapsed]);

        assert!(
            h.trigger
                .poll(&(), &clock, &StopToken::new())
                .expect("no fatal claim verdict")
                .is_none(),
            "we claimed a card a live run is holding"
        );
        assert_eq!(
            h.board.actions(),
            vec![],
            "the pre-scan wrote to a card it should have passed over"
        );
        let ids: Vec<String> = h
            .board
            .comments_on("card1")
            .into_iter()
            .map(|c| c.id)
            .collect();
        assert_eq!(ids, ["rival1"], "a marker was posted on a leased card");
    }

    /// The race half, reached by seeding **epoch-relative on a high base**: to the
    /// wall-clock pre-scan that renewal is still decades old, so it does not skip and
    /// the claim really runs. `won_claim` then sees a rival earlier in the order
    /// (second 500 against our 40 000) whose renewal is sixty seconds old — stale by
    /// post time, live by renewal — so we must lose and take our own marker back.
    #[test]
    fn an_edited_claim_loses_us_the_race_past_the_pre_scan() {
        let h = Harness::new(cfg(1, vec![], vec![], vec![]), "me");
        seed_source_card(&h.board, "card1");
        h.board.nest_comments("card1");
        h.board
            .seed_comment_renewed("card1", "rival1", &claim_text("other"), 500, 39_940);
        h.board.set_clock(40_000);
        let clock = FakeClock::interrupting([Tick::Elapsed]);

        assert!(
            h.trigger
                .poll(&(), &clock, &StopToken::new())
                .expect("no fatal claim verdict")
                .is_none(),
            "we won a race against a claim its holder is still renewing"
        );
        let ids: Vec<String> = h
            .board
            .comments_on("card1")
            .into_iter()
            .map(|c| c.id)
            .collect();
        assert_eq!(ids, ["rival1"], "only the holder's marker is left");
        assert!(
            h.board
                .actions()
                .iter()
                .any(|a| matches!(a, Action::DeleteComment { comment, .. } if comment == "c40000")),
            "our own marker was not taken back: {:?}",
            h.board.actions()
        );
    }

    /// The renewal itself: the claim comment is edited **in place** — same id, a body
    /// that still reads as a claim — and the board's last-edited stamp moves with it,
    /// which is the whole liveness signal. The owner rides into the body verbatim, so
    /// it carries punctuation and non-ASCII.
    #[test]
    fn renewing_a_claim_edits_the_marker_in_place() {
        let owner = "björn-öst[bot]";
        let h = Harness::new(cfg(1, vec![], vec![], vec![]), owner);
        seed_source_card(&h.board, "card1");
        h.board
            .seed_comment("card1", "myclaim", &claim_text(owner), 1);
        h.board.set_clock(50_000);

        h.trigger
            .units()
            .renew_claim(&claimed_unit("card1"), 3, &h.diag);

        let renewed = claim_renewal_text(owner, 3);
        assert_eq!(
            h.board.actions(),
            vec![Action::EditComment {
                card: "card1".into(),
                comment: "myclaim".into(),
                text: renewed.clone(),
            }],
            "the marker was not edited by its own id"
        );
        let comments = h.board.comments_on("card1");
        assert_eq!(comments.len(), 1, "a renewal minted a second comment");
        assert_eq!(comments[0].id, "myclaim", "the comment id moved");
        assert_eq!(comments[0].text, renewed);
        assert!(
            is_claim(&comments[0].text),
            "a renewal stopped being a claim"
        );
        assert!(
            comments[0].renewed_at > comments[0].posted_at,
            "the liveness half did not move"
        );
    }

    /// A renewal the board refuses is one diagnostic line and nothing else: the hook
    /// returns normally, the marker is untouched, and no fire ever learns of it.
    #[test]
    fn a_failing_renewal_raises_one_diagnostic_and_nothing_else() {
        let h = DiagHarness::new(cfg(1, vec![], vec![], vec![]), "me");
        seed_source_card(&h.board, "card1");
        let claim = claim_text("me");
        h.board.seed_comment("card1", "myclaim", &claim, 1);
        h.board.fail("edit comment");

        h.trigger
            .units()
            .renew_claim(&claimed_unit("card1"), 1, &h.diag);

        let lines = stderr_lines(&h);
        assert_eq!(lines.len(), 1, "not exactly one diagnostic: {lines:?}");
        assert!(
            lines[0].contains("edit comment"),
            "the diagnostic does not name the stage: {lines:?}"
        );
        assert_eq!(
            h.board.comments_on("card1")[0].text,
            claim,
            "a failed renewal changed the marker"
        );
    }
}

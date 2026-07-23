//! The card-board trigger: an effectful provider adapter implementing the engine's
//! [`Trigger`] seam (ADR-0005 decision 6).
//!
//! It polls a board through the mockable [`BoardClient`] seam and, on each poll,
//! claims one source card and runs it to completion inline before polling again —
//! strictly one card at a time, no fan-out. Its logic — the comment-based claim
//! lock, attempt counting, lifecycle actions — is unit-tested with no network by
//! driving it against an in-memory mock board (`board::MockBoard`) and a fake clock.
//!
//! Work is only ever *claimed from the source list*; a card already in the
//! in-progress list is never picked up. That card may be a human's work, or one
//! a crashed run left mid-flight — either way this process must not seize it in
//! its `on_claim` destination list.
//!
//! A card *this* daemon claimed and then crashed on is recovered without a human:
//! the claim is journaled (ADR-0059) before its `on_claim` moves it, so the next
//! start reads the frozen victim set, prunes the stale claim comment, and moves
//! the card back to the source list where the poll loop finds it again. Only a
//! claim this daemon never journaled — another host's, or a crash before the
//! journal write — still needs a human to move it back.
//!
//! The claim win is the *commit point*. Before it — abandon: delete the claim
//! comment, claim nothing, let `drive` break. After it — drain: run the claimed
//! unit to completion, fire the terminal lifecycle, release the lease (finishing
//! a started body under a tripped token is deliberate — "finish what you
//! started"). Because a stop can always land one instruction after any check,
//! the guarantee is "we never *begin* a unit after *observing* a stop," not "a
//! stop never starts a unit."
//!
//! SoC: the *board protocol* lives behind [`BoardClient`]; *running the steps*
//! lives behind [`StepsRunner`]; this module owns only the trigger's own
//! control flow. The pure decision helpers (claim tie-break, task-text
//! assembly, marker formatting) sit at the bottom of the file, free of any seam.

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use afkd_config::DurationSpec;
use afkd_engine::claimjournal::ClaimTracker;
use afkd_engine::clock::{Clock, WaitOutcome};
use afkd_engine::context::{RunContext, RunToken};
use afkd_engine::fire::FireGate;
use afkd_engine::log::{stdio_sink, JsonlTraceSink, LogSink, LogStream, RunFileTee};
use afkd_engine::logclock::{EpochLogClock, LogClock};
use afkd_engine::report::ReportHandle;
use afkd_engine::run_ref;
use afkd_engine::runname::{run_name, RunKind};
use afkd_engine::signal::Signal;
use afkd_engine::step::{RunFacts, StepsRunner};
use afkd_engine::sync::StopToken;
use afkd_engine::trigger::{drive_poll_loop, Trigger};

use crate::board::{BoardClient, BoardError, Card, Checklist, Comment};
use crate::settings::{BoardConfig, DiscussWith, LifecycleAction, ListPosition, MemberRef};

/// Marker prefix on a claim comment (the lightweight lock).
const CLAIM_MARKER: &str = "[afkd-claim]";

/// Marker prefix on a failed-attempt comment.
const ATTEMPT_MARKER: &str = "[afkd-attempt]";

/// Marker prefix on the durable high-water-mark comment posted at run end.
const RAN_MARKER: &str = "[afkd-ran]";

/// Marker prefix that once tagged a substantive reply the agent itself posted
/// back to the card. **Read-only legacy**: afkd no longer writes it — a comment
/// is afkd's own when its [`author`](Comment::author) is afkd's member id (see
/// [`is_afkd`]) — but boards in flight are full of marked comments, so a marked
/// comment still reads as afkd's own reply: shown in the brief as prior
/// conversation with the marker stripped, and kept out of the
/// new-human-feedback delta.
const NOTE_MARKER: &str = "[afkd-note]";

/// A claim's lifetime, measured from its own post time.
const CLAIM_LIFETIME: Duration = Duration::from_secs(3600);

/// The default settle period waited after posting a claim before re-reading.
const DEFAULT_SETTLE: Duration = Duration::from_secs(1);

// --- Scratch-directory layout (internal spellings, referenced
// by these constants, never spelled inline). ---

/// The Markdown brief written at the scratch directory's root (becomes the
/// agent's prompt via a `prompt file` step referencing it by its literal path).
pub const TASK_FILE: &str = "task.md";

/// The per-run transcript afkd writes inside each attempt's run directory
/// (ADR-0050 §3, as amended): a fixed name, since the dir already carries the
/// timestamp, kind/id, and attempt. Reserved — no agent artifact may claim it.
const RUN_LOG_FILE: &str = "run.log";

/// The per-run trace transcript afkd writes inside each attempt's run directory
/// (ADR-0068): one JSON line per trace event, a fixed name beside [`RUN_LOG_FILE`].
/// Reserved — no agent artifact may claim it.
const TRACE_FILE: &str = "trace.jsonl";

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
struct Unit {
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

/// The `discuss_with` gate resolved for one poll: afkd's own member id (the tail
/// boundary), whether any author is allowed, and — when not — the allow-list of
/// member ids. Resolved once and reused across the candidate scan.
struct DiscussGate {
    self_id: String,
    anyone: bool,
    allowed: HashSet<String>,
}

/// The outcome of a unit's attempts: a clean run, or exhaustion carrying the last
/// fault reason so the `discuss_with` backstop can state why the run did not finish.
enum RunOutcome {
    /// An attempt returned `Proceed`/`Break`.
    Clean,
    /// Every attempt faulted; carries the last fault's reason.
    Exhausted(String),
}

/// The card-board trigger.
pub struct TrelloTrigger {
    board: Box<dyn BoardClient>,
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
    /// The board poll cadence; a range spec is re-sampled each poll (jitter).
    poll_interval: DurationSpec,
    settle: Duration,
    claim_lifetime: Duration,
    max_attempts: u32,
    on_claim: Vec<LifecycleAction>,
    on_done: Vec<LifecycleAction>,
    on_fail: Vec<LifecycleAction>,
    /// This process's claim owner identity.
    owner: String,
    /// Root the per-card-attempt scratch directories are created under.
    scratch_root: PathBuf,
    /// Working directory each run uses (the service root).
    working_dir: PathBuf,
    /// Credentials merged into every run's environment (board key/token/id).
    creds_env: BTreeMap<String, String>,
    /// Where this trigger's own diagnostics (poll/claim/lifecycle/scratch faults) go:
    /// the per-service scrollback under `run -i`, the byte-for-byte console default
    /// ([`StdioSink`](afkd_engine::log::StdioSink)) headless. Stamped at wiring time via
    /// [`with_sink`](Self::with_sink), exactly as `LazyFsWatch` stores its arm-time sink.
    sink: Arc<dyn LogSink>,
    /// The status-signal destination for those same diagnostics: a non-fire
    /// `service_error` so the dashboard card reads visibly non-idle. The no-op handle
    /// headless, the observer-bound handle under `run -i`.
    report: ReportHandle,
    /// The civil-time clock the per-attempt run names are minted against (ADR-0050 §5).
    naming_clock: Arc<dyn LogClock>,
    /// The per-service file-log tee each attempt's `run.log` is installed into (§4).
    run_log: Option<Arc<RunFileTee>>,
    /// The per-service trace sink each attempt's `trace.jsonl` is armed on (ADR-0068),
    /// the vendor-seam sibling of `run_log`.
    trace_sink: Option<Arc<JsonlTraceSink>>,
    /// The operator force-fire gate (`[t]`): a `request` wakes the poll wait for an
    /// immediate forced poll (a card is claimed/run iff one is eligible right then).
    gate: FireGate,
    /// The claim journal (ADR-0059): records each won card in-flight and, at the
    /// first poll, reaps a crashed previous run's stranded claims. `None` off the
    /// headless run path (no journal installed), leaving the claim path unchanged.
    claim_journal: Option<ClaimTracker>,
}

/// The kind label this trigger stamps into a run name (ADR-0050 §5).
const RUN_KIND: &str = "card";

impl TrelloTrigger {
    /// Build a trigger for `cfg`, talking to the board through `board`.
    ///
    /// `working_dir` is the service root each run uses; `scratch_root` is where
    /// per-card-attempt scratch directories are created; `owner` is this
    /// process's claim identity.
    pub fn new(
        board: Box<dyn BoardClient>,
        cfg: &BoardConfig,
        working_dir: impl Into<PathBuf>,
        scratch_root: impl Into<PathBuf>,
        owner: impl Into<String>,
    ) -> Self {
        let mut creds_env = BTreeMap::new();
        creds_env.insert(ENV_API_KEY.to_string(), cfg.api_key.clone());
        creds_env.insert(ENV_TOKEN.to_string(), cfg.token.clone());
        creds_env.insert(ENV_BOARD_ID.to_string(), cfg.board_id.clone());
        Self {
            board,
            board_id: cfg.board_id.clone(),
            pick_from: cfg.pick_from.clone(),
            require_member: cfg.require_member.clone(),
            require_label: cfg.require_label.clone(),
            without_label: cfg.without_label.clone(),
            discuss_with: cfg.discuss_with.clone(),
            min_age: cfg.min_age,
            poll_interval: cfg.poll_interval,
            settle: DEFAULT_SETTLE,
            claim_lifetime: CLAIM_LIFETIME,
            max_attempts: cfg.max_attempts.max(1),
            on_claim: cfg.on_claim.clone(),
            on_done: cfg.on_done.clone(),
            on_fail: cfg.on_fail.clone(),
            owner: owner.into(),
            scratch_root: scratch_root.into(),
            working_dir: working_dir.into(),
            creds_env,
            // Default to the headless no-ops so `new` keeps its current behaviour: the
            // wiring stamps the real per-service destinations via the builders below.
            sink: stdio_sink(),
            report: ReportHandle::noop(),
            naming_clock: Arc::new(EpochLogClock),
            run_log: None,
            trace_sink: None,
            gate: FireGate::new(),
            claim_journal: None,
        }
    }

    /// Set the civil-time clock the per-attempt run names are minted against
    /// (ADR-0050 §5): the shared [`SystemLogClock`] in production, a fixed clock in
    /// tests.
    pub fn with_naming_clock(mut self, clock: Arc<dyn LogClock>) -> Self {
        self.naming_clock = clock;
        self
    }

    /// Set the per-service file-log tee each attempt's `run.log` is installed into
    /// (ADR-0050 §4).
    pub fn with_run_log(mut self, run_log: Option<Arc<RunFileTee>>) -> Self {
        self.run_log = run_log;
        self
    }

    /// Set the per-service trace sink each attempt's `trace.jsonl` is armed on (ADR-0068).
    pub fn with_trace_sink(mut self, trace_sink: Option<Arc<JsonlTraceSink>>) -> Self {
        self.trace_sink = trace_sink;
        self
    }

    /// Bind the claim journal (ADR-0059) so the trigger records its claimed cards
    /// and, at its first poll, reaps a crashed previous run's leftover claims
    /// (mirrors the forge triggers' `with_claim_journal`).
    pub fn with_claim_journal(mut self, tracker: Option<ClaimTracker>) -> Self {
        self.claim_journal = tracker;
        self
    }

    /// Reap a crashed previous run's stranded claims (ADR-0059): for each in-flight
    /// key the journal remembers, reverse the claim's effect on the board — prune the
    /// stale `[afkd-claim]` comment and move the card back to `pick_from`, the list the
    /// trigger polls — so it is re-claimed from the top, then clear the journal entry.
    ///
    /// Runs once at the top of `drive`, on the journal's frozen startup snapshot, so it
    /// never touches a claim made this run. Best-effort per the ADR-0059 contract: a
    /// board failure is logged and the entry is cleared regardless, matching the forge's
    /// `release_claim` (which swallows and clears) — avoiding a reap-retry loop on a
    /// persistently-failing board at the cost of that card's automatic recovery.
    fn reap_stale_claims(&self) {
        let Some(tracker) = &self.claim_journal else {
            return;
        };
        for key in tracker.in_flight() {
            let Some((card_id, claim_id)) = split_card_key(&key) else {
                // An unparseable key names no card to release; drop it so it is not retried.
                tracker.release(&key);
                continue;
            };
            // Prune the stale claim comment: while it is still within `CLAIM_LIFETIME` it
            // out-orders the next process's claim and blocks re-claim, so it must go.
            if let Err(e) = self.board.delete_comment(card_id, claim_id) {
                self.log_board(&e);
            }
            // Move the card back to `pick_from` — a config's `on_claim` typically moved it
            // into a list the trigger never polls, so without this it stays stranded. Land
            // it at the bottom so a repeatedly-crashing card cannot starve the queue head.
            match self.board.resolve_list(&self.board_id, &self.pick_from) {
                Ok(list_id) => {
                    if let Err(e) = self
                        .board
                        .move_card(card_id, &list_id, ListPosition::Bottom)
                    {
                        self.log_board(&e);
                    }
                }
                Err(e) => self.log_board(&e),
            }
            self.diagnose(&format!(
                "afkd: released a stale claim on {key} left by a previous run"
            ));
            tracker.release(&key);
        }
    }

    /// Route this trigger's own diagnostics into `sink` — the per-service scrollback
    /// under `run -i` (mirrors `LazyFsWatch::with_sink`). The headless default is the
    /// console [`StdioSink`](afkd_engine::log::StdioSink), so omitting this is byte-for-byte
    /// the prior `eprintln!` behaviour.
    pub fn with_sink(mut self, sink: Arc<dyn LogSink>) -> Self {
        self.sink = sink;
        self
    }

    /// Raise this trigger's own diagnostics as non-fire `service_error` signals on
    /// `report` so the dashboard card reads non-idle. The headless default is the no-op
    /// handle (no observer attached).
    pub fn with_report(mut self, report: ReportHandle) -> Self {
        self.report = report;
        self
    }

    /// Surface one of afkd's own trigger diagnostics: byte-for-byte the old `eprintln!`
    /// line under the default [`StdioSink`](afkd_engine::log::StdioSink) (headless),
    /// captured into the service's scrollback under an interactive sink, AND a non-fire
    /// error signal so the dashboard card reads non-idle. Never a raw terminal write.
    fn diagnose(&self, msg: &str) {
        self.sink
            .write_line(LogStream::Stderr, format!("{msg}\n").as_bytes());
        self.report.service_error(msg);
    }

    /// One poll's bookkeeping: claim the next source card. Returns the unit to
    /// run, or `None`. A card already in progress is never picked up — only cards
    /// this process can claim from the source list are worked, so a human's
    /// in-progress card (or one a crashed run left mid-flight) is left untouched.
    /// Board failures are logged with their stage and swallowed (returning `None`).
    fn poll(&self, clock: &dyn Clock, stop: &StopToken) -> Option<Unit> {
        match self.try_claim_next(clock, stop) {
            Ok(unit) => unit,
            Err(e) => {
                self.log_board(&e);
                None
            }
        }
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
    fn try_claim_next(
        &self,
        clock: &dyn Clock,
        stop: &StopToken,
    ) -> Result<Option<Unit>, BoardError> {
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
        // Selection is a compound filter: the first card that passes both the
        // `require_member` eligibility test and the `discuss_with` tail-check. Because
        // grooming does no list moves, gating only the head card would let one quiet
        // card starve every card under it, so both gates scan rather than test the head.
        let mut picked = None;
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
            if let Some(gate) = &discuss {
                if !self.discuss_tail_passes(&card.id, gate)? {
                    continue;
                }
            }
            picked = Some(card);
            break;
        }
        let Some(card) = picked else {
            return Ok(None);
        };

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
            if let Err(e) = self.board.delete_comment(&card.id, &claim.id) {
                self.log_board(&e);
            }
            return Ok(None);
        }
        let comments = match self.board.card_comments(&card.id) {
            Ok(c) => c,
            Err(e) => {
                if let Err(e) = self.board.delete_comment(&card.id, &claim.id) {
                    self.log_board(&e);
                }
                return Err(e);
            }
        };
        if won_claim(&comments, &claim.id, self.claim_lifetime) {
            // Commit point: we hold the sole live claim. But a stop observed here
            // — a realistic landing spot, since the `card_comments` read above is
            // a real HTTP round-trip — means we must not *begin* a unit. Abandon:
            // delete our claim so the card is left unclaimed, and claim nothing so
            // `drive` breaks (see the commit-point contract in the module doc).
            if stop.is_stopped() {
                if let Err(e) = self.board.delete_comment(&card.id, &claim.id) {
                    self.log_board(&e);
                }
                return Ok(None);
            }
            // Record the claim in-flight (ADR-0059) BEFORE `on_claim` runs — which
            // typically moves the card out of `pick_from` — so a crash between the
            // journal write and the fire's completion leaves an entry the next start
            // reaps and re-queues. Journaling before the move (unlike the forge's
            // after-`on_claim` placement) closes the moved-but-unrecorded window; it is
            // still after the stop-abandon check, so an abandoned claim is never journaled.
            if let Some(tracker) = &self.claim_journal {
                tracker.claim(&card_key(&card.id, &claim.id));
            }
            // First claim of this card: narrate the win, then the on_claim
            // lifecycle runs now (its own success lines follow this one).
            self.narrate(&claimed_line(&card));
            // on_claim runs before any fire, so neutral facts.
            self.apply_actions(&self.on_claim, &card, &RunFacts::none());
            // The human-feedback delta for this run, computed once from the
            // comment read that judged the claim (no extra board read). Our
            // just-posted claim is present but dropped by `is_afkd` (it is
            // self-authored); this run's own `[afkd-ran]` does not exist yet
            // (posted at release), so it cannot pollute the watermark. The
            // delivery boundary is fixed here, at the read, so comments arriving
            // during the run land strictly after it and are delivered next run
            // (never swallowed).
            let feedback = feedback_comments(&comments, &self_author);
            let delivered = delivered_upto(&comments, &feedback);
            Ok(Some(Unit {
                card,
                claim_id: claim.id,
                comments,
                delivered_upto: delivered,
                self_author,
            }))
        } else {
            if let Err(e) = self.board.delete_comment(&card.id, &claim.id) {
                self.log_board(&e);
            }
            Ok(None)
        }
    }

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

    /// Whether card `card_id` passes the `discuss_with` claim gate. The boundary is
    /// afkd's own last comment (keyed on `Comment.author`, so any comment afkd
    /// authored — a control marker, an `[afkd-note]`, or the backstop — bounds it,
    /// independent of marker text). On first sight (afkd never commented) the card
    /// fires unconditionally: assignment is the opt-in, so a freshly-assigned card
    /// grooms on the next poll even with a description and no comments — and even if
    /// the only comment is from a disallowed author. Once afkd has spoken, fire iff
    /// a comment posted after that boundary is from an allowed, non-self author. The
    /// whole tail is scanned, not just the newest comment, so a disallowed author
    /// commenting after an allowed one cannot mask the still-unanswered allowed one.
    fn discuss_tail_passes(&self, card_id: &str, gate: &DiscussGate) -> Result<bool, BoardError> {
        let comments = self.board.card_comments(card_id)?;
        let Some(boundary) = comments
            .iter()
            .filter(|c| c.author == gate.self_id)
            .map(|c| c.posted_at)
            .max()
        else {
            // First sight: afkd has never commented, so the card is freshly
            // assigned and never groomed — fire regardless of the allow-list.
            return Ok(true);
        };
        Ok(comments.iter().any(|c| {
            c.posted_at > boundary
                && c.author != gate.self_id
                && (gate.anyone || gate.allowed.contains(&c.author))
        }))
    }

    /// Run one unit, returning whether it **did work**: a clean run (a caught panic or
    /// an exhausted unit is *not* work). The poll loop re-polls immediately on `true`,
    /// so a drained backlog keeps flowing without an idle interval between cards. A
    /// caught panic is surfaced as a non-fire diagnostic so the poll loop keeps going
    /// rather than the panic propagating out of `drive`. The `catch_unwind` runs inside
    /// a [`RecoveryScope`](afkd_engine::recover::RecoveryScope) so an interactive
    /// front-end's global panic hook stands down — the swallowed panic must not
    /// tear the live dashboard's terminal down mid-session.
    fn run_unit(&self, runner: &(dyn StepsRunner + Sync), stop: &StopToken, unit: &Unit) -> bool {
        // `AssertUnwindSafe` is sound here: the run touches no shared mutable
        // state (the loop is strictly serial), so a panic leaves no torn
        // invariant to observe.
        //
        // Mark this `catch_unwind` window as a recovery scope: the panic hook runs
        // mid-unwind, before the `Err` lands here, so an interactive front-end's
        // global terminal-restoring hook would otherwise tear the live session's
        // screen down for a panic we are about to swallow. The marker tells that
        // hook to stand down (ADR-0024); headless runs are unaffected (the default
        // hook does not consult it).
        let outcome = {
            let _recover = afkd_engine::recover::RecoveryScope::enter();
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.run_unit_inner(runner, stop, unit)
            }))
        };
        let did_work = match outcome {
            Ok(did_work) => did_work,
            Err(payload) => {
                self.diagnose(&format!(
                    "afkd: unit panicked during run/wind-down: {}",
                    panic_message(payload.as_ref())
                ));
                // A caught panic is not work: take the interval, do not re-poll.
                false
            }
        };
        // The fire completed (success, failure, or a caught panic): the process is no
        // longer in-flight on this card, so clear its journal entry (ADR-0059). Placed
        // after the `catch_unwind` so a caught panic still releases.
        if let Some(tracker) = &self.claim_journal {
            tracker.release(&card_key(&unit.card.id, &unit.claim_id));
        }
        did_work
    }

    /// The unit body: attempts until clean or exhausted, then the terminal
    /// lifecycle and lease release. Returns whether the run **did work** (a clean
    /// run; an exhausted unit does not).
    fn run_unit_inner(
        &self,
        runner: &(dyn StepsRunner + Sync),
        stop: &StopToken,
        unit: &Unit,
    ) -> bool {
        let (outcome, facts) = self.run_attempts(runner, stop, unit);
        // The fire is over (timed by the runner's own span). The last attempt's `facts`
        // ride into the terminal dispatch.
        // Terminal lifecycle: run the moment's actions; release the lease only
        // if they all succeeded (else leave the claim to age out).
        let clean = matches!(outcome, RunOutcome::Clean);
        let actions = if clean { &self.on_done } else { &self.on_fail };
        if self.apply_actions(actions, &unit.card, &facts) {
            // Release the lease; narrate it only when the delete actually
            // succeeds (mirroring the success-only contract of the action lines).
            match self.board.delete_comment(&unit.card.id, &unit.claim_id) {
                Ok(()) => self.narrate(&released_line(&unit.card)),
                Err(e) => self.log_board(&e),
            }
        }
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
                                self.log_board(&e);
                            }
                        }
                    }
                    Err(e) => self.log_board(&e),
                }
            }
            // Grooming path: no `[afkd-ran]` watermark — afkd's own last comment IS
            // the tail boundary. The backstop instead guarantees afkd is the last
            // speaker, so a silent turn cannot leave an allowed comment unanswered and
            // re-fire every poll.
            Some(_) => self.post_backstop_if_silent(unit, &outcome),
        }
        // A clean run did work; an exhausted unit did not (re-polling on failure would
        // hot-loop on an immediately-re-claimable card).
        clean
    }

    /// Run up to `max_attempts` attempts, stopping on the first clean run. A
    /// faulting attempt posts a marked comment. Returns [`RunOutcome::Clean`] on the
    /// first clean run, else [`RunOutcome::Exhausted`] carrying the last fault reason,
    /// paired with the [`RunFacts`] of the attempt that decided the outcome (the clean
    /// run's, or the last failed attempt's) so the terminal dispatch sees what the run
    /// did.
    fn run_attempts(
        &self,
        runner: &(dyn StepsRunner + Sync),
        stop: &StopToken,
        unit: &Unit,
    ) -> (RunOutcome, RunFacts) {
        let mut last_reason = String::new();
        let mut last = RunFacts::none();
        for n in 1..=self.max_attempts {
            let facts = self.run_one_attempt(
                runner,
                stop,
                &unit.card,
                &unit.comments,
                &unit.self_author,
                n,
            );
            match &facts.outcome {
                Signal::Proceed | Signal::Break => return (RunOutcome::Clean, facts),
                Signal::Fault(reason) => {
                    let text = attempt_text(n, self.max_attempts, reason);
                    if let Err(e) = self.board.post_comment(&unit.card.id, &text) {
                        self.log_board(&e);
                    }
                    last_reason.clone_from(reason);
                    last = facts;
                }
            }
        }
        (RunOutcome::Exhausted(last_reason), last)
    }

    /// On the `discuss_with` path, guarantee afkd is the last speaker after a turn.
    /// Re-read the card's comments (the "after") and compare against the claim-time
    /// snapshot (the "before"): if no comment authored by afkd this turn is new, the
    /// agent said nothing, so post one backstop comment to reclaim last-speaker. The
    /// diff keys on comment id + author (never timestamp/newest), so an attempt
    /// marker afkd posted *does* count as speaking and a human straggler that landed
    /// during the run does *not*. If the after-read fails, post anyway — a rare
    /// redundant comment beats risking the re-fire loop.
    fn post_backstop_if_silent(&self, unit: &Unit, outcome: &RunOutcome) {
        let spoke = match self.board.card_comments(&unit.card.id) {
            Ok(after) => {
                let before_ids: HashSet<&str> =
                    unit.comments.iter().map(|c| c.id.as_str()).collect();
                after
                    .iter()
                    .any(|c| c.author == unit.self_author && !before_ids.contains(c.id.as_str()))
            }
            Err(e) => {
                self.log_board(&e);
                false
            }
        };
        if !spoke {
            if let Err(e) = self
                .board
                .post_comment(&unit.card.id, &backstop_text(outcome))
            {
                self.log_board(&e);
            }
        }
    }

    /// Prepare a fresh per-card-attempt scratch directory (task text + card id),
    /// then run the service workflow once against it.
    fn run_one_attempt(
        &self,
        runner: &(dyn StepsRunner + Sync),
        stop: &StopToken,
        card: &Card,
        comments: &[Comment],
        self_id: &str,
        n: u32,
    ) -> RunFacts {
        // Mint the §5 run name (`…-card-<id>-<attempt>`) once, shared by the dir and the
        // run token; the card's short link — the id in its URL, not the internal one — is
        // slugified for a filesystem-safe path component.
        let name = run_name(
            self.naming_clock.now_local(),
            &RunKind::Unit {
                kind: RUN_KIND,
                id: sanitize(&card.short_link),
                attempt: n,
            },
            |candidate| self.scratch_root.join(candidate).exists(),
        );
        let scratch = self.prepare_scratch(card, comments, self_id, &name);
        let _run_log = RunFileLog::open(
            self.run_log.as_ref(),
            self.trace_sink.as_ref(),
            &self.scratch_root,
            &name,
        );
        let token = RunToken::new(name);
        let mut ctx = RunContext::new(self.working_dir.clone(), &scratch, token);
        ctx.extra_env = self.creds_env.clone();
        ctx.extra_env
            .insert(ENV_CARD_ID.to_string(), card.id.clone());
        // Stamp the stable claimed-unit thread (ADR-0067, decision 6): the card's
        // human-legible short link — already the id in the run name — stable across
        // every fire of this card, distinct across cards. Deliberately **not**
        // `card.id`, nor the ClaimJournal `card_key` (`<card_id>#<claim_comment_id>`,
        // which changes on every claim and so is not stable across fires).
        ctx.thread = Some(card.short_link.clone());
        // `AFKD_SCRATCH_DIR` is exported centrally by `ServiceRunner::context_for`
        // for every trigger kind (ADR-0050 §5), so the vendor path no longer sets it.
        // Stamp the trigger loop's cooperative stop onto the run (ADR-0009 §8) so
        // the interpreter can observe a graceful-shutdown flip — the same token
        // `drive` waits on. Slice-A plumbing: no current step reads it.
        ctx = ctx.with_stop(stop.clone());
        runner.run_once_facts(&ctx)
    }

    /// Create the scratch directory and write the task text into it. The card id
    /// now travels only via [`ENV_CARD_ID`], so no `card/id` file is written.
    /// Best-effort: a write failure is logged and surfaces later as a step fault.
    fn prepare_scratch(
        &self,
        card: &Card,
        comments: &[Comment],
        self_id: &str,
        name: &str,
    ) -> PathBuf {
        let dir = self.scratch_root.join(name);
        if let Err(e) = std::fs::create_dir_all(&dir)
            .and_then(|()| std::fs::write(dir.join(TASK_FILE), brief_text(card, comments, self_id)))
        {
            let msg = format!(
                "afkd: trello could not prepare scratch for card '{}': {e}",
                card.id
            );
            self.diagnose(&msg);
        }
        dir
    }

    /// Run a lifecycle moment's actions in order, surfacing and stopping on the
    /// first failure. Returns whether every action succeeded.
    ///
    /// `facts` are the [`RunFacts`] the run that just finished produced (duration,
    /// cost, turns, tokens, outcome) — the terminal `on_done`/`on_fail` dispatch
    /// hands them in so an action can read what the run actually did. The pre-run
    /// `on_claim` dispatch (no run yet) passes [`RunFacts::none`]. The value is
    /// unread here — this is the plumbing seam for the `@{run:…}` card, which
    /// consumes it in `do_action`.
    fn apply_actions(&self, actions: &[LifecycleAction], card: &Card, facts: &RunFacts) -> bool {
        for action in actions {
            if let Err(e) = self.do_action(action, card, facts) {
                self.log_board(&e);
                return false;
            }
        }
        true
    }

    /// Carry out one (already-flattened) lifecycle action against a card, and on
    /// success narrate it into the service log. Each fallible board call is
    /// `?`-propagated *before* the narration, so a failing action returns `Err`
    /// and emits no success line — the error path stays the caller's `log_board`.
    ///
    /// `facts` are the finishing run's [`RunFacts`], read by a `comment`'s `@{run:…}`
    /// interpolation (ADR-0064); `on_claim`'s dispatch passes [`RunFacts::none`].
    fn do_action(
        &self,
        action: &LifecycleAction,
        card: &Card,
        facts: &RunFacts,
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
        self.narrate(&action_line(action, card));
        Ok(())
    }

    /// Surface one of afkd's own trigger success lines: a human-readable account of
    /// a completed lifecycle action, routed through the same `self.sink` `diagnose`
    /// uses (so it wears the per-service stamping and reaches both the interactive
    /// `l` view and the headless console). Unlike `diagnose`, a success is
    /// informational: it goes on [`LogStream::Stdout`] and raises no `service_error`
    /// signal, so a successful action never marks the dashboard card non-idle.
    fn narrate(&self, line: &str) {
        self.sink
            .write_line(LogStream::Stdout, format!("{line}\n").as_bytes());
    }

    fn log_board(&self, err: &BoardError) {
        let msg = format!("afkd: {err}");
        self.diagnose(&msg);
    }
}

impl Trigger for TrelloTrigger {
    fn drive(&self, runner: &(dyn StepsRunner + Sync), clock: &dyn Clock, stop: &StopToken) {
        // Strictly serial: each poll claims at most one card and runs it to completion
        // inline before the next `wait`, so a service provably has one live unit at a
        // time. The shared `drive_poll_loop` owns the cadence — a poll that ran a card to
        // a clean finish re-polls immediately (a drained backlog keeps flowing), an empty
        // poll or an exhausted card takes the jittered interval. A native tick and an
        // operator `[t]` force-fire both poll now (a forced fire is an immediate poll);
        // the nested settle wait inside `poll` stays on the raw `stop`, so a fire never
        // aborts an in-flight claim.
        // Whether the one-time stale-claim reap has run this `drive` (ADR-0059). It
        // rides the first poll tick (not startup) so the frozen victim snapshot never
        // touches a live claim, exactly as the forge triggers place it.
        let mut reaped = false;
        drive_poll_loop(
            &self.gate,
            clock,
            stop,
            &self.poll_interval,
            &self.report,
            || {
                // Release a crashed previous run's leftover claims once, before the first
                // real poll, so a stranded card is pruned and moved back to `pick_from` and
                // re-claimed. No `me`/network resolve is needed — the claim is identified by
                // the journaled `claim_id` and the move target is the static `pick_from`.
                if !reaped {
                    self.reap_stale_claims();
                    reaped = true;
                }
                let unit = self.poll(clock, stop);
                match unit {
                    Some(unit) => self.run_unit(runner, stop, &unit),
                    None => false,
                }
            },
        );
    }

    fn fire(&self) {
        self.gate.request();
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

/// A per-attempt file guard (ADR-0050 §3/§4, ADR-0068): [`open`](Self::open) creates
/// `<scratch_root>/<name>/run.log` (*inside* the run dir the caller has just prepared) and
/// installs it into the per-service tee, and arms the fire's `trace.jsonl` on the
/// per-service trace sink beside it; [`Drop`] clears both so the handles are closed at
/// attempt end even on a fault. Each leg is a no-op when its sink is unwired (the
/// `validate`/`doctor` build, which never fires) or the file cannot be created (best-effort
/// — a run is never faulted by a missing transcript). The trello `CallerPrepared` trigger
/// owns its own per-attempt dir-mint seam, so — unlike the keyless `ServiceRunner` path —
/// this is where the trace sink learns each fire's `trace.jsonl` target. Mirrors
/// `forge::RunFileLog` (the two guards stay parallel; trello keeps its own copy rather than
/// depend on `afkd-forge`).
struct RunFileLog<'a> {
    tee: Option<&'a RunFileTee>,
    trace: Option<&'a JsonlTraceSink>,
}

impl<'a> RunFileLog<'a> {
    /// Open and install this attempt's `run.log` into `tee`, and arm its `trace.jsonl` on
    /// `trace`, for whichever sinks are wired. `run.log` opens eagerly; the trace file is
    /// opened **lazily** by the sink on the first emitted node, so a fire that opens no node
    /// leaves no empty `trace.jsonl`.
    fn open(
        tee: Option<&'a Arc<RunFileTee>>,
        trace: Option<&'a Arc<JsonlTraceSink>>,
        scratch_root: &std::path::Path,
        name: &str,
    ) -> Self {
        let dir = scratch_root.join(name);
        let tee = tee.and_then(|tee| {
            let path = dir.join(RUN_LOG_FILE);
            std::fs::File::create(&path).ok().map(|file| {
                tee.install(Box::new(file));
                &**tee
            })
        });
        let trace = trace.map(|trace| {
            let path = dir.join(TRACE_FILE);
            trace.install(Box::new(move || {
                std::fs::File::create(&path)
                    .ok()
                    .map(|f| Box::new(f) as Box<dyn std::io::Write + Send>)
            }));
            &**trace
        });
        Self { tee, trace }
    }
}

impl Drop for RunFileLog<'_> {
    fn drop(&mut self) {
        if let Some(tee) = self.tee {
            tee.clear();
        }
        if let Some(trace) = self.trace {
            trace.clear();
        }
    }
}

/// Render a caught panic payload as a readable line. Rust's common panic
/// payloads are `&str` / `String`; anything else falls back to a generic note.
fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "non-string panic payload".to_string()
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

/// The text of a claim comment carrying `owner`'s identity.
fn claim_text(owner: &str) -> String {
    format!("{CLAIM_MARKER} owner={owner}")
}

/// Whether a comment's text is a claim comment.
fn is_claim(text: &str) -> bool {
    text.trim_start().starts_with(CLAIM_MARKER)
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

/// Whether our claim is the unique minimum among still-live claims under the
/// total order `(posted_at, id)`.
///
/// Trello comment post-times are only second-granular (recovered from the
/// ObjectId prefix), so two claims posted in the same second carry *equal*
/// `posted_at`. Ordering on `posted_at` alone is not a total order: with equality
/// each contender sees the other as "at or before" and both back off, so the card
/// is never claimed (the same-second livelock fixed here). We instead break ties
/// by the unique comment id, giving a total order both processes — reading the
/// same comment set — compute identically and so agree on exactly one winner.
///
/// Liveness is judged relative to our own claim's post time `t0` (no shared clock
/// is trusted): a *different* claim `c` is a threat iff it is still within
/// `lifetime` of `t0` *and* strictly earlier in the order —
/// `c.posted_at < t0 || (c.posted_at == t0 && c.id < my_id)`. A same-second rival
/// has age 0 (live); the smaller id wins it. We win iff nothing threatens.
fn won_claim(comments: &[Comment], my_id: &str, lifetime: Duration) -> bool {
    let claims: Vec<&Comment> = comments.iter().filter(|c| is_claim(&c.text)).collect();
    let Some(mine) = claims.iter().find(|c| c.id == my_id) else {
        return false;
    };
    let t0 = mine.posted_at;
    !claims.iter().any(|c| {
        let earlier_in_order = c.posted_at < t0 || (c.posted_at == t0 && c.id.as_str() < my_id);
        c.id != my_id
            && earlier_in_order
            && t0
                .duration_since(c.posted_at)
                .is_ok_and(|age| age <= lifetime)
    })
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
fn backstop_text(outcome: &RunOutcome) -> String {
    match outcome {
        RunOutcome::Clean => "reviewed, nothing to add".to_string(),
        RunOutcome::Exhausted(reason) => format!("run did not complete: {reason}"),
    }
}

/// Whether a comment is the run-end watermark marker.
fn is_ran(text: &str) -> bool {
    text.trim_start().starts_with(RAN_MARKER)
}

/// The delivery boundary stamped on an `[afkd-ran]` marker's text, if present.
/// `None` for a non-marker, or a marker whose `upto=` field is missing or
/// unparseable (a garbled or truncated marker — the caller then bounds the
/// delta by its post time).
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
/// boundary they carry (a marker whose `upto=` cannot be parsed still bounds
/// the delta by its own post time, so afkd never re-delivers feedback on a
/// garbled marker). `None` when no prior marker exists — the first run.
fn watermark_of(comments: &[Comment]) -> Option<SystemTime> {
    comments
        .iter()
        .filter(|c| is_ran(&c.text))
        .map(|c| ran_upto(&c.text).unwrap_or(c.posted_at))
        .max()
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
/// attempt / ran). These are dropped from the brief entirely — they are
/// bookkeeping, not conversation.
fn is_control_marker(text: &str) -> bool {
    let t = text.trim_start();
    t.starts_with(CLAIM_MARKER) || t.starts_with(ATTEMPT_MARKER) || t.starts_with(RAN_MARKER)
}

/// Whether a comment carries the legacy [`NOTE_MARKER`] — a reply the agent
/// itself posted back when the skill tagged its comments. Notes *are* shown in
/// the brief (as prior conversation, marker stripped) but are kept out of the
/// new-human-feedback delta.
fn is_note(text: &str) -> bool {
    text.trim_start().starts_with(NOTE_MARKER)
}

/// Whether a comment's **text** marks it as afkd-originated — a control marker
/// **or** the legacy `[afkd-note]`. The marker half of [`is_afkd`], kept for the
/// comments already on live boards; nothing afkd posts today carries a note
/// marker, so text alone is no longer the identity.
fn is_afkd_marked(text: &str) -> bool {
    is_control_marker(text) || is_note(text)
}

/// Whether a comment is afkd's own. Identity is the **member id**: afkd's own id
/// (`self_id`, taken from the claim it posted) against [`Comment::author`], so a
/// comment afkd posted any way at all — through the skill, hand-rolled around it,
/// or by the engine backstop — is recognized as its own and never handed back as
/// human feedback. [`is_afkd_marked`] remains as a fallback for comments posted
/// before that, and for a board action carrying no `idMemberCreator` (`self_id`
/// empty ⇒ the author is not evidence, so only the marker is).
fn is_afkd(c: &Comment, self_id: &str) -> bool {
    (!self_id.is_empty() && c.author == self_id) || is_afkd_marked(&c.text)
}

/// The display text of a shown comment: leading whitespace and a leading
/// `[afkd-note]` marker trimmed off, so an agent reply reads naturally rather
/// than echoing its marker. Only notes reach display (control markers are
/// dropped wholesale), so stripping the note marker is sufficient.
fn strip_marker(text: &str) -> &str {
    let t = text.trim_start();
    t.strip_prefix(NOTE_MARKER).unwrap_or(t).trim_start()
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
/// claim/attempt/ran markers (including *this* run's own claim, already posted,
/// self-authored, and read back into `comments` by the time this is called) are
/// per-run bookkeeping and must not move the line — anchoring to them would mask
/// every real human comment. With neither a watermark nor an afkd reply, all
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

/// One comment rendered for the brief: `**<speaker>:** <body>`, where `body` is
/// the marker-stripped text and `speaker` is the literal `afkd` for the agent's
/// own reply ([`is_afkd`] — so afkd's own display name is never mistaken for a
/// human's), else the commenter's [`author_name`](Comment::author_name) — so a
/// thread with two people disagreeing reads with its speakers named rather than as
/// an undifferentiated stream. The name is the display half resolved at parse time
/// (`client.rs::action_to_comment`); `Comment.author` stays the opaque
/// `idMemberCreator` the claim and `discuss_with` paths match on.
fn render_comment(c: &Comment, self_id: &str) -> String {
    let speaker = if is_afkd(c, self_id) {
        "afkd"
    } else {
        &c.author_name
    };
    format!("**{speaker}:** {}", strip_marker(&c.text).trim_end())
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::{Action, MockBoard, SELF_ID};
    use crate::settings::ListPosition;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};
    use std::time::{Instant, UNIX_EPOCH};
    use tempfile::TempDir;

    /// Lock a mutex, recovering the guard if a previous holder panicked (the
    /// scripted-double state is plain data, so a poisoned lock carries no torn
    /// invariant). The doubles below serialize their state behind this.
    fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
        m.lock().unwrap_or_else(|p| p.into_inner())
    }

    // --- Test doubles (the engine's are private to its crate). ---

    /// A clock returning scripted wait outcomes; defaults to `Interrupted` once
    /// exhausted so a `drive` loop always terminates.
    struct StepClock {
        ticks: Mutex<VecDeque<WaitOutcome>>,
        /// Every duration handed to `wait`, in call order — the seam the jitter
        /// test reads back to check a range `poll_interval` re-samples per poll.
        waits: Mutex<Vec<Duration>>,
    }
    impl StepClock {
        fn new(ticks: impl IntoIterator<Item = WaitOutcome>) -> Self {
            Self {
                ticks: Mutex::new(ticks.into_iter().collect()),
                waits: Mutex::new(Vec::new()),
            }
        }
        fn waits(&self) -> Vec<Duration> {
            lock(&self.waits).clone()
        }
    }
    impl Clock for StepClock {
        fn now(&self) -> Instant {
            Instant::now()
        }
        fn wait(&self, dur: Duration, _stop: &StopToken) -> WaitOutcome {
            lock(&self.waits).push(dur);
            lock(&self.ticks)
                .pop_front()
                .unwrap_or(WaitOutcome::Interrupted)
        }
    }

    /// A [`StepsRunner`] replaying scripted signals and recording each base.
    struct ScriptRunner {
        signals: Mutex<VecDeque<Signal>>,
        seen: Mutex<Vec<RunContext>>,
    }
    impl ScriptRunner {
        fn new(signals: impl IntoIterator<Item = Signal>) -> Self {
            Self {
                signals: Mutex::new(signals.into_iter().collect()),
                seen: Mutex::new(Vec::new()),
            }
        }
        fn seen(&self) -> Vec<RunContext> {
            lock(&self.seen).clone()
        }
    }
    impl StepsRunner for ScriptRunner {
        fn run_once(&self, base: &RunContext) -> Signal {
            lock(&self.seen).push(base.clone());
            lock(&self.signals).pop_front().unwrap_or(Signal::Proceed)
        }

        fn run_body(&self, base: &RunContext, _body: &[afkd_config::Step]) -> Signal {
            // The Trello drive tests fire only `run_once`; the supervisor's
            // lifecycle bracket (which calls `run_body`) is exercised in the engine
            // crate, so here it suffices to mirror `run_once` for trait completeness.
            self.run_once(base)
        }
    }

    /// A [`StepsRunner`] that records whether the thread is inside a panic
    /// [`RecoveryScope`](afkd_engine::recover::RecoveryScope) at run time, then
    /// panics — modelling a unit body that panics mid-run. The recorded flag lets
    /// a test observe, race-free and on-thread, that the trigger marked the
    /// recovery window (so an interactive front-end's global panic hook stands
    /// down instead of tearing the live terminal down).
    struct PanicRunner {
        recovering_at_run: Arc<std::sync::atomic::AtomicBool>,
    }
    impl StepsRunner for PanicRunner {
        fn run_once(&self, _base: &RunContext) -> Signal {
            self.recovering_at_run.store(
                afkd_engine::recover::recovering(),
                std::sync::atomic::Ordering::SeqCst,
            );
            panic!("unit body blew up");
        }
        fn run_body(&self, base: &RunContext, _body: &[afkd_config::Step]) -> Signal {
            self.run_once(base)
        }
    }

    /// A runner that returns crafted [`RunFacts`] from `run_once_facts` — the value the
    /// drive loop threads to the terminal lifecycle dispatch.
    struct FactsRunner(RunFacts);
    impl StepsRunner for FactsRunner {
        fn run_once(&self, base: &RunContext) -> Signal {
            self.run_once_facts(base).outcome
        }
        fn run_body(&self, base: &RunContext, _body: &[afkd_config::Step]) -> Signal {
            self.run_once(base)
        }
        fn run_once_facts(&self, _base: &RunContext) -> RunFacts {
            self.0.clone()
        }
    }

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
        }
    }

    /// A trigger over a shared [`MockBoard`], with a settle of zero ticks unless
    /// the test scripts one via the clock.
    struct Harness {
        _tmp: TempDir,
        board: Arc<MockBoard>,
        trigger: TrelloTrigger,
    }
    impl Harness {
        fn new(cfg: BoardConfig, owner: &str) -> Self {
            let tmp = TempDir::new().unwrap();
            let board = Arc::new(MockBoard::new());
            let trigger = TrelloTrigger::new(
                Box::new(Arc::clone(&board)),
                &cfg,
                tmp.path().join("work"),
                tmp.path().join("scratch"),
                owner,
            );
            Self {
                _tmp: tmp,
                board,
                trigger,
            }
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

    #[test]
    fn panic_message_renders_strings_and_falls_back_on_typed_payloads() {
        // Rust's common panic payloads (`&str`/`String`) render verbatim; a typed payload
        // (a caught panic carrying anything else) falls back to the generic note rather
        // than losing the diagnostic.
        assert_eq!(panic_message(&"boom"), "boom");
        assert_eq!(panic_message(&"boom".to_string()), "boom");
        assert_eq!(panic_message(&42u8), "non-string panic payload");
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

    /// A **legacy** `[afkd-note]` comment: the shape afkd's own replies carry on
    /// boards in flight, from back when the skill tagged them. Deliberately keeps
    /// `comment`'s non-self `author`, so every test built on it exercises the
    /// marker fallback alone — the author path cannot rescue it.
    fn note(id: &str, text: &str, secs: u64) -> Comment {
        comment(id, &format!("{NOTE_MARKER} {text}"), secs)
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

    #[test]
    fn won_claim_when_sole_live_and_earliest() {
        let mine = comment("mine", &claim_text("me"), 100);
        // Sole claim.
        assert!(won_claim(
            std::slice::from_ref(&mine),
            "mine",
            CLAIM_LIFETIME
        ));
        // A later rival does not beat us.
        let later = comment("r", &claim_text("rival"), 200);
        assert!(won_claim(&[mine.clone(), later], "mine", CLAIM_LIFETIME));
    }

    #[test]
    fn loses_claim_to_an_earlier_still_live_claim() {
        let earlier = comment("r", &claim_text("rival"), 50);
        let mine = comment("mine", &claim_text("me"), 100);
        assert!(!won_claim(&[earlier, mine], "mine", CLAIM_LIFETIME));
    }

    #[test]
    fn earlier_claim_past_its_lifetime_does_not_block() {
        // Rival posted 2h before ours: aged out, so we win.
        let stale = comment("r", &claim_text("rival"), 100);
        let mine = comment("mine", &claim_text("me"), 100 + 7200);
        assert!(won_claim(&[stale, mine], "mine", CLAIM_LIFETIME));
    }

    // Regression: two `afkd` instances racing for one card processed it 0
    // times. Trello post-times are second-granular, so claims landing in the same
    // second had equal `posted_at`; the old "at or before" rule made each see the
    // other as a threat, so BOTH backed off and deleted their claims — starvation.
    // The `(posted_at, id)` total order below breaks the tie so exactly one wins.

    #[test]
    fn same_second_tie_is_broken_by_id_so_exactly_one_wins() {
        // Two claims with EQUAL posted_at, different ids.
        let a = comment("aaa", &claim_text("inst-a"), 100);
        let b = comment("bbb", &claim_text("inst-b"), 100);
        let pair = [a, b];
        // The smaller-id claim wins; the larger-id claim loses.
        let a_wins = won_claim(&pair, "aaa", CLAIM_LIFETIME);
        let b_wins = won_claim(&pair, "bbb", CLAIM_LIFETIME);
        assert!(a_wins);
        assert!(!b_wins);
        // Exactly one of the contenders considers itself the winner.
        assert_eq!([a_wins, b_wins].iter().filter(|w| **w).count(), 1);
    }

    #[test]
    fn many_same_second_claims_yield_exactly_one_winner() {
        // N (>= 3) claims all posted in the same second: exactly one wins.
        let ids = ["c", "a", "e", "b", "d"];
        let claims: Vec<Comment> = ids
            .iter()
            .map(|id| comment(id, &claim_text("inst"), 100))
            .collect();
        let winners = ids
            .iter()
            .filter(|id| won_claim(&claims, id, CLAIM_LIFETIME))
            .count();
        assert_eq!(winners, 1);
        // It is the unique minimum id ("a").
        assert!(won_claim(&claims, "a", CLAIM_LIFETIME));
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
        // Claim/attempt/ran markers AND legacy `[afkd-note]` replies are all
        // afkd-originated by their TEXT alone — the fallback that keeps boards in
        // flight behaving — and are never echoed back into the delta, even when
        // newer than the watermark.
        assert!(is_afkd_marked(&claim_text("me")));
        assert!(is_afkd_marked(&attempt_text(1, 3, "boom")));
        assert!(is_afkd_marked(&ran_text("me", UNIX_EPOCH)));
        assert!(!is_afkd_marked("a human comment"));
        assert!(is_ran(&ran_text("me", UNIX_EPOCH)));
        assert!(!is_ran(&claim_text("me")));
        // A note is afkd-originated but is NOT a control marker — it is shown in
        // the brief (control markers are not).
        let note_text = format!("{NOTE_MARKER} on it");
        assert!(is_afkd_marked(&note_text));
        assert!(is_note(&note_text));
        assert!(!is_control_marker(&note_text));
        assert!(!is_note(&claim_text("me")));

        let comments = [
            ran("ran0", 50, 100),
            comment("claim1", &claim_text("me"), 200),
            comment("att1", &attempt_text(1, 3, "boom"), 300),
            note("note1", "already replied", 350),
            comment("h1", "real feedback", 400),
        ];
        // The legacy note is authored by someone *other* than afkd, so it is the
        // marker — not the member id — carrying it out of the delta. Without this
        // guard a future edit to `note()` would quietly turn the whole legacy suite
        // into an author-keyed one and nothing would cover the fallback.
        assert_ne!(comments[3].author, SELF_ID);
        let fb = feedback_comments(&comments, SELF_ID);
        let got: Vec<&str> = fb.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(got, vec!["real feedback"]);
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
    fn feedback_no_watermark_measures_from_last_note() {
        // A groomed card carries an `[afkd-note]` but no `[afkd-ran]` (the
        // `discuss_with` path posts none). With no watermark the boundary falls
        // back to afkd's newest note, so the human comment before the note is
        // earlier conversation and only the one after it is new.
        let comments = [
            comment("h1", "initial ask", 100),
            note("n1", "here is my read", 150),
            comment("h2", "actually reconsider X", 300),
        ];
        let fb = feedback_comments(&comments, SELF_ID);
        let got: Vec<&str> = fb.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(got, vec!["actually reconsider X"]);
    }

    #[test]
    fn feedback_control_markers_do_not_move_no_watermark_boundary() {
        // The same trap as
        // `feedback_no_watermark_boundary_ignores_this_runs_own_control_markers`,
        // guarded for a LEGACY-marked thread: with no watermark the boundary is
        // afkd's newest note, never a control marker. The dev service posts its
        // claim before reading the thread back, so this run's own claim — authored
        // by afkd, as the real board records it — sits in `comments` at delta time;
        // anchoring the boundary to it would push the line past every real comment
        // and mask them all. The note (150), not the claim (1000), is the line, so
        // the post-note human is still new.
        let claim1 = Comment {
            author: SELF_ID.into(),
            ..comment("claim1", &claim_text("me"), 1000)
        };
        let comments = [
            comment("h1", "grooming question", 100),
            note("n1", "grooming answer", 150),
            comment("h2", "promoted, one tweak", 200),
            claim1.clone(),
        ];
        let fb = feedback_comments(&comments, SELF_ID);
        let got: Vec<&str> = fb.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(got, vec!["promoted, one tweak"]);

        // Usual promoted case: nothing added after the last grooming note, so the
        // delta is empty — no flood of settled Q&A, even with the fresh claim.
        let settled = [
            comment("h1", "grooming question", 100),
            note("n1", "grooming answer", 150),
            claim1,
        ];
        assert!(feedback_comments(&settled, SELF_ID).is_empty());
    }

    #[test]
    fn brief_no_watermark_puts_grooming_qa_in_earlier() {
        // A groomed-then-promoted card (a human ask, an
        // afkd note, this run's claim, then one post-note human) with no
        // `[afkd-ran]`. The grooming Q&A renders under `## Earlier conversation`
        // and only the post-note human under `## New comments`.
        let card = Card {
            id: "1".into(),
            short_link: "sl-1".into(),
            title: "Fix".into(),
            description: "do x".into(),
            checklists: Vec::new(),
            members: Vec::new(),
            labels: Vec::new(),
            created_at: Some(UNIX_EPOCH),
        };
        let comments = [
            comment("h1", "please use approach B", 100),
            note("n1", "sounds good, going with B", 150),
            comment("claim1", &claim_text("me"), 180),
            comment("h2", "one more thing before you start", 200),
        ];
        let brief = brief_text(&card, &comments, SELF_ID);
        let earlier = brief
            .find("## Earlier conversation")
            .expect("prior heading");
        let new = brief.find("## New comments").expect("new heading");
        assert!(earlier < new, "earlier precedes new: {brief:?}");
        // The grooming Q&A (human ask + afkd note) is earlier conversation.
        let ask_at = brief.find("please use approach B").expect("ask shown");
        let note_at = brief.find("sounds good, going with B").expect("note shown");
        assert!(
            earlier < ask_at && ask_at < new && earlier < note_at && note_at < new,
            "grooming Q&A is earlier: {brief:?}"
        );
        // Only the post-note human is new.
        let fresh_at = brief
            .find("one more thing before you start")
            .expect("post-note human shown");
        assert!(new < fresh_at, "post-note human is new: {brief:?}");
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
    fn unparseable_ran_marker_falls_back_to_post_time() {
        // A `[afkd-ran]` whose `upto=` is truncated away (a clipped Trello body,
        // or a hand-edited comment) still bounds the delta by its own post time,
        // so afkd never re-delivers feedback already accounted for on a garbled
        // marker.
        let comments = [
            comment("h1", "old", 100),
            comment("ranX", &format!("{RAN_MARKER} owner=afkd-1 upto="), 200),
            comment("h2", "new", 300),
        ];
        let fb = feedback_comments(&comments, SELF_ID);
        let got: Vec<&str> = fb.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(got, vec!["new"]);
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
        };
        let comments = [
            comment("h1", "old note", 100),
            ran("ran1", 100, 200),
            comment("h2", "new note", 300),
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
        // The `ran` watermark is never shown.
        assert!(!brief.contains(RAN_MARKER), "no raw ran marker: {brief:?}");
    }

    #[test]
    fn brief_labels_agent_notes_and_human_comments() {
        // A note renders `**afkd:** …` (marker stripped) and a human comment
        // is attributed to its author by name, so the back-and-forth reads
        // coherently and each speaker is identifiable.
        let card = Card {
            id: "1".into(),
            short_link: "sl-1".into(),
            title: "Fix".into(),
            description: "do x".into(),
            checklists: Vec::new(),
            members: Vec::new(),
            labels: Vec::new(),
            created_at: Some(UNIX_EPOCH),
        };
        let comments = [
            comment("h1", "please use approach B", 100),
            note("n1", "done, switched to B", 150),
            ran("ran1", 150, 200),
            comment("h2", "great, ship it", 300),
        ];
        let brief = brief_text(&card, &comments, SELF_ID);
        assert!(
            brief.contains("**afkd:** done, switched to B"),
            "the note is labelled afkd, marker stripped: {brief:?}"
        );
        assert!(
            brief.contains("**Dana Rivera:** please use approach B"),
            "the human comment is labelled human: {brief:?}"
        );
        assert!(
            brief.contains("**Dana Rivera:** great, ship it"),
            "the new human comment is labelled human: {brief:?}"
        );
        // The note's marker is not echoed in the rendered text.
        assert!(
            !brief.contains(NOTE_MARKER),
            "note marker stripped: {brief:?}"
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
        // that round's fresh HUMAN comment — the agent's own note from round N
        // never resurfaces as "new" in round N+1.
        let mut comments: Vec<Comment> = Vec::new();

        // Round 1: a human asks, the agent replies + stamps its watermark.
        comments.push(comment("h1", "do the first thing", 100));
        let r1 = feedback_comments(&comments, SELF_ID);
        assert_eq!(
            r1.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(),
            vec!["do the first thing"]
        );
        comments.push(note("n1", "first thing done", 150));
        comments.push(ran("ran1", 150, 160));

        // Round 2: a fresh human comment. The round-1 note must NOT be "new".
        comments.push(comment("h2", "now the second thing", 200));
        let r2 = feedback_comments(&comments, SELF_ID);
        assert_eq!(
            r2.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(),
            vec!["now the second thing"]
        );
        comments.push(note("n2", "second thing done", 250));
        comments.push(ran("ran2", 250, 260));

        // Round 3: another fresh human comment; neither prior note resurfaces.
        comments.push(comment("h3", "finally the third thing", 300));
        let r3 = feedback_comments(&comments, SELF_ID);
        assert_eq!(
            r3.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(),
            vec!["finally the third thing"]
        );

        // The final brief shows both notes as prior `**afkd:** …`, the last human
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
        };
        let brief = brief_text(&card, &comments, SELF_ID);
        assert!(
            brief.contains("**afkd:** first thing done"),
            "note1 prior: {brief:?}"
        );
        assert!(
            brief.contains("**afkd:** second thing done"),
            "note2 prior: {brief:?}"
        );
        let new = brief.find("## New comments").expect("new heading");
        let third = brief.find("finally the third thing").expect("third shown");
        assert!(new < third, "the last human comment is new: {brief:?}");
        assert!(
            !brief.contains(NOTE_MARKER),
            "no raw note marker: {brief:?}"
        );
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
        let clock = StepClock::new([WaitOutcome::Elapsed]); // the settle wait
        let stop = StopToken::new();

        let unit = h.trigger.poll(&clock, &stop).expect("claimed");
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
        let clock = StepClock::new([WaitOutcome::Elapsed]); // the settle wait

        let unit = h.trigger.poll(&clock, &StopToken::new()).expect("claimed");
        assert_eq!(unit.card.id, "card2");
        // The gate runs strictly before the claim is posted, so the skipped card
        // never receives — and so never has to have deleted — a claim comment.
        assert!(h.board.comments_on("card1").is_empty());
    }

    #[test]
    fn require_member_with_no_eligible_card_claims_nothing() {
        // Nothing eligible is nothing to do this poll, not a board error.
        let h = Harness::new(gated_cfg(MemberRef::SelfMember), "me");
        seed_source_card(&h.board, "card1");
        h.board.add_card("Up for Grabs", "card2", "Second", "Body");
        h.board.set_clock(1000);
        let clock = StepClock::new([WaitOutcome::Elapsed]);

        let claimed = h
            .trigger
            .try_claim_next(&clock, &StopToken::new())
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
        let clock = StepClock::new([WaitOutcome::Elapsed]);

        let unit = h.trigger.poll(&clock, &StopToken::new()).expect("claimed");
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
        let clock = StepClock::new([WaitOutcome::Elapsed; 3]);
        let stop = StopToken::new();

        for _ in 0..3 {
            let _ = h.trigger.poll(&clock, &stop);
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
        let clock = StepClock::new([WaitOutcome::Elapsed; 2]);
        let stop = StopToken::new();

        assert!(h.trigger.poll(&clock, &stop).is_none());
        assert!(h.trigger.poll(&clock, &stop).is_none());

        assert_eq!(
            stderr_lines(&h),
            ["afkd: trello resolve member: no member named 'ghost'"; 2]
        );
        assert!(h.board.comments_on("card1").is_empty());
    }

    #[test]
    fn drive_resamples_a_range_poll_interval_each_cycle() {
        // A `2m..3m` poll_interval draws a fresh wait per cycle, so successive waits
        // land in `[2m,3m]` and vary. The board is empty, so each poll returns
        // without a settle wait — every recorded wait is a fresh poll_interval sample.
        let cfg = BoardConfig {
            poll_interval: DurationSpec::Range {
                lo: Duration::from_secs(120),
                hi: Duration::from_secs(180),
            },
            ..cfg(1, vec![], vec![], vec![])
        };
        let h = Harness::new(cfg, "me");
        let runner = ScriptRunner::new([]);
        // Enough elapsed cycles that all-equal draws are effectively impossible,
        // then an interrupt ends the loop.
        let mut ticks: Vec<WaitOutcome> = vec![WaitOutcome::Elapsed; 16];
        ticks.push(WaitOutcome::Interrupted);
        let clock = StepClock::new(ticks);
        let stop = StopToken::new();

        h.trigger.drive(&runner, &clock, &stop);

        let waits = clock.waits();
        let lo = Duration::from_secs(120);
        let hi = Duration::from_secs(180);
        for w in &waits {
            assert!(
                (lo..=hi).contains(w),
                "sampled poll gap out of range: {w:?}"
            );
        }
        let distinct = waits.iter().collect::<std::collections::HashSet<_>>().len();
        assert!(distinct > 1, "poll gap never varied: {waits:?}");
    }

    #[test]
    fn drive_repolls_immediately_after_a_card_runs_clean() {
        // A poll that claimed and ran a card to a clean finish re-polls IMMEDIATELY
        // (a drained backlog keeps flowing) rather than sleeping the interval. The
        // recorded waits are [poll_interval, settle, re-poll]; the re-poll is ZERO.
        let cfg = BoardConfig {
            poll_interval: DurationSpec::Fixed(Duration::from_secs(180)),
            ..cfg(1, vec![], vec![], vec![])
        };
        let h = Harness::new(cfg, "me");
        seed_source_card(&h.board, "card1");
        h.board.set_clock(1000);
        let runner = ScriptRunner::new([Signal::Proceed]);
        // poll (Elapsed) → settle (Elapsed) → claim + clean run → ZERO re-poll (Interrupted).
        let clock = StepClock::new([
            WaitOutcome::Elapsed,
            WaitOutcome::Elapsed,
            WaitOutcome::Interrupted,
        ]);
        let stop = StopToken::new();

        h.trigger.drive(&runner, &clock, &stop);

        let waits = clock.waits();
        assert_eq!(
            *waits.last().unwrap(),
            Duration::ZERO,
            "a clean run re-polls immediately: {waits:?}"
        );
    }

    #[test]
    fn drive_takes_the_interval_after_a_card_is_exhausted() {
        // The failure rule (the card's decided edge): an exhausted card typically
        // returns to the board immediately re-claimable, so re-polling on failure would
        // hot-loop the vendor API. A `max_attempts=1` + `Fault` run exhausts the card, so
        // the next wait is the full jittered interval (180s here), never ZERO.
        let cfg = BoardConfig {
            poll_interval: DurationSpec::Fixed(Duration::from_secs(180)),
            ..cfg(1, vec![], vec![], vec![])
        };
        let h = Harness::new(cfg, "me");
        seed_source_card(&h.board, "card1");
        h.board.set_clock(1000);
        let runner = ScriptRunner::new([Signal::Fault("boom".into())]);
        // poll (Elapsed) → settle (Elapsed) → claim + exhausted run → interval (Interrupted).
        let clock = StepClock::new([
            WaitOutcome::Elapsed,
            WaitOutcome::Elapsed,
            WaitOutcome::Interrupted,
        ]);
        let stop = StopToken::new();

        h.trigger.drive(&runner, &clock, &stop);

        let waits = clock.waits();
        assert_eq!(
            *waits.last().unwrap(),
            Duration::from_secs(180),
            "an exhausted card takes the full interval, not an immediate re-poll: {waits:?}"
        );
    }

    // --- The claim journal + stale-claim reaper (ADR-0059) ---

    /// An in-memory [`ClaimJournal`](afkd_engine::claimjournal::ClaimJournal) double:
    /// records every `claim`/`release` call (with its owner + key) in order, and hands
    /// `in_flight` a scripted victim set — the frozen crash snapshot a previous run left
    /// behind — draining it so a second read is empty (as the real frozen journal is).
    /// The engine's own file-backed journal is private to its crate, so tests bring their
    /// own recorder.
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
        }
        fn in_flight(&self, _owner: &str) -> Vec<String> {
            std::mem::take(&mut lock(&self.victims))
        }
    }

    /// A harness whose trigger carries a claim-journal double, kept beside it so a
    /// test reads back the recorded claim/release calls (mirrors [`Harness`], plus the
    /// journal wiring the factory does in production).
    struct JournalHarness {
        _tmp: TempDir,
        board: Arc<MockBoard>,
        journal: Arc<MockJournal>,
        trigger: TrelloTrigger,
    }
    impl JournalHarness {
        fn new(cfg: BoardConfig, owner: &str, journal: MockJournal) -> Self {
            let tmp = TempDir::new().unwrap();
            let board = Arc::new(MockBoard::new());
            let journal = Arc::new(journal);
            let trigger = TrelloTrigger::new(
                Box::new(Arc::clone(&board)),
                &cfg,
                tmp.path().join("work"),
                tmp.path().join("scratch"),
                owner,
            )
            .with_claim_journal(Some(ClaimTracker::new(
                Arc::clone(&journal) as Arc<dyn afkd_engine::claimjournal::ClaimJournal>,
                owner,
            )));
            Self {
                _tmp: tmp,
                board,
                journal,
                trigger,
            }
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
        let clock = StepClock::new([
            WaitOutcome::Elapsed,
            WaitOutcome::Elapsed,
            WaitOutcome::Interrupted,
        ]);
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
        let clock = StepClock::new([
            WaitOutcome::Elapsed,
            WaitOutcome::Elapsed,
            WaitOutcome::Interrupted,
        ]);
        h.trigger.drive(&runner, &clock, &StopToken::new());

        assert_eq!(
            h.journal.calls(),
            vec!["claim me card1#c1000", "release me card1#c1000"],
        );
    }

    #[test]
    fn releases_the_claim_even_when_the_run_panics() {
        // A caught panic (the `catch_unwind` arm) must still clear the journal entry —
        // the release sits after the unwind in `run_unit`, so a unit that blows up
        // mid-run is not left looking like a crash victim.
        let h = JournalHarness::new(cfg(1, vec![], vec![], vec![]), "me", MockJournal::empty());
        seed_source_card(&h.board, "card1");
        h.board.set_clock(1000);
        let runner = PanicRunner {
            recovering_at_run: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        };
        let clock = StepClock::new([
            WaitOutcome::Elapsed,
            WaitOutcome::Elapsed,
            WaitOutcome::Interrupted,
        ]);
        h.trigger.drive(&runner, &clock, &StopToken::new());

        assert_eq!(
            h.journal.calls(),
            vec!["claim me card1#c1000", "release me card1#c1000"],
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

        h.trigger.reap_stale_claims();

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
    fn reap_runs_once_per_drive() {
        // The `reaped` flag guards the reap to the first poll tick: over a multi-tick
        // drive the victim's reversal ops are issued exactly once, never re-run on every
        // beat. The `require_member` gate keeps the poll idle (the reaped card carries no
        // members) so the only board actions are the reap's own.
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
        let clock = StepClock::new([
            WaitOutcome::Elapsed,
            WaitOutcome::Elapsed,
            WaitOutcome::Elapsed,
            WaitOutcome::Interrupted,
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

        h.trigger.reap_stale_claims();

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
        h.trigger.reap_stale_claims();
        assert!(h.board.actions().is_empty());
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
        let clock = StepClock::new([WaitOutcome::Elapsed]); // the settle wait

        let unit = h.trigger.poll(&clock, &StopToken::new()).expect("claimed");
        assert_eq!(unit.card.id, "card2");
        // The gate runs strictly before the claim is posted, so the skipped card
        // never receives a claim comment.
        assert!(h.board.comments_on("card1").is_empty());
    }

    #[test]
    fn require_label_with_no_labelled_card_claims_nothing() {
        // No card carries the label ⇒ nothing eligible this poll, not a board error,
        // and no comment posted on any card.
        let h = Harness::new(labelled_cfg("Redo"), "me");
        seed_source_card(&h.board, "card1");
        h.board.add_card("Up for Grabs", "card2", "Second", "Body");
        h.board.set_clock(1000);
        let clock = StepClock::new([WaitOutcome::Elapsed]);

        let claimed = h
            .trigger
            .try_claim_next(&clock, &StopToken::new())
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
        let clock = StepClock::new([WaitOutcome::Elapsed]);

        let unit = h.trigger.poll(&clock, &StopToken::new()).expect("claimed");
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
        let clock = StepClock::new([WaitOutcome::Elapsed]); // the settle wait

        let unit = h.trigger.poll(&clock, &StopToken::new()).expect("claimed");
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
        let clock = StepClock::new([WaitOutcome::Elapsed]); // the settle wait

        let unit = h.trigger.poll(&clock, &StopToken::new()).expect("claimed");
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
        let clock = StepClock::new([WaitOutcome::Elapsed]);

        let unit = h.trigger.poll(&clock, &StopToken::new()).expect("claimed");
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
        let clock = StepClock::new([WaitOutcome::Elapsed]);

        let unit = h.trigger.poll(&clock, &StopToken::new()).expect("claimed");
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
        let clock = StepClock::new([WaitOutcome::Elapsed]); // the settle wait

        let unit = h.trigger.poll(&clock, &StopToken::new()).expect("claimed");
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
        let clock = StepClock::new([WaitOutcome::Elapsed]); // only the firing poll waits

        let claimed = h
            .trigger
            .try_claim_next(&clock, &StopToken::new())
            .expect("a card that is merely young is not an error");
        assert!(claimed.is_none());
        assert!(h.board.comments_on("card1").is_empty(), "no claim comment");
        assert_eq!(h.board.actions(), vec![], "no lifecycle action");
        // The board dated the card for free, so the gate bought no extra request.
        assert_eq!(h.board.created_at_calls(), 0);

        // The same card, now past the threshold.
        h.board.seed_card_created_at("card1", born_ago(660));
        let unit = h.trigger.poll(&clock, &StopToken::new()).expect("claimed");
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
        let clock = StepClock::new([WaitOutcome::Elapsed]);

        assert!(h
            .trigger
            .try_claim_next(&clock, &StopToken::new())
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
        let clock = StepClock::new([WaitOutcome::Elapsed]);

        let unit = h.trigger.poll(&clock, &StopToken::new()).expect("claimed");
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
        h.board.seed_comment_by(
            "card1",
            "a1",
            &format!("{NOTE_MARKER} answered"),
            SELF_ID,
            now_secs - 10,
        );
        h.board
            .seed_comment_by("card1", "h1", "one more thing", "human", now_secs - 2);
        h.board.set_clock(now_secs);
        let clock = StepClock::new([WaitOutcome::Elapsed]);

        let unit = h.trigger.poll(&clock, &StopToken::new()).expect("claimed");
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
        let clock = StepClock::new([WaitOutcome::Elapsed]);

        let unit = h.trigger.poll(&clock, &StopToken::new()).expect("claimed");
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
        let clock = StepClock::new([WaitOutcome::Elapsed]);

        let claimed = h
            .trigger
            .try_claim_next(&clock, &StopToken::new())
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
            let clock = StepClock::new([WaitOutcome::Elapsed]);

            let picked = h
                .trigger
                .try_claim_next(&clock, &StopToken::new())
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
        let clock = StepClock::new([WaitOutcome::Elapsed]);
        let stop = StopToken::new();

        let Err(err) = h.trigger.try_claim_next(&clock, &stop) else {
            panic!("a board fault is an error, not an eligible card");
        };
        assert_eq!(err.stage(), "read card created");
        assert!(h.trigger.poll(&clock, &stop).is_none());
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
        let clock = StepClock::new([WaitOutcome::Elapsed]);

        let unit = h.trigger.poll(&clock, &StopToken::new()).expect("claimed");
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
        h.board.seed_comment_by(
            "card1",
            "a1",
            &format!("{NOTE_MARKER} answered"),
            SELF_ID,
            200,
        );
        h.board.set_clock(1000);
        // Only the firing poll reaches the settle wait; a skipped poll returns before it.
        let clock = StepClock::new([WaitOutcome::Elapsed]);
        let stop = StopToken::new();

        assert!(h.trigger.poll(&clock, &stop).is_none(), "quiet poll 1");
        assert!(h.trigger.poll(&clock, &stop).is_none(), "quiet poll 2");
        // A newer allowed comment lands, after afkd's last word.
        h.board
            .seed_comment_by("card1", "h2", "one more thing", "human", 300);
        let unit = h.trigger.poll(&clock, &stop).expect("refires");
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
        let clock = StepClock::new([WaitOutcome::Elapsed]);
        let stop = StopToken::new();

        let unit = h.trigger.poll(&clock, &stop).expect("claims once");
        assert_eq!(unit.card.id, "card1");
        // The claim afkd just posted (author self, t=1000) now bounds the tail, so a
        // second poll collapses the two humans into the one turn already taken.
        assert!(
            h.trigger.poll(&clock, &stop).is_none(),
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
            h.board.seed_comment_by(
                "card1",
                "self1",
                &format!("{NOTE_MARKER} groomed"),
                SELF_ID,
                50,
            );
            h.board.set_clock(1000);
            h
        };
        let clock = || StepClock::new([WaitOutcome::Elapsed]);

        // bob alone: disallowed author ⇒ no claim.
        let bob = harness();
        bob.board
            .seed_comment_by("card1", "b1", "bob says", "mb", 100);
        assert!(
            bob.trigger.poll(&clock(), &StopToken::new()).is_none(),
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
                .poll(&clock(), &StopToken::new())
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
                .poll(&clock(), &StopToken::new())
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
        let clock = StepClock::new([WaitOutcome::Elapsed]);

        let unit = h.trigger.poll(&clock, &StopToken::new()).expect("claimed");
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
        let clock = StepClock::new([WaitOutcome::Elapsed]);

        let unit = h.trigger.poll(&clock, &StopToken::new()).expect("claimed");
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
        let clock = StepClock::new([WaitOutcome::Elapsed]);

        let unit = h.trigger.poll(&clock, &StopToken::new()).expect("claimed");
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
        let clock = StepClock::new([WaitOutcome::Elapsed]);

        assert!(
            h.trigger.poll(&clock, &StopToken::new()).is_none(),
            "a self-authored comment bounds the tail even without a marker"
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
        let clock = StepClock::new([WaitOutcome::Elapsed]);

        let unit = h.trigger.poll(&clock, &StopToken::new()).expect("claimed");
        assert_eq!(unit.card.id, "card1");
        assert_eq!(h.board.resolve_count(), 0);
    }

    #[test]
    fn backstop_posts_when_agent_is_silent() {
        // On the `discuss_with` path a turn where the agent posts nothing ends with
        // exactly one engine backstop comment — authored by self, carrying NO marker
        // — and NO `[afkd-ran]` watermark (that machinery is off this path). The
        // filter is author + not-a-control-marker, which is how afkd's own replies
        // are identified everywhere now; an `is_note` filter would find nothing.
        let h = Harness::new(discuss_cfg(DiscussWith::Anyone), "me");
        seed_source_card(&h.board, "card1");
        h.board
            .seed_comment("card1", "myclaim", &claim_text("me"), 1);
        let runner = ScriptRunner::new([Signal::Proceed]);

        h.trigger
            .run_unit(&runner, &StopToken::new(), &claimed_unit("card1"));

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
    /// as "afkd spoke" (its own reply) without being fooled by the straggler.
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
            .run_unit(&runner, &StopToken::new(), &claimed_unit("card1"));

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

    #[test]
    fn backstop_text_states_outcome() {
        // A clean-but-silent turn says there was nothing to add; an exhausted run
        // states the failure reason. Neither carries a marker: afkd posts them, so
        // author=self already tells the tail boundary and the brief they are afkd's.
        let clean = backstop_text(&RunOutcome::Clean);
        assert!(!clean.contains(NOTE_MARKER), "{clean}");
        assert!(clean.contains("reviewed, nothing to add"), "{clean}");
        let exhausted = backstop_text(&RunOutcome::Exhausted("compile failed".into()));
        assert!(!exhausted.contains(NOTE_MARKER), "{exhausted}");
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
        let clock = StepClock::new([WaitOutcome::Interrupted]); // the settle wait is cut short
        let stop = StopToken::new();

        assert!(
            h.trigger.poll(&clock, &stop).is_none(),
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
        // `stop.is_stopped()` guard, not the `WaitOutcome::Interrupted` settle branch.
        let h = Harness::new(cfg(1, vec![move_to("In Progress")], vec![], vec![]), "me");
        seed_source_card(&h.board, "card1");
        h.board.set_clock(1000);
        let clock = StepClock::new([WaitOutcome::Elapsed]); // the settle elapses; we judge the claim
        let stop = StopToken::new();
        stop.stop(); // but a stop was observed after the win

        assert!(
            h.trigger.poll(&clock, &stop).is_none(),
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
        let clock = StepClock::new([WaitOutcome::Elapsed]);
        let stop = StopToken::new();
        stop.stop();

        assert!(h.trigger.poll(&clock, &stop).is_none());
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
        let clock = StepClock::new([WaitOutcome::Elapsed]);
        let stop = StopToken::new();

        let unit = h.trigger.poll(&clock, &stop).expect("claimed");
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
        let clock = StepClock::new([WaitOutcome::Elapsed]);
        let stop = StopToken::new();

        assert!(h.trigger.poll(&clock, &stop).is_none());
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
        let clock = StepClock::new([WaitOutcome::Elapsed]);
        let stop = StopToken::new();

        assert!(h.trigger.poll(&clock, &stop).is_some());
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
        let clock = StepClock::new([WaitOutcome::Elapsed]);
        let stop = StopToken::new();

        // Nothing to claim from the source list, so the poll yields no unit and
        // the in-progress card stays put and unclaimed.
        assert!(h.trigger.poll(&clock, &stop).is_none());
        assert!(h.board.comments_on("card1").is_empty());
    }

    // --- Attempts + lifecycle (run_unit) ---

    fn claimed_unit(id: &str) -> Unit {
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
            },
            claim_id: "myclaim".into(),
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
            .run_unit(&runner, &StopToken::new(), &claimed_unit("card1"));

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
            .run_unit(&runner, &StopToken::new(), &claimed_unit("card1"));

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
            .run_unit(&runner, &StopToken::new(), &claimed_unit("card1"));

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
            .run_unit(&runner, &StopToken::new(), &claimed_unit("card1"));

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
            .run_unit(&runner, &StopToken::new(), &claimed_unit("card1"));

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
        let runner = FactsRunner(RunFacts {
            outcome: Signal::Proceed,
            duration: std::time::Duration::from_secs(5),
            cost: 1.5,
            turns: Some(3),
            tokens: None,
            run_name: Some("260722-141802-card-IZBI0GeQ-1".into()),
        });

        h.trigger
            .run_unit(&runner, &StopToken::new(), &claimed_unit("card1"));

        assert!(
            h.board.comments_on("card1").iter().any(|c| c.text
                == "done in 5.00s — $1.50, 3 turns — \
                        log: .afkd/runs/afkd::selfdev/260722-141802-card-IZBI0GeQ-1/run.log"),
            "on_done must post the substituted comment, saw {:?}",
            h.board.comments_on("card1"),
        );
    }

    #[test]
    fn comment_action_line_names_the_card_not_the_body() {
        // The friendly log line names the card, never the (possibly long/multi-line)
        // comment body.
        let card = Card {
            id: "card1".into(),
            short_link: "sl-1".into(),
            title: "Fix the thing".into(),
            description: String::new(),
            checklists: Vec::new(),
            members: Vec::new(),
            labels: Vec::new(),
            created_at: Some(UNIX_EPOCH),
        };
        let line = action_line(&comment_action("a long\nmulti-line body"), &card);
        assert_eq!(line, "[trello] commenting on card \"Fix the thing\"");
    }

    #[test]
    fn failed_terminal_action_leaves_the_lease_to_age_out() {
        let h = Harness::new(cfg(1, vec![], vec![move_to("Review")], vec![]), "me");
        seed_source_card(&h.board, "card1");
        h.board
            .seed_comment("card1", "myclaim", &claim_text("me"), 1);
        h.board.fail("move card"); // the on_done move fails
        let runner = ScriptRunner::new([Signal::Proceed]);

        h.trigger
            .run_unit(&runner, &StopToken::new(), &claimed_unit("card1"));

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
            .run_unit(&runner, &StopToken::new(), &claimed_unit("card1"));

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
        };
        let prior1 = Comment {
            id: "ran-old1".into(),
            text: ran_text("me", UNIX_EPOCH + Duration::from_secs(20)),
            author: SELF_ID.into(),
            author_name: SELF_ID.into(),
            posted_at: UNIX_EPOCH + Duration::from_secs(20),
        };
        h.board.seed_comment("card1", &prior0.id, &prior0.text, 10);
        h.board.seed_comment("card1", &prior1.id, &prior1.text, 20);

        // A unit whose claim-read snapshot carries those priors; the boundary is the
        // max over them (what `delivered_upto` resolves to on a real read).
        let mut unit = claimed_unit("card1");
        unit.comments = vec![prior0, prior1];
        unit.delivered_upto = UNIX_EPOCH + Duration::from_secs(20);
        let runner = ScriptRunner::new([Signal::Proceed]);

        h.trigger.run_unit(&runner, &StopToken::new(), &unit);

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
        h.trigger.run_unit(&runner, &StopToken::new(), &unit);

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
            .run_unit(&runner, &StopToken::new(), &claimed_unit("card1"));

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
        };
        let facts = h
            .trigger
            .run_one_attempt(&runner, &StopToken::new(), &card, &[], SELF_ID, 1);
        assert_eq!(facts.outcome, Signal::Proceed);

        let base = &runner.seen()[0];
        // Scratch dir holds the task text; the card id now travels only via env.
        assert_eq!(
            std::fs::read_to_string(base.scratch_dir.join(TASK_FILE)).unwrap(),
            "Fix\n\ndo x"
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
        };
        let other = Card {
            id: "card2".into(),
            short_link: "sl-card2".into(),
            ..card.clone()
        };
        h.trigger
            .run_one_attempt(&runner, &StopToken::new(), &card, &[], SELF_ID, 1);
        h.trigger
            .run_one_attempt(&runner, &StopToken::new(), &card, &[], SELF_ID, 2);
        let runner2 = ScriptRunner::new([Signal::Proceed]);
        h.trigger
            .run_one_attempt(&runner2, &StopToken::new(), &other, &[], SELF_ID, 1);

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
        // attempt into `run_attempts`, beside the `RunOutcome`, so the `on_done`/`on_fail`
        // dispatch is handed what the run did — the `@{run:…}` seam's endpoint.
        // Compilation proves `apply_actions` receives them; this asserts they arrive
        // unmangled at that boundary.
        let h = Harness::new(cfg(2, vec![], vec![], vec![]), "me");
        let runner = FactsRunner(RunFacts {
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
        assert!(matches!(outcome, RunOutcome::Clean));
        assert!((facts.cost - 0.42).abs() < 1e-9, "cost {}", facts.cost);
        assert_eq!(facts.turns, Some(3));
        assert_eq!(facts.tokens, Some(120));
        assert_eq!(
            facts.run_name.as_deref(),
            Some("260722-141802-card-IZBI0GeQ-1")
        );
    }

    /// A [`LogClock`] pinned to a fixed instant, so the §5 run name is deterministic.
    struct FixedClock(afkd_engine::logclock::StampTime);
    impl afkd_engine::logclock::LogClock for FixedClock {
        fn now_local(&self) -> afkd_engine::logclock::StampTime {
            self.0
        }
    }

    #[test]
    fn a_run_mints_the_grammar_name_and_its_run_log() {
        // ADR-0050 §3/§5: a card attempt mints `<yymmdd>-<hhmmss>-card-<id>-<attempt>`
        // as its scratch dir, holding the attempt's `run.log` INSIDE it (never a sibling).
        // The `<id>` segment is the card's SHORT LINK — the id in its `trello.com/c/<…>`
        // URL — not the internal 24-hex id.
        //
        // That name is also the `RunToken` asserted below — the sole input to
        // `afkd_system::worktree::branch_for`/`dir_for`, so it names the branch an
        // `in_worktree` run cuts. The end-to-end witness for that fourth consumer is
        // `trello_names_run_dir_and_worktree_branch_from_the_short_link`
        // (`crates/cli/tests/e2e_trigger_forge.rs`), which cuts a real git branch.
        let tmp = TempDir::new().unwrap();
        let scratch_root = tmp.path().join("scratch");
        std::fs::create_dir_all(&scratch_root).unwrap();
        let board = Arc::new(MockBoard::new());
        let tee = Arc::new(RunFileTee::new(
            Arc::new(afkd_engine::logclock::EpochLogClock),
            afkd_engine::log::stdio_sink(),
        ));
        let clock = FixedClock(afkd_engine::logclock::StampTime {
            year: 2026,
            month: 7,
            day: 8,
            hour: 6,
            minute: 52,
            second: 12,
            millis: 0,
        });
        let trigger = TrelloTrigger::new(
            Box::new(Arc::clone(&board)),
            &cfg(1, vec![], vec![], vec![]),
            tmp.path().join("work"),
            &scratch_root,
            "me",
        )
        .with_naming_clock(Arc::new(clock))
        .with_run_log(Some(Arc::clone(&tee)));
        let runner = ScriptRunner::new([Signal::Proceed]);
        let card = Card {
            id: "6a4dd5de1234abcd5678ef90".into(),
            short_link: "9Ywonlbz".into(),
            title: "Fix".into(),
            description: "do x".into(),
            checklists: Vec::new(),
            members: Vec::new(),
            labels: Vec::new(),
            created_at: Some(UNIX_EPOCH),
        };

        trigger.run_one_attempt(&runner, &StopToken::new(), &card, &[], SELF_ID, 1);

        let dir = scratch_root.join("260708-065212-card-9Ywonlbz-1");
        assert!(dir.is_dir(), "the grammar-named scratch dir exists");
        assert!(
            dir.join("run.log").is_file(),
            "`run.log` sits inside the run dir"
        );
        // The log is no longer a sibling of the run dir.
        assert!(!scratch_root
            .join("260708-065212-card-9Ywonlbz-1.log")
            .exists());
        // Nothing is ever named from the internal 24-hex id.
        assert!(!scratch_root
            .join("260708-065212-card-6a4dd5de1234abcd5678ef90-1")
            .exists());
        assert_eq!(runner.seen()[0].scratch_dir, dir);
        assert_eq!(
            runner.seen()[0].run_token.as_str(),
            "260708-065212-card-9Ywonlbz-1"
        );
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
        };
        let comments = [comment("h1", "also handle empty input", 100)];
        h.trigger
            .run_one_attempt(&runner, &StopToken::new(), &card, &comments, SELF_ID, 1);

        let base = &runner.seen()[0];
        assert_eq!(
            std::fs::read_to_string(base.scratch_dir.join(TASK_FILE)).unwrap(),
            "Fix\n\ndo x\n\n## New comments\n\n**Dana Rivera:** also handle empty input\n"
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
        let clock = StepClock::new([WaitOutcome::Elapsed]);
        let stop = StopToken::new();

        let unit = h.trigger.poll(&clock, &stop).expect("claimed");
        let runner = ScriptRunner::new([Signal::Proceed]);
        h.trigger.run_one_attempt(
            &runner,
            &stop,
            &unit.card,
            &unit.comments,
            &unit.self_author,
            1,
        );

        // The whole chain, end to end: `poll` resolves the self id off the claim it
        // posted, `Unit.self_author` carries it, and the brief keys on it — Alice and
        // afkd's own unmarked reply are earlier conversation (afkd's reply is the
        // no-watermark boundary), only Bob's post-reply comment is new, and the reply
        // is labelled `afkd` rather than `Robin Vale`.
        let brief = std::fs::read_to_string(runner.seen()[0].scratch_dir.join(TASK_FILE)).unwrap();
        assert_eq!(
            brief,
            "Title\n\nBody\n\n## Earlier conversation\n\
             \n**Alice Smith:** this breaks the retry path when the token expires:\
             \n\n```\nGET /v1 401\n```\n\
             \n**afkd:** q2 restated, plainly: which of the two boundaries wins?\
             \n\n- the watermark\n- the last reply\n\
             \n\n## New comments\n\
             \n**Bob Jones:** disagree — 陳's patch already handles that 🙂\n"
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
        let clock = StepClock::new([WaitOutcome::Elapsed]);
        let stop = StopToken::new();
        // No panic, no card.
        assert!(h.trigger.poll(&clock, &stop).is_none());
        // After the transient failure clears, a later poll claims as normal.
        h.board.clear_failure();
        assert!(h.trigger.poll(&clock, &stop).is_some());
    }

    // --- The trigger's own diagnostics route to the sink + status signal -------

    /// A capturing [`LogSink`] double recording every `(stream, line)` it sees —
    /// stands in for the tui crate's `ChannelLogSink` (the interactive scrollback).
    struct CaptureSink(Mutex<Vec<(LogStream, Vec<u8>)>>);
    impl LogSink for CaptureSink {
        fn write_line(&self, stream: LogStream, line: &[u8]) {
            lock(&self.0).push((stream, line.to_vec()));
        }
    }

    /// A recording [`Reporter`](afkd_engine::report::Reporter) double tagging each
    /// forwarded event, so a test can assert a `service_error` fired (and no
    /// `fire_failed` did — a swallowed trigger diagnostic is not a fire).
    struct RecordingReporter(Mutex<Vec<String>>);
    impl afkd_engine::report::Reporter for RecordingReporter {
        fn service_armed(&self, _: &str) {}
        fn service_paused(&self, _: &str, _: bool) {}
        fn service_stopping(&self, _: &str) {}
        fn fire_started(&self, _: &str) {}
        fn step_entered(&self, _: &str, _: &str) {}
        fn fire_ok(&self, _: &str, _: std::time::Duration) {}
        fn fire_failed(&self, s: &str, r: &str, _: std::time::Duration) {
            lock(&self.0).push(format!("fire_failed:{s}:{r}"));
        }
        fn agent_finished(&self, _: &str, _: Option<u32>, _: Option<u64>, _: Option<f64>) {}
        fn service_error(&self, s: &str, r: &str) {
            lock(&self.0).push(format!("service_error:{s}:{r}"));
        }
        fn service_crashed(&self, s: &str, r: &str) {
            lock(&self.0).push(format!("crashed:{s}:{r}"));
        }
    }

    /// A trigger whose own diagnostics route into a fresh capture sink + recorder,
    /// over a shared [`MockBoard`] — the seam-test analogue of [`Harness`].
    struct DiagHarness {
        _tmp: TempDir,
        board: Arc<MockBoard>,
        capture: Arc<CaptureSink>,
        recorder: Arc<RecordingReporter>,
        trigger: TrelloTrigger,
    }
    impl DiagHarness {
        fn new(cfg: BoardConfig, owner: &str) -> Self {
            let tmp = TempDir::new().unwrap();
            let board = Arc::new(MockBoard::new());
            let capture = Arc::new(CaptureSink(Mutex::new(Vec::new())));
            let recorder = Arc::new(RecordingReporter(Mutex::new(Vec::new())));
            let trigger = TrelloTrigger::new(
                Box::new(Arc::clone(&board)),
                &cfg,
                tmp.path().join("work"),
                tmp.path().join("scratch"),
                owner,
            )
            .with_sink(Arc::clone(&capture) as Arc<dyn LogSink>)
            .with_report(ReportHandle::new(
                Arc::clone(&recorder) as Arc<dyn afkd_engine::report::Reporter>,
                "svc",
            ));
            Self {
                _tmp: tmp,
                board,
                capture,
                recorder,
                trigger,
            }
        }
        fn captured(&self) -> Vec<(LogStream, String)> {
            lock(&self.capture.0)
                .iter()
                .map(|(s, l)| (*s, String::from_utf8_lossy(l).into_owned()))
                .collect()
        }
        fn events(&self) -> Vec<String> {
            lock(&self.recorder.0).clone()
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
        let clock = StepClock::new([WaitOutcome::Elapsed]);
        let stop = StopToken::new();

        assert!(h.trigger.poll(&clock, &stop).is_none());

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

    #[test]
    fn move_to_logs_friendly_line_with_title_list_and_placement() {
        // A successful move logs one line per action through the capturing sink
        // (the interactive-scrollback stand-in), naming the card title, the
        // configured list name, and the effective placement (top *and* bottom).
        // The lines carry no error signal.
        let h = DiagHarness::new(cfg(1, vec![], vec![], vec![]), "me");
        h.board.add_list("In Progress");
        h.board.add_list("Review");
        let card = Card {
            id: "card1".into(),
            short_link: "sl-card1".into(),
            title: "Fix the bug".into(),
            description: "B".into(),
            checklists: Vec::new(),
            members: Vec::new(),
            labels: Vec::new(),
            created_at: Some(UNIX_EPOCH),
        };

        assert!(h.trigger.apply_actions(
            &[
                move_to_at("In Progress", ListPosition::Top),
                move_to_at("Review", ListPosition::Bottom),
            ],
            &card,
            &RunFacts::none(),
        ));

        let outs = stdout_lines(&h);
        assert_eq!(outs.len(), 2);
        assert!(outs[0].starts_with(ACTION_TAG));
        assert!(outs[0].contains("Fix the bug"));
        assert!(outs[0].contains("In Progress"));
        assert!(outs[0].contains("top"));
        assert!(outs[1].starts_with(ACTION_TAG));
        assert!(outs[1].contains("Fix the bug"));
        assert!(outs[1].contains("Review"));
        assert!(outs[1].contains("bottom"));
        // A success is informational: no `service_error` is raised.
        assert!(h.events().is_empty());
    }

    #[test]
    fn mark_complete_logs_friendly_line() {
        let h = DiagHarness::new(cfg(1, vec![], vec![], vec![]), "me");
        let card = Card {
            id: "card1".into(),
            short_link: "sl-card1".into(),
            title: "Ship it".into(),
            description: "B".into(),
            checklists: Vec::new(),
            members: Vec::new(),
            labels: Vec::new(),
            created_at: Some(UNIX_EPOCH),
        };

        assert!(h.trigger.apply_actions(
            &[LifecycleAction::MarkComplete],
            &card,
            &RunFacts::none()
        ));

        let outs = stdout_lines(&h);
        assert_eq!(outs.len(), 1);
        assert!(outs[0].starts_with(ACTION_TAG));
        assert!(outs[0].contains("Ship it"));
        assert!(outs[0].contains("complete"));
        assert!(h.events().is_empty());
    }

    #[test]
    fn archive_logs_friendly_line() {
        let h = DiagHarness::new(cfg(1, vec![], vec![], vec![]), "me");
        let card = Card {
            id: "card1".into(),
            short_link: "sl-card1".into(),
            title: "Old card".into(),
            description: "B".into(),
            checklists: Vec::new(),
            members: Vec::new(),
            labels: Vec::new(),
            created_at: Some(UNIX_EPOCH),
        };

        assert!(h
            .trigger
            .apply_actions(&[LifecycleAction::Archive], &card, &RunFacts::none()));

        let outs = stdout_lines(&h);
        assert_eq!(outs.len(), 1);
        assert!(outs[0].starts_with(ACTION_TAG));
        assert!(outs[0].contains("Old card"));
        assert!(outs[0].contains("archiv"));
        assert!(h.events().is_empty());
    }

    #[test]
    fn add_label_logs_friendly_line() {
        // A successful add_label narrates one tagged line naming the label and the
        // card title, on Stdout, with no error signal.
        let h = DiagHarness::new(cfg(1, vec![], vec![], vec![]), "me");
        let card = Card {
            id: "card1".into(),
            short_link: "sl-card1".into(),
            title: "Fix the bug".into(),
            description: "B".into(),
            checklists: Vec::new(),
            members: Vec::new(),
            labels: Vec::new(),
            created_at: Some(UNIX_EPOCH),
        };

        assert!(h
            .trigger
            .apply_actions(&[add_label("Problem")], &card, &RunFacts::none()));

        let outs = stdout_lines(&h);
        assert_eq!(outs.len(), 1);
        assert!(outs[0].starts_with(ACTION_TAG));
        assert!(outs[0].contains("Problem"));
        assert!(outs[0].contains("Fix the bug"));
        assert!(h.events().is_empty());
    }

    #[test]
    fn remove_label_logs_friendly_line() {
        // A successful remove_label narrates one tagged line naming the label and
        // the card title, on Stdout, with no error signal — the mirror of
        // `add_label_logs_friendly_line`.
        let h = DiagHarness::new(cfg(1, vec![], vec![], vec![]), "me");
        let card = Card {
            id: "card1".into(),
            short_link: "sl-card1".into(),
            title: "Fix the bug".into(),
            description: "B".into(),
            checklists: Vec::new(),
            members: Vec::new(),
            labels: Vec::new(),
            created_at: Some(UNIX_EPOCH),
        };

        assert!(h
            .trigger
            .apply_actions(&[remove_label("Problem")], &card, &RunFacts::none()));

        let outs = stdout_lines(&h);
        assert_eq!(outs.len(), 1);
        assert!(outs[0].starts_with(ACTION_TAG));
        assert!(outs[0].contains("removing label"));
        assert!(outs[0].contains("Problem"));
        assert!(outs[0].contains("Fix the bug"));
        assert!(h.events().is_empty());
    }

    #[test]
    fn add_member_logs_friendly_line() {
        // A successful add_member narrates one tagged line naming the member and the
        // card title, on Stdout, with no error signal.
        let h = DiagHarness::new(cfg(1, vec![], vec![], vec![]), "me");
        let card = Card {
            id: "card1".into(),
            short_link: "sl-card1".into(),
            title: "Fix the bug".into(),
            description: "B".into(),
            checklists: Vec::new(),
            members: Vec::new(),
            labels: Vec::new(),
            created_at: Some(UNIX_EPOCH),
        };

        assert!(h
            .trigger
            .apply_actions(&[add_member_named("marisa")], &card, &RunFacts::none()));

        let outs = stdout_lines(&h);
        assert_eq!(outs.len(), 1);
        assert!(outs[0].starts_with(ACTION_TAG));
        assert!(outs[0].contains("marisa"));
        assert!(outs[0].contains("Fix the bug"));
        assert!(h.events().is_empty());
    }

    #[test]
    fn add_member_self_logs_the_configured_operand() {
        // The line names the operand as configured — `self` — never the board id it
        // resolves to, nor the username behind it.
        let h = DiagHarness::new(cfg(1, vec![], vec![], vec![]), "me");
        let card = Card {
            id: "card1".into(),
            short_link: "sl-card1".into(),
            title: "Fix the bug".into(),
            description: "B".into(),
            checklists: Vec::new(),
            members: Vec::new(),
            labels: Vec::new(),
            created_at: Some(UNIX_EPOCH),
        };

        assert!(h.trigger.apply_actions(
            &[LifecycleAction::AddMember(MemberRef::SelfMember)],
            &card,
            &RunFacts::none()
        ));

        let outs = stdout_lines(&h);
        assert_eq!(
            outs,
            vec![format!(
                "{ACTION_TAG} adding member \"self\" to card \"Fix the bug\""
            )]
        );
        assert!(!outs[0].contains("BID"), "board id leaked: {}", outs[0]);
        assert!(h.events().is_empty());
    }

    #[test]
    fn remove_member_logs_friendly_line() {
        // A successful remove_member narrates one tagged line naming the member and
        // the card title, on Stdout with no error signal, and the board records the
        // detach against the configured operand — proving both the dispatch arm and
        // the log line.
        let h = DiagHarness::new(cfg(1, vec![], vec![], vec![]), "me");
        let card = Card {
            id: "card1".into(),
            short_link: "sl-card1".into(),
            title: "Fix the bug".into(),
            description: "B".into(),
            checklists: Vec::new(),
            members: Vec::new(),
            labels: Vec::new(),
            created_at: Some(UNIX_EPOCH),
        };

        assert!(h.trigger.apply_actions(
            &[remove_member_named("marisa")],
            &card,
            &RunFacts::none()
        ));

        let outs = stdout_lines(&h);
        assert_eq!(outs.len(), 1);
        assert!(outs[0].starts_with(ACTION_TAG));
        assert!(outs[0].contains("removing"));
        assert!(outs[0].contains("marisa"));
        assert!(outs[0].contains("Fix the bug"));
        assert!(h.events().is_empty());
        assert!(h.board.actions().iter().any(|a| matches!(
            a,
            Action::RemoveMember { card, member }
                if card == "card1" && *member == MemberRef::Username("marisa".into())
        )));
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
        };

        assert!(!h.trigger.apply_actions(
            &[add_member_named("marisa"), move_to("In Progress")],
            &card,
            &RunFacts::none()
        ));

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
        };

        assert!(!h
            .trigger
            .apply_actions(&[move_to("In Progress")], &card, &RunFacts::none()));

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
        let clock = StepClock::new([WaitOutcome::Elapsed]);
        let stop = StopToken::new();

        h.trigger.poll(&clock, &stop).expect("claimed");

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
            },
            claim_id: "myclaim".into(),
            comments: vec![],
            delivered_upto: UNIX_EPOCH,
            self_author: SELF_ID.into(),
        };

        h.trigger.run_unit(&runner, &StopToken::new(), &unit);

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
        let clock = StepClock::new([WaitOutcome::Elapsed, WaitOutcome::Elapsed]);
        let stop = StopToken::new();

        let unit = h.trigger.poll(&clock, &stop).expect("claimed card1");
        assert_eq!(unit.card.id, "card1");

        // A board call panics mid-wind-down, after the claim.
        h.board.panic_on("delete comment");
        // `run_unit` catches the panic; it must not propagate out here.
        h.trigger.run_unit(&runner, &stop, &unit);

        let next = h.trigger.poll(&clock, &stop).expect("claimed card2");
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
        let clock = StepClock::new([WaitOutcome::Elapsed, WaitOutcome::Elapsed]);
        let stop = StopToken::new();

        let unit = h.trigger.poll(&clock, &stop).expect("claimed card1");
        h.trigger.run_unit(&runner, &stop, &unit);

        let next = h.trigger.poll(&clock, &stop).expect("claimed card2");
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
        let clock = StepClock::new([WaitOutcome::Elapsed, WaitOutcome::Elapsed]);
        let stop = StopToken::new();

        let unit = h.trigger.poll(&clock, &stop).expect("claimed card1");
        h.board.fail("delete comment");
        h.trigger.run_unit(&runner, &stop, &unit);
        h.board.clear_failure();

        let next = h.trigger.poll(&clock, &stop).expect("claimed card2");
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
    fn a_recovered_unit_panic_runs_under_a_recovery_scope() {
        // The trigger/TUI seam: a unit panic that `run_unit` swallows must run
        // inside a panic `RecoveryScope`, so the interactive front-end's
        // process-global terminal-restoring panic hook stands down (consulting
        // `recover::recovering()`) instead of tearing the live dashboard down
        // mid-poll. Observed on-thread at panic time (race-free, no global hook):
        // the marker is thread-local and stable from scope entry through the
        // panic, so reading it in the panicking body is what the hook would read.
        let h = DiagHarness::new(cfg(1, vec![move_to("In Progress")], vec![], vec![]), "me");
        seed_source_card(&h.board, "card1");
        h.board.set_clock(1000);
        let recovering_at_run = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let runner = PanicRunner {
            recovering_at_run: recovering_at_run.clone(),
        };
        let clock = StepClock::new([WaitOutcome::Elapsed]);
        let stop = StopToken::new();

        let unit = h.trigger.poll(&clock, &stop).expect("claimed card1");
        // The panic during the run is caught; it must not propagate out here.
        h.trigger.run_unit(&runner, &stop, &unit);

        assert!(
            recovering_at_run.load(std::sync::atomic::Ordering::SeqCst),
            "the unit body must run inside a RecoveryScope so the panic hook stands down"
        );
        // And the swallowed panic still surfaces as a service_error.
        let events = h.events();
        assert_eq!(events.len(), 1);
        assert!(events[0].starts_with("service_error:svc:afkd:"));
        assert!(events[0].contains("panicked"));
    }

    #[test]
    fn scratch_prep_failure_routes_through_sink_and_report() {
        // A scratch-prep failure surfaces the same way: one captured line + one
        // service_error. Force the failure by planting a FILE where the per-attempt
        // scratch directory must be created, so `create_dir_all` faults.
        let mut h = DiagHarness::new(cfg(1, vec![], vec![], vec![]), "me");
        // Poison the scratch root: point it under an existing regular file so
        // `create_dir_all` faults (ENOTDIR), independent of the §5 run name.
        let file = h._tmp.path().join("not-a-dir");
        std::fs::write(&file, b"x").unwrap();
        h.trigger.scratch_root = file.join("scratch");
        let runner = ScriptRunner::new([Signal::Proceed]);
        let card = Card {
            id: "card1".into(),
            short_link: "sl-card1".into(),
            title: "T".into(),
            description: "B".into(),
            checklists: Vec::new(),
            members: Vec::new(),
            labels: Vec::new(),
            created_at: Some(UNIX_EPOCH),
        };

        h.trigger
            .run_one_attempt(&runner, &StopToken::new(), &card, &[], SELF_ID, 1);

        assert!(h
            .captured()
            .iter()
            .any(|(s, l)| *s == LogStream::Stderr && l.contains("could not prepare scratch")));
        assert!(h.events().iter().any(
            |e| e.starts_with("service_error:svc:") && e.contains("could not prepare scratch")
        ));
    }

    #[test]
    fn drive_loops_through_a_board_error_then_stops_on_interrupt() {
        let h = Harness::new(cfg(1, vec![], vec![], vec![]), "me");
        seed_source_card(&h.board, "card1");
        h.board.fail("resolve list");
        let runner = ScriptRunner::new([]);
        // poll (Elapsed, swallowed error), then a stop ends the loop.
        let clock = StepClock::new([WaitOutcome::Elapsed, WaitOutcome::Interrupted]);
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
        /// win into a loss (only earlier live claims can).
        #[test]
        fn prop_later_claims_never_unseat_us(laters in proptest::collection::vec(1u64..3600, 0..6)) {
            let base = 10_000u64;
            let mut comments = vec![comment("mine", &claim_text("me"), base)];
            for (i, dt) in laters.iter().enumerate() {
                comments.push(comment(&format!("r{i}"), &claim_text("rival"), base + dt));
            }
            prop_assert!(won_claim(&comments, "mine", CLAIM_LIFETIME));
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
        let clock = StepClock::new([
            WaitOutcome::Elapsed,
            WaitOutcome::Elapsed,
            WaitOutcome::Interrupted,
        ]);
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

    #[test]
    fn a_forced_fire_polls_immediately() {
        // An operator `[t]` forces an immediate poll — a `Fired` beat claims and
        // runs an eligible card just as an `Elapsed` beat would. A pre-`fire()` turns the
        // first `Interrupted` tick into a forced poll; the settle wait (raw `stop`) then
        // elapses, the card runs, and the next `Interrupted` drains the loop.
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
        // forced poll (Interrupted+pending fire) -> settle (Elapsed) -> run; next poll Interrupt.
        let clock = StepClock::new([
            WaitOutcome::Interrupted,
            WaitOutcome::Elapsed,
            WaitOutcome::Interrupted,
        ]);
        let stop = StopToken::new();

        h.trigger.fire(); // operator pressed `t`
        h.trigger.drive(&runner, &clock, &stop);

        assert_eq!(
            runner.seen().len(),
            1,
            "a forced fire polls and runs one eligible card"
        );
    }

    #[test]
    fn drive_runs_two_cards_strictly_one_after_another() {
        // The serialization lock: with the fan-out gone, two claimable cards over
        // two poll ticks are run STRICTLY sequentially — the first card's full
        // lifecycle (its on_done move to Review) lands before the second is even
        // claimed (its on_claim move to In Progress). No `scope.spawn`, so the two
        // units provably never overlap. Observed via the run order the runner
        // records AND the board action log's ordering.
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
        seed_second_source_card(&h.board, "card2");
        h.board.set_clock(1000);
        let runner = ScriptRunner::new([Signal::Proceed, Signal::Proceed]);
        // Two full poll+claim cycles (each consumes a poll-interval tick then a
        // settle tick), then a stop.
        let clock = StepClock::new([
            WaitOutcome::Elapsed,
            WaitOutcome::Elapsed,
            WaitOutcome::Elapsed,
            WaitOutcome::Elapsed,
            WaitOutcome::Interrupted,
        ]);
        let stop = StopToken::new();

        h.trigger.drive(&runner, &clock, &stop);

        // Both units ran, in claim order: card1's run_once precedes card2's.
        let ran: Vec<String> = runner
            .seen()
            .iter()
            .map(|c| c.extra_env.get(ENV_CARD_ID).cloned().unwrap_or_default())
            .collect();
        assert_eq!(ran, vec!["card1".to_string(), "card2".to_string()]);

        // card1 completed (its on_done Review move) before card2 was claimed (its
        // on_claim In Progress move) — the units never overlapped.
        let acts = h.board.actions();
        let card1_done = acts
            .iter()
            .position(|a| matches!(a, Action::Move { card, list, .. } if card == "card1" && list == "Review"))
            .expect("card1 reached on_done");
        let card2_started = acts
            .iter()
            .position(|a| matches!(a, Action::Move { card, list, .. } if card == "card2" && list == "In Progress"))
            .expect("card2 reached on_claim");
        assert!(
            card1_done < card2_started,
            "card1 must finish before card2 begins: {acts:?}"
        );
    }
}

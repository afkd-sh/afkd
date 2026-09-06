//! Validate a [`Trigger`]'s generic settings into a typed [`BoardConfig`], and
//! the provider-internal lifecycle types (ADR-0006 §3/§4).
//!
//! Pure: no I/O, no network. The trigger factory calls [`board_config`] once at
//! construction, so a bad board setting becomes a configuration error (with a
//! source line) before any poll. [`LifecycleAction`], [`ListPosition`], and
//! board-id derivation live here — they are Trello/task-tracker vocabulary the
//! core no longer owns (superseding ADR-0004 §4).
//!
//! [`Trigger`]: afkd_config::Trigger

use std::time::Duration;

use afkd_config::{DurationSpec, SettingsEntry, SettingsError, SettingsTree, SettingsValue};
use afkd_engine::run_ref::{self, RunRefFault};

use crate::client::TRELLO_BASE;

/// Where a moved card lands in its destination list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ListPosition {
    /// Land at the top of the list (the default).
    #[default]
    Top,
    /// Land at the bottom of the list.
    Bottom,
}

/// Who an `add_member` action, or a `require_member` intake gate, names.
///
/// Follows ADR-0052 §3's `LifecycleTarget` precedent: the reserved operand `self`
/// selects the member the trigger's credentials authenticate as, whether written
/// bare (`add_member self`) or quoted (`add_member "self"`) — by the time this
/// parser sees the operand it is a [`SettingsValue::Scalar`] and the quoting is
/// gone. The consequence is that a board member whose username is literally
/// `self` cannot be named.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemberRef {
    /// The member the trigger's credentials authenticate as.
    SelfMember,
    /// A board member named by their Trello **username**.
    Username(String),
}

/// Whose comment drives a `discuss_with` grooming card: any non-afkd author, or a
/// named allow-list of board members.
///
/// The reserved sole operand `anyone` selects any author but afkd's own — written
/// bare (`discuss_with anyone`); by the time this parser sees the operand it is a
/// [`SettingsValue::Scalar`]. A `discuss_with alice bob` names members the same
/// [`MemberRef`] way `require_member` does (so `self` is a reserved operand there
/// too, always excluded from the allow-list at gate time). A member whose username
/// is literally `anyone` is therefore untargetable, the same tradeoff `self`
/// carries — a mixed `discuss_with anyone alice` reads as two usernames, and the
/// literal `anyone` will fail to resolve at poll time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscussWith {
    /// Any comment not authored by afkd itself drives the card.
    Anyone,
    /// Only comments by these named board members drive the card.
    Members(Vec<MemberRef>),
}

/// A lifecycle action performed on a task's card at a moment in its life.
///
/// The settings parser flattens an `on_*` block into a flat, ordered list of
/// these leaf actions, so (unlike the old core type) there is no nesting variant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LifecycleAction {
    /// Mark the card complete.
    MarkComplete,
    /// Archive the card.
    Archive,
    /// Move the card into a named list, landing at a [`ListPosition`].
    MoveTo {
        /// Destination list name.
        list: String,
        /// Where in the list the card lands.
        position: ListPosition,
    },
    /// Add a named label to the card (resolving the name on the board, creating
    /// it if absent). Names the label by its Trello **name**, not its id.
    AddLabel {
        /// The label's name on the board.
        name: String,
    },
    /// Add a member to the card. Additive and idempotent: a card holds many
    /// members, so two of these leave two members on it, and re-adding a member
    /// already on the card is a no-op.
    AddMember(MemberRef),
    /// Remove a member from the card. The mirror of [`AddMember`], and idempotent
    /// the same way: detaching a member who is not on the card is a no-op.
    RemoveMember(MemberRef),
    /// Remove a named label from the card (resolving the name on the board). The
    /// mirror of [`AddLabel`]: names the label by its Trello **name**, not its id,
    /// and is idempotent — detaching a label the card does not carry is a no-op,
    /// and it never creates a label.
    RemoveLabel {
        /// The label's name on the board.
        name: String,
    },
    /// Post a literal comment on the card.
    Comment(String),
}

/// A validated Trello trigger configuration, parsed from the generic settings
/// tree the grammar built for the `trigger trello { … }` block.
///
/// `Debug` is **hand-written** (not derived) so the credential fields never reach
/// a log/diagnostic: a derived `Debug` would render `api_key`/`token` verbatim,
/// and this struct is exactly the kind of thing that ends up in a `{:?}` someday.
#[derive(Clone, PartialEq, Eq, Default)]
pub struct BoardConfig {
    /// The board's web address.
    pub board_address: String,
    /// Board identity derived from the address (segment after the board marker).
    pub board_id: String,
    /// API base the client is pointed at; defaults to the public Trello REST base
    /// (`TRELLO_BASE`). A testability seam, not a user-facing knob — a
    /// Trello board only ever lives at the public API.
    pub base_url: String,
    /// API key used to reach the board (empty when not given).
    pub api_key: String,
    /// Token used to reach the board (empty when not given).
    pub token: String,
    /// Named list new tasks are drawn from (empty when not given).
    pub pick_from: String,
    /// The intake gate: when set, only cards this member is already on are
    /// claimed, and the trigger takes the *first eligible* card rather than the
    /// head of `pick_from`. Unset (the default) claims the head card and resolves
    /// nothing.
    pub require_member: Option<MemberRef>,
    /// The label intake gate: the label mirror of [`require_member`](Self::require_member).
    /// When set, only cards carrying a label whose **name** exactly equals this are
    /// eligible to claim; unset (the default) applies no label filter. Composes with
    /// `require_member` (both must hold) and `discuss_with`.
    pub require_label: Option<String>,
    /// The negative label intake gate: the deny mirror of [`require_label`](Self::require_label).
    /// When non-empty, a card carrying a label whose **name** exactly equals *any* of
    /// these is never claimed; an empty vec (the default) applies no exclusion. Accepts
    /// one or many labels. Composes with the other gates, and **deny wins**: a card
    /// carrying both a required and an excluded label is skipped.
    pub without_label: Vec<String>,
    /// The comment-driven grooming gate: when set, a card is claimed only if its
    /// tail — the comments after afkd's own last comment — carries a comment from an
    /// allowed author. Unset (the default) leaves the claim path byte-for-byte as it
    /// was; [`Anyone`](DiscussWith::Anyone) is an explicit value, not the same as
    /// omitting the key.
    pub discuss_with: Option<DiscussWith>,
    /// The age intake gate: a card younger than this is not eligible to claim, so a
    /// card still being written is left alone until the human has finished typing it.
    /// Measured from the card's **creation**, never reset by activity.
    /// [`Duration::ZERO`] (the default) filters nothing.
    pub min_age: Duration,
    /// How many attempts are made per task; defaults to one.
    pub max_attempts: u32,
    /// How often the board is polled; defaults to ten seconds. A `2m..3m` range is
    /// re-sampled each poll so multiple instances stop polling in lockstep.
    pub poll_interval: DurationSpec,
    /// How often a claimed card is re-read **while its run is in flight**, so a comment
    /// posted after the brief was written reaches the agent already working rather than
    /// only the card's next fire. `None` — the unset key — runs no mid-run watch. A
    /// range jitters, like `poll_interval`.
    pub follow_comments: Option<DurationSpec>,
    /// Actions performed (in order) when work on a card begins.
    pub on_claim: Vec<LifecycleAction>,
    /// Actions performed when a card's work finishes successfully.
    pub on_done: Vec<LifecycleAction>,
    /// Actions performed when a card's work fails.
    pub on_fail: Vec<LifecycleAction>,
    /// Optional extras performed when a run **parks** a card awaiting a human reply
    /// (the clarification gate). The trigger manages the `Awaiting Reply` badge — the
    /// state the parked scan re-finds the card by — itself, so the gate holds with no
    /// block at all; this is only for a board that wants parked cards gathered
    /// somewhere, or announced.
    pub on_park: Vec<LifecycleAction>,
}

/// Redact the credential fields so a `{:?}` of a [`BoardConfig`] can never spill
/// `api_key`/`token` into a log line; presence is shown as `<set>`/`<unset>` so
/// the config stays debuggable without exposing the secret.
impl std::fmt::Debug for BoardConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let redact = |s: &str| if s.is_empty() { "<unset>" } else { "<set>" };
        f.debug_struct("BoardConfig")
            .field("board_address", &self.board_address)
            .field("board_id", &self.board_id)
            .field("base_url", &self.base_url)
            .field("api_key", &redact(&self.api_key))
            .field("token", &redact(&self.token))
            .field("pick_from", &self.pick_from)
            .field("require_member", &self.require_member)
            .field("require_label", &self.require_label)
            .field("without_label", &self.without_label)
            .field("discuss_with", &self.discuss_with)
            .field("min_age", &self.min_age)
            .field("max_attempts", &self.max_attempts)
            .field("poll_interval", &self.poll_interval)
            .field("follow_comments", &self.follow_comments)
            .field("on_claim", &self.on_claim)
            .field("on_done", &self.on_done)
            .field("on_fail", &self.on_fail)
            .field("on_park", &self.on_park)
            .finish()
    }
}

/// The settings keys a `trello` trigger recognizes; any other is rejected with a
/// "did you mean …?" hint (the ADR-0004 §3 strictness, relocated here).
const ALLOWED_KEYS: &[&str] = &[
    "board",
    "base_url",
    "api_key",
    "token",
    "pick_from",
    "require_member",
    "require_label",
    "without_label",
    "discuss_with",
    "min_age",
    "follow_comments",
    "max_attempts",
    "poll_interval",
    "on_claim",
    "on_done",
    "on_fail",
    "on_park",
];

/// The subset of [`ALLOWED_KEYS`] a `trigger trello { … }` block may write **more than
/// once**: the two filter lists it reads as sequences. Every other key is single-valued
/// — one board, one credential, one poll interval, one `on_done` — so a repeat is a
/// fault rather than a silently-dropped second line.
const REPEATABLE_KEYS: &[&str] = &["without_label", "discuss_with"];

/// The subset of [`ALLOWED_KEYS`] this provider reads as a **duration** (ADR-0028
/// amendment): the reload compares those by value rather than by spelling, so
/// `poll_interval "60s"` and `poll_interval "1m"` are the same trigger. Every other key
/// stays an opaque scalar whose spelling *is* its identity — a `pick_from` list named `1m`
/// is not the list named `60s`.
pub const DURATION_KEYS: &[&str] = &["poll_interval", "min_age", "follow_comments"];

/// The lifecycle actions a `on_*` block recognizes.
const LIFECYCLE_KEYS: &[&str] = &[
    "mark_complete",
    "archive",
    "move_to",
    "add_label",
    "remove_label",
    "add_member",
    "remove_member",
    "comment",
];

/// Every lifecycle key may be written **more than once**: an `on_*` body is a
/// *sequence* of actions, one per entry, so two `add_label` lines add two labels and
/// two `comment` lines post two comments (the folded one-line form is rejected by
/// `label_name`). A const alias of [`LIFECYCLE_KEYS`], so the fact stays true when a
/// new action joins the vocabulary.
const LIFECYCLE_REPEATABLE_KEYS: &[&str] = LIFECYCLE_KEYS;

/// This provider's full settings vocabulary — the sorted union of the trigger's
/// [`ALLOWED_KEYS`] and the `on_*` block's [`LIFECYCLE_KEYS`]. The one queryable
/// surface tooling needs to prove the grammar highlights every Trello key (the VS
/// Code grammar drift guard); a view of the private tables, not a second copy.
pub fn settings_keys() -> Vec<&'static str> {
    let mut keys: Vec<&'static str> = ALLOWED_KEYS.iter().chain(LIFECYCLE_KEYS).copied().collect();
    keys.sort_unstable();
    keys.dedup();
    keys
}

/// Validate `settings` into a [`BoardConfig`], or report the first bad setting.
pub fn board_config(settings: &SettingsTree) -> Result<BoardConfig, SettingsError> {
    settings.reject_unknown(ALLOWED_KEYS, REPEATABLE_KEYS)?;
    let board_address = settings.opt_scalar("board").unwrap_or_default().to_string();
    let board_id = derive_board_id(&board_address);
    let cfg = BoardConfig {
        board_address,
        board_id,
        base_url: settings
            .opt_scalar("base_url")
            .map_or_else(|| TRELLO_BASE.to_string(), str::to_string),
        api_key: settings
            .opt_scalar("api_key")
            .unwrap_or_default()
            .to_string(),
        token: settings.opt_scalar("token").unwrap_or_default().to_string(),
        pick_from: settings
            .opt_scalar("pick_from")
            .unwrap_or_default()
            .to_string(),
        require_member: parse_require_member(settings)?,
        require_label: parse_require_label(settings)?,
        without_label: parse_without_label(settings)?,
        discuss_with: parse_discuss_with(settings)?,
        min_age: parse_min_age(settings)?,
        max_attempts: settings.opt_u32("max_attempts", 1)?,
        poll_interval: settings.opt_duration_spec(
            "poll_interval",
            DurationSpec::Fixed(Duration::from_secs(10)),
        )?,
        // Unset ⇒ no mid-run watch, so a trigger costs exactly what it did before the
        // seam existed.
        follow_comments: settings
            .has("follow_comments")
            .then(|| settings.opt_duration_spec("follow_comments", DurationSpec::default()))
            .transpose()?,
        // `on_claim` runs before any fire, so a `@{run:…}` reference is illegal there
        // (no run facts yet); the terminal moments receive the attempt's real facts.
        on_claim: parse_actions(settings.block("on_claim"), false)?,
        on_done: parse_actions(settings.block("on_done"), true)?,
        on_fail: parse_actions(settings.block("on_fail"), true)?,
        // A park has a run behind it — the ask that wrote the marker — so `@{run:…}`
        // is legal here too (ADR-0064).
        on_park: parse_actions(settings.block("on_park"), true)?,
    };
    // The board address and credentials are required in the config (`api_key`/`token`
    // flow config → child env with no process-env fallback — an omitted cred injects
    // `""`, so an empty-block `trigger trello { }` is a useless trigger, the hole this
    // closes). Checked LAST, so any earlier fault (unknown key, bad `max_*`/duration)
    // preempts them; `board`/`api_key`/`token` are reported in that order.
    settings.require_present("board")?;
    settings.require_present("api_key")?;
    settings.require_present("token")?;
    Ok(cfg)
}

/// Derive a board identity from a board address: the segment following the `/b/`
/// marker, falling back to the raw address.
///
/// URL structure is knowledge about what a board address *means*, so it lives in
/// the Trello provider (superseding ADR-0004 §4, which kept it in the core).
pub fn derive_board_id(address: &str) -> String {
    if let Some(rest) = address.split("/b/").nth(1) {
        let seg = rest.split('/').next().unwrap_or("");
        if !seg.is_empty() {
            return seg.to_string();
        }
    }
    address.to_string()
}

/// Parse a lifecycle `on_*` block into a flat, ordered list of leaf actions.
///
/// Each entry is a lifecycle action: a bare `mark_complete`/`archive` flag, or a
/// `move_to` whose own scalar value names the destination list and whose nested
/// block (if any) gives the position (ADR-0007 §2.3 — value and block are read as
/// separate parts, no `to` fold). An absent block is an empty list.
/// `run_refs_allowed` is whether this moment receives the run's facts (`true` for
/// `on_done`/`on_fail`, `false` for the pre-run `on_claim`); it gates a `@{run:…}`
/// reference in a `comment` (ADR-0064).
fn parse_actions(
    block: Option<&SettingsTree>,
    run_refs_allowed: bool,
) -> Result<Vec<LifecycleAction>, SettingsError> {
    let Some(tree) = block else {
        return Ok(Vec::new());
    };
    tree.reject_unknown(LIFECYCLE_KEYS, LIFECYCLE_REPEATABLE_KEYS)?;
    let mut actions = Vec::with_capacity(tree.entries().len());
    for entry in tree.entries() {
        let action = match entry.key.as_str() {
            "mark_complete" => LifecycleAction::MarkComplete,
            "archive" => LifecycleAction::Archive,
            "move_to" => parse_move_to(entry)?,
            "add_label" => parse_add_label(entry)?,
            "remove_label" => parse_remove_label(entry)?,
            "add_member" => parse_add_member(entry)?,
            "remove_member" => parse_remove_member(entry)?,
            "comment" => parse_comment(entry, run_refs_allowed)?,
            other => {
                // reject_unknown already guards this, so it is unreachable in
                // practice; fault defensively rather than silently dropping it.
                return Err(SettingsError {
                    key: other.to_string(),
                    line: entry.line,
                    problem: format!("unknown lifecycle action `{other}`"),
                });
            }
        };
        actions.push(action);
    }
    Ok(actions)
}

/// Parse a `move_to` entry into a [`LifecycleAction::MoveTo`].
///
/// Under ADR-0007 §2.3 the entry's own scalar value names the destination list and
/// its nested block (if any) carries the position: `move_to "Done"` (value only)
/// and `move_to "Done" { at bottom }` (value beside a block) are both accepted —
/// no `to` key is folded into the block. The position defaults to the top of the
/// list; a missing destination is a fault.
fn parse_move_to(entry: &SettingsEntry) -> Result<LifecycleAction, SettingsError> {
    let list = match &entry.value {
        Some(SettingsValue::Scalar(list)) => list.clone(),
        _ => {
            return Err(SettingsError {
                key: "move_to".to_string(),
                line: entry.line,
                problem: "`move_to` expects a destination list".to_string(),
            });
        }
    };
    let position = match entry.block.as_ref().and_then(|b| b.opt_scalar("at")) {
        Some("bottom") => ListPosition::Bottom,
        _ => ListPosition::Top,
    };
    Ok(LifecycleAction::MoveTo { list, position })
}

/// Parse an `add_label` entry into a [`LifecycleAction::AddLabel`].
///
/// The entry's own scalar value names the label (by name, not id): `add_label
/// "Problem"`. A non-scalar/missing value is a fault, mirroring `parse_move_to`'s
/// missing-destination check.
fn parse_add_label(entry: &SettingsEntry) -> Result<LifecycleAction, SettingsError> {
    match &entry.value {
        Some(SettingsValue::Scalar(name)) => Ok(LifecycleAction::AddLabel { name: name.clone() }),
        _ => Err(SettingsError {
            key: "add_label".to_string(),
            line: entry.line,
            problem: "`add_label` expects a label name".to_string(),
        }),
    }
}

/// Parse a `comment` entry into a [`LifecycleAction::Comment`].
///
/// The entry's own scalar value is the comment text: `comment "handled by afkd"`. A
/// non-scalar/missing value is a fault, mirroring `parse_add_label`. An empty string
/// is accepted (the API rejects an empty body — not our business). The text is checked
/// for `@{run:…}` legality (ADR-0064) given `run_refs_allowed`: a run reference in a
/// claim-time comment, or an unknown run key, is a hard `path:line` fault here, never
/// a silent empty string. Substitution happens later, in `do_action` against the facts.
fn parse_comment(
    entry: &SettingsEntry,
    run_refs_allowed: bool,
) -> Result<LifecycleAction, SettingsError> {
    let text = match &entry.value {
        Some(SettingsValue::Scalar(text)) => text.clone(),
        _ => {
            return Err(SettingsError {
                key: "comment".to_string(),
                line: entry.line,
                problem: "`comment` expects a comment".to_string(),
            });
        }
    };
    if let Err(fault) = run_ref::check(&text, run_refs_allowed) {
        return Err(SettingsError {
            key: "comment".to_string(),
            line: entry.line,
            problem: run_ref_problem(fault),
        });
    }
    Ok(LifecycleAction::Comment(text))
}

/// Word a [`RunRefFault`] into a `comment` fault's `problem` (ADR-0064). The `path`
/// half of `path:line` is stamped by the existing `SettingsError → ConfigError`
/// conversion, exactly as `comment`'s other faults are located.
fn run_ref_problem(fault: RunRefFault) -> String {
    match fault {
        RunRefFault::ReservedContext { key } => {
            format!("`@{{run:{key}}}` references the run's facts, but no run happens at claim time")
        }
        RunRefFault::UnknownKey { key } => {
            format!(
                "unknown run fact `{key}` (valid: {})",
                run_ref::KEYS.join(", ")
            )
        }
    }
}

/// Parse a `remove_label` entry into a [`LifecycleAction::RemoveLabel`].
///
/// The mirror of [`parse_add_label`]: the entry's own scalar value names the label
/// (by name, not id): `remove_label "Problem"`. A non-scalar/missing value is a
/// fault.
fn parse_remove_label(entry: &SettingsEntry) -> Result<LifecycleAction, SettingsError> {
    match &entry.value {
        Some(SettingsValue::Scalar(name)) => {
            Ok(LifecycleAction::RemoveLabel { name: name.clone() })
        }
        _ => Err(SettingsError {
            key: "remove_label".to_string(),
            line: entry.line,
            problem: "`remove_label` expects a label name".to_string(),
        }),
    }
}

/// Parse an `add_member` entry into a [`LifecycleAction::AddMember`].
///
/// The entry's own scalar value names the member. A non-scalar/missing value is a
/// fault, mirroring `parse_add_label`.
fn parse_add_member(entry: &SettingsEntry) -> Result<LifecycleAction, SettingsError> {
    match &entry.value {
        Some(SettingsValue::Scalar(who)) => Ok(LifecycleAction::AddMember(member_ref(who))),
        _ => Err(SettingsError {
            key: "add_member".to_string(),
            line: entry.line,
            problem: "`add_member` expects a member name".to_string(),
        }),
    }
}

/// Parse a `remove_member` entry into a [`LifecycleAction::RemoveMember`].
///
/// The mirror of [`parse_add_member`]: the entry's own scalar value names the
/// member (`self` or a username), and a non-scalar/missing value is a fault.
fn parse_remove_member(entry: &SettingsEntry) -> Result<LifecycleAction, SettingsError> {
    match &entry.value {
        Some(SettingsValue::Scalar(who)) => Ok(LifecycleAction::RemoveMember(member_ref(who))),
        _ => Err(SettingsError {
            key: "remove_member".to_string(),
            line: entry.line,
            problem: "`remove_member` expects a member name".to_string(),
        }),
    }
}

/// Parse the optional `require_member` intake gate: the same `self`-or-username
/// rule as `add_member`, read off the trigger block itself rather than a lifecycle
/// entry. An absent key is `None` (today's head-card behaviour); a present but
/// valueless one (`require_member`, or `require_member { … }`) faults on the key
/// with its own source line, rather than reading as absent.
fn parse_require_member(settings: &SettingsTree) -> Result<Option<MemberRef>, SettingsError> {
    if !settings.has("require_member") {
        return Ok(None);
    }
    Ok(Some(member_ref(settings.scalar("require_member")?)))
}

/// Parse the optional `require_label` intake gate: the label mirror of
/// [`parse_require_member`]. An absent key is `None` (no label filter — today's
/// behaviour); a present but valueless one (`require_label`, or `require_label { … }`)
/// faults on its own key/line via [`SettingsTree::scalar`], rather than reading as
/// absent (which would silently claim any card — the opposite of the operator's ask).
/// The operand is a single label **name**, matched by name against the card's labels.
fn parse_require_label(settings: &SettingsTree) -> Result<Option<String>, SettingsError> {
    if !settings.has("require_label") {
        return Ok(None);
    }
    Ok(Some(settings.scalar("require_label")?.to_string()))
}

/// Parse the optional `without_label` negative intake gate: the deny mirror of
/// [`parse_require_label`], accepting one or many labels. An absent key is an empty
/// vec (no exclusion — today's behaviour). A present but valueless one
/// (`without_label`, or `without_label { … }`) excludes nothing and faults on its own
/// key/line, mirroring [`parse_discuss_with`], rather than reading as absent. The
/// operands are label **names**, each matched by name against the card's labels.
fn parse_without_label(settings: &SettingsTree) -> Result<Vec<String>, SettingsError> {
    if !settings.has("without_label") {
        return Ok(Vec::new());
    }
    // `list` normalizes a single operand (Scalar) and many (List) alike; a
    // valueless key yields an empty list, which is the fault below.
    let labels = settings.list("without_label");
    if labels.is_empty() {
        return Err(SettingsError {
            key: "without_label".to_string(),
            line: settings.line_of("without_label"),
            problem: "`without_label` expects one or more label names".to_string(),
        });
    }
    Ok(labels)
}

/// Parse the optional `discuss_with` grooming gate off the trigger block. An absent
/// key is `None` — today's claim path, untouched. The sole reserved operand
/// `anyone` yields [`DiscussWith::Anyone`]; any other operand list yields
/// [`DiscussWith::Members`], each name read the same `self`-or-username way
/// [`member_ref`] reads `require_member`. A present but valueless key (`discuss_with`,
/// or `discuss_with { … }`) names no author and faults on its own key/line,
/// mirroring [`parse_require_member`].
fn parse_discuss_with(settings: &SettingsTree) -> Result<Option<DiscussWith>, SettingsError> {
    if !settings.has("discuss_with") {
        return Ok(None);
    }
    // `list` normalizes a single operand (Scalar) and many (List) alike; a
    // valueless key yields an empty list, which is the fault below.
    let ops = settings.list("discuss_with");
    if ops.is_empty() {
        return Err(SettingsError {
            key: "discuss_with".to_string(),
            line: settings.line_of("discuss_with"),
            problem: "`discuss_with` expects `anyone` or a member list".to_string(),
        });
    }
    if ops == ["anyone"] {
        Ok(Some(DiscussWith::Anyone))
    } else {
        Ok(Some(DiscussWith::Members(
            ops.iter().map(|s| member_ref(s)).collect(),
        )))
    }
}

/// Parse the optional `min_age` age intake gate: how old a card must be before it
/// is eligible to claim. An absent key is [`Duration::ZERO`] (no filter — today's
/// behaviour); a present but valueless one (`min_age`, or `min_age { … }`) faults on
/// its own key/line via [`SettingsTree::duration`], rather than reading as absent —
/// a gate the operator asked for must never silently degrade into no gate, the same
/// doctrine [`parse_require_label`] follows.
///
/// A plain duration only: `duration` (not `opt_duration_spec`) is what rejects a
/// `2m..3m` range, which would mean "resample per read" — jitter, meaningless for a
/// threshold.
fn parse_min_age(settings: &SettingsTree) -> Result<Duration, SettingsError> {
    if !settings.has("min_age") {
        return Ok(Duration::ZERO);
    }
    settings.duration("min_age")
}

/// The one `self`-or-username rule both `add_member` and `require_member` read
/// operands by: the reserved operand `self` (matched case-sensitively — Trello
/// usernames are lowercase) selects the authed member, any other scalar names a
/// board member by username. Per the [`MemberRef`] docs, a member whose username
/// is literally `self` is therefore untargetable.
fn member_ref(who: &str) -> MemberRef {
    match who {
        "self" => MemberRef::SelfMember,
        username => MemberRef::Username(username.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The declared duration key is a key this provider actually recognizes, so renaming
    /// `poll_interval` cannot leave a stale declaration behind for the reload to canonicalize
    /// (ADR-0028 amendment).
    #[test]
    fn duration_keys_are_a_subset_of_the_allowed_keys() {
        assert_eq!(
            DURATION_KEYS,
            ["poll_interval", "min_age", "follow_comments"]
        );
        assert!(DURATION_KEYS.iter().all(|k| ALLOWED_KEYS.contains(k)));
    }
    use afkd_config::SettingsValue;

    fn scalar(key: &str, value: &str) -> SettingsEntry {
        SettingsEntry {
            key: key.into(),
            line: 3,
            value: Some(SettingsValue::Scalar(value.into())),
            block: None,
        }
    }

    /// The three now-required credentials (`board`/`api_key`/`token`), for a fixture
    /// whose point is a *non*-credential behaviour (defaults, base_url, lifecycle).
    fn creds() -> Vec<SettingsEntry> {
        vec![
            scalar("board", "https://trello.com/b/BID/x"),
            scalar("api_key", "k"),
            scalar("token", "t"),
        ]
    }

    fn block(key: &str, entries: Vec<SettingsEntry>) -> SettingsEntry {
        SettingsEntry {
            key: key.into(),
            line: 3,
            value: None,
            block: Some(SettingsTree::from_entries(entries)),
        }
    }

    fn flag(key: &str) -> SettingsEntry {
        SettingsEntry {
            key: key.into(),
            line: 3,
            value: None,
            block: None,
        }
    }

    /// A `move_to` entry: its scalar value names the destination list, and an
    /// optional `at` position lives in a nested block beside it (ADR-0007 §2.3 —
    /// no `to` fold).
    fn move_to(list: &str, at: Option<&str>) -> SettingsEntry {
        let block = at.map(|at| {
            SettingsTree::from_entries(vec![SettingsEntry {
                key: "at".into(),
                line: 4,
                value: Some(SettingsValue::Scalar(at.into())),
                block: None,
            }])
        });
        SettingsEntry {
            key: "move_to".into(),
            line: 4,
            value: Some(SettingsValue::Scalar(list.into())),
            block,
        }
    }

    #[test]
    fn derive_board_id_takes_the_segment_after_b() {
        assert_eq!(derive_board_id("https://trello.com/b/ABC/name"), "ABC");
        assert_eq!(derive_board_id("no-marker"), "no-marker");
    }

    #[test]
    fn derive_board_id_falls_back_to_raw_on_empty_segment_after_b() {
        // `/b/` immediately followed by `/` leaves an empty segment; rather than
        // yield "", the whole address is kept as the identity.
        assert_eq!(
            derive_board_id("https://trello.com/b//name"),
            "https://trello.com/b//name"
        );
    }

    #[test]
    fn move_to_without_a_destination_list_faults() {
        // A `move_to` whose value is not a scalar (here: no value at all) has no
        // destination, which is a configuration fault tagged to its line.
        let err = board_config(&SettingsTree::from_entries(vec![block(
            "on_done",
            vec![SettingsEntry {
                key: "move_to".into(),
                line: 7,
                value: None,
                block: None,
            }],
        )]))
        .unwrap_err();
        assert_eq!(err.key, "move_to");
        assert_eq!(err.line, 7);
        assert!(err.problem.contains("destination list"), "{}", err.problem);
    }

    #[test]
    fn add_label_parses_into_the_action() {
        // `on_fail { add_label "Problem" }` parses to a single AddLabel action
        // carrying the label name verbatim.
        let cfg = board_config(&SettingsTree::from_entries(
            [
                creds(),
                vec![block("on_fail", vec![scalar("add_label", "Problem")])],
            ]
            .concat(),
        ))
        .expect("valid");
        assert_eq!(
            cfg.on_fail,
            vec![LifecycleAction::AddLabel {
                name: "Problem".into(),
            }]
        );
    }

    #[test]
    fn add_label_without_a_name_faults() {
        // An `add_label` whose value is not a scalar (here: no value at all) has no
        // label name, which is a configuration fault tagged to its line.
        let err = board_config(&SettingsTree::from_entries(vec![block(
            "on_fail",
            vec![SettingsEntry {
                key: "add_label".into(),
                line: 9,
                value: None,
                block: None,
            }],
        )]))
        .unwrap_err();
        assert_eq!(err.key, "add_label");
        assert_eq!(err.line, 9);
        assert!(err.problem.contains("label name"), "{}", err.problem);
    }

    /// Every lifecycle key is a **sequence** element, so an `on_done` body may
    /// repeat one: two `add_label` lines add two labels and two `comment` lines post
    /// two comments, in source order. The folded one-line form is not an option —
    /// `label_name` rejects it — so repeating the line is the only spelling there is.
    #[test]
    fn on_done_performs_two_add_labels_in_source_order() {
        let cfg = board_config(&SettingsTree::from_entries(
            [
                creds(),
                vec![block(
                    "on_done",
                    vec![
                        scalar("add_label", "shipped"),
                        scalar("add_label", "reviewed ✅"),
                        scalar("comment", "landed by @{run:name}"),
                        scalar("comment", "see the run log"),
                        flag("mark_complete"),
                    ],
                )],
            ]
            .concat(),
        ))
        .expect("a repeated lifecycle action is legal");
        assert_eq!(
            cfg.on_done,
            vec![
                LifecycleAction::AddLabel {
                    name: "shipped".into(),
                },
                LifecycleAction::AddLabel {
                    name: "reviewed ✅".into(),
                },
                LifecycleAction::Comment("landed by @{run:name}".into()),
                LifecycleAction::Comment("see the run log".into()),
                LifecycleAction::MarkComplete,
            ]
        );
    }

    /// The trigger block's own cardinality: `board` is single-valued, so a second
    /// `board` line is a load error naming the key and both lines — not a trigger
    /// that silently polls the first board.
    #[test]
    fn a_repeated_board_is_rejected() {
        let mut first = scalar("board", "https://trello.com/b/BID/backlog");
        first.line = 4;
        let mut second = scalar("board", "https://trello.com/b/OTHER/inbox");
        second.line = 8;
        let err = board_config(&SettingsTree::from_entries(vec![
            first,
            scalar("api_key", "k"),
            scalar("token", "t"),
            second,
        ]))
        .expect_err("a repeated board is a load error");
        assert_eq!(err.key, "board");
        assert_eq!(err.line, 8, "the repeat's line — the one to delete");
        assert_eq!(
            err.problem,
            "setting `board` is set more than once (line 4 already set it); keep one"
        );
    }

    #[test]
    fn comment_parses_into_the_action() {
        // `on_done { comment "handled by afkd" }` parses to a single Comment action
        // carrying the literal text verbatim.
        let cfg = board_config(&SettingsTree::from_entries(
            [
                creds(),
                vec![block("on_done", vec![scalar("comment", "handled by afkd")])],
            ]
            .concat(),
        ))
        .expect("valid");
        assert_eq!(
            cfg.on_done,
            vec![LifecycleAction::Comment("handled by afkd".into())]
        );
    }

    #[test]
    fn comment_without_text_faults() {
        // A `comment` whose value is not a scalar (here: no value) has no text,
        // which is a configuration fault tagged to its line.
        let err = board_config(&SettingsTree::from_entries(vec![block(
            "on_done",
            vec![SettingsEntry {
                key: "comment".into(),
                line: 9,
                value: None,
                block: None,
            }],
        )]))
        .unwrap_err();
        assert_eq!(err.key, "comment");
        assert_eq!(err.line, 9);
        assert!(err.problem.contains("expects a comment"), "{}", err.problem);
    }

    #[test]
    fn a_run_reference_in_a_terminal_comment_parses() {
        // `on_done`/`on_fail` receive the run's facts, so a `@{run:…}` comment there is
        // legal and carried verbatim (substituted at run end, ADR-0064).
        let cfg = board_config(&SettingsTree::from_entries(
            [
                creds(),
                vec![block(
                    "on_done",
                    vec![scalar("comment", "done in @{run:duration}")],
                )],
            ]
            .concat(),
        ))
        .expect("valid");
        assert_eq!(
            cfg.on_done,
            vec![LifecycleAction::Comment("done in @{run:duration}".into())]
        );
    }

    #[test]
    fn on_park_parses_its_extras_and_allows_run_refs() {
        // The park moment's optional extras. A park has a run behind it — the ask that
        // wrote the marker — so `@{run:…}` is legal here exactly as in `on_done`
        // (ADR-0064), and the actions land in source order in their own field.
        let cfg = board_config(&SettingsTree::from_entries(
            [
                creds(),
                vec![block(
                    "on_park",
                    vec![
                        scalar("move_to", "Discussion"),
                        scalar("comment", "parked after @{run:duration}"),
                    ],
                )],
            ]
            .concat(),
        ))
        .expect("valid");
        assert_eq!(
            cfg.on_park,
            vec![
                LifecycleAction::MoveTo {
                    list: "Discussion".into(),
                    position: ListPosition::Top,
                },
                LifecycleAction::Comment("parked after @{run:duration}".into()),
            ]
        );
        // An absent block is the expected case: the badge is the trigger's own.
        let bare = board_config(&SettingsTree::from_entries(creds())).expect("valid");
        assert!(bare.on_park.is_empty());
    }

    #[test]
    fn a_repeated_on_park_is_rejected_as_single_valued() {
        // `on_park` is a moment, not a list: two blocks would silently drop one, so a
        // repeat is a load error naming the key and both lines — the same cardinality
        // rule `on_done`/`on_fail` carry.
        let mut first = block("on_park", vec![scalar("move_to", "Discussion")]);
        first.line = 5;
        let mut second = block("on_park", vec![scalar("move_to", "Backlog")]);
        second.line = 11;
        let err = board_config(&SettingsTree::from_entries(
            [creds(), vec![first, second]].concat(),
        ))
        .expect_err("a repeated on_park is a load error");
        assert_eq!(err.key, "on_park");
        assert_eq!(err.line, 11, "the repeat's line — the one to delete");
        assert!(err.problem.contains("more than once"), "{}", err.problem);
    }

    #[test]
    fn the_run_name_reference_is_terminal_only() {
        // `name` is a POST-run key, so the realistic run-log idiom parses verbatim
        // in a terminal moment and is a hard claim-time fault NAMING the key — the
        // two-set split (ADR-0067) is what keeps those two answers apart.
        let cfg = board_config(&SettingsTree::from_entries(
            [
                creds(),
                vec![block(
                    "on_done",
                    vec![scalar(
                        "comment",
                        "log: .afkd/runs/@{service}/@{run:name}/run.log",
                    )],
                )],
            ]
            .concat(),
        ))
        .expect("valid");
        assert_eq!(
            cfg.on_done,
            vec![LifecycleAction::Comment(
                "log: .afkd/runs/@{service}/@{run:name}/run.log".into()
            )]
        );

        let err = board_config(&SettingsTree::from_entries(
            [
                creds(),
                vec![block(
                    "on_claim",
                    vec![scalar(
                        "comment",
                        "log: .afkd/runs/@{service}/@{run:name}/run.log",
                    )],
                )],
            ]
            .concat(),
        ))
        .unwrap_err();
        assert_eq!(err.key, "comment");
        assert_eq!(err.line, 3);
        assert!(
            err.problem.contains("`@{run:name}`")
                && err.problem.contains("no run happens at claim time"),
            "{}",
            err.problem
        );
    }

    #[test]
    fn a_run_reference_in_a_claim_comment_faults() {
        // No run at claim time: a `@{run:…}` reference in `on_claim` is a hard fault
        // stamped at the comment's line (ADR-0064).
        let err = board_config(&SettingsTree::from_entries(
            [
                creds(),
                vec![block(
                    "on_claim",
                    vec![scalar("comment", "cost @{run:cost}")],
                )],
            ]
            .concat(),
        ))
        .unwrap_err();
        assert_eq!(err.key, "comment");
        assert_eq!(err.line, 3);
        assert!(
            err.problem.contains("no run happens at claim time"),
            "{}",
            err.problem
        );
    }

    #[test]
    fn an_unknown_run_key_faults() {
        // An unrecognized run fact is a loud parse fault naming the key and valid set.
        let err = board_config(&SettingsTree::from_entries(
            [
                creds(),
                vec![block("on_done", vec![scalar("comment", "@{run:bogus}")])],
            ]
            .concat(),
        ))
        .unwrap_err();
        assert_eq!(err.key, "comment");
        assert!(
            err.problem.contains("unknown run fact `bogus`")
                && err.problem.contains("duration, cost, turns, name"),
            "{}",
            err.problem
        );
    }

    #[test]
    fn remove_label_parses_into_the_action() {
        // `on_claim { remove_label "Redo" }` parses to a single RemoveLabel action
        // carrying the label name verbatim — the mirror of `add_label`.
        let cfg = board_config(&SettingsTree::from_entries(
            [
                creds(),
                vec![block("on_claim", vec![scalar("remove_label", "Redo")])],
            ]
            .concat(),
        ))
        .expect("valid");
        assert_eq!(
            cfg.on_claim,
            vec![LifecycleAction::RemoveLabel {
                name: "Redo".into(),
            }]
        );
    }

    #[test]
    fn remove_label_without_a_name_faults() {
        // A `remove_label` whose value is not a scalar (here: no value at all) has
        // no label name, which is a configuration fault tagged to its line.
        let err = board_config(&SettingsTree::from_entries(vec![block(
            "on_claim",
            vec![SettingsEntry {
                key: "remove_label".into(),
                line: 9,
                value: None,
                block: None,
            }],
        )]))
        .unwrap_err();
        assert_eq!(err.key, "remove_label");
        assert_eq!(err.line, 9);
        assert!(err.problem.contains("label name"), "{}", err.problem);
    }

    #[test]
    fn add_member_parses_self_and_a_username() {
        // The reserved `self` operand selects the authed member; any other scalar
        // names a board member by username.
        let cfg = board_config(&SettingsTree::from_entries(
            [
                creds(),
                vec![
                    block("on_claim", vec![scalar("add_member", "self")]),
                    block("on_fail", vec![scalar("add_member", "marisa")]),
                ],
            ]
            .concat(),
        ))
        .expect("valid");
        assert_eq!(
            cfg.on_claim,
            vec![LifecycleAction::AddMember(MemberRef::SelfMember)]
        );
        assert_eq!(
            cfg.on_fail,
            vec![LifecycleAction::AddMember(MemberRef::Username(
                "marisa".into()
            ))]
        );
    }

    #[test]
    fn add_member_without_a_name_faults() {
        // An `add_member` whose value is not a scalar (here: no value at all) names
        // no member, which is a configuration fault tagged to its line.
        let err = board_config(&SettingsTree::from_entries(vec![block(
            "on_fail",
            vec![SettingsEntry {
                key: "add_member".into(),
                line: 9,
                value: None,
                block: None,
            }],
        )]))
        .unwrap_err();
        assert_eq!(err.key, "add_member");
        assert_eq!(err.line, 9);
        assert!(err.problem.contains("member"), "{}", err.problem);
    }

    #[test]
    fn remove_member_parses_self_and_a_username() {
        // The mirror of `add_member`: `self` selects the authed member, any other
        // scalar names a board member by username. By the time the parser sees the
        // operand it is a `Scalar`, so `remove_member self` and the quoted
        // `remove_member "self"` are the same `Scalar("self")` here.
        let cfg = board_config(&SettingsTree::from_entries(
            [
                creds(),
                vec![
                    block("on_claim", vec![scalar("remove_member", "self")]),
                    block("on_fail", vec![scalar("remove_member", "marisa")]),
                ],
            ]
            .concat(),
        ))
        .expect("valid");
        assert_eq!(
            cfg.on_claim,
            vec![LifecycleAction::RemoveMember(MemberRef::SelfMember)]
        );
        assert_eq!(
            cfg.on_fail,
            vec![LifecycleAction::RemoveMember(MemberRef::Username(
                "marisa".into()
            ))]
        );
    }

    #[test]
    fn remove_member_without_a_name_faults() {
        // A `remove_member` whose value is not a scalar (here: no value at all)
        // names no member, which is a configuration fault tagged to its line.
        let err = board_config(&SettingsTree::from_entries(vec![block(
            "on_fail",
            vec![SettingsEntry {
                key: "remove_member".into(),
                line: 9,
                value: None,
                block: None,
            }],
        )]))
        .unwrap_err();
        assert_eq!(err.key, "remove_member");
        assert_eq!(err.line, 9);
        assert!(err.problem.contains("member"), "{}", err.problem);
    }

    #[test]
    fn require_member_parses_self_and_a_username() {
        // The intake gate reads the same `self`-or-username operand as `add_member`,
        // off the trigger block itself. An absent key leaves the gate unset — today's
        // head-card behaviour, and no member is ever resolved.
        let gated = |who: &str| {
            board_config(&SettingsTree::from_entries(
                [creds(), vec![scalar("require_member", who)]].concat(),
            ))
            .expect("valid")
            .require_member
        };
        assert_eq!(gated("self"), Some(MemberRef::SelfMember));
        assert_eq!(gated("marisa"), Some(MemberRef::Username("marisa".into())));

        let ungated = board_config(&SettingsTree::from_entries(creds())).expect("valid");
        assert_eq!(ungated.require_member, None);
    }

    #[test]
    fn require_member_without_a_name_faults() {
        // A valueless `require_member` names no member. It must fault on its own key
        // and line rather than read as an absent gate (which would silently claim the
        // head card — the opposite of what the operator asked for). A block carries no
        // member name either, and faults the same way.
        for entry in [flag("require_member"), block("require_member", vec![])] {
            let err = board_config(&SettingsTree::from_entries([creds(), vec![entry]].concat()))
                .unwrap_err();
            assert_eq!(err.key, "require_member");
            assert_eq!(err.line, 3);
            assert!(err.problem.contains("single value"), "{}", err.problem);
        }
    }

    #[test]
    fn require_label_parses_a_name() {
        // The label intake gate reads a single label name off the trigger block. An
        // absent key leaves the gate unset — no label filter, today's behaviour.
        let labelled = board_config(&SettingsTree::from_entries(
            [creds(), vec![scalar("require_label", "Redo")]].concat(),
        ))
        .expect("valid");
        assert_eq!(labelled.require_label, Some("Redo".to_string()));

        let ungated = board_config(&SettingsTree::from_entries(creds())).expect("valid");
        assert_eq!(ungated.require_label, None);
    }

    #[test]
    fn require_label_without_a_name_faults() {
        // A valueless `require_label` names no label. It must fault on its own key and
        // line rather than read as an absent gate (which would silently claim any card
        // — the opposite of what the operator asked for). A block carries no name
        // either, and faults the same way. Mirrors `require_member_without_a_name_faults`.
        for entry in [flag("require_label"), block("require_label", vec![])] {
            let err = board_config(&SettingsTree::from_entries([creds(), vec![entry]].concat()))
                .unwrap_err();
            assert_eq!(err.key, "require_label");
            assert_eq!(err.line, 3);
            assert!(err.problem.contains("single value"), "{}", err.problem);
        }
    }

    #[test]
    fn without_label_parses_one_or_many() {
        // The negative gate accepts one label (a Scalar) or many (a List); an absent
        // key is an empty vec — no exclusion. Mirrors `discuss_with`'s list shape.
        let parsed = |entry: SettingsEntry| {
            board_config(&SettingsTree::from_entries([creds(), vec![entry]].concat()))
                .expect("valid")
                .without_label
        };
        assert_eq!(parsed(scalar("without_label", "Hold")), vec!["Hold"]);
        assert_eq!(
            parsed(list("without_label", &["Hold", "WIP"])),
            vec!["Hold", "WIP"]
        );

        let ungated = board_config(&SettingsTree::from_entries(creds())).expect("valid");
        assert!(ungated.without_label.is_empty());
    }

    #[test]
    fn without_label_valueless_faults() {
        // A valueless `without_label` (a bare flag, or block-only) names no label. It
        // must fault on its own key/line rather than read as an absent gate, mirroring
        // `discuss_with_valueless_faults`.
        for entry in [flag("without_label"), block("without_label", vec![])] {
            let err = board_config(&SettingsTree::from_entries([creds(), vec![entry]].concat()))
                .unwrap_err();
            assert_eq!(err.key, "without_label");
            assert_eq!(err.line, 3);
            assert!(err.problem.contains("label"), "{}", err.problem);
        }
    }

    /// A multi-operand entry (`discuss_with alice bob`): the grammar yields a
    /// [`SettingsValue::List`] for two or more operands.
    fn list(key: &str, items: &[&str]) -> SettingsEntry {
        SettingsEntry {
            key: key.into(),
            line: 3,
            value: Some(SettingsValue::List(
                items.iter().map(|s| s.to_string()).collect(),
            )),
            block: None,
        }
    }

    #[test]
    fn discuss_with_parses_anyone_and_members() {
        // `anyone` (a lone reserved operand) ⇒ Anyone; any other operand list ⇒
        // Members, each name read the same `self`-or-username way `require_member`
        // reads a member ref.
        let parsed = |entry: SettingsEntry| {
            board_config(&SettingsTree::from_entries([creds(), vec![entry]].concat()))
                .expect("valid")
                .discuss_with
        };
        assert_eq!(
            parsed(scalar("discuss_with", "anyone")),
            Some(DiscussWith::Anyone)
        );
        assert_eq!(
            parsed(list("discuss_with", &["alice", "bob"])),
            Some(DiscussWith::Members(vec![
                MemberRef::Username("alice".into()),
                MemberRef::Username("bob".into()),
            ]))
        );
        // A lone non-`anyone` operand is still a one-member allow-list.
        assert_eq!(
            parsed(scalar("discuss_with", "alice")),
            Some(DiscussWith::Members(vec![MemberRef::Username(
                "alice".into()
            )]))
        );
        // `self` is the reserved operand `member_ref` recognizes.
        assert_eq!(
            parsed(scalar("discuss_with", "self")),
            Some(DiscussWith::Members(vec![MemberRef::SelfMember]))
        );
    }

    #[test]
    fn discuss_with_absent_is_none() {
        // Omitting the key leaves the gate unset — today's claim path, byte-for-byte.
        let cfg = board_config(&SettingsTree::from_entries(creds())).expect("valid");
        assert_eq!(cfg.discuss_with, None);
    }

    #[test]
    fn discuss_with_valueless_faults() {
        // A valueless `discuss_with` (a bare flag, or block-only) names no author.
        // It must fault on its own key/line rather than read as an absent gate,
        // mirroring `require_member`.
        for entry in [flag("discuss_with"), block("discuss_with", vec![])] {
            let err = board_config(&SettingsTree::from_entries([creds(), vec![entry]].concat()))
                .unwrap_err();
            assert_eq!(err.key, "discuss_with");
            assert_eq!(err.line, 3);
            assert!(err.problem.contains("anyone"), "{}", err.problem);
        }
    }

    #[test]
    fn min_age_defaults_to_zero_and_parses_a_plain_duration() {
        // The age gate reads a plain duration off the trigger block; an absent key is
        // `Duration::ZERO` — no filter, and the poll path unchanged.
        let gated = board_config(&SettingsTree::from_entries(
            [creds(), vec![scalar("min_age", "10m")]].concat(),
        ))
        .expect("valid");
        assert_eq!(gated.min_age, Duration::from_secs(600));

        let ungated = board_config(&SettingsTree::from_entries(creds())).expect("valid");
        assert_eq!(ungated.min_age, Duration::ZERO);
    }

    #[test]
    fn min_age_spellings_of_one_duration_are_one_config() {
        // `min_age` is a declared `DURATION_KEYS` member, so the ADR-0028 cold reload
        // compares it by value: two spellings of ten minutes are the same trigger and
        // must not force a restart. The configs themselves are equal, which is what
        // that comparison ultimately reads.
        let parsed = |spelling: &str| {
            board_config(&SettingsTree::from_entries(
                [creds(), vec![scalar("min_age", spelling)]].concat(),
            ))
            .expect("valid")
        };
        assert_eq!(parsed("600s"), parsed("10m"));
        assert!(DURATION_KEYS.contains(&"min_age"));
    }

    #[test]
    fn min_age_without_a_duration_faults() {
        // A valueless `min_age` (a bare flag, or block-only) names no threshold. It
        // must fault on its own key/line rather than read as an absent gate — the
        // doctrine `require_label`/`without_label` follow.
        for entry in [flag("min_age"), block("min_age", vec![])] {
            let err = board_config(&SettingsTree::from_entries([creds(), vec![entry]].concat()))
                .unwrap_err();
            assert_eq!(err.key, "min_age");
            assert_eq!(err.line, 3);
            assert!(err.problem.contains("duration"), "{}", err.problem);
        }
    }

    #[test]
    fn min_age_rejects_a_range() {
        // A threshold is not resampled per read, so the `poll_interval` jitter range
        // is not a legal `min_age` — `duration` (not `opt_duration_spec`) rejects it,
        // naming the key.
        let err = board_config(&SettingsTree::from_entries(
            [creds(), vec![scalar("min_age", "2m..3m")]].concat(),
        ))
        .expect_err("a range is not a threshold");
        assert_eq!(err.key, "min_age");
        assert!(err.problem.contains("not a duration"), "{}", err.problem);
    }

    #[test]
    fn defaults_apply_when_settings_absent() {
        // The now-required creds are present; every *other* key defaults.
        let cfg = board_config(&SettingsTree::from_entries(creds())).expect("valid");
        assert_eq!(cfg.max_attempts, 1);
        assert_eq!(
            cfg.poll_interval,
            DurationSpec::Fixed(Duration::from_secs(10))
        );
        assert!(cfg.on_claim.is_empty());
    }

    #[test]
    fn reads_scalars_and_derives_board_id() {
        let cfg = board_config(&SettingsTree::from_entries(vec![
            scalar("board", "https://trello.com/b/BID/x"),
            scalar("api_key", "k"),
            scalar("token", "t"),
            scalar("pick_from", "Up for Grabs"),
            scalar("max_attempts", "2"),
            scalar("poll_interval", "30s"),
        ]))
        .expect("valid");
        assert_eq!(cfg.board_id, "BID");
        assert_eq!(cfg.api_key, "k");
        assert_eq!(cfg.pick_from, "Up for Grabs");
        assert_eq!(cfg.max_attempts, 2);
        assert_eq!(
            cfg.poll_interval,
            DurationSpec::Fixed(Duration::from_secs(30))
        );
    }

    #[test]
    fn poll_interval_accepts_a_jitter_range() {
        let cfg = board_config(&SettingsTree::from_entries(vec![
            scalar("board", "https://trello.com/b/BID/x"),
            scalar("api_key", "k"),
            scalar("token", "t"),
            scalar("pick_from", "Up for Grabs"),
            scalar("poll_interval", "2m..3m"),
        ]))
        .expect("valid");
        assert_eq!(
            cfg.poll_interval,
            DurationSpec::Range {
                lo: Duration::from_secs(120),
                hi: Duration::from_secs(180),
            }
        );
    }

    #[test]
    fn poll_interval_rejects_an_inverted_range() {
        let err = board_config(&SettingsTree::from_entries(vec![
            scalar("board", "https://trello.com/b/BID/x"),
            scalar("api_key", "k"),
            scalar("token", "t"),
            scalar("pick_from", "Up for Grabs"),
            scalar("poll_interval", "3m..2m"),
        ]))
        .expect_err("inverted range is rejected");
        assert_eq!(err.key, "poll_interval");
    }

    #[test]
    fn parses_lifecycle_block_in_order() {
        let cfg = board_config(&SettingsTree::from_entries(
            [
                creds(),
                vec![block(
                    "on_done",
                    vec![flag("mark_complete"), move_to("Done", Some("top"))],
                )],
            ]
            .concat(),
        ))
        .expect("valid");
        assert_eq!(
            cfg.on_done,
            vec![
                LifecycleAction::MarkComplete,
                LifecycleAction::MoveTo {
                    list: "Done".into(),
                    position: ListPosition::Top,
                },
            ]
        );
    }

    #[test]
    fn move_to_at_bottom_is_honored() {
        let cfg = board_config(&SettingsTree::from_entries(
            [
                creds(),
                vec![block(
                    "on_claim",
                    vec![move_to("In Progress", Some("bottom"))],
                )],
            ]
            .concat(),
        ))
        .expect("valid");
        assert_eq!(
            cfg.on_claim,
            vec![LifecycleAction::MoveTo {
                list: "In Progress".into(),
                position: ListPosition::Bottom,
            }]
        );
    }

    #[test]
    fn positionless_move_to_scalar_defaults_to_top() {
        // The generic grammar yields a bare scalar for `move_to "Done"` (no
        // position block); the provider reads it as a move to the top of the list.
        let cfg = board_config(&SettingsTree::from_entries(
            [
                creds(),
                vec![block(
                    "on_done",
                    vec![SettingsEntry {
                        key: "move_to".into(),
                        line: 4,
                        value: Some(SettingsValue::Scalar("Done".into())),
                        block: None,
                    }],
                )],
            ]
            .concat(),
        ))
        .expect("valid");
        assert_eq!(
            cfg.on_done,
            vec![LifecycleAction::MoveTo {
                list: "Done".into(),
                position: ListPosition::Top,
            }]
        );
    }

    #[test]
    fn base_url_defaults_to_public_api_and_is_read() {
        // Omitting the key yields the real public REST base, so an existing config
        // is byte-for-byte unchanged; giving it redirects the client (the test seam).
        // The now-required creds are present in both trees.
        let default = board_config(&SettingsTree::from_entries(creds())).expect("valid");
        assert_eq!(default.base_url, TRELLO_BASE);
        let redirected = board_config(&SettingsTree::from_entries(
            [creds(), vec![scalar("base_url", "http://127.0.0.1:9")]].concat(),
        ))
        .expect("valid");
        assert_eq!(redirected.base_url, "http://127.0.0.1:9");
    }

    #[test]
    fn unknown_key_is_rejected_with_a_hint() {
        let err =
            board_config(&SettingsTree::from_entries(vec![scalar("borad", "x")])).unwrap_err();
        assert_eq!(err.key, "borad");
        assert!(
            err.problem.contains("did you mean `board`"),
            "{}",
            err.problem
        );
    }

    #[test]
    fn retired_lifecycle_keys_are_rejected_without_an_alias() {
        // The claim/done hooks were hard-renamed (from the `start`/`finish`
        // verbs, and `claim` again from `pick`) with no back-compat alias, so
        // feeding a retired key must now fault as unknown rather than be
        // silently accepted. The retired names are assembled from fragments so
        // the retired tokens do not survive literally in the tree (keeping it
        // grep-clean).
        for verb in ["start", "finish", "pick"] {
            let retired = format!("on_{verb}");
            let err = board_config(&SettingsTree::from_entries(vec![block(&retired, vec![])]))
                .unwrap_err();
            assert_eq!(
                err.key, retired,
                "retired lifecycle key should be unknown: {retired}"
            );
            assert!(err.problem.contains("unknown setting"), "{}", err.problem);
        }
    }

    #[test]
    fn unknown_lifecycle_action_is_rejected() {
        let err = board_config(&SettingsTree::from_entries(vec![block(
            "on_claim",
            vec![flag("teleport")],
        )]))
        .unwrap_err();
        assert_eq!(err.key, "teleport");
    }

    #[test]
    fn debug_redacts_api_key_and_token() {
        // The credential fields must never render verbatim in `{:?}` — they are
        // shown only as presence so a debug-print can't spill them into a log.
        let cfg = board_config(&SettingsTree::from_entries(vec![
            scalar("board", "https://trello.com/b/BID/x"),
            scalar("api_key", "SECRET-KEY-abc123"),
            scalar("token", "SECRET-TOKEN-def456"),
        ]))
        .expect("valid");
        let shown = format!("{cfg:?}");
        assert!(
            !shown.contains("SECRET-KEY-abc123") && !shown.contains("SECRET-TOKEN-def456"),
            "creds leaked into Debug: {shown}"
        );
        assert!(
            shown.contains("<set>"),
            "presence should still show: {shown}"
        );
        // An unset credential reads as `<unset>`, not an empty string. A cred-less tree
        // can no longer produce a valid config (they are now required), so the redaction
        // is exercised by constructing the config directly with empty cred fields.
        let empty = BoardConfig::default();
        assert!(format!("{empty:?}").contains("<unset>"));
    }

    #[test]
    fn malformed_max_attempts_faults() {
        // A bad `max_attempts` faults on THAT key even though the creds are also absent
        // (the cred check runs LAST — D5 ordering), so the fixture needs no creds.
        let err = board_config(&SettingsTree::from_entries(vec![scalar(
            "max_attempts",
            "lots",
        )]))
        .unwrap_err();
        assert_eq!(err.key, "max_attempts");
    }

    #[test]
    fn required_credentials_present_ok_absent_faults_on_the_key() {
        // AC F: `board`/`api_key`/`token` are required. All present ⇒ Ok; each one
        // absent ⇒ a `SettingsError` naming that key, reported at the block line
        // (never `0`).
        assert!(board_config(&SettingsTree::from_entries(creds())).is_ok());
        for missing in ["board", "api_key", "token"] {
            let present: Vec<SettingsEntry> =
                creds().into_iter().filter(|e| e.key != missing).collect();
            let err = board_config(&SettingsTree::from_entries_at(present, 4)).unwrap_err();
            assert_eq!(err.key, missing, "absent {missing} should fault on its key");
            assert_eq!(err.line, 4, "the block line, never 0");
        }
    }

    #[test]
    fn an_empty_trello_block_is_rejected() {
        // The `trigger trello { }` hole, explicitly locked closed: an empty block is no
        // longer accepted — the first required cred (`board`) faults.
        let err = board_config(&SettingsTree::default()).unwrap_err();
        assert_eq!(err.key, "board");
    }
}

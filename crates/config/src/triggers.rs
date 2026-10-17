//! Parse + validate the **core** host-native trigger settings (`fswatch`/`daily`/
//! `hourly`/`monthly`) from the generic settings tree (ADR-0016 §3/§7, ADR-0048).
//!
//! These are core triggers, not vendor providers, so — like `interval`'s defaults —
//! their settings grammar is owned by the config layer rather than a provider crate.
//! This module reads the ADR-0007 generic [`SettingsTree`] through the typed
//! accessors and the `reject_unknown` whitelist, validating the time-of-day
//! (`"HH:MM"`), minute-past-the-hour (`":MM"`), `days`/`events` flag-list, and
//! `fswatch` path/glob/duration formats, and returns plain typed values (minutes since
//! midnight, a `0..=6` Monday-first weekday set, an optional window; for `fswatch` the
//! relative path/glob/ignore string-lists, the event-kind set, and a debounce
//! duration). It is **hermetic** (load-time, no I/O) and **names no tz library or
//! file-watch library**: the zone name and the watched paths are carried through as
//! opaque strings for the system adapter to resolve — in particular, **`fswatch` does
//! not touch the filesystem here** (the absent-root check is an arm-time concern in
//! the trigger wiring, not this hermetic validate; ADR-0016 §9, see the app layer).
//!
//! The engine's schedule arithmetic / `watch` filter and the app's trigger factory
//! consume these typed values; the config layer never reasons about run instants.

use std::time::Duration;

use crate::settings::{SettingsError, SettingsTree};
use crate::suggest;

/// The settings keys a `daily` trigger recognizes (ADR-0016 §3); any other is
/// rejected with a "did you mean …?" hint (ADR-0004 §3 strictness).
pub(crate) const DAILY_KEYS: &[&str] = &["at", "days", "timezone", "catch_up"];

/// The `daily` keys that may be written more than once: the two lists it reads as
/// sequences. `timezone`/`catch_up` are single-valued, so a repeat is a fault.
pub(crate) const DAILY_REPEATABLE_KEYS: &[&str] = &["at", "days"];

/// The settings keys an `hourly` trigger recognizes (ADR-0016 §3).
pub(crate) const HOURLY_KEYS: &[&str] = &["at", "between", "days", "timezone", "catch_up"];

/// The `hourly` keys that may be written more than once — **not** `between`.
/// `between` is read through `list` like `at`/`days`, but it is a two-bound *window*,
/// not a sequence: [`parse_between`] accepts exactly two `"HH:MM"` bounds, so a second
/// `between` line can never compose a legal window. Declaring it single-instance earns
/// the repeat the "set more than once" diagnostic naming both lines, instead of
/// `parse_between`'s complaint about four times.
pub(crate) const HOURLY_REPEATABLE_KEYS: &[&str] = &["at", "days"];

/// The settings keys a `monthly` trigger recognizes (ADR-0048); mirrors `daily`
/// with the weekday `days` swapped for a day-of-month `day` list, whose vocabulary
/// ADR-0054 widened with `<ordinal>-<weekday>` tokens.
pub(crate) const MONTHLY_KEYS: &[&str] = &["day", "at", "timezone", "catch_up"];

/// The `monthly` keys that may be written more than once: the day-of-month and
/// time-of-day lists, mirroring [`DAILY_REPEATABLE_KEYS`].
pub(crate) const MONTHLY_REPEATABLE_KEYS: &[&str] = &["at", "day"];

/// The settings keys an `interval` trigger recognizes: the `every` gap and the
/// `catch_up` boolean the four **time** kinds share.
///
/// `interval` was for a long time the one trigger with **no** whitelist — an
/// unrecognized key inside its block was silently ignored. `catch_up` is what made that
/// untenable: a misspelled `catch_upp yes` would silently keep the old behaviour on
/// exactly the service that asked not to have it. Per ADR-0069 the old leniency is a
/// removal, not an alias: a junk key inside `interval` now fails the load with a
/// did-you-mean hint, like every other kind.
pub(crate) const INTERVAL_KEYS: &[&str] = &["every", "catch_up"];

/// The `interval` keys that may be written more than once: **none**. Both keys are
/// single-valued, so `every 1h; every 5m` is a fault rather than an hourly service
/// that silently ignored the second line.
pub(crate) const INTERVAL_REPEATABLE_KEYS: &[&str] = &[];

/// The settings keys a `fswatch` trigger recognizes (ADR-0016 §3). Note there is **no
/// `recursive` key** — depth is the `glob`'s job (`*.md` vs `**/*.md`).
pub(crate) const FSWATCH_KEYS: &[&str] = &["paths", "events", "glob", "ignore", "debounce"];

/// The `fswatch` keys that may be written more than once: the four lists it reads as
/// sequences. `debounce` is a single window, so a repeat is a fault.
pub(crate) const FSWATCH_REPEATABLE_KEYS: &[&str] = &["paths", "events", "glob", "ignore"];

/// The settings keys a `manual` trigger recognizes: **none**. A `manual` service has no
/// native trigger source — it runs only on the operator's `t` key, so it carries no
/// schedule and no settings; an empty block is valid and any key inside is rejected.
pub(crate) const MANUAL_KEYS: &[&str] = &[];

/// The `manual` keys that may be written more than once: vacuously **none**, since it
/// recognizes no key at all. Declared rather than inlined so every kind states its
/// cardinality beside its vocabulary.
pub(crate) const MANUAL_REPEATABLE_KEYS: &[&str] = &[];

/// The settings keys a `webhook` trigger recognizes (ADR-0055): the secret `id` (the
/// capability-URL path segment that both routes and authenticates the request) and the
/// optional `listen` address the shared server binds. There is **no `token`/`secret`
/// key** — the `id` *is* the secret; afkd generates nothing.
pub(crate) const WEBHOOK_KEYS: &[&str] = &["id", "listen"];

/// The `webhook` keys that may be written more than once: **none**. One secret `id`,
/// one bind address — a second line of either is a fault, not an override.
pub(crate) const WEBHOOK_REPEATABLE_KEYS: &[&str] = &[];

/// The `interval` trigger's duration-typed keys, declared for the
/// [`SettingsSchema`](crate::SettingsSchema) seam (ADR-0028 amendment). `interval` has no
/// typed *reader* in this module — its `every` is read inline by the app's trigger
/// factory, which rejects unknown keys through [`interval_config`] first — so the
/// declaration is written out here, beside the other built-ins' key vocabulary.
pub const INTERVAL_DURATION_KEYS: &[&str] = &["every"];

/// The `fswatch` trigger's duration-typed keys: the `debounce` window
/// [`fswatch_config`] reads. The other four `fswatch` keys are path/glob/event lists.
pub const FSWATCH_DURATION_KEYS: &[&str] = &["debounce"];

/// The `events` flag-list tokens — the coarse event-kind vocabulary (ADR-0016 §3).
const EVENT_TOKENS: &[&str] = &["create", "modify", "delete"];

/// The `days` flag-list tokens, in Monday-first order — the index in this list is
/// the weekday's `0..=6` ordinal the engine maps to its `Weekday`.
const WEEKDAY_TOKENS: &[&str] = &["mon", "tue", "wed", "thu", "fri", "sat", "sun"];

/// The full weekday names, parallel to [`WEEKDAY_TOKENS`] — never accepted, only used
/// by the suggester to map a `first-monday` mistake back onto `first-mon`.
const WEEKDAY_NAMES: &[&str] = &[
    "monday",
    "tuesday",
    "wednesday",
    "thursday",
    "friday",
    "saturday",
    "sunday",
];

/// The **class** words a `monthly` `day` ordinal token's second half accepts beside a
/// named weekday (ADR-0078): `weekday` = any of Mon–Fri. Deliberately its own list and
/// **not** an entry in [`WEEKDAY_TOKENS`], which is also `daily`/`hourly`'s `days`
/// vocabulary ([`parse_days`]) — `daily { days weekday }` stays a fault.
const DAY_CLASS_TOKENS: &[&str] = &["weekday"];

/// The near-miss spellings of the [`DAY_CLASS_TOKENS`] class — never accepted, only used
/// by the suggester to map a `first-workday` mistake back onto `first-weekday`, exactly
/// as [`WEEKDAY_NAMES`] does for the named weekdays.
const DAY_CLASS_ALIASES: &[&str] = &[
    "weekdays",
    "workday",
    "workdays",
    "workingday",
    "businessday",
    "bizday",
];

/// The **two-word** class spellings, folded to `weekday` before a rejected token is split
/// (`first-business-day` is three parts after the split, so the structural suggester would
/// otherwise never see a shape it recognizes). Never accepted, suggester-only.
const DAY_CLASS_PHRASES: &[&str] = &["business-day", "working-day"];

/// The ordinal half of a `monthly` `day` list's `<ordinal>-<weekday>` token, in the
/// order [`OrdinalToken`] declares its variants (ADR-0054).
const ORDINAL_TOKENS: &[&str] = &["first", "second", "third", "fourth", "fifth", "last"];

/// The numeric ordinal spellings, parallel to [`ORDINAL_TOKENS`] — never accepted (the
/// spelling is one way only), only used by the suggester to map `1st-mon` back onto
/// `first-mon`. `last` has no numeric form, so this list is one shorter.
const ORDINAL_NUMERALS: &[&str] = &["1st", "2nd", "3rd", "4th", "5th"];

/// A validated `daily` trigger configuration (ADR-0016 §3): run at one or more
/// times of day, on a set of weekdays, in a named zone.
///
/// All times are minutes since midnight (`0..=1439`); `days` is a Monday-first
/// `0..=6` ordinal set (empty ⇒ every day, the engine applies the default); `tz` is
/// the opaque zone name (empty ⇒ system-local).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DailyConfig {
    /// Target times of day, minutes since midnight. Always non-empty after validation.
    pub at: Vec<u32>,
    /// Allowed weekdays as Monday-first `0..=6` ordinals (empty ⇒ every day).
    pub days: Vec<u8>,
    /// IANA zone name (empty ⇒ system-local). Opaque to config.
    pub timezone: String,
}

/// A validated `hourly` trigger configuration (ADR-0016 §3): run at minute(s) past
/// each hour, optionally within an active window, on a set of weekdays.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HourlyConfig {
    /// Target minutes past the hour (`0..=59`). Always non-empty after validation.
    pub at: Vec<u8>,
    /// Optional active window `[start, end)` as minutes since midnight.
    pub between: Option<(u32, u32)>,
    /// Allowed weekdays as Monday-first `0..=6` ordinals (empty ⇒ every day).
    pub days: Vec<u8>,
    /// IANA zone name (empty ⇒ system-local). Opaque to config.
    pub timezone: String,
}

/// The ordinal half of an [`OrdinalDayToken`] — "the *first* Monday", "the *last*
/// Friday" (ADR-0054). The declaration order **is** the [`Ord`] order
/// (`First < … < Fifth < Last`), so a token set sorts chronologically-ish and
/// de-duplicates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum OrdinalToken {
    /// `first-<wd>` — the 1st such weekday of the month.
    First,
    /// `second-<wd>` — the 2nd such weekday.
    Second,
    /// `third-<wd>` — the 3rd such weekday.
    Third,
    /// `fourth-<wd>` — the 4th such weekday.
    Fourth,
    /// `fifth-<wd>` — the 5th such weekday; does **not** occur in every month.
    Fifth,
    /// `last-<wd>` — the final such weekday, whichever occurrence that is. Always exists.
    Last,
}

impl OrdinalToken {
    /// The ordinal word as written in the DSL — the index into [`ORDINAL_TOKENS`].
    fn token(self) -> &'static str {
        ORDINAL_TOKENS[self as usize]
    }
}

/// The second half of an `<ordinal>-<half>` `day` token: one named weekday, or the
/// `weekday` class (Mon–Fri, ADR-0078). Declaration order **is** the [`Ord`] order, so a
/// named-only `day` list sorts exactly as it did before the class existed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DayTargetToken {
    /// `mon`…`sun` — one weekday, as a Monday-first `0..=6` ordinal (the [`parse_days`]
    /// encoding).
    Named(u8),
    /// `weekday` — any of Mon–Fri, the business-day class.
    Business,
}

impl DayTargetToken {
    /// The half's word as written in the DSL — the index into [`WEEKDAY_TOKENS`], or the
    /// class word. The one place either spelling is rendered.
    fn token(self) -> &'static str {
        match self {
            DayTargetToken::Named(weekday) => WEEKDAY_TOKENS[usize::from(weekday)],
            DayTargetToken::Business => DAY_CLASS_TOKENS[0],
        }
    }
}

/// A `monthly` `day` list's **ordinal weekday** token: `first-mon`, `last-fri`
/// (ADR-0054), or an ordinal of the `weekday` class — `first-weekday`, `last-weekday`
/// (ADR-0078). A parsed DSL token the engine lowers to its own calendar type, exactly
/// as [`EventKindToken`] is lowered to the engine's `EventKind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct OrdinalDayToken {
    /// Which occurrence within the month.
    pub ordinal: OrdinalToken,
    /// Which days the occurrence is counted over: one weekday, or the Mon–Fri class.
    pub target: DayTargetToken,
}

impl OrdinalDayToken {
    /// The canonical `first-mon` / `first-weekday` spelling — the one place the token is
    /// rendered, reused by the overshoot warning and the "did you mean …?" suggester.
    pub fn token(&self) -> String {
        format!("{}-{}", self.ordinal.token(), self.target.token())
    }
}

/// A validated `monthly` trigger configuration (ADR-0048, ADR-0054): run at one or
/// more times of day, on a set of days-of-month, in a named zone. Mirrors
/// [`DailyConfig`] with the weekday set swapped for a day-of-month list plus a `last`
/// keyword and ordinal-weekday tokens.
///
/// `at` is minutes since midnight (`0..=1439`), always non-empty; `days` is the
/// numeric day-of-month set (`1..=31`), sorted/de-duplicated; `last` records that the
/// `last` keyword (⇒ the actual last day of each month) was present; `ordinals` holds
/// the `<ordinal>-<weekday>` tokens — over a named weekday (`first-mon`, `last-fri`) or
/// over the Mon–Fri `weekday` class (`first-weekday`, ADR-0078) — sorted/de-duplicated.
/// The combined run set (`days` ∪ `last` ∪ `ordinals`) is always non-empty after
/// validation. `day_line` is the source line of the `day` setting — carried so the app
/// factory (which knows the service name) can build the overshoot warning at a usable
/// `path:line`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MonthlyConfig {
    /// Target times of day, minutes since midnight. Always non-empty after validation.
    pub at: Vec<u32>,
    /// Numeric days-of-month (`1..=31`), sorted and de-duplicated (empty ⇒ `last`-only).
    pub days: Vec<u8>,
    /// Whether the `last` keyword was present (⇒ run on each month's real last day).
    pub last: bool,
    /// Ordinal-weekday tokens (`first-mon`, `last-fri`), sorted and de-duplicated.
    pub ordinals: Vec<OrdinalDayToken>,
    /// IANA zone name (empty ⇒ system-local). Opaque to config.
    pub timezone: String,
    /// Source line of the `day` setting, for the overshoot warning's `location()`.
    pub day_line: usize,
}

impl MonthlyConfig {
    /// The **overshooting** numeric days — those `> 28`, i.e. `29`/`30`/`31`, which do
    /// not occur in every month (ADR-0048 §overshoot). The `28` threshold lives here
    /// so the app factory that builds the warning does not re-encode it. `last` never
    /// overshoots (it resolves to whatever the month's real last day is), so it is not
    /// counted here.
    pub fn overshoot_days(&self) -> Vec<u8> {
        self.days.iter().copied().filter(|&d| d > 28).collect()
    }

    /// The **overshooting** ordinal tokens, canonically spelled — those with a `fifth`
    /// ordinal *over a named weekday*, which does not occur in every month (ADR-0054,
    /// the `day 31` rule one step on). The `Fifth` threshold lives here beside
    /// [`Self::overshoot_days`]'s `28`, so the app factory that builds the warning
    /// re-encodes neither it nor the spelling. `first`…`fourth` always occur;
    /// `last-<wd>` always exists.
    ///
    /// `fifth-weekday` is the **exception** and is excluded (ADR-0078): the shortest
    /// possible month is 28 days = exactly four weeks = exactly 20 business days, and
    /// every longer month holds at least that, so every class ordinal occurs in every
    /// month. Warning on it would nudge the operator from `fifth-weekday` onto
    /// `last-weekday` — a *different* schedule — to fix a problem that does not exist.
    pub fn overshoot_ordinals(&self) -> Vec<String> {
        self.ordinals
            .iter()
            .filter(|o| {
                o.ordinal == OrdinalToken::Fifth && matches!(o.target, DayTargetToken::Named(_))
            })
            .map(OrdinalDayToken::token)
            .collect()
    }
}

/// The coarse event kinds a `fswatch` trigger runs on (ADR-0016 §3) — the
/// `create`/`modify`/`delete` taxonomy the engine maps to its own `EventKind`.
/// Opaque to config beyond the token set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventKindToken {
    /// `create` — a path appeared.
    Create,
    /// `modify` — a path's contents changed.
    Modify,
    /// `delete` — a path was removed.
    Delete,
}

/// A validated `fswatch` trigger configuration (ADR-0016 §3): watch a set of paths,
/// filter by event kind and path glob (default everything at any depth), exclude by
/// ignore glob, and collapse a burst over a trailing `debounce` window.
///
/// All lists are carried as opaque strings (the config names no file-watch library);
/// `events` empty ⇒ every kind; `glob` empty ⇒ everything; `debounce` defaults to
/// [`WatchConfig::DEFAULT_DEBOUNCE`] when absent. The absent-root existence check is
/// **not** done here (this validate is hermetic, ADR-0010): it is an arm-time concern
/// the trigger wiring enforces (ADR-0016 §9).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchConfig {
    /// Paths to watch. Required and non-empty. A **relative** entry is resolved
    /// against the service root; an **absolute** one is used as written, whatever
    /// `work_dir` says. An entry may name a directory or a single file. A leading
    /// `~` is rejected here — afkd expands no tilde, and `@{env:HOME}/…` is the one
    /// spelling for a path out of the environment (ADR-0056).
    pub paths: Vec<String>,
    /// Allowed event kinds (empty ⇒ all of create/modify/delete).
    pub events: Vec<EventKindToken>,
    /// Admitting path globs (empty ⇒ everything, any depth).
    pub glob: Vec<String>,
    /// Ignore path globs (exclude even an admitted event).
    pub ignore: Vec<String>,
    /// The trailing-debounce quiet window (default [`WatchConfig::DEFAULT_DEBOUNCE`]).
    pub debounce: Duration,
}

impl WatchConfig {
    /// The default debounce window when the config names none (ADR-0016 §3 example
    /// uses `500ms`); kept here so the config default and the engine default agree.
    pub const DEFAULT_DEBOUNCE: Duration = Duration::from_millis(500);
}

/// Validate a `fswatch` trigger's settings into a [`WatchConfig`], or report the first
/// bad setting (ADR-0016 §7). `paths` is required and non-empty (a watch over no
/// path is a fault) and no entry may start with `~` ([`reject_leading_tilde`]);
/// `events` is an optional flag-list of `create modify delete`; `glob`/`ignore` are
/// optional string-lists; `debounce` is an optional duration (default `500ms`).
/// **Hermetic**: no path is touched — the absent-root check lives at arm time
/// (ADR-0016 §9), not in this load-time validate.
pub fn fswatch_config(settings: &SettingsTree) -> Result<WatchConfig, SettingsError> {
    settings.reject_unknown(FSWATCH_KEYS, FSWATCH_REPEATABLE_KEYS)?;
    let paths = settings.list("paths");
    require_non_empty(&paths, "paths", settings.block_line())?;
    reject_leading_tilde(&paths, setting_line(settings, "paths"))?;
    // Presence, not shape: `opt_scalar` reads a list- or block-shaped `debounce` as
    // absent, which would silently default a malformed value instead of faulting.
    // Mirrors `settings.rs`'s `opt_u32`/`opt_duration_spec` idiom.
    let debounce = if settings.has("debounce") {
        settings.duration("debounce")?
    } else {
        WatchConfig::DEFAULT_DEBOUNCE
    };
    Ok(WatchConfig {
        paths,
        events: parse_events(settings)?,
        glob: settings.list("glob"),
        ignore: settings.list("ignore"),
        debounce,
    })
}

/// Validate a `manual` trigger's settings: it takes **no** settings (a `manual` service has
/// no native trigger source and runs only on the operator's `t` key, carrying no
/// schedule), so an empty block is valid and any key is rejected with an "unknown
/// setting" error. There is no typed output — this is purely the reject-unknown seam that
/// keeps the strictness uniform with the other kinds. With zero valid keys there is no
/// candidate to suggest, so the rejection carries no "did you mean?" hint.
pub fn manual_config(settings: &SettingsTree) -> Result<(), SettingsError> {
    settings.reject_unknown(MANUAL_KEYS, MANUAL_REPEATABLE_KEYS)
}

/// Validate an `interval` trigger's settings: the reject-unknown seam plus the presence of
/// `every`, since that one typed key is read inline by the app's trigger factory and
/// `catch_up` is a plain boolean. There is no typed output — this keeps `interval`'s
/// strictness uniform with the other kinds (ADR-0069: the old silent-ignore leniency is
/// removed, not aliased), so a misspelled `evry`/`catch_upp` is a load error with a "did
/// you mean …?" hint. `every` is required (lang-v2 §13.1): a forgotten one would otherwise
/// run the service every second, so its absence faults at the block line instead.
pub fn interval_config(settings: &SettingsTree) -> Result<(), SettingsError> {
    settings.reject_unknown(INTERVAL_KEYS, INTERVAL_REPEATABLE_KEYS)?;
    settings.require_present("every")
}

/// A validated `webhook` trigger configuration (ADR-0055): a service runs when an
/// authenticated inbound request for its `id` arrives.
///
/// The `id` is the **secret** (a capability URL): a request to the path carrying it
/// runs the trigger, and it is compared constant-time by the system adapter. `listen`
/// is the opaque `host:port` the shared server binds (config names no socket library —
/// the default `127.0.0.1:8787` is applied by the adapter, not here). `id_line`/`listen_line`
/// are carried so the app factory (which knows the service name) can attribute the
/// weak-id warning and a bad-`listen` fault to a usable `path:line`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebhookConfig {
    /// The capability-URL secret that routes and authenticates the request. Required,
    /// non-empty.
    pub id: String,
    /// Source line of the `id` setting, for the weak-id warning's `location()`.
    pub id_line: usize,
    /// The opaque `host:port` the shared server binds (`None` ⇒ the adapter's default).
    pub listen: Option<String>,
    /// Source line of the `listen` setting (or the block line when absent), for a
    /// bad-address fault's `location()`.
    pub listen_line: usize,
}

impl WebhookConfig {
    /// The floor below which an `id` is nudged as weak (ADR-0055). A capability URL's
    /// only defense is the id's unguessability, so a short id is effectively an
    /// unauthenticated trigger. 32 characters of random alphanumerics is ~190 bits —
    /// comfortably infeasible to enumerate. Kept here beside the grammar so the app
    /// factory that builds the warning does not re-encode the threshold (mirroring
    /// [`WatchConfig::DEFAULT_DEBOUNCE`]).
    pub const MIN_STRONG_ID_LEN: usize = 32;

    /// Whether the configured `id` is short enough to nudge as weak (`< 32` chars).
    /// Counts Unicode scalar values, not bytes, so a multi-byte id is judged by its
    /// visible length.
    pub fn is_weak_id(&self) -> bool {
        self.id.chars().count() < Self::MIN_STRONG_ID_LEN
    }
}

/// Validate a `webhook` trigger's settings into a [`WebhookConfig`], or report the first
/// bad setting (ADR-0055). `id` is a **required** scalar and must be non-empty (an empty
/// id would be an open door that any request runs); `listen` is an optional opaque
/// `host:port` scalar the adapter parses. A short-but-non-empty id is **not** a fault —
/// it still works — it earns the app factory's weak-id warning. **Hermetic**: no socket
/// is touched (the bind and its default live in the system adapter).
pub fn webhook_config(settings: &SettingsTree) -> Result<WebhookConfig, SettingsError> {
    settings.reject_unknown(WEBHOOK_KEYS, WEBHOOK_REPEATABLE_KEYS)?;
    let id = settings
        .scalar("id")
        .map_err(|_| {
            bad(
                "id",
                settings.block_line(),
                "setting `id` is required (the capability-URL secret that routes and \
                 authenticates the request)"
                    .to_string(),
            )
        })?
        .to_string();
    if id.is_empty() {
        return Err(bad(
            "id",
            setting_line(settings, "id"),
            "setting `id` must not be empty (an empty id is an open door any request runs)"
                .to_string(),
        ));
    }
    Ok(WebhookConfig {
        id,
        id_line: setting_line(settings, "id"),
        listen: settings.opt_scalar("listen").map(str::to_string),
        listen_line: setting_line(settings, "listen"),
    })
}

/// Parse the optional `events` flag-list into [`EventKindToken`]s (absent ⇒ empty,
/// meaning every kind). Each token must be a known event kind.
fn parse_events(settings: &SettingsTree) -> Result<Vec<EventKindToken>, SettingsError> {
    let tokens = settings.list("events");
    if tokens.is_empty() {
        return Ok(Vec::new());
    }
    let line = setting_line(settings, "events");
    let mut kinds = Vec::with_capacity(tokens.len());
    for tok in tokens {
        let kind = match tok.as_str() {
            "create" => EventKindToken::Create,
            "modify" => EventKindToken::Modify,
            "delete" => EventKindToken::Delete,
            other => {
                return Err(bad(
                    "events",
                    line,
                    format!(
                        "`{other}` is not an event kind ({})",
                        EVENT_TOKENS.join(" ")
                    ),
                ));
            }
        };
        if !kinds.contains(&kind) {
            kinds.push(kind);
        }
    }
    Ok(kinds)
}

/// Validate a `daily` trigger's settings into a [`DailyConfig`], or report the first
/// bad setting (ADR-0016 §7). The `at` list is required and each entry must be a
/// `"HH:MM"` time of day; `days` is an optional weekday flag-list; `timezone` is an
/// optional opaque string.
pub fn daily_config(settings: &SettingsTree) -> Result<DailyConfig, SettingsError> {
    settings.reject_unknown(DAILY_KEYS, DAILY_REPEATABLE_KEYS)?;
    let at = parse_times_of_day(settings, "at")?;
    require_non_empty(&at, "at", settings.block_line())?;
    Ok(DailyConfig {
        at,
        days: parse_days(settings)?,
        timezone: settings
            .opt_scalar("timezone")
            .unwrap_or_default()
            .to_string(),
    })
}

/// Validate an `hourly` trigger's settings into an [`HourlyConfig`], or report the
/// first bad setting (ADR-0016 §7). The `at` list is required and each entry must be
/// a `":MM"` minute past the hour; `between` is an optional `"HH:MM" "HH:MM"`
/// window; `days`/`timezone` as for `daily`.
pub fn hourly_config(settings: &SettingsTree) -> Result<HourlyConfig, SettingsError> {
    settings.reject_unknown(HOURLY_KEYS, HOURLY_REPEATABLE_KEYS)?;
    let at = parse_minutes_past_hour(settings, "at")?;
    require_non_empty(&at, "at", settings.block_line())?;
    Ok(HourlyConfig {
        at,
        between: parse_between(settings)?,
        days: parse_days(settings)?,
        timezone: settings
            .opt_scalar("timezone")
            .unwrap_or_default()
            .to_string(),
    })
}

/// Validate a `monthly` trigger's settings into a [`MonthlyConfig`], or report the
/// first bad setting (ADR-0048, ADR-0054). Mirrors [`daily_config`]: `at` is required
/// and each entry must be a `"HH:MM"` time of day; `day` is a required list of
/// days-of-month (`1..=31`, the `last` keyword, or an `<ordinal>-<weekday>` token);
/// `timezone` is an optional opaque string. Both `at` and the combined day set are
/// required and non-empty (a `monthly` with no run time, or no day-of-month, can never
/// run — a fault, not a default).
pub fn monthly_config(settings: &SettingsTree) -> Result<MonthlyConfig, SettingsError> {
    settings.reject_unknown(MONTHLY_KEYS, MONTHLY_REPEATABLE_KEYS)?;
    let at = parse_times_of_day(settings, "at")?;
    require_non_empty(&at, "at", settings.block_line())?;
    let DayTokens {
        days,
        last,
        ordinals,
    } = parse_days_of_month(settings)?;
    // The combined run set (numerics ∪ `last` ∪ ordinals) must be non-empty, like
    // `at`: a `monthly` with no day-of-month can never run.
    if days.is_empty() && !last && ordinals.is_empty() {
        return Err(bad(
            "day",
            settings.block_line(),
            "setting `day` is required and must list at least one day-of-month \
             (1..=31, `last`, or an ordinal weekday like `first-mon`/`first-weekday`)"
                .to_string(),
        ));
    }
    Ok(MonthlyConfig {
        at,
        days,
        last,
        ordinals,
        timezone: settings
            .opt_scalar("timezone")
            .unwrap_or_default()
            .to_string(),
        day_line: setting_line(settings, "day"),
    })
}

/// The three kinds of token a `monthly` `day` flag-list mixes, as parsed by
/// [`parse_days_of_month`]. The run set is their union (ADR-0054).
struct DayTokens {
    /// Numeric days-of-month, sorted and de-duplicated.
    days: Vec<u8>,
    /// Whether the bare `last` keyword was present.
    last: bool,
    /// Ordinal-weekday tokens, sorted and de-duplicated.
    ordinals: Vec<OrdinalDayToken>,
}

/// Parse the required `day` flag-list into its numeric / `last` / ordinal-weekday
/// parts. Each token is classified in order: the bare `last` keyword (⇒ set the flag),
/// a `1..=31` integer, then an `<ordinal>-<weekday>` word (ADR-0054). `0`, `>=32`, and
/// anything else are faults, each carrying an ADR-0004 §3 "did you mean …?" hint when a
/// plausible token is near. Numerics and ordinals are de-duplicated and sorted,
/// mirroring [`parse_days`].
fn parse_days_of_month(settings: &SettingsTree) -> Result<DayTokens, SettingsError> {
    let tokens = settings.list("day");
    let line = setting_line(settings, "day");
    let mut days: Vec<u8> = Vec::with_capacity(tokens.len());
    let mut ordinals: Vec<OrdinalDayToken> = Vec::new();
    let mut last = false;
    for tok in tokens {
        if tok == "last" {
            last = true;
            continue;
        }
        if let Some(day) = tok.parse::<u8>().ok().filter(|d| (1..=31).contains(d)) {
            if !days.contains(&day) {
                days.push(day);
            }
            continue;
        }
        let ordinal = parse_ordinal_day(&tok).ok_or_else(|| {
            let hint = match suggest_day_token(&tok) {
                Some(s) => format!("; did you mean `{s}`?"),
                None => String::new(),
            };
            bad(
                "day",
                line,
                format!(
                    "`{tok}` is not a day-of-month (1..=31, `last`, or an ordinal \
                     weekday like `first-mon`/`last-fri`/`first-weekday`){hint}"
                ),
            )
        })?;
        if !ordinals.contains(&ordinal) {
            ordinals.push(ordinal);
        }
    }
    days.sort_unstable();
    ordinals.sort_unstable();
    Ok(DayTokens {
        days,
        last,
        ordinals,
    })
}

/// Parse one canonical `<ordinal>-<half>` token (`first-mon`, `last-fri`,
/// `first-weekday`) — the **only** accepted spelling: lowercase word ordinal, hyphen,
/// then either a three-letter weekday abbreviation or the `weekday` class word, in that
/// order (ADR-0054, ADR-0078). The weekday vocabulary is [`WEEKDAY_TOKENS`], shared with
/// `daily`'s `days`, not a fork of it; the class vocabulary is [`DAY_CLASS_TOKENS`],
/// which that key deliberately does **not** share.
fn parse_ordinal_day(tok: &str) -> Option<OrdinalDayToken> {
    let (ord, half) = tok.split_once('-')?;
    let ordinal = match ORDINAL_TOKENS.iter().position(|o| *o == ord)? {
        0 => OrdinalToken::First,
        1 => OrdinalToken::Second,
        2 => OrdinalToken::Third,
        3 => OrdinalToken::Fourth,
        4 => OrdinalToken::Fifth,
        _ => OrdinalToken::Last,
    };
    let target = match WEEKDAY_TOKENS.iter().position(|w| *w == half) {
        Some(weekday) => DayTargetToken::Named(weekday as u8),
        None if DAY_CLASS_TOKENS.contains(&half) => DayTargetToken::Business,
        None => return None,
    };
    Some(OrdinalDayToken { ordinal, target })
}

/// The "did you mean …?" candidate for a rejected `day` token, or `None` when nothing
/// plausibly matches (the honest no-guess [`suggest::nearest`] documents).
///
/// A raw edit-distance call cannot serve this vocabulary: `1st-mon` is two edits from
/// the *valid* `last-mon` and `mon-first` / `first-monday` are out of its bound
/// entirely. So the token is classified **structurally** — halves are recognized in
/// either order, through the numeric (`1st`) and full-name (`monday`) spellings, and an
/// underscore is read as a hyphen — and only the per-half typo case (`frist-mon`) falls
/// back to `nearest`.
fn suggest_day_token(tok: &str) -> Option<String> {
    let norm = tok.to_ascii_lowercase().replace('_', "-");
    // A two-word class spelling (`first-business-day`, ADR-0078) is *three* parts after
    // the split and would fall straight into the no-shape arm, so it is folded onto the
    // one-word class before the split rather than given its own shape arm.
    let norm = DAY_CLASS_PHRASES
        .iter()
        .fold(norm, |acc, phrase| acc.replace(phrase, DAY_CLASS_TOKENS[0]));
    let parts: Vec<&str> = norm.split('-').collect();
    match parts[..] {
        [a, b] => {
            for (ord, wd) in [(a, b), (b, a)] {
                if let (Some(ord), Some(wd)) = (ordinal_like(ord), weekday_like(wd)) {
                    return Some(format!("{ord}-{wd}"));
                }
            }
            None
        }
        // A bare weekday (`day mon`) is the likeliest mistake of all — `daily`'s `days`
        // sits one section away in the docs — so it is nudged toward the first occurrence.
        // Spelled **exactly**: a fuzzy match here would read `lst` as the weekday `sat`
        // and hide the `last` the fallback below finds.
        [one] => weekday_word(one).map(|wd| format!("first-{wd}")),
        _ => None,
    }
    // Every hyphenated token is reachable structurally above, so the fallback only has
    // to cover the one bare word in the vocabulary (`lst` ⇒ `last`). Handing `nearest`
    // the ordinal words here would let it suggest a bare `first`, which is no token.
    .or_else(|| suggest::nearest(&norm, &["last"]))
}

/// The ordinal word `part` spells outright: itself, or its numeral form (`1st` ⇒
/// `first` — never accepted, only suggested). `None` when it is neither.
fn ordinal_word(part: &str) -> Option<&'static str> {
    let numeral = || ORDINAL_NUMERALS.iter().position(|n| *n == part);
    ORDINAL_TOKENS
        .iter()
        .position(|o| *o == part)
        .or_else(numeral)
        .map(|i| ORDINAL_TOKENS[i])
}

/// The weekday abbreviation — or class word — `part` spells outright: itself, its full
/// name (`monday` ⇒ `mon`), or a class alias (`workday` ⇒ `weekday`), none of the latter
/// two accepted, only suggested. `None` when it is none of them.
fn weekday_word(part: &str) -> Option<&'static str> {
    let full_name = || WEEKDAY_NAMES.iter().position(|n| *n == part);
    WEEKDAY_TOKENS
        .iter()
        .position(|w| *w == part)
        .or_else(full_name)
        .map(|i| WEEKDAY_TOKENS[i])
        .or_else(|| class_word(part))
}

/// The `weekday` class word `part` spells outright: the word itself, or one of the
/// [`DAY_CLASS_ALIASES`] (ADR-0078). `None` when it is neither.
fn class_word(part: &str) -> Option<&'static str> {
    (DAY_CLASS_TOKENS.contains(&part) || DAY_CLASS_ALIASES.contains(&part))
        .then_some(DAY_CLASS_TOKENS[0])
}

/// The canonical ordinal word `part` most likely means — [`ordinal_word`] widened by a
/// near typo (`frist` ⇒ `first`). `None` when it is not ordinal-shaped at all.
fn ordinal_like(part: &str) -> Option<&'static str> {
    ordinal_word(part).or_else(|| {
        let near = suggest::nearest(part, ORDINAL_TOKENS)?;
        ORDINAL_TOKENS.iter().find(|o| **o == near).copied()
    })
}

/// The canonical weekday abbreviation — or class word — `part` most likely means:
/// [`weekday_word`] widened by a near typo (`mo` ⇒ `mon`, `weekdy` ⇒ `weekday`). `None`
/// when it is neither shape. Searching both vocabularies at once is safe: `nearest`
/// bounds at two edits and takes the strict minimum, and `weekday` is four or more edits
/// from every entry in [`WEEKDAY_TOKENS`], so neither can be dragged onto the other.
fn weekday_like(part: &str) -> Option<&'static str> {
    weekday_word(part).or_else(|| {
        let candidates: Vec<&'static str> = WEEKDAY_TOKENS
            .iter()
            .chain(DAY_CLASS_TOKENS)
            .copied()
            .collect();
        let near = suggest::nearest(part, &candidates)?;
        candidates.into_iter().find(|w| *w == near)
    })
}

/// Read `key` as a list of `"HH:MM"` times, each parsed to minutes since midnight.
fn parse_times_of_day(settings: &SettingsTree, key: &str) -> Result<Vec<u32>, SettingsError> {
    let line = setting_line(settings, key);
    settings
        .list(key)
        .iter()
        .map(|s| {
            parse_hh_mm(s).ok_or_else(|| bad(key, line, format!("`{s}` is not a `HH:MM` time")))
        })
        .collect()
}

/// Read `key` as a list of `":MM"` minutes-past-the-hour (`0..=59`).
fn parse_minutes_past_hour(settings: &SettingsTree, key: &str) -> Result<Vec<u8>, SettingsError> {
    let line = setting_line(settings, key);
    settings
        .list(key)
        .iter()
        .map(|s| {
            parse_colon_minute(s).ok_or_else(|| {
                bad(
                    key,
                    line,
                    format!("`{s}` is not a `:MM` minute past the hour"),
                )
            })
        })
        .collect()
}

/// Parse the optional `between "HH:MM" "HH:MM"` window into `[start, end)` minutes.
/// Absent ⇒ `None`. A malformed time, the wrong number of bounds, or a non-ascending
/// window (start >= end) is a fault.
fn parse_between(settings: &SettingsTree) -> Result<Option<(u32, u32)>, SettingsError> {
    let items = settings.list("between");
    if items.is_empty() {
        return Ok(None);
    }
    let line = setting_line(settings, "between");
    if items.len() != 2 {
        return Err(bad(
            "between",
            line,
            "`between` expects two `HH:MM` times (start and end)".to_string(),
        ));
    }
    let start = parse_hh_mm(&items[0]).ok_or_else(|| {
        bad(
            "between",
            line,
            format!("`{}` is not a `HH:MM` time", items[0]),
        )
    })?;
    let end = parse_hh_mm(&items[1]).ok_or_else(|| {
        bad(
            "between",
            line,
            format!("`{}` is not a `HH:MM` time", items[1]),
        )
    })?;
    if start >= end {
        return Err(bad(
            "between",
            line,
            "`between` start must be before end".to_string(),
        ));
    }
    Ok(Some((start, end)))
}

/// Parse the optional `days` flag-list into Monday-first `0..=6` ordinals (absent ⇒
/// empty, meaning every day). Each token must be a known weekday abbreviation.
fn parse_days(settings: &SettingsTree) -> Result<Vec<u8>, SettingsError> {
    let tokens = settings.list("days");
    if tokens.is_empty() {
        return Ok(Vec::new());
    }
    let line = setting_line(settings, "days");
    let mut days = Vec::with_capacity(tokens.len());
    for tok in tokens {
        let idx = WEEKDAY_TOKENS
            .iter()
            .position(|w| *w == tok.as_str())
            .ok_or_else(|| {
                bad(
                    "days",
                    line,
                    format!("`{tok}` is not a weekday (mon tue wed thu fri sat sun)"),
                )
            })?;
        let ord = idx as u8;
        if !days.contains(&ord) {
            days.push(ord);
        }
    }
    Ok(days)
}

/// Reject the first `paths` entry starting with `~`. afkd expands no tilde anywhere,
/// so `~/.local/bin` is a literal directory named `~` under the service root and the
/// watch can never arm — silently, since a relative `paths` entry is perfectly legal.
/// `@{env:NAME}` (ADR-0056) is afkd's one spelling for a value out of the environment,
/// and the substitution pass runs before this, so a substituted `@{env:HOME}/…` is an
/// ordinary absolute path by the time it gets here.
///
/// Only a **leading** `~` faults: an interior one (`docs/backup~`) is an ordinary file
/// name. The suggestion echoes the entry with `~` swapped for `@{env:HOME}` when the
/// entry is `~` or `~/…`; a `~user/…` form names no path afkd could rewrite, so it
/// gets the generic spelling.
fn reject_leading_tilde(paths: &[String], line: usize) -> Result<(), SettingsError> {
    let Some(entry) = paths.iter().find(|p| p.starts_with('~')) else {
        return Ok(());
    };
    let suggestion = match entry.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => format!("@{{env:HOME}}{rest}"),
        _ => "@{env:HOME}/…".to_string(),
    };
    Err(bad(
        "paths",
        line,
        format!(
            "`{entry}` starts with `~`, which afkd never expands - write the path in \
             full, or `{suggestion}`; a directory genuinely named `~` is `./~`"
        ),
    ))
}

/// Reject an empty required list (`at`/`paths`) — a `daily`/`hourly` with no run
/// time, or a `fswatch` over no path, is a fault, not a default. `block_line` locates
/// the fault at the trigger block's opening brace when the key is absent (never `0`).
fn require_non_empty<T>(list: &[T], key: &str, block_line: usize) -> Result<(), SettingsError> {
    if list.is_empty() {
        Err(bad(
            key,
            block_line,
            format!("setting `{key}` is required and must list at least one time"),
        ))
    } else {
        Ok(())
    }
}

/// Parse a `"HH:MM"` time of day into minutes since midnight (`0..=1439`), or `None`
/// when malformed (wrong shape, non-numeric, or out of range).
fn parse_hh_mm(s: &str) -> Option<u32> {
    let (h, m) = s.split_once(':')?;
    if h.len() != 2 || m.len() != 2 {
        return None;
    }
    let hour: u32 = h.parse().ok()?;
    let minute: u32 = m.parse().ok()?;
    if hour > 23 || minute > 59 {
        return None;
    }
    Some(hour * 60 + minute)
}

/// Parse a `":MM"` minute-past-the-hour into `0..=59`, or `None` when malformed.
fn parse_colon_minute(s: &str) -> Option<u8> {
    let rest = s.strip_prefix(':')?;
    if rest.len() != 2 {
        return None;
    }
    let minute: u8 = rest.parse().ok()?;
    if minute > 59 {
        return None;
    }
    Some(minute)
}

/// The source line of `key`'s entry, or the **block line** when absent (never a
/// meaningless `0`) — for diagnostics that point at the setting, else its block.
fn setting_line(settings: &SettingsTree, key: &str) -> usize {
    settings
        .entries()
        .iter()
        .find(|e| e.key == key)
        .map_or_else(|| settings.block_line(), |e| e.line)
}

/// Build a [`SettingsError`] for `key` at `line` with `problem`.
fn bad(key: &str, line: usize, problem: String) -> SettingsError {
    SettingsError {
        key: key.to_string(),
        line,
        problem,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{SettingsEntry, SettingsValue};

    fn scalar(key: &str, v: &str) -> SettingsEntry {
        SettingsEntry {
            key: key.into(),
            line: 5,
            value: Some(SettingsValue::Scalar(v.into())),
            block: None,
        }
    }

    fn list(key: &str, items: &[&str]) -> SettingsEntry {
        SettingsEntry {
            key: key.into(),
            line: 5,
            value: Some(SettingsValue::List(
                items.iter().map(|s| s.to_string()).collect(),
            )),
            block: None,
        }
    }

    fn tree(entries: Vec<SettingsEntry>) -> SettingsTree {
        SettingsTree::from_entries(entries)
    }

    /// A duration declaration names a key its trigger actually recognizes, so a renamed key
    /// cannot leave a stale declaration behind. Both built-in pairs are checkable from
    /// here now that `interval` has a whitelist of its own — the vendor crates run the same
    /// test against their own `ALLOWED_KEYS`.
    #[test]
    fn watch_declares_a_duration_key_it_recognizes() {
        assert_eq!(FSWATCH_DURATION_KEYS, ["debounce"]);
        assert!(FSWATCH_DURATION_KEYS
            .iter()
            .all(|k| FSWATCH_KEYS.contains(k)));
        assert_eq!(INTERVAL_DURATION_KEYS, ["every"]);
        assert!(INTERVAL_DURATION_KEYS
            .iter()
            .all(|k| INTERVAL_KEYS.contains(k)));
    }

    /// `catch_up` is declared by exactly the four **time** kinds — the ones that can make
    /// a missed run up — and by no other, so every other kind rejects it for free through
    /// its own whitelist (with a hint where there is a candidate to suggest).
    #[test]
    fn catch_up_is_declared_by_the_four_time_kinds_and_no_other() {
        for keys in [INTERVAL_KEYS, DAILY_KEYS, HOURLY_KEYS, MONTHLY_KEYS] {
            assert!(keys.contains(&"catch_up"), "a time kind declares catch_up");
        }
        for keys in [FSWATCH_KEYS, WEBHOOK_KEYS, MANUAL_KEYS] {
            assert!(
                !keys.contains(&"catch_up"),
                "only a time kind may declare catch_up",
            );
        }
    }

    /// The `interval` reject seam (ADR-0069's removal of its silent-ignore leniency): the
    /// two real keys pass, and a misspelling of either is a load error naming the key with
    /// a "did you mean …?" hint — the whole point of the whitelist, since a swallowed
    /// `catch_upp` would leave the service on the old behaviour it asked to leave.
    #[test]
    fn interval_rejects_an_unknown_key_with_a_hint() {
        interval_config(&tree(vec![
            scalar("every", "24h"),
            scalar("catch_up", "yes"),
        ]))
        .expect("every + catch_up are the interval vocabulary");
        // `every` is required: an empty block, or one setting only `catch_up`, faults on
        // the missing key rather than running every second.
        for settings in [Vec::new(), vec![scalar("catch_up", "yes")]] {
            let err = interval_config(&tree(settings)).expect_err("every is required");
            assert_eq!(err.key, "every");
            assert!(
                err.problem.contains("missing required setting"),
                "the fault names the missing key; got {}",
                err.problem
            );
        }

        let err = interval_config(&tree(vec![
            scalar("every", "24h"),
            scalar("catch_upp", "yes"),
        ]))
        .expect_err("a misspelled catch_up is a load error");
        assert_eq!(err.key, "catch_upp");
        assert!(
            err.problem.contains("did you mean `catch_up`"),
            "the hint names the real key; got {}",
            err.problem
        );

        let err = interval_config(&tree(vec![scalar("evry", "24h")]))
            .expect_err("a misspelled every is a load error");
        assert!(
            err.problem.contains("did you mean `every`"),
            "the hint names the real key; got {}",
            err.problem
        );
    }

    /// `interval` declares **no** repeatable key, so the card's `every 1h; every 5m`
    /// is a load error rather than a service that silently runs hourly. The fault
    /// names the key, the repeat's line, and the line that already set it.
    #[test]
    fn a_repeated_every_is_rejected() {
        let mut hourly = scalar("every", "1h");
        hourly.line = 7;
        let mut catch_up = scalar("catch_up", "yes");
        catch_up.line = 8;
        let mut five_minutely = scalar("every", "5m");
        five_minutely.line = 9;
        let err = interval_config(&tree(vec![hourly, catch_up, five_minutely]))
            .expect_err("a repeated `every` is a load error");
        assert_eq!(err.key, "every");
        assert_eq!(err.line, 9, "the repeat's line — the one to delete");
        assert_eq!(
            err.problem,
            "setting `every` is set more than once (line 7 already set it); keep one"
        );
    }

    // --- HH:MM / :MM parsing -----------------------------------------------

    #[test]
    fn hh_mm_parses_valid_times() {
        assert_eq!(parse_hh_mm("00:00"), Some(0));
        assert_eq!(parse_hh_mm("09:00"), Some(540));
        assert_eq!(parse_hh_mm("13:30"), Some(810));
        assert_eq!(parse_hh_mm("23:59"), Some(1439));
    }

    #[test]
    fn hh_mm_rejects_malformed() {
        assert_eq!(parse_hh_mm("9:00"), None); // not zero-padded
        assert_eq!(parse_hh_mm("24:00"), None); // hour out of range
        assert_eq!(parse_hh_mm("09:60"), None); // minute out of range
        assert_eq!(parse_hh_mm("0900"), None); // no colon
        assert_eq!(parse_hh_mm("ab:cd"), None); // non-numeric
        assert_eq!(parse_hh_mm("09:00:00"), None); // extra field
    }

    #[test]
    fn colon_minute_parses_and_rejects() {
        assert_eq!(parse_colon_minute(":00"), Some(0));
        assert_eq!(parse_colon_minute(":15"), Some(15));
        assert_eq!(parse_colon_minute(":59"), Some(59));
        assert_eq!(parse_colon_minute(":60"), None); // out of range
        assert_eq!(parse_colon_minute("15"), None); // missing colon
        assert_eq!(parse_colon_minute(":5"), None); // not zero-padded
        assert_eq!(parse_colon_minute(":ab"), None); // non-numeric
    }

    // --- daily -------------------------------------------------------------

    #[test]
    fn daily_reads_at_days_and_timezone() {
        let cfg = daily_config(&tree(vec![
            list("at", &["09:00", "13:30", "17:00"]),
            list("days", &["mon", "tue", "wed", "thu", "fri"]),
            scalar("timezone", "Asia/Tokyo"),
        ]))
        .expect("valid daily");
        assert_eq!(cfg.at, vec![540, 810, 1020]);
        assert_eq!(cfg.days, vec![0, 1, 2, 3, 4]);
        assert_eq!(cfg.timezone, "Asia/Tokyo");
    }

    #[test]
    fn daily_single_at_reads_as_one_element() {
        let cfg = daily_config(&tree(vec![scalar("at", "02:00")])).expect("valid");
        assert_eq!(cfg.at, vec![120]);
        assert!(cfg.days.is_empty()); // default: every day
        assert!(cfg.timezone.is_empty());
    }

    #[test]
    fn daily_requires_at() {
        let err = daily_config(&tree(vec![scalar("timezone", "UTC")])).unwrap_err();
        assert_eq!(err.key, "at");
        assert!(err.problem.contains("required"), "{}", err.problem);
    }

    #[test]
    fn daily_rejects_a_bad_time() {
        let err = daily_config(&tree(vec![list("at", &["09:00", "25:00"])])).unwrap_err();
        assert_eq!(err.key, "at");
        assert!(err.problem.contains("HH:MM"), "{}", err.problem);
        assert_eq!(err.line, 5);
    }

    #[test]
    fn daily_rejects_a_bad_weekday() {
        let err = daily_config(&tree(vec![
            scalar("at", "09:00"),
            list("days", &["mon", "funday"]),
        ]))
        .unwrap_err();
        assert_eq!(err.key, "days");
        assert!(err.problem.contains("weekday"), "{}", err.problem);
    }

    #[test]
    fn daily_rejects_an_unknown_key() {
        let err = daily_config(&tree(vec![scalar("at", "09:00"), scalar("att", "x")])).unwrap_err();
        assert_eq!(err.key, "att");
        assert!(err.problem.contains("did you mean `at`"), "{}", err.problem);
    }

    #[test]
    fn daily_dedupes_repeated_days() {
        let cfg = daily_config(&tree(vec![
            scalar("at", "09:00"),
            list("days", &["mon", "mon", "tue"]),
        ]))
        .expect("valid");
        assert_eq!(cfg.days, vec![0, 1]);
    }

    // --- monthly -----------------------------------------------------------

    #[test]
    fn monthly_reads_day_at_and_timezone() {
        let cfg = monthly_config(&tree(vec![
            list("day", &["1", "15", "last"]),
            list("at", &["09:00", "17:00"]),
            scalar("timezone", "Asia/Kolkata"),
        ]))
        .expect("valid monthly");
        assert_eq!(cfg.days, vec![1, 15]);
        assert!(cfg.last);
        assert_eq!(cfg.at, vec![540, 1020]);
        assert_eq!(cfg.timezone, "Asia/Kolkata");
    }

    #[test]
    fn monthly_dedupes_and_sorts_days() {
        let cfg = monthly_config(&tree(vec![
            list("day", &["5", "1", "5"]),
            scalar("at", "09:00"),
        ]))
        .expect("valid");
        assert_eq!(cfg.days, vec![1, 5]);
        assert!(!cfg.last);
    }

    #[test]
    fn monthly_requires_at() {
        let err = monthly_config(&tree(vec![scalar("day", "1")])).unwrap_err();
        assert_eq!(err.key, "at");
        assert!(err.problem.contains("required"), "{}", err.problem);
    }

    #[test]
    fn monthly_requires_day() {
        let err = monthly_config(&tree(vec![scalar("at", "09:00")])).unwrap_err();
        assert_eq!(err.key, "day");
        assert!(err.problem.contains("required"), "{}", err.problem);
    }

    #[test]
    fn monthly_rejects_an_unknown_key() {
        let err = monthly_config(&tree(vec![
            scalar("day", "1"),
            scalar("at", "09:00"),
            scalar("dya", "x"),
        ]))
        .unwrap_err();
        assert_eq!(err.key, "dya");
        assert!(
            err.problem.contains("did you mean `day`"),
            "{}",
            err.problem
        );
    }

    #[test]
    fn monthly_accepts_day_31() {
        // An overshoot day is legal at parse time (it warns, but does not fault).
        let cfg = monthly_config(&tree(vec![scalar("day", "31"), scalar("at", "09:00")]))
            .expect("day 31 parses");
        assert_eq!(cfg.days, vec![31]);
        assert_eq!(cfg.overshoot_days(), vec![31]);
    }

    #[test]
    fn monthly_rejects_day_0_and_32() {
        let zero =
            monthly_config(&tree(vec![scalar("day", "0"), scalar("at", "09:00")])).unwrap_err();
        assert_eq!(zero.key, "day");
        assert!(zero.problem.contains("day-of-month"), "{}", zero.problem);
        let over =
            monthly_config(&tree(vec![scalar("day", "32"), scalar("at", "09:00")])).unwrap_err();
        assert_eq!(over.key, "day");
        assert!(over.problem.contains("day-of-month"), "{}", over.problem);
    }

    #[test]
    fn monthly_rejects_garbage_day() {
        let err = monthly_config(&tree(vec![
            scalar("day", "eleventh"),
            scalar("at", "09:00"),
        ]))
        .unwrap_err();
        assert_eq!(err.key, "day");
    }

    #[test]
    fn monthly_last_alone_parses() {
        // `day last` with no numerics: the combined set is non-empty, and there is no
        // overshoot (`last` never warns).
        let cfg = monthly_config(&tree(vec![scalar("day", "last"), scalar("at", "09:00")]))
            .expect("day last parses");
        assert!(cfg.days.is_empty());
        assert!(cfg.last);
        assert!(cfg.overshoot_days().is_empty());
    }

    #[test]
    fn monthly_carries_the_day_line() {
        let cfg =
            monthly_config(&tree(vec![scalar("day", "31"), scalar("at", "09:00")])).expect("valid");
        assert_eq!(cfg.day_line, 5); // the test `scalar`/`list` helpers stamp line 5
    }

    // --- monthly ordinal weekdays (ADR-0054) -------------------------------

    /// Shorthand for the token an `<ordinal>-<weekday>` word parses to.
    fn ord(ordinal: OrdinalToken, weekday: u8) -> OrdinalDayToken {
        OrdinalDayToken {
            ordinal,
            target: DayTargetToken::Named(weekday),
        }
    }

    /// Shorthand for the token an `<ordinal>-weekday` **class** word parses to.
    fn ord_class(ordinal: OrdinalToken) -> OrdinalDayToken {
        OrdinalDayToken {
            ordinal,
            target: DayTargetToken::Business,
        }
    }

    /// Every ordinal word × a weekday round-trips through the parser and back out
    /// through the canonical `token()` spelling.
    #[test]
    fn monthly_parses_every_ordinal_weekday() {
        let cfg = monthly_config(&tree(vec![
            list(
                "day",
                &[
                    "first-mon",
                    "second-tue",
                    "third-wed",
                    "fourth-thu",
                    "fifth-fri",
                    "last-sat",
                ],
            ),
            scalar("at", "09:00"),
        ]))
        .expect("valid monthly");
        assert_eq!(
            cfg.ordinals,
            vec![
                ord(OrdinalToken::First, 0),
                ord(OrdinalToken::Second, 1),
                ord(OrdinalToken::Third, 2),
                ord(OrdinalToken::Fourth, 3),
                ord(OrdinalToken::Fifth, 4),
                ord(OrdinalToken::Last, 5),
            ]
        );
        let spelled: Vec<String> = cfg.ordinals.iter().map(OrdinalDayToken::token).collect();
        assert_eq!(
            spelled,
            vec![
                "first-mon",
                "second-tue",
                "third-wed",
                "fourth-thu",
                "fifth-fri",
                "last-sat",
            ]
        );
        // `sun` is the one weekday the round-trip above misses (six ordinals, seven days).
        let sunday = monthly_config(&tree(vec![
            scalar("day", "first-sun"),
            scalar("at", "09:00"),
        ]))
        .expect("valid");
        assert_eq!(sunday.ordinals, vec![ord(OrdinalToken::First, 6)]);
    }

    #[test]
    fn monthly_mixes_numerics_last_and_ordinals() {
        let cfg = monthly_config(&tree(vec![
            list("day", &["1", "last", "first-mon", "last-fri"]),
            scalar("at", "09:00"),
        ]))
        .expect("valid monthly");
        assert_eq!(cfg.days, vec![1]);
        assert!(cfg.last);
        assert_eq!(
            cfg.ordinals,
            vec![ord(OrdinalToken::First, 0), ord(OrdinalToken::Last, 4)]
        );
    }

    /// Ordinals sort by their declaration order (`First < … < Fifth < Last`) and
    /// de-duplicate, exactly as the numeric days do.
    #[test]
    fn monthly_dedupes_and_sorts_ordinals() {
        let cfg = monthly_config(&tree(vec![
            list("day", &["last-fri", "first-mon", "last-fri"]),
            scalar("at", "09:00"),
        ]))
        .expect("valid");
        assert_eq!(
            cfg.ordinals,
            vec![ord(OrdinalToken::First, 0), ord(OrdinalToken::Last, 4)]
        );
    }

    /// Only `fifth-*` overshoots. `first`…`fourth` always occur and `last-<wd>`
    /// always exists, so neither is reported.
    #[test]
    fn monthly_only_fifth_ordinals_overshoot() {
        let quiet = monthly_config(&tree(vec![
            list(
                "day",
                &[
                    "first-mon",
                    "second-mon",
                    "third-mon",
                    "fourth-mon",
                    "last-fri",
                ],
            ),
            scalar("at", "09:00"),
        ]))
        .expect("valid");
        assert!(quiet.overshoot_ordinals().is_empty());

        let loud = monthly_config(&tree(vec![
            list("day", &["fifth-mon", "first-tue", "fifth-fri"]),
            scalar("at", "09:00"),
        ]))
        .expect("valid");
        assert_eq!(loud.overshoot_ordinals(), vec!["fifth-mon", "fifth-fri"]);
    }

    /// An ordinal alone satisfies the required-non-empty day set (no numerics, no `last`).
    #[test]
    fn monthly_an_ordinal_alone_satisfies_the_required_day_set() {
        let cfg = monthly_config(&tree(vec![
            scalar("day", "last-fri"),
            scalar("at", "09:00"),
        ]))
        .expect("day last-fri parses");
        assert!(cfg.days.is_empty());
        assert!(!cfg.last);
        assert_eq!(cfg.ordinals, vec![ord(OrdinalToken::Last, 4)]);
    }

    /// A pre-ADR-0054 numeric config carries no ordinals and no ordinal overshoot —
    /// `day 1 15 last` behaves exactly as it did.
    #[test]
    fn monthly_numeric_only_config_has_no_ordinals() {
        let cfg = monthly_config(&tree(vec![
            list("day", &["1", "15", "last"]),
            scalar("at", "09:00"),
        ]))
        .expect("valid");
        assert!(cfg.ordinals.is_empty());
        assert!(cfg.overshoot_ordinals().is_empty());
        assert!(cfg.overshoot_days().is_empty());
    }

    /// The required-`day` message names the ordinal form alongside the numerics/`last`.
    #[test]
    fn monthly_required_day_message_names_the_ordinal_form() {
        let err = monthly_config(&tree(vec![scalar("at", "09:00")])).unwrap_err();
        assert!(err.problem.contains("first-mon"), "{}", err.problem);
    }

    /// The spelling is one way only. Each rejected spelling faults **and** earns a
    /// "did you mean …?" hint naming the valid token — the numeral form, the swapped
    /// order, the full weekday name, an underscore, and a plain typo. The base message
    /// keeps the `day-of-month` substring the CLI e2e pins.
    #[test]
    fn monthly_rejects_every_misspelled_ordinal_with_a_hint() {
        for spelling in [
            "1st-mon",
            "mon-first",
            "first-monday",
            "first_mon",
            "frist-mon",
            "mon",
        ] {
            let err = monthly_config(&tree(vec![scalar("day", spelling), scalar("at", "09:00")]))
                .unwrap_err();
            assert_eq!(err.key, "day");
            assert!(
                err.problem.contains("day-of-month"),
                "{spelling}: {}",
                err.problem
            );
            assert!(
                err.problem.contains("did you mean `first-mon`?"),
                "{spelling}: {}",
                err.problem
            );
        }
    }

    /// A wild token earns **no** guess — the honest-no-suggestion property `suggest.rs`
    /// documents — while a near-miss on the one bare word still resolves to `last`.
    #[test]
    fn monthly_suggests_nothing_for_a_wild_day_token() {
        let wild =
            monthly_config(&tree(vec![scalar("day", "xyzzy"), scalar("at", "09:00")])).unwrap_err();
        assert!(!wild.problem.contains("did you mean"), "{}", wild.problem);

        let near =
            monthly_config(&tree(vec![scalar("day", "lst"), scalar("at", "09:00")])).unwrap_err();
        assert!(
            near.problem.contains("did you mean `last`?"),
            "{}",
            near.problem
        );
    }

    /// An out-of-range numeric keeps the numeric fault, unchanged and unhinted: `32`/`0`
    /// are not ordinal-shaped, so the structural suggester declines them.
    #[test]
    fn monthly_out_of_range_numerics_carry_no_ordinal_hint() {
        for spelling in ["0", "32"] {
            let err = monthly_config(&tree(vec![scalar("day", spelling), scalar("at", "09:00")]))
                .unwrap_err();
            assert!(
                err.problem.contains("day-of-month") && !err.problem.contains("did you mean"),
                "{spelling}: {}",
                err.problem
            );
        }
    }

    /// A hyphenated token whose halves are individually meaningless is rejected without a
    /// guess (`parse_ordinal_day` sees no `-`-split match, the suggester none either).
    #[test]
    fn monthly_rejects_an_unknown_ordinal_or_weekday_half() {
        let bad_wd = monthly_config(&tree(vec![
            scalar("day", "first-xyz"),
            scalar("at", "09:00"),
        ]))
        .unwrap_err();
        assert!(
            !bad_wd.problem.contains("did you mean"),
            "{}",
            bad_wd.problem
        );
        let bad_ord = monthly_config(&tree(vec![
            scalar("day", "sixth-mon"),
            scalar("at", "09:00"),
        ]))
        .unwrap_err();
        assert_eq!(bad_ord.key, "day");
    }

    // --- monthly weekday class (ADR-0078) ----------------------------------

    /// Every ordinal word × the `weekday` class parses, and each round-trips back
    /// out through the canonical `token()` spelling — the one seam the overshoot warning
    /// and the suggester both render through.
    #[test]
    fn monthly_parses_the_weekday_class() {
        let cfg = monthly_config(&tree(vec![
            list(
                "day",
                &[
                    "first-weekday",
                    "second-weekday",
                    "third-weekday",
                    "fourth-weekday",
                    "fifth-weekday",
                    "last-weekday",
                ],
            ),
            scalar("at", "09:00"),
        ]))
        .expect("valid monthly");
        assert_eq!(
            cfg.ordinals,
            vec![
                ord_class(OrdinalToken::First),
                ord_class(OrdinalToken::Second),
                ord_class(OrdinalToken::Third),
                ord_class(OrdinalToken::Fourth),
                ord_class(OrdinalToken::Fifth),
                ord_class(OrdinalToken::Last),
            ]
        );
        let spelled: Vec<String> = cfg.ordinals.iter().map(OrdinalDayToken::token).collect();
        assert_eq!(
            spelled,
            vec![
                "first-weekday",
                "second-weekday",
                "third-weekday",
                "fourth-weekday",
                "fifth-weekday",
                "last-weekday",
            ]
        );
    }

    /// The class mixes freely with the other three token kinds in one
    /// list, each landing in its own field, sorted and de-duplicated. `last`, `last-fri`
    /// and `last-weekday` are three **different** tokens (ADR-0078 §6) and all survive.
    #[test]
    fn monthly_mixes_the_class_with_numerics_last_and_named_ordinals() {
        let cfg = monthly_config(&tree(vec![
            list(
                "day",
                &[
                    "last-weekday",
                    "1",
                    "first-weekday",
                    "last",
                    "first-mon",
                    "last-fri",
                    "first-weekday",
                ],
            ),
            scalar("at", "09:00"),
        ]))
        .expect("valid monthly");
        assert_eq!(cfg.days, vec![1]);
        assert!(cfg.last);
        // Named halves sort before the class at the same ordinal (`DayTargetToken`'s
        // declaration order), and the repeated `first-weekday` appears once.
        assert_eq!(
            cfg.ordinals,
            vec![
                ord(OrdinalToken::First, 0),
                ord_class(OrdinalToken::First),
                ord(OrdinalToken::Last, 4),
                ord_class(OrdinalToken::Last),
            ]
        );
    }

    /// `fifth-weekday` is **exempt** from the ordinal overshoot — every
    /// month holds 20 business days, so it always runs (ADR-0078 §5.3). Asserted over a
    /// **mixed** list, so a filter widened to exempt everything would fail here too.
    #[test]
    fn weekday_class_is_exempt_from_the_ordinal_overshoot() {
        let mixed = monthly_config(&tree(vec![
            list("day", &["fifth-mon", "fifth-weekday", "fifth-sun"]),
            scalar("at", "09:00"),
        ]))
        .expect("valid");
        assert_eq!(mixed.overshoot_ordinals(), vec!["fifth-mon", "fifth-sun"]);

        // A class-only list warns about nothing at all, at any ordinal.
        let quiet = monthly_config(&tree(vec![
            list("day", &["fifth-weekday", "last-weekday", "first-weekday"]),
            scalar("at", "09:00"),
        ]))
        .expect("valid");
        assert!(quiet.overshoot_ordinals().is_empty());
    }

    /// The class spelling is one way only. Every near-miss faults on `day`, keeps
    /// the `day-of-month` substring the CLI e2e pins, and carries a hint naming
    /// `first-weekday` — the numeral ordinal, the swapped halves, an underscore, a
    /// per-half typo, both two-word phrasings, every never-accepted alias, and the bare
    /// class word.
    #[test]
    fn monthly_rejects_every_misspelled_weekday_class_with_a_hint() {
        for spelling in [
            "first-workday",
            "first-weekdays",
            "first-business-day",
            "first-working-day",
            "first_business_day",
            "first-workdays",
            "first-workingday",
            "first-businessday",
            "first-bizday",
            "1st-weekday",
            "weekday-first",
            "first_weekday",
            "frist-weekday",
            "first-weekdy",
            "weekday",
            "workday",
        ] {
            let err = monthly_config(&tree(vec![scalar("day", spelling), scalar("at", "09:00")]))
                .unwrap_err();
            assert_eq!(err.key, "day");
            assert!(
                err.problem.contains("day-of-month"),
                "{spelling}: {}",
                err.problem
            );
            assert!(
                err.problem.contains("did you mean `first-weekday`?"),
                "{spelling}: {}",
                err.problem
            );
        }
    }

    /// The class word cannot be dragged onto a named weekday, or a named weekday onto
    /// it: `nearest` bounds at two edits and `weekday` is four or more from every entry
    /// in `WEEKDAY_TOKENS`. So a `wed` typo still resolves to `wed`, and the class's own
    /// typos still resolve to the class.
    #[test]
    fn a_weekday_typo_is_never_dragged_onto_the_class() {
        for (spelling, expected) in [
            ("first-wd", "first-wed"),
            ("first-wesd", "first-wed"),
            ("first-weeday", "first-weekday"),
            ("first-weekay", "first-weekday"),
        ] {
            let err = monthly_config(&tree(vec![scalar("day", spelling), scalar("at", "09:00")]))
                .unwrap_err();
            assert!(
                err.problem.contains(&format!("did you mean `{expected}`?")),
                "{spelling}: {}",
                err.problem
            );
        }
    }

    /// The class word did **not** leak into the shared weekday vocabulary — `daily`
    /// and `hourly` reject `days weekday` with their own unchanged text, because
    /// `DAY_CLASS_TOKENS` is a separate list from `WEEKDAY_TOKENS` (ADR-0078 §5.2).
    #[test]
    fn daily_and_hourly_reject_the_monthly_weekday_class() {
        let daily = daily_config(&tree(vec![
            scalar("at", "09:00"),
            scalar("days", "weekday"),
        ]))
        .unwrap_err();
        assert_eq!(daily.key, "days");
        assert!(
            daily
                .problem
                .contains("`weekday` is not a weekday (mon tue wed thu fri sat sun)"),
            "{}",
            daily.problem
        );

        let hourly =
            hourly_config(&tree(vec![scalar("at", ":15"), scalar("days", "weekday")])).unwrap_err();
        assert_eq!(hourly.key, "days");
        assert!(
            hourly.problem.contains("is not a weekday"),
            "{}",
            hourly.problem
        );
    }

    /// The required-`day` message names the class beside the named ordinal form, so an
    /// empty `monthly` block points at both halves of the vocabulary.
    #[test]
    fn monthly_required_day_message_names_the_class() {
        let err = monthly_config(&tree(vec![scalar("at", "09:00")])).unwrap_err();
        assert!(err.problem.contains("first-weekday"), "{}", err.problem);
    }

    // --- hourly ------------------------------------------------------------

    #[test]
    fn hourly_reads_at_between_days_and_timezone() {
        let cfg = hourly_config(&tree(vec![
            list("at", &[":15", ":45"]),
            list("between", &["08:00", "20:00"]),
            list("days", &["sat", "sun"]),
            scalar("timezone", "UTC"),
        ]))
        .expect("valid hourly");
        assert_eq!(cfg.at, vec![15, 45]);
        assert_eq!(cfg.between, Some((480, 1200)));
        assert_eq!(cfg.days, vec![5, 6]);
        assert_eq!(cfg.timezone, "UTC");
    }

    #[test]
    fn hourly_without_between_is_all_day() {
        let cfg = hourly_config(&tree(vec![scalar("at", ":00")])).expect("valid");
        assert_eq!(cfg.at, vec![0]);
        assert_eq!(cfg.between, None);
    }

    #[test]
    fn hourly_requires_at() {
        let err = hourly_config(&tree(vec![list("between", &["08:00", "20:00"])])).unwrap_err();
        assert_eq!(err.key, "at");
    }

    #[test]
    fn hourly_rejects_a_bad_minute() {
        let err = hourly_config(&tree(vec![list("at", &[":15", ":99"])])).unwrap_err();
        assert_eq!(err.key, "at");
        assert!(err.problem.contains(":MM"), "{}", err.problem);
    }

    #[test]
    fn hourly_between_needs_two_times() {
        let err = hourly_config(&tree(vec![
            scalar("at", ":15"),
            list("between", &["08:00"]),
        ]))
        .unwrap_err();
        assert_eq!(err.key, "between");
        assert!(err.problem.contains("two"), "{}", err.problem);
    }

    #[test]
    fn hourly_between_must_be_ascending() {
        let err = hourly_config(&tree(vec![
            scalar("at", ":15"),
            list("between", &["20:00", "08:00"]),
        ]))
        .unwrap_err();
        assert_eq!(err.key, "between");
        assert!(err.problem.contains("before end"), "{}", err.problem);
    }

    #[test]
    fn hourly_between_rejects_a_bad_time() {
        let err = hourly_config(&tree(vec![
            scalar("at", ":15"),
            list("between", &["08:00", "bad"]),
        ]))
        .unwrap_err();
        assert_eq!(err.key, "between");
        assert!(err.problem.contains("HH:MM"), "{}", err.problem);
    }

    #[test]
    fn hourly_between_rejects_a_bad_start_time() {
        let err = hourly_config(&tree(vec![
            scalar("at", ":15"),
            list("between", &["nope", "20:00"]),
        ]))
        .unwrap_err();
        assert_eq!(err.key, "between");
    }

    /// `between` is a **window**, not a sequence: two windows can never compose one
    /// legal window, so it is left out of [`HOURLY_REPEATABLE_KEYS`] and a repeat is
    /// caught by name, at the line to delete — rather than surfacing downstream as
    /// `parse_between` complaining that four times are not two.
    #[test]
    fn a_repeated_between_is_rejected() {
        let mut morning = list("between", &["09:00", "13:00"]);
        morning.line = 12;
        let mut evening = list("between", &["19:00", "23:00"]);
        evening.line = 13;
        let err = hourly_config(&tree(vec![scalar("at", ":15"), morning, evening])).unwrap_err();
        assert_eq!(err.key, "between");
        assert_eq!(
            err.problem,
            "setting `between` is set more than once (line 12 already set it); keep one"
        );
        assert_eq!(err.line, 13, "the repeat's line — the one to delete");
    }

    /// The other side of `hourly`'s cardinality: `at` and `days` **are** sequences,
    /// so an operator may split them across lines and every occurrence is read.
    #[test]
    fn a_repeated_at_is_still_read() {
        let mut opening = list("at", &[":00", ":15"]);
        opening.line = 12;
        let mut closing = scalar("at", ":45");
        closing.line = 13;
        let mut weekdays = scalar("days", "mon");
        weekdays.line = 14;
        let mut weekend = list("days", &["sat", "sun"]);
        weekend.line = 15;
        let cfg = hourly_config(&tree(vec![opening, closing, weekdays, weekend])).unwrap();
        assert_eq!(cfg.at, vec![0, 15, 45]);
        assert_eq!(cfg.days, vec![0, 5, 6]);
    }

    #[test]
    fn hourly_rejects_an_unknown_key() {
        let err =
            hourly_config(&tree(vec![scalar("at", ":15"), scalar("betwen", "x")])).unwrap_err();
        assert_eq!(err.key, "betwen");
        assert!(
            err.problem.contains("did you mean `between`"),
            "{}",
            err.problem
        );
    }

    // --- watch -------------------------------------------------------------

    #[test]
    fn watch_reads_paths_events_glob_ignore_and_debounce() {
        let cfg = fswatch_config(&tree(vec![
            list("paths", &["content", "assets", "config.toml"]),
            list("events", &["create", "modify", "delete"]),
            list("glob", &["**/*.md", "**/*.scss"]),
            list("ignore", &[".git", "node_modules", "*.tmp"]),
            scalar("debounce", "500ms"),
        ]))
        .expect("valid watch");
        assert_eq!(cfg.paths, vec!["content", "assets", "config.toml"]);
        assert_eq!(
            cfg.events,
            vec![
                EventKindToken::Create,
                EventKindToken::Modify,
                EventKindToken::Delete
            ]
        );
        assert_eq!(cfg.glob, vec!["**/*.md", "**/*.scss"]);
        assert_eq!(cfg.ignore, vec![".git", "node_modules", "*.tmp"]);
        assert_eq!(cfg.debounce, std::time::Duration::from_millis(500));
    }

    #[test]
    fn watch_defaults_events_glob_ignore_and_debounce() {
        // Only `paths` given: events/glob/ignore default empty (= all/everything/none)
        // and debounce defaults to 500ms.
        let cfg = fswatch_config(&tree(vec![scalar("paths", "content")])).expect("valid");
        assert_eq!(cfg.paths, vec!["content"]);
        assert!(cfg.events.is_empty());
        assert!(cfg.glob.is_empty());
        assert!(cfg.ignore.is_empty());
        assert_eq!(cfg.debounce, WatchConfig::DEFAULT_DEBOUNCE);
    }

    #[test]
    fn watch_requires_paths() {
        let err = fswatch_config(&tree(vec![scalar("debounce", "1s")])).unwrap_err();
        assert_eq!(err.key, "paths");
        assert!(err.problem.contains("required"), "{}", err.problem);
    }

    #[test]
    fn watch_rejects_a_bad_event_kind() {
        let err = fswatch_config(&tree(vec![
            scalar("paths", "content"),
            list("events", &["create", "touch"]),
        ]))
        .unwrap_err();
        assert_eq!(err.key, "events");
        assert!(err.problem.contains("event kind"), "{}", err.problem);
    }

    #[test]
    fn watch_dedupes_repeated_events() {
        let cfg = fswatch_config(&tree(vec![
            scalar("paths", "content"),
            list("events", &["modify", "modify", "create"]),
        ]))
        .expect("valid");
        assert_eq!(
            cfg.events,
            vec![EventKindToken::Modify, EventKindToken::Create]
        );
    }

    #[test]
    fn watch_rejects_a_bad_debounce() {
        let err = fswatch_config(&tree(vec![
            scalar("paths", "content"),
            scalar("debounce", "soon"),
        ]))
        .unwrap_err();
        assert_eq!(err.key, "debounce");
        assert!(err.problem.contains("duration"), "{}", err.problem);
    }

    /// A `debounce` that is present but not a single scalar — a two-atom list
    /// (`debounce 1s 2s`) or a block (`debounce { … }`) — is a fault, not a silent
    /// fall-back to [`WatchConfig::DEFAULT_DEBOUNCE`]. The reader keys off *presence*,
    /// so a shape it cannot read reaches `duration()`'s reject instead of reading as
    /// absent.
    #[test]
    fn watch_rejects_a_debounce_that_is_present_but_not_a_scalar() {
        let block = SettingsEntry {
            key: "debounce".into(),
            line: 5,
            value: None,
            block: Some(tree(vec![scalar("quiet", "1s")])),
        };
        for entry in [list("debounce", &["1s", "2s"]), block] {
            let err = fswatch_config(&tree(vec![scalar("paths", "content"), entry])).unwrap_err();
            assert_eq!(err.key, "debounce");
            assert!(
                err.problem.contains("single duration value"),
                "{}",
                err.problem
            );
        }
        // The controls: a well-formed scalar still parses, and an absent key still
        // takes the default — the reject is about the shape, not the key.
        let cfg = fswatch_config(&tree(vec![
            scalar("paths", "content"),
            scalar("debounce", "1500ms"),
        ]))
        .expect("valid");
        assert_eq!(cfg.debounce, std::time::Duration::from_millis(1500));
        let cfg = fswatch_config(&tree(vec![scalar("paths", "content")])).expect("valid");
        assert_eq!(cfg.debounce, WatchConfig::DEFAULT_DEBOUNCE);
    }

    /// A list key written on **several lines** inside one block reads as the
    /// concatenation of those lines, in source order — the non-sandbox shape
    /// where a second watched root could be parsed, kept in the tree, and then never
    /// watched.
    #[test]
    fn a_watch_folds_paths_and_globs_written_on_several_lines() {
        let cfg = fswatch_config(&tree(vec![
            list("paths", &["/srv/données/content", "/srv/데이터"]),
            list("glob", &["**/*.md"]),
            scalar("paths", "/var/lib/acme/a very long asset root/assets"),
            list("events", &["create", "modify"]),
            list("glob", &["**/*.scss", "**/*.träge"]),
            scalar("debounce", "200ms"),
        ]))
        .expect("valid watch");
        assert_eq!(
            cfg.paths,
            vec![
                "/srv/données/content",
                "/srv/데이터",
                "/var/lib/acme/a very long asset root/assets",
            ]
        );
        assert_eq!(cfg.glob, vec!["**/*.md", "**/*.scss", "**/*.träge"]);
        // The repeated lines are not unknown keys, and the block's other settings
        // read exactly as they do without a repeat.
        assert_eq!(
            cfg.events,
            vec![EventKindToken::Create, EventKindToken::Modify]
        );
        assert_eq!(cfg.debounce, std::time::Duration::from_millis(200));
        assert!(cfg.ignore.is_empty());
    }

    /// A leading `~` in `paths` is a load error, not a literal directory named `~`:
    /// afkd expands no tilde, so the watch could only ever fail to arm. The message
    /// names the offending entry, points at the `@{env:HOME}` spelling with the rest
    /// of the path carried through, and says how a real `~` directory is written.
    #[test]
    fn watch_rejects_a_leading_tilde_in_paths() {
        let err = fswatch_config(&tree(vec![list(
            "paths",
            &["docs", "~/.local/bin", "assets"],
        )]))
        .unwrap_err();
        assert_eq!(err.key, "paths");
        assert_eq!(err.line, 5, "attributed to the `paths` entry's own line");
        assert!(err.problem.contains("`~/.local/bin`"), "{}", err.problem);
        assert!(err.problem.contains("never expands"), "{}", err.problem);
        assert!(
            err.problem.contains("`@{env:HOME}/.local/bin`"),
            "{}",
            err.problem
        );
        assert!(err.problem.contains("`./~`"), "{}", err.problem);
    }

    /// Every leading-`~` shape faults, and each gets a suggestion that is actually
    /// writable: `~` and `~/…` carry the remainder through, while `~user/…` names a
    /// home afkd cannot rewrite, so it gets the generic spelling rather than a
    /// nonsense `@{env:HOME}user/…`.
    #[test]
    fn watch_rejects_every_leading_tilde_shape_with_a_writable_suggestion() {
        for (entry, want) in [
            ("~", "`@{env:HOME}`"),
            ("~/", "`@{env:HOME}/`"),
            (
                "~/.config/afkd/données 😀",
                "`@{env:HOME}/.config/afkd/données 😀`",
            ),
            ("~marisa/.local/bin", "`@{env:HOME}/…`"),
            ("~root", "`@{env:HOME}/…`"),
        ] {
            let err = fswatch_config(&tree(vec![scalar("paths", entry)])).unwrap_err();
            assert_eq!(err.key, "paths", "{entry}");
            assert!(err.problem.contains(want), "{entry}: {}", err.problem);
        }
    }

    /// Only a **leading** `~` faults. An interior one is an ordinary character in a
    /// file name (an editor's backup file, a directory whose name ends in `~`), and an
    /// absolute or already-substituted `@{env:HOME}`-derived entry is untouched — the
    /// const pass runs before this, so it arrives as a plain absolute path.
    #[test]
    fn watch_accepts_an_interior_tilde_and_an_absolute_path() {
        let cfg = fswatch_config(&tree(vec![list(
            "paths",
            &[
                "docs/backup~",
                "a~/b",
                "./~",
                "/home/marisa/.local/bin",
                "/srv/données~/assets",
            ],
        )]))
        .expect("only a leading `~` is a fault");
        assert_eq!(cfg.paths.len(), 5);
    }

    #[test]
    fn watch_rejects_an_unknown_key() {
        let err = fswatch_config(&tree(vec![
            scalar("paths", "content"),
            scalar("recursive", "true"),
        ]))
        .unwrap_err();
        assert_eq!(err.key, "recursive");
        assert!(err.problem.contains("unknown setting"), "{}", err.problem);
    }

    // --- manual ------------------------------------------------------------

    #[test]
    fn manual_accepts_an_empty_block() {
        // A `manual` trigger takes no settings: an empty tree validates.
        assert!(manual_config(&tree(vec![])).is_ok());
    }

    #[test]
    fn manual_rejects_any_key() {
        // Any key is unknown (there are none valid); with no candidate to suggest, the
        // rejection carries no "did you mean?" hint.
        let err = manual_config(&tree(vec![scalar("nope", "x")])).unwrap_err();
        assert_eq!(err.key, "nope");
        assert!(err.problem.contains("unknown setting"), "{}", err.problem);
        assert!(
            !err.problem.contains("did you mean"),
            "no candidate to suggest: {}",
            err.problem
        );
    }

    // --- webhook -----------------------------------------------------------

    #[test]
    fn webhook_reads_id_and_listen() {
        let cfg = webhook_config(&tree(vec![
            scalar("id", "s3cret-long-random-capability-url-value"),
            scalar("listen", "127.0.0.1:9000"),
        ]))
        .expect("valid webhook");
        assert_eq!(cfg.id, "s3cret-long-random-capability-url-value");
        assert_eq!(cfg.listen.as_deref(), Some("127.0.0.1:9000"));
    }

    #[test]
    fn webhook_defaults_listen_to_none() {
        // Only `id` given: `listen` defaults to None (the adapter applies its default).
        let cfg = webhook_config(&tree(vec![scalar(
            "id",
            "another-long-random-capability-url-string",
        )]))
        .expect("valid");
        assert!(cfg.listen.is_none());
    }

    #[test]
    fn webhook_requires_id() {
        // An absent `id` faults at the block line (a webhook with no secret cannot run).
        let err = webhook_config(&tree(vec![scalar("listen", "127.0.0.1:8787")])).unwrap_err();
        assert_eq!(err.key, "id");
        assert!(err.problem.contains("required"), "{}", err.problem);
    }

    #[test]
    fn webhook_rejects_an_empty_id() {
        // An empty `id` is an open door any request runs: a fault, not a default.
        let err = webhook_config(&tree(vec![scalar("id", "")])).unwrap_err();
        assert_eq!(err.key, "id");
        assert!(err.problem.contains("must not be empty"), "{}", err.problem);
    }

    #[test]
    fn webhook_rejects_an_unknown_key() {
        let err = webhook_config(&tree(vec![
            scalar("id", "a-sufficiently-long-random-capability-url"),
            scalar("idd", "x"),
        ]))
        .unwrap_err();
        assert_eq!(err.key, "idd");
        assert!(err.problem.contains("did you mean `id`"), "{}", err.problem);
    }

    #[test]
    fn webhook_flags_a_short_id_and_accepts_a_long_one() {
        // A short (but non-empty) id still validates — it is not a fault — but reports
        // `is_weak_id`. A 32+-char id is strong.
        let weak = webhook_config(&tree(vec![scalar("id", "short-id")])).expect("valid");
        assert!(weak.is_weak_id(), "an 8-char id is weak");
        let strong = webhook_config(&tree(vec![scalar(
            "id",
            "0123456789abcdef0123456789abcdef", // 32 chars
        )]))
        .expect("valid");
        assert!(!strong.is_weak_id(), "a 32-char id is strong");
    }

    #[test]
    fn webhook_carries_the_id_line() {
        // The `id` line is carried for the weak-id warning's location (the test helpers
        // stamp line 5).
        let cfg = webhook_config(&tree(vec![scalar("id", "short")])).expect("valid");
        assert_eq!(cfg.id_line, 5);
    }

    #[test]
    fn all_three_event_kinds_map() {
        let cfg = fswatch_config(&tree(vec![
            scalar("paths", "."),
            list("events", EVENT_TOKENS),
        ]))
        .expect("valid");
        assert_eq!(
            cfg.events,
            vec![
                EventKindToken::Create,
                EventKindToken::Modify,
                EventKindToken::Delete
            ]
        );
    }

    #[test]
    fn all_seven_weekdays_map_to_ordinals() {
        let cfg = daily_config(&tree(vec![
            scalar("at", "09:00"),
            list("days", WEEKDAY_TOKENS),
        ]))
        .expect("valid");
        assert_eq!(cfg.days, vec![0, 1, 2, 3, 4, 5, 6]);
    }
}

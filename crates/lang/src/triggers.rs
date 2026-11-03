//! Parses and validates the core host-native trigger settings (`fswatch`, `daily`,
//! `hourly`, `monthly`, `webhook`) from the generic settings tree into plain typed values.
//! Hermetic: zone names and watched paths stay opaque strings for the system adapter, and
//! no file is touched, since an absent root is an arm-time fault. The schema has already
//! refused unknown keys and words, so this checks only the string formats it leaves.

use std::net::SocketAddr;
use std::time::Duration;

use crate::settings::{SettingsError, SettingsTree};

/// The `interval` trigger's duration-typed keys. It has no reader here, since the app's
/// factory reads `every`, so the declaration sits beside the other built-ins'.
pub const INTERVAL_DURATION_KEYS: &[&str] = &["every"];

/// The `fswatch` trigger's duration-typed keys: the `debounce` window
/// [`fswatch_config`] reads. The other four `fswatch` keys are path/glob/event lists.
pub const FSWATCH_DURATION_KEYS: &[&str] = &["debounce"];

/// The `events` flag-list tokens.
pub(crate) const EVENT_TOKENS: &[&str] = &["create", "modify", "delete"];

/// The `day` flag-list tokens of `daily` and `hourly`, Monday first: the index is the
/// weekday's ordinal.
pub(crate) const WEEKDAY_TOKENS: &[&str] = &["mon", "tue", "wed", "thu", "fri", "sat", "sun"];

/// The class words a `monthly` ordinal's second half accepts beside a named weekday.
/// Not in [`WEEKDAY_TOKENS`], so `daily { day weekday }` stays a fault.
pub(crate) const DAY_CLASS_TOKENS: &[&str] = &["weekday"];

/// The ordinal half of a `monthly` `<ordinal>-<weekday>` token, in [`OrdinalToken`]'s
/// order.
pub(crate) const ORDINAL_TOKENS: &[&str] = &["first", "second", "third", "fourth", "fifth", "last"];

/// A validated `daily` trigger: times of day in minutes since midnight, on Monday-first
/// weekday ordinals (empty is every day), in an opaque zone (empty is system-local).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DailyConfig {
    /// Target times of day, minutes since midnight. Always non-empty after validation.
    pub at: Vec<u32>,
    /// Allowed weekdays as Monday-first `0..=6` ordinals (empty ⇒ every day).
    pub days: Vec<u8>,
    /// IANA zone name (empty ⇒ system-local). Opaque to config.
    pub timezone: String,
}

/// A validated `hourly` trigger: minutes past each hour, optionally within an active
/// window, on a set of weekdays.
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

/// The ordinal half of an [`OrdinalDayToken`]; its declaration order is its [`Ord`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum OrdinalToken {
    /// The 1st such weekday of the month.
    First,
    /// The 2nd such weekday.
    Second,
    /// The 3rd such weekday.
    Third,
    /// The 4th such weekday.
    Fourth,
    /// The 5th such weekday, which does not occur in every month.
    Fifth,
    /// The final such weekday, which always exists.
    Last,
}

impl OrdinalToken {
    /// The ordinal word as written.
    fn token(self) -> &'static str {
        ORDINAL_TOKENS[self as usize]
    }
}

/// The second half of an `<ordinal>-<half>` token: one named weekday or the Mon–Fri
/// class. Its declaration order keeps a named-only list sorting as before.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DayTargetToken {
    /// One weekday, as a Monday-first `0..=6` ordinal.
    Named(u8),
    /// Any of Mon–Fri.
    Business,
}

impl DayTargetToken {
    /// The half's word as written.
    fn token(self) -> &'static str {
        match self {
            Self::Named(weekday) => WEEKDAY_TOKENS[usize::from(weekday)],
            Self::Business => DAY_CLASS_TOKENS[0],
        }
    }
}

/// A `monthly` `day` list's ordinal weekday token, `first-mon` or `last-weekday`, which
/// the engine lowers to its own calendar type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct OrdinalDayToken {
    /// Which occurrence within the month.
    pub ordinal: OrdinalToken,
    /// Which days the occurrence is counted over: one weekday, or the Mon–Fri class.
    pub target: DayTargetToken,
}

impl OrdinalDayToken {
    /// The canonical `first-mon` spelling, the one place it is rendered.
    #[must_use]
    pub fn token(self) -> String {
        format!("{}-{}", self.ordinal.token(), self.target.token())
    }
}

/// A validated `monthly` trigger: times of day, on the union of numeric days, `last` and
/// ordinal weekdays, in a zone. `day_line` lets the app place the overshoot warning.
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
    /// The overshooting numeric days, `29` to `31`, which some months lack; the threshold
    /// lives here so the app does not re-encode it.
    #[must_use]
    pub fn overshoot_days(&self) -> Vec<u8> {
        self.days.iter().copied().filter(|&d| d > 28).collect()
    }

    /// The overshooting ordinals, a `fifth` over a named weekday, canonically spelled.
    /// `fifth-weekday` is excluded: even a 28-day month holds 20 business days, and warning
    /// would nudge the operator onto `last-weekday`, a different schedule.
    pub fn overshoot_ordinals(&self) -> Vec<String> {
        self.ordinals
            .iter()
            .copied()
            .filter(|o| {
                o.ordinal == OrdinalToken::Fifth && matches!(o.target, DayTargetToken::Named(_))
            })
            .map(OrdinalDayToken::token)
            .collect()
    }
}

/// The coarse event kinds a `fswatch` trigger runs on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventKindToken {
    /// A path appeared.
    Create,
    /// A path's contents changed.
    Modify,
    /// A path was removed.
    Delete,
}

/// A validated `fswatch` trigger: paths, event kinds, admitting and ignore globs as
/// opaque strings, and a trailing debounce window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchConfig {
    /// Paths to watch, non-empty: a relative entry resolves against the service root, an
    /// absolute one is used as written. A leading `~` is refused, since afkd expands no
    /// tilde.
    pub paths: Vec<String>,
    /// Allowed event kinds; empty allows all.
    pub events: Vec<EventKindToken>,
    /// Admitting path globs; empty matches everything.
    pub glob: Vec<String>,
    /// Ignore path globs, which exclude even an admitted event.
    pub ignore: Vec<String>,
    /// The trailing-debounce quiet window.
    pub debounce: Duration,
}

impl WatchConfig {
    /// The default debounce window, which the engine's default matches.
    pub const DEFAULT_DEBOUNCE: Duration = Duration::from_millis(500);
}

/// Validates a `fswatch` trigger's settings into a [`WatchConfig`], or reports the first
/// bad setting. Hermetic: no path is touched.
///
/// # Errors
///
/// Returns the [`SettingsError`] of the first bad setting.
pub fn fswatch_config(settings: &SettingsTree) -> Result<WatchConfig, SettingsError> {
    let paths = settings.list("paths");
    require_non_empty(&paths, "paths")?;
    reject_leading_tilde(&paths, setting_line(settings, "paths"))?;
    // Presence, not shape: `opt_scalar` would read a malformed `debounce` as absent and
    // silently default it.
    let debounce = if settings.has("debounce") {
        settings.duration("debounce")?
    } else {
        WatchConfig::DEFAULT_DEBOUNCE
    };
    Ok(WatchConfig {
        paths,
        events: parse_events(settings),
        glob: settings.list("glob"),
        ignore: settings.list("ignore"),
        debounce,
    })
}

/// A validated `webhook` trigger. The `id` is the secret of a capability URL, the setting a
/// config writes `secret`; `listen` is the `host:port` the shared server binds, whose
/// default the adapter applies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebhookConfig {
    /// The capability-URL secret, non-empty.
    pub id: String,
    /// The address the shared server binds; `None` takes the adapter's default.
    pub listen: Option<SocketAddr>,
}

/// The lowered key a `webhook` trigger's secret is read from; the config writes it `secret`.
const WEBHOOK_SECRET: &str = "id";

/// Validates a `webhook` trigger's settings into a [`WebhookConfig`]. An empty secret would
/// be an open door, so it faults; a short one is valid, and the checker warns about it. A
/// fault names the setting as the config wrote it, `secret`, not the lowered `id`.
///
/// # Errors
///
/// Returns a [`SettingsError`] when the secret is missing or empty, or when `listen` is not
/// a `host:port` address.
pub fn webhook_config(settings: &SettingsTree) -> Result<WebhookConfig, SettingsError> {
    let written = crate::lower::v2_trigger_key("webhook", WEBHOOK_SECRET);
    let id = settings
        .scalar(WEBHOOK_SECRET)
        .map_err(|_| {
            bad(
                written,
                0,
                format!(
                    "setting `{written}` is required (the capability-URL secret that routes \
                     and authenticates the request)"
                ),
            )
        })?
        .to_owned();
    if id.is_empty() {
        return Err(empty_webhook_secret(setting_line(settings, WEBHOOK_SECRET)));
    }
    Ok(WebhookConfig {
        id,
        listen: parse_listen(settings)?,
    })
}

/// The fault an empty webhook secret is, at `line`: an empty secret is an open door any
/// request runs. The checker raises the same text at the secret's span, so a checked config
/// stops there before [`webhook_config`] sees it.
pub(crate) fn empty_webhook_secret(line: usize) -> SettingsError {
    let written = crate::lower::v2_trigger_key("webhook", WEBHOOK_SECRET);
    bad(
        written,
        line,
        format!(
            "setting `{written}` must not be empty (an empty {written} is an open door any \
             request runs)"
        ),
    )
}

/// Runs the format checks of `kind`'s reader on `settings`, in the reader's order, and
/// reports the first bad setting: a `daily` or `monthly` time, an `hourly` minute and
/// window, a `webhook` address. The checker calls it on the settings it knows at load, so
/// it reports what `afkd validate` reports when it builds the trigger. A required setting
/// that is missing is the reader's alone, and any other kind has no format to check.
pub(crate) fn check_formats(kind: &str, settings: &SettingsTree) -> Result<(), SettingsError> {
    match kind {
        "daily" | "monthly" => parse_times_of_day(settings, "at").map(drop),
        "hourly" => {
            parse_minutes_past_hour(settings, "at")?;
            parse_between(settings).map(drop)
        }
        "webhook" => parse_listen(settings).map(drop),
        _ => Ok(()),
    }
}

/// Parses the optional `listen` setting into the address the shared server binds.
fn parse_listen(settings: &SettingsTree) -> Result<Option<SocketAddr>, SettingsError> {
    settings
        .opt_scalar("listen")
        .map(|listen| {
            listen.parse().map_err(|_| {
                bad(
                    "listen",
                    setting_line(settings, "listen"),
                    format!("`{listen}` is not a valid `host:port` address"),
                )
            })
        })
        .transpose()
}

/// Parses the optional `events` flag-list, de-duplicated; empty means every kind.
fn parse_events(settings: &SettingsTree) -> Vec<EventKindToken> {
    let mut kinds = Vec::new();
    for tok in settings.list("events") {
        // `schema::trigger` admits only an `EVENT_TOKENS` word, so none is skipped.
        let kind = match tok.as_str() {
            "create" => EventKindToken::Create,
            "modify" => EventKindToken::Modify,
            "delete" => EventKindToken::Delete,
            _ => continue,
        };
        if !kinds.contains(&kind) {
            kinds.push(kind);
        }
    }
    kinds
}

/// Validates a `daily` trigger's settings into a [`DailyConfig`], or reports the first bad
/// setting.
///
/// # Errors
///
/// Returns the [`SettingsError`] of the first bad setting.
pub fn daily_config(settings: &SettingsTree) -> Result<DailyConfig, SettingsError> {
    let at = parse_times_of_day(settings, "at")?;
    require_non_empty(&at, "at")?;
    Ok(DailyConfig {
        at,
        days: parse_days(settings),
        timezone: settings
            .opt_scalar("timezone")
            .unwrap_or_default()
            .to_owned(),
    })
}

/// Validates an `hourly` trigger's settings into an [`HourlyConfig`], or reports the first
/// bad setting.
///
/// # Errors
///
/// Returns the [`SettingsError`] of the first bad setting.
pub fn hourly_config(settings: &SettingsTree) -> Result<HourlyConfig, SettingsError> {
    let at = parse_minutes_past_hour(settings, "at")?;
    require_non_empty(&at, "at")?;
    Ok(HourlyConfig {
        at,
        between: parse_between(settings)?,
        days: parse_days(settings),
        timezone: settings
            .opt_scalar("timezone")
            .unwrap_or_default()
            .to_owned(),
    })
}

/// Validates a `monthly` trigger's settings into a [`MonthlyConfig`], or reports the first
/// bad setting. A `monthly` with no time or no day could never run, so both are required.
///
/// # Errors
///
/// Returns the [`SettingsError`] of the first bad setting, a missing time or day included.
pub fn monthly_config(settings: &SettingsTree) -> Result<MonthlyConfig, SettingsError> {
    let at = parse_times_of_day(settings, "at")?;
    require_non_empty(&at, "at")?;
    let DayTokens {
        days,
        last,
        ordinals,
    } = parse_days_of_month(settings);
    if days.is_empty() && !last && ordinals.is_empty() {
        return Err(bad(
            "day",
            0,
            "setting `day` is required and must list at least one day-of-month \
             (1..=31, `last`, or an ordinal weekday like `first-mon`/`first-weekday`)"
                .to_owned(),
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
            .to_owned(),
        day_line: setting_line(settings, "day"),
    })
}

/// The three kinds of token a `monthly` `day` list mixes; the run set is their union.
struct DayTokens {
    /// Numeric days-of-month, sorted and de-duplicated.
    days: Vec<u8>,
    /// Whether the bare `last` keyword was present.
    last: bool,
    /// Ordinal-weekday tokens, sorted and de-duplicated.
    ordinals: Vec<OrdinalDayToken>,
}

/// Parses the `day` flag-list into its numeric, `last` and ordinal parts, de-duplicated
/// and sorted.
fn parse_days_of_month(settings: &SettingsTree) -> DayTokens {
    let tokens = settings.list("day");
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
        // `schema::trigger` admits only `1..=31`, `last` or an ordinal weekday word.
        if let Some(ordinal) = parse_ordinal_day(&tok) {
            if !ordinals.contains(&ordinal) {
                ordinals.push(ordinal);
            }
        }
    }
    days.sort_unstable();
    ordinals.sort_unstable();
    DayTokens {
        days,
        last,
        ordinals,
    }
}

/// Parses one canonical `<ordinal>-<half>` token, the only accepted spelling. The weekday
/// half shares [`WEEKDAY_TOKENS`] with `daily`; the class word is deliberately not
/// shared.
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

/// Reads `key` as a list of `"HH:MM"` times, each parsed to minutes since midnight.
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

/// Reads `key` as a list of `":MM"` minutes-past-the-hour (`0..=59`).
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

/// Parses the optional `between "HH:MM" "HH:MM"` window into `[start, end)` minutes; a
/// malformed or non-ascending window is a fault.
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
            "`between` expects two `HH:MM` times (start and end)".to_owned(),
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
            "`between` start must be before end".to_owned(),
        ));
    }
    Ok(Some((start, end)))
}

/// Parses the optional `day` flag-list into Monday-first ordinals; empty means every day.
fn parse_days(settings: &SettingsTree) -> Vec<u8> {
    let mut days = Vec::new();
    for tok in settings.list("day") {
        // `schema::trigger` admits only a `WEEKDAY_TOKENS` word, so none is skipped.
        let Some(ord) = WEEKDAY_TOKENS.iter().position(|w| *w == tok) else {
            continue;
        };
        let ord = ord as u8;
        if !days.contains(&ord) {
            days.push(ord);
        }
    }
    days
}

/// Rejects the first `paths` entry starting with `~`. afkd expands no tilde, so such a
/// watch could silently never arm; `@{env:HOME}` is the spelling, already substituted by
/// now. Only a leading `~` faults, and the suggestion rewrites `~` and `~/…` only.
fn reject_leading_tilde(paths: &[String], line: usize) -> Result<(), SettingsError> {
    let Some(entry) = paths.iter().find(|p| p.starts_with('~')) else {
        return Ok(());
    };
    let suggestion = match entry.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => format!("@{{env:HOME}}{rest}"),
        _ => "@{env:HOME}/…".to_owned(),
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

/// Rejects an empty required list: a trigger with no time or no path is a fault.
fn require_non_empty<T>(list: &[T], key: &str) -> Result<(), SettingsError> {
    if list.is_empty() {
        Err(bad(
            key,
            0,
            format!("setting `{key}` is required and must list at least one time"),
        ))
    } else {
        Ok(())
    }
}

/// Parses a `"HH:MM"` time of day into minutes since midnight, or `None`.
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

/// Parses a `":MM"` minute-past-the-hour into `0..=59`, or `None` when malformed.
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

/// The source line of `key`'s entry, or `0` when absent.
fn setting_line(settings: &SettingsTree, key: &str) -> usize {
    settings
        .entries()
        .iter()
        .find(|e| e.key == key)
        .map_or(0, |e| e.line)
}

/// Builds a [`SettingsError`] for `key` at `line` with `problem`.
fn bad(key: &str, line: usize, problem: String) -> SettingsError {
    SettingsError {
        key: key.to_owned(),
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
                items.iter().map(ToString::to_string).collect(),
            )),
            block: None,
        }
    }

    fn tree(entries: Vec<SettingsEntry>) -> SettingsTree {
        SettingsTree::from_entries(entries)
    }

    /// A duration declaration names a key its trigger's schema actually has, so a renamed
    /// key cannot leave a stale declaration behind — the vendor crates run the same test
    /// against their own `ALLOWED_KEYS`.
    #[test]
    fn watch_declares_a_duration_key_it_recognizes() {
        for (kind, keys) in [
            ("fswatch", FSWATCH_DURATION_KEYS),
            ("interval", INTERVAL_DURATION_KEYS),
        ] {
            let schema = crate::schema::trigger(kind).expect("a compiled-in kind");
            for key in keys {
                assert!(schema.settings.key(key).is_some(), "{kind} has no `{key}`");
            }
        }
        assert_eq!(FSWATCH_DURATION_KEYS, ["debounce"]);
        assert_eq!(INTERVAL_DURATION_KEYS, ["every"]);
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
    fn daily_reads_at_day_and_timezone() {
        let cfg = daily_config(&tree(vec![
            list("at", &["09:00", "13:30", "17:00"]),
            list("day", &["mon", "tue", "wed", "thu", "fri"]),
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
        assert_eq!(cfg.days, Vec::<u8>::new()); // default: every day
        assert_eq!(cfg.timezone, "");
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
    fn daily_dedupes_repeated_days() {
        let cfg = daily_config(&tree(vec![
            scalar("at", "09:00"),
            list("day", &["mon", "mon", "tue"]),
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
    fn monthly_accepts_day_31() {
        // An overshoot day is legal at parse time (it warns, but does not fault).
        let cfg = monthly_config(&tree(vec![scalar("day", "31"), scalar("at", "09:00")]))
            .expect("day 31 parses");
        assert_eq!(cfg.days, vec![31]);
        assert_eq!(cfg.overshoot_days(), vec![31]);
    }

    #[test]
    fn monthly_last_alone_parses() {
        // `day last` with no numerics: the combined set is non-empty, and there is no
        // overshoot (`last` never warns).
        let cfg = monthly_config(&tree(vec![scalar("day", "last"), scalar("at", "09:00")]))
            .expect("day last parses");
        assert_eq!(cfg.days, Vec::<u8>::new());
        assert!(cfg.last);
        assert_eq!(cfg.overshoot_days(), Vec::<u8>::new());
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
        let spelled: Vec<String> = cfg
            .ordinals
            .iter()
            .copied()
            .map(OrdinalDayToken::token)
            .collect();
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

    /// A list mixing all three token kinds puts each in its own
    /// field — `last` and `last-fri` are different tokens that do not interact.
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
        assert_eq!(quiet.overshoot_ordinals(), Vec::<String>::new());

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
        assert_eq!(cfg.days, Vec::<u8>::new());
        assert!(!cfg.last);
        assert_eq!(cfg.ordinals, vec![ord(OrdinalToken::Last, 4)]);
    }

    /// A numeric-only config carries no ordinals and no overshoot of either kind:
    /// `day 1 15 last` is a plain day list.
    #[test]
    fn monthly_numeric_only_config_has_no_ordinals() {
        let cfg = monthly_config(&tree(vec![
            list("day", &["1", "15", "last"]),
            scalar("at", "09:00"),
        ]))
        .expect("valid");
        assert_eq!(cfg.ordinals, Vec::<OrdinalDayToken>::new());
        assert_eq!(cfg.overshoot_ordinals(), Vec::<String>::new());
        assert_eq!(cfg.overshoot_days(), Vec::<u8>::new());
    }

    /// The required-`day` message names the ordinal form alongside the numerics/`last`.
    #[test]
    fn monthly_required_day_message_names_the_ordinal_form() {
        let err = monthly_config(&tree(vec![scalar("at", "09:00")])).unwrap_err();
        assert!(err.problem.contains("first-mon"), "{}", err.problem);
    }

    // --- monthly weekday class (ADR-0078) ----------------------------------

    /// Every ordinal word × the `weekday` class parses, and each round-trips back
    /// out through the canonical `token()` spelling — the one seam the overshoot warning
    /// renders through.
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
        let spelled: Vec<String> = cfg
            .ordinals
            .iter()
            .copied()
            .map(OrdinalDayToken::token)
            .collect();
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

    /// The load half: the class mixes freely with the other three token kinds in one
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

    /// The load half: `fifth-weekday` is **exempt** from the ordinal overshoot — every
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
        assert_eq!(quiet.overshoot_ordinals(), Vec::<String>::new());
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
    fn hourly_reads_at_between_day_and_timezone() {
        let cfg = hourly_config(&tree(vec![
            list("at", &[":15", ":45"]),
            list("between", &["08:00", "20:00"]),
            list("day", &["sat", "sun"]),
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

    /// The other side of `hourly`'s cardinality: `at` and `day` **are** sequences,
    /// so an operator may split them across lines and every occurrence is read.
    #[test]
    fn a_repeated_at_is_still_read() {
        let mut opening = list("at", &[":00", ":15"]);
        opening.line = 12;
        let mut closing = scalar("at", ":45");
        closing.line = 13;
        let mut weekdays = scalar("day", "mon");
        weekdays.line = 14;
        let mut weekend = list("day", &["sat", "sun"]);
        weekend.line = 15;
        let cfg = hourly_config(&tree(vec![opening, closing, weekdays, weekend])).unwrap();
        assert_eq!(cfg.at, vec![0, 15, 45]);
        assert_eq!(cfg.days, vec![0, 5, 6]);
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
        assert_eq!(cfg.debounce, Duration::from_millis(500));
    }

    #[test]
    fn watch_defaults_events_glob_ignore_and_debounce() {
        // Only `paths` given: events/glob/ignore default empty (= all/everything/none)
        // and debounce defaults to 500ms.
        let cfg = fswatch_config(&tree(vec![scalar("paths", "content")])).expect("valid");
        assert_eq!(cfg.paths, vec!["content"]);
        assert_eq!(cfg.events, Vec::<EventKindToken>::new());
        assert_eq!(cfg.glob, Vec::<String>::new());
        assert_eq!(cfg.ignore, Vec::<String>::new());
        assert_eq!(cfg.debounce, WatchConfig::DEFAULT_DEBOUNCE);
    }

    #[test]
    fn watch_requires_paths() {
        let err = fswatch_config(&tree(vec![scalar("debounce", "1s")])).unwrap_err();
        assert_eq!(err.key, "paths");
        assert!(err.problem.contains("required"), "{}", err.problem);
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
        assert_eq!(cfg.debounce, Duration::from_millis(1500));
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
        assert_eq!(cfg.debounce, Duration::from_millis(200));
        assert_eq!(cfg.ignore, Vec::<String>::new());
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

    // --- webhook -----------------------------------------------------------

    #[test]
    fn webhook_reads_id_and_listen() {
        let cfg = webhook_config(&tree(vec![
            scalar("id", "s3cret-long-random-capability-url-value"),
            scalar("listen", "127.0.0.1:9000"),
        ]))
        .expect("valid webhook");
        assert_eq!(cfg.id, "s3cret-long-random-capability-url-value");
        assert_eq!(cfg.listen, "127.0.0.1:9000".parse().ok());
    }

    #[test]
    fn webhook_rejects_a_listen_that_is_no_address() {
        // A host without a port, a name, which the server never resolves, an IPv6 address
        // without a port and a port past 65535 each fault at the setting's line.
        for listen in ["localhost", "example.com:8787", "[::1]", "127.0.0.1:99999"] {
            let err = webhook_config(&tree(vec![
                scalar("id", "0123456789abcdef0123456789abcdef"),
                scalar("listen", listen),
            ]))
            .unwrap_err();
            assert_eq!(err.key, "listen", "{listen}");
            assert_eq!(err.line, 5, "{listen}");
            assert_eq!(
                err.problem,
                format!("`{listen}` is not a valid `host:port` address")
            );
        }
        let cfg = webhook_config(&tree(vec![
            scalar("id", "0123456789abcdef0123456789abcdef"),
            scalar("listen", "[::1]:8787"),
        ]))
        .expect("an IPv6 address with a port");
        assert_eq!(cfg.listen, "[::1]:8787".parse().ok());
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

    // --- formats -----------------------------------------------------------

    #[test]
    fn check_formats_reports_each_reader_s_first_format_error() {
        // Each kind's error is the one its reader gives, so the checker and the trigger
        // factory cannot word it apart.
        for (kind, entries, reader) in [
            (
                "daily",
                vec![list("at", &["02:30", "25:00"])],
                daily_config(&tree(vec![list("at", &["02:30", "25:00"])])).map(drop),
            ),
            (
                "monthly",
                vec![scalar("at", "6pm")],
                monthly_config(&tree(vec![scalar("at", "6pm"), list("day", &["1"])])).map(drop),
            ),
            (
                "hourly",
                vec![scalar("at", "09:15"), list("between", &["18:00", "08:00"])],
                hourly_config(&tree(vec![
                    scalar("at", "09:15"),
                    list("between", &["18:00", "08:00"]),
                ]))
                .map(drop),
            ),
            (
                "hourly",
                vec![scalar("at", ":15"), list("between", &["18:00", "08:00"])],
                hourly_config(&tree(vec![
                    scalar("at", ":15"),
                    list("between", &["18:00", "08:00"]),
                ]))
                .map(drop),
            ),
            (
                "webhook",
                vec![scalar("listen", "localhost")],
                webhook_config(&tree(vec![
                    scalar("id", "0123456789abcdef0123456789abcdef"),
                    scalar("listen", "localhost"),
                ]))
                .map(drop),
            ),
        ] {
            let err = check_formats(kind, &tree(entries)).unwrap_err();
            assert_eq!(Err(err), reader, "{kind}");
        }
    }

    #[test]
    fn check_formats_leaves_a_missing_setting_and_other_kinds_alone() {
        // A missing time or secret is the reader's error, not a format's.
        for kind in ["daily", "hourly", "monthly", "webhook"] {
            assert_eq!(check_formats(kind, &tree(vec![])), Ok(()), "{kind}");
        }
        for kind in ["interval", "fswatch", "manual", "acme.kanban"] {
            let bad = tree(vec![scalar("at", "25:00"), scalar("listen", "localhost")]);
            assert_eq!(check_formats(kind, &bad), Ok(()), "{kind}");
        }
    }

    /// Whether `text` holds `word` as a whole identifier, not inside a longer one.
    fn has_word(text: &str, word: &str) -> bool {
        text.split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .any(|token| token == word)
    }

    #[test]
    fn webhook_requires_a_secret() {
        // An absent secret faults (a webhook with no secret cannot run), named as the config
        // writes it, not as the lowering keys it.
        let err = webhook_config(&tree(vec![scalar("listen", "127.0.0.1:8787")])).unwrap_err();
        assert_eq!(err.key, "secret");
        assert!(
            err.problem.contains("setting `secret` is required"),
            "{}",
            err.problem
        );
        assert!(!has_word(&err.problem, "id"), "{}", err.problem);
    }

    #[test]
    fn webhook_rejects_an_empty_secret() {
        // An empty secret is an open door any request runs: a fault, not a default, named
        // as the config writes it.
        let err = webhook_config(&tree(vec![scalar("id", "")])).unwrap_err();
        assert_eq!(err.key, "secret");
        assert!(
            err.problem.contains("setting `secret` must not be empty"),
            "{}",
            err.problem
        );
        assert!(!has_word(&err.problem, "id"), "{}", err.problem);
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
            list("day", WEEKDAY_TOKENS),
        ]))
        .expect("valid");
        assert_eq!(cfg.days, vec![0, 1, 2, 3, 4, 5, 6]);
    }
}

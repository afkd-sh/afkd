//! Parse + validate the **core** host-native trigger settings (`watch`/`daily`/
//! `hourly`/`monthly`) from the generic settings tree (ADR-0016 §3/§7, ADR-0048).
//!
//! These are core triggers, not vendor providers, so — like `interval`'s defaults —
//! their settings grammar is owned by the config layer rather than a provider crate.
//! This module reads the ADR-0007 generic [`SettingsTree`] through the typed
//! accessors and the `reject_unknown` whitelist, validating the time-of-day
//! (`"HH:MM"`), minute-past-the-hour (`":MM"`), `days`/`events` flag-list, and
//! `watch` path/glob/duration formats, and returns plain typed values (minutes since
//! midnight, a `0..=6` Monday-first weekday set, an optional window; for `watch` the
//! relative path/glob/ignore string-lists, the event-kind set, and a debounce
//! duration). It is **hermetic** (load-time, no I/O) and **names no tz library or
//! file-watch library**: the zone name and the watched paths are carried through as
//! opaque strings for the system adapter to resolve — in particular, **`watch` does
//! not touch the filesystem here** (the absent-root check is an arm-time concern in
//! the trigger wiring, not this hermetic validate; ADR-0016 §9, see the app layer).
//!
//! The engine's schedule arithmetic / `watch` filter and the app's trigger factory
//! consume these typed values; the config layer never reasons about firing instants.

use std::time::Duration;

use crate::settings::{SettingsError, SettingsTree};

/// The settings keys a `daily` trigger recognizes (ADR-0016 §3); any other is
/// rejected with a "did you mean …?" hint (ADR-0004 §3 strictness).
const DAILY_KEYS: &[&str] = &["at", "days", "timezone"];

/// The settings keys an `hourly` trigger recognizes (ADR-0016 §3).
const HOURLY_KEYS: &[&str] = &["at", "between", "days", "timezone"];

/// The settings keys a `monthly` trigger recognizes (ADR-0048); mirrors `daily`
/// with the weekday `days` swapped for a day-of-month `day` list.
const MONTHLY_KEYS: &[&str] = &["day", "at", "timezone"];

/// The settings keys a `watch` trigger recognizes (ADR-0016 §3). Note there is **no
/// `recursive` key** — depth is the `glob`'s job (`*.md` vs `**/*.md`).
const WATCH_KEYS: &[&str] = &["paths", "events", "glob", "ignore", "debounce"];

/// The settings keys a `none` trigger recognizes: **none**. A `none` service has no
/// native trigger source — it fires only on the operator's `t` key, so it carries no
/// schedule and no settings; an empty block is valid and any key inside is rejected.
const NONE_KEYS: &[&str] = &[];

/// The `events` flag-list tokens — the coarse event-kind vocabulary (ADR-0016 §3).
const EVENT_TOKENS: &[&str] = &["create", "modify", "delete"];

/// The `days` flag-list tokens, in Monday-first order — the index in this list is
/// the weekday's `0..=6` ordinal the engine maps to its `Weekday`.
const WEEKDAY_TOKENS: &[&str] = &["mon", "tue", "wed", "thu", "fri", "sat", "sun"];

/// A validated `daily` trigger configuration (ADR-0016 §3): fire at one or more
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

/// A validated `hourly` trigger configuration (ADR-0016 §3): fire at minute(s) past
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

/// A validated `monthly` trigger configuration (ADR-0048): fire at one or more
/// times of day, on a set of days-of-month, in a named zone. Mirrors [`DailyConfig`]
/// with the weekday set swapped for a day-of-month list plus a `last` keyword.
///
/// `at` is minutes since midnight (`0..=1439`), always non-empty; `days` is the
/// numeric day-of-month set (`1..=31`), sorted/de-duplicated; `last` records that the
/// `last` keyword (⇒ the actual last day of each month) was present. The combined
/// firing set (`days` ∪ `last`) is always non-empty after validation. `day_line` is
/// the source line of the `day` setting — carried so the app factory (which knows the
/// service name) can build the overshoot warning at a usable `path:line`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MonthlyConfig {
    /// Target times of day, minutes since midnight. Always non-empty after validation.
    pub at: Vec<u32>,
    /// Numeric days-of-month (`1..=31`), sorted and de-duplicated (empty ⇒ `last`-only).
    pub days: Vec<u8>,
    /// Whether the `last` keyword was present (⇒ fire on each month's real last day).
    pub last: bool,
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
}

/// The coarse event kinds a `watch` trigger fires on (ADR-0016 §3) — the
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

/// A validated `watch` trigger configuration (ADR-0016 §3): watch a set of paths
/// (relative to the service root), filter by event kind and path glob (default
/// everything at any depth), exclude by ignore glob, and collapse a burst over a
/// trailing `debounce` window.
///
/// All lists are carried as opaque strings (the config names no file-watch library);
/// `events` empty ⇒ every kind; `glob` empty ⇒ everything; `debounce` defaults to
/// [`WatchConfig::DEFAULT_DEBOUNCE`] when absent. The absent-root existence check is
/// **not** done here (this validate is hermetic, ADR-0010): it is an arm-time concern
/// the trigger wiring enforces (ADR-0016 §9).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchConfig {
    /// Paths to watch, relative to the service root. Required and non-empty.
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

/// Validate a `watch` trigger's settings into a [`WatchConfig`], or report the first
/// bad setting (ADR-0016 §7). `paths` is required and non-empty (a watch over no
/// path is a fault); `events` is an optional flag-list of `create modify delete`;
/// `glob`/`ignore` are optional string-lists; `debounce` is an optional duration
/// (default `500ms`). **Hermetic**: no path is touched — the absent-root check lives
/// at arm time (ADR-0016 §9), not in this load-time validate.
pub fn watch_config(settings: &SettingsTree) -> Result<WatchConfig, SettingsError> {
    settings.reject_unknown(WATCH_KEYS)?;
    let paths = settings.list("paths");
    require_non_empty(&paths, "paths", settings.block_line())?;
    let debounce = match settings.opt_scalar("debounce") {
        None => WatchConfig::DEFAULT_DEBOUNCE,
        Some(_) => settings.duration("debounce")?,
    };
    Ok(WatchConfig {
        paths,
        events: parse_events(settings)?,
        glob: settings.list("glob"),
        ignore: settings.list("ignore"),
        debounce,
    })
}

/// Validate a `none` trigger's settings: it takes **no** settings (a `none` service has
/// no native trigger source and fires only on the operator's `t` key, carrying no
/// schedule), so an empty block is valid and any key is rejected with an "unknown
/// setting" error. There is no typed output — this is purely the reject-unknown seam that
/// keeps the strictness uniform with the other kinds. With zero valid keys there is no
/// candidate to suggest, so the rejection carries no "did you mean?" hint.
pub fn none_config(settings: &SettingsTree) -> Result<(), SettingsError> {
    settings.reject_unknown(NONE_KEYS)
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
                let _ = EVENT_TOKENS; // documents the accepted set in one place
                return Err(bad(
                    "events",
                    line,
                    format!("`{other}` is not an event kind (create modify delete)"),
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
    settings.reject_unknown(DAILY_KEYS)?;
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
    settings.reject_unknown(HOURLY_KEYS)?;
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
/// first bad setting (ADR-0048). Mirrors [`daily_config`]: `at` is required and each
/// entry must be a `"HH:MM"` time of day; `day` is a required list of days-of-month
/// (`1..=31` or the `last` keyword); `timezone` is an optional opaque string. Both
/// `at` and the combined day set are required and non-empty (a `monthly` with no fire
/// time, or no day-of-month, can never fire — a fault, not a default).
pub fn monthly_config(settings: &SettingsTree) -> Result<MonthlyConfig, SettingsError> {
    settings.reject_unknown(MONTHLY_KEYS)?;
    let at = parse_times_of_day(settings, "at")?;
    require_non_empty(&at, "at", settings.block_line())?;
    let (days, last) = parse_days_of_month(settings)?;
    // The combined firing set (numerics ∪ `last`) must be non-empty, like `at`: a
    // `monthly` with no day-of-month can never fire.
    if days.is_empty() && !last {
        return Err(bad(
            "day",
            settings.block_line(),
            "setting `day` is required and must list at least one day-of-month (1..=31 or `last`)"
                .to_string(),
        ));
    }
    Ok(MonthlyConfig {
        at,
        days,
        last,
        timezone: settings
            .opt_scalar("timezone")
            .unwrap_or_default()
            .to_string(),
        day_line: setting_line(settings, "day"),
    })
}

/// Parse the required `day` flag-list into a numeric day-of-month set plus a `last`
/// flag. Each token is either the `last` keyword (⇒ set the flag) or a `1..=31`
/// integer; `0`, `>=32`, and any non-numeric-non-`last` token are faults. The
/// numerics are de-duplicated and sorted, mirroring [`parse_days`].
fn parse_days_of_month(settings: &SettingsTree) -> Result<(Vec<u8>, bool), SettingsError> {
    let tokens = settings.list("day");
    let line = setting_line(settings, "day");
    let mut days: Vec<u8> = Vec::with_capacity(tokens.len());
    let mut last = false;
    for tok in tokens {
        if tok == "last" {
            last = true;
            continue;
        }
        let day = tok
            .parse::<u8>()
            .ok()
            .filter(|d| (1..=31).contains(d))
            .ok_or_else(|| {
                bad(
                    "day",
                    line,
                    format!("`{tok}` is not a day-of-month (1..=31 or `last`)"),
                )
            })?;
        if !days.contains(&day) {
            days.push(day);
        }
    }
    days.sort_unstable();
    Ok((days, last))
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

/// Reject an empty required list (`at`/`paths`) — a `daily`/`hourly` with no fire
/// time, or a `watch` over no path, is a fault, not a default. `block_line` locates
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
        .map(|e| e.line)
        .unwrap_or_else(|| settings.block_line())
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
            scalar("timezone", "Europe/Amsterdam"),
        ]))
        .expect("valid daily");
        assert_eq!(cfg.at, vec![540, 810, 1020]);
        assert_eq!(cfg.days, vec![0, 1, 2, 3, 4]);
        assert_eq!(cfg.timezone, "Europe/Amsterdam");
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
            scalar("timezone", "Europe/Amsterdam"),
        ]))
        .expect("valid monthly");
        assert_eq!(cfg.days, vec![1, 15]);
        assert!(cfg.last);
        assert_eq!(cfg.at, vec![540, 1020]);
        assert_eq!(cfg.timezone, "Europe/Amsterdam");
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
        let cfg = watch_config(&tree(vec![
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
        let cfg = watch_config(&tree(vec![scalar("paths", "content")])).expect("valid");
        assert_eq!(cfg.paths, vec!["content"]);
        assert!(cfg.events.is_empty());
        assert!(cfg.glob.is_empty());
        assert!(cfg.ignore.is_empty());
        assert_eq!(cfg.debounce, WatchConfig::DEFAULT_DEBOUNCE);
    }

    #[test]
    fn watch_requires_paths() {
        let err = watch_config(&tree(vec![scalar("debounce", "1s")])).unwrap_err();
        assert_eq!(err.key, "paths");
        assert!(err.problem.contains("required"), "{}", err.problem);
    }

    #[test]
    fn watch_rejects_a_bad_event_kind() {
        let err = watch_config(&tree(vec![
            scalar("paths", "content"),
            list("events", &["create", "touch"]),
        ]))
        .unwrap_err();
        assert_eq!(err.key, "events");
        assert!(err.problem.contains("event kind"), "{}", err.problem);
    }

    #[test]
    fn watch_dedupes_repeated_events() {
        let cfg = watch_config(&tree(vec![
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
        let err = watch_config(&tree(vec![
            scalar("paths", "content"),
            scalar("debounce", "soon"),
        ]))
        .unwrap_err();
        assert_eq!(err.key, "debounce");
        assert!(err.problem.contains("duration"), "{}", err.problem);
    }

    #[test]
    fn watch_rejects_an_unknown_key() {
        let err = watch_config(&tree(vec![
            scalar("paths", "content"),
            scalar("recursive", "true"),
        ]))
        .unwrap_err();
        assert_eq!(err.key, "recursive");
        assert!(err.problem.contains("unknown setting"), "{}", err.problem);
    }

    // --- none --------------------------------------------------------------

    #[test]
    fn none_accepts_an_empty_block() {
        // A `none` trigger takes no settings: an empty tree validates.
        assert!(none_config(&tree(vec![])).is_ok());
    }

    #[test]
    fn none_rejects_any_key() {
        // Any key is unknown (there are none valid); with no candidate to suggest, the
        // rejection carries no "did you mean?" hint.
        let err = none_config(&tree(vec![scalar("nope", "x")])).unwrap_err();
        assert_eq!(err.key, "nope");
        assert!(err.problem.contains("unknown setting"), "{}", err.problem);
        assert!(
            !err.problem.contains("did you mean"),
            "no candidate to suggest: {}",
            err.problem
        );
    }

    #[test]
    fn all_three_event_kinds_map() {
        let cfg = watch_config(&tree(vec![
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

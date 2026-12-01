//! The service kinds' entries (reference §11): what each kind runs on, and for each key it
//! takes the Type, Default and Notes cells of the kind's table, worded as the reference words
//! them. The reference is hand-written prose, so a test parses its tables and holds this one
//! to every cell: a note the reference writes as "as for daily", a kind's own row by
//! another's, is spelled out here.

use std::fmt::Write as _;

use super::EntryDoc;
use crate::schema::{self, ValueType};

/// What a compiled-in kind's service runs on, §11.1's Runs column, by kind.
pub(super) const RUNS: [(&str, &str); 7] = [
    ("interval", "every so often"),
    ("daily", "at times of day"),
    ("hourly", "at minutes past each hour"),
    ("monthly", "on days of the month"),
    ("fswatch", "when files change"),
    ("webhook", "when an HTTP request arrives"),
    ("manual", "only when asked"),
];

/// One key of a kind's table (§11.2–§11.8): its Type, Default and Notes cells.
pub(super) struct Row {
    pub(super) kind: &'static str,
    pub(super) key: &'static str,
    pub(super) ty: &'static str,
    pub(super) default: &'static str,
    pub(super) notes: &'static str,
}

const fn row(
    kind: &'static str,
    key: &'static str,
    ty: &'static str,
    default: &'static str,
    notes: &'static str,
) -> Row {
    Row {
        kind,
        key,
        ty,
        default,
        notes,
    }
}

const SYSTEMS: &str = "the system's";
const IANA: &str = "`str`, an IANA zone name";
const ZONE_NOTE: &str = "the zone `at` and `day` are read in";
const DAY_NOTE: &str = "the days it runs on";
const MISSED_NOTE: &str = "make up one time missed while afkd was down";
const WEEKDAYS: &str = "`list[time.Weekday]`";
const HH_MM: &str = "`list[str]` of `\"HH:MM\"` times";

/// Every key of every compiled-in kind, in the order of the tables, each as the reference
/// words it; `manual` has no keys (§11.8).
pub(super) const ROWS: [Row; 22] = [
    row(
        "interval",
        "every",
        "`duration`, or a jitter range",
        "required",
        "the gap between one run's end and the next run's start",
    ),
    row(
        "interval",
        "run_missed",
        "`bool`",
        "`false`",
        "keep the countdown across a restart, and make up a run missed while afkd was down",
    ),
    row(
        "daily",
        "at",
        HH_MM,
        "required",
        "when each day the service runs",
    ),
    row(
        "daily",
        "day",
        "`list[time.Weekday]`: `Mon`, `Tue`, `Wed`, `Thu`, `Fri`, `Sat` and `Sun`",
        "every day",
        DAY_NOTE,
    ),
    row("daily", "timezone", IANA, SYSTEMS, ZONE_NOTE),
    row("daily", "run_missed", "`bool`", "`false`", MISSED_NOTE),
    row(
        "hourly",
        "at",
        "`list[str]` of `\":MM\"` minutes",
        "required",
        "the minutes past each hour the service runs at",
    ),
    row(
        "hourly",
        "between",
        "`list[str]` of two `\"HH:MM\"` times",
        "all day",
        "the window of hours it runs in: from the first time, up to but not including the second",
    ),
    row("hourly", "day", WEEKDAYS, "every day", DAY_NOTE),
    row("hourly", "timezone", IANA, SYSTEMS, ZONE_NOTE),
    row("hourly", "run_missed", "`bool`", "`false`", MISSED_NOTE),
    row(
        "monthly",
        "day",
        "`list` of day tokens",
        "required",
        "the days of the month the service runs on",
    ),
    row(
        "monthly",
        "at",
        HH_MM,
        "required",
        "when on each of those days",
    ),
    row("monthly", "timezone", IANA, SYSTEMS, ZONE_NOTE),
    row("monthly", "run_missed", "`bool`", "`false`", MISSED_NOTE),
    row(
        "fswatch",
        "paths",
        "`list[str]` of paths",
        "required",
        "the files and directories watched; relative ones under `work_dir`",
    ),
    row(
        "fswatch",
        "events",
        "`list` of `create`, `modify` and `delete`",
        "all three",
        "the kinds of change that count",
    ),
    row(
        "fswatch",
        "match",
        "`list[str]` of globs",
        "everything",
        "only the paths that match one count",
    ),
    row(
        "fswatch",
        "ignore",
        "`list[str]` of globs",
        "nothing",
        "the paths that match one never count",
    ),
    row(
        "fswatch",
        "debounce",
        "`duration`",
        "`500ms`",
        "the quiet after the last change before the run starts; no jitter range",
    ),
    row(
        "webhook",
        "secret",
        "`str`",
        "required",
        "the last segment of the hook's URL, `/hook/<secret>`",
    ),
    row(
        "webhook",
        "listen",
        "`str`, `host:port`",
        "`\"127.0.0.1:8787\"`",
        "the address the hook's server listens on",
    ),
];

/// The cells of key `key` of kind `kind`.
pub(super) fn cells(kind: &str, key: &str) -> Option<&'static Row> {
    ROWS.iter().find(|row| row.kind == kind && row.key == key)
}

/// What a service of kind `kind` runs on.
pub(super) fn runs(kind: &str) -> Option<&'static str> {
    RUNS.iter()
        .find(|(name, _)| *name == kind)
        .map(|(_, on)| *on)
}

/// The entry of compiled-in service kind `kind`: `service(<kind>)`, what it runs on, and in
/// full each setting of the kind with its cells, then each slot a service of it has with the
/// parameters it is passed.
pub(super) fn kind_entry(kind: &str) -> Option<EntryDoc> {
    let schema_of = schema::trigger(kind)?;
    let summary = runs(kind)?;
    let signature = format!("service({kind})");
    let mut full = format!("{signature}\n\n{summary}\n");
    let service = schema::service(&schema_of);
    full.push_str("\nSettings:\n");
    if schema_of.settings.keys.is_empty() {
        full.push_str("  none\n");
    }
    for key in &schema_of.settings.keys {
        match cells(kind, &key.name) {
            Some(row) => {
                let default = match row.default {
                    "required" => "required".to_owned(),
                    other => format!("default {other}"),
                };
                let _ = writeln!(full, "  {}: {}, {default}. {}", key.name, row.ty, row.notes);
            }
            None => {
                let _ = writeln!(full, "  {}", key.name);
            }
        }
    }
    full.push_str("\nSlots:\n");
    for key in &service.keys {
        if let ValueType::Slot(sig) = &key.ty {
            let _ = writeln!(full, "  {}: {}", key.name, sig.shown());
        }
    }
    Some(EntryDoc {
        name: kind.to_owned(),
        signature,
        summary: Some(summary.to_owned()),
        full,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    /// The reference's §11, from its heading to §12's.
    fn reference_11() -> &'static str {
        let reference = include_str!("../../../../docs/language/reference.md");
        let start = reference
            .find("\n## 11. ")
            .expect("the reference has a §11");
        let end = reference[start..]
            .find("\n## 12. ")
            .expect("the reference has a §12");
        &reference[start..start + end]
    }

    /// The cells of a table row `| a | b | c |`.
    fn cells_of(line: &str) -> Vec<&str> {
        line.trim()
            .strip_prefix("| ")
            .and_then(|rest| rest.strip_suffix(" |"))
            .map_or_default(|rest| rest.split(" | ").collect())
    }

    /// The text of a cell inside one pair of backticks: `daily` of `` `daily` ``.
    fn ticked(cell: &str) -> &str {
        cell.strip_prefix('`')
            .and_then(|rest| rest.strip_suffix('`'))
            .unwrap_or(cell)
    }

    /// Each kind's rows of §11.2–§11.8: the Type, Default and Notes cells by kind and key,
    /// in the table's order, a note "as for daily" read as that kind's cell for the key.
    fn reference_rows() -> BTreeMap<(String, String), [String; 3]> {
        let mut raw: BTreeMap<(String, String), [String; 3]> = BTreeMap::new();
        let mut order: Vec<(String, String)> = Vec::new();
        let mut kind = String::new();
        for line in reference_11().lines() {
            if let Some(heading) = line.strip_prefix("### 11.") {
                kind = heading.split('`').nth(1).map_or_default(str::to_owned);
                continue;
            }
            let cells = cells_of(line);
            let [key, ty, default, notes] = cells.as_slice() else {
                continue;
            };
            if kind.is_empty() || !key.starts_with('`') || *key == "`Key`" {
                continue;
            }
            if !RUNS.iter().any(|(name, _)| *name == kind) {
                continue;
            }
            let id = (kind.clone(), ticked(key).to_owned());
            order.push(id.clone());
            raw.insert(id, [ty.to_string(), default.to_string(), notes.to_string()]);
        }
        let mut resolved = raw.clone();
        for (id, cells) in &raw {
            let mut notes = cells[2].clone();
            while let Some(other) = notes
                .strip_prefix("as for `")
                .and_then(|rest| rest.strip_suffix('`'))
            {
                let next = raw
                    .get(&(other.to_owned(), id.1.clone()))
                    .unwrap_or_else(|| panic!("{} of {other} is not in §11", id.1));
                notes = next[2].clone();
            }
            let row = resolved.get_mut(id).expect("a row of the table");
            row[2] = notes;
        }
        resolved
    }

    #[test]
    fn the_kinds_table_matches_the_reference_cell_for_cell() {
        let reference = reference_rows();
        let ours: BTreeMap<(String, String), [String; 3]> = ROWS
            .iter()
            .map(|row| {
                (
                    (row.kind.to_owned(), row.key.to_owned()),
                    [
                        row.ty.to_owned(),
                        row.default.to_owned(),
                        row.notes.to_owned(),
                    ],
                )
            })
            .collect();
        assert_eq!(ours, reference);
        // The notes a table leaves to another kind's row read that row's.
        for kind in ["hourly", "monthly"] {
            for key in ["timezone", "run_missed"] {
                let own = cells(kind, key).expect("a row").notes;
                let daily = cells("daily", key).expect("a row").notes;
                assert_eq!(own, daily, "{kind} {key}");
            }
        }
        assert_eq!(cells("hourly", "day").expect("a row").notes, DAY_NOTE);
    }

    #[test]
    fn the_runs_column_matches_the_reference() {
        let reference: Vec<(String, String)> = reference_11()
            .lines()
            .map(cells_of)
            .filter(|cells| {
                cells.len() == 4 && cells[1].starts_with("`svc:") && cells[3].starts_with("§11.")
            })
            .map(|cells| (ticked(cells[0]).to_owned(), cells[2].to_owned()))
            .collect();
        let ours: Vec<(String, String)> = RUNS
            .iter()
            .map(|(kind, on)| ((*kind).to_owned(), (*on).to_owned()))
            .collect();
        assert_eq!(ours, reference);
    }

    #[test]
    fn every_key_of_every_kind_has_its_cells() {
        for (kind, _) in RUNS {
            let schema = schema::trigger(kind).expect("a compiled-in kind");
            for key in &schema.settings.keys {
                assert!(cells(kind, &key.name).is_some(), "{kind} {}", key.name);
            }
            let rows = ROWS.iter().filter(|row| row.kind == kind).count();
            assert_eq!(rows, schema.settings.keys.len(), "{kind}");
        }
    }

    #[test]
    fn a_kind_entry_lists_its_settings_and_slots() {
        let manual = kind_entry("manual").expect("a kind");
        assert_eq!(manual.signature, "service(manual)");
        assert_eq!(manual.summary.as_deref(), Some("only when asked"));
        assert!(
            manual.full.contains("Settings:\n  none\n"),
            "{}",
            manual.full
        );
        assert!(
            manual.full.contains("  on_run: (run: afkd.Run)\n"),
            "{}",
            manual.full
        );
        assert!(
            manual.full.contains("  on_start: none\n"),
            "{}",
            manual.full
        );

        let hourly = kind_entry("hourly").expect("a kind");
        assert!(
            hourly
                .full
                .contains("  day: `list[time.Weekday]`, default every day. the days it runs on\n"),
            "{}",
            hourly.full
        );
        assert!(
            hourly
                .full
                .contains("  at: `list[str]` of `\":MM\"` minutes, required. "),
            "{}",
            hourly.full
        );
        assert!(!hourly.full.contains("as for"), "{}", hourly.full);
        assert!(kind_entry("nope").is_none());
    }
}

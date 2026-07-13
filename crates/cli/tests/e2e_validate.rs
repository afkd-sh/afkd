//! End-to-end `afkd validate` tests: the aligned findings card — multiple errors
//! and warnings collected per run, interleaved in source order, with a
//! severity-coloured glyph and a fault-count verdict — plus the fatal cascade guard,
//! the required/optional matrix, the regression locks, and the exit codes (AC A–J).
//!
//! `validate` is a non-interactive read-only mode, so each case is a straight
//! spawn-and-capture (no PTY): `afkd validate` resolves the ADR-0020 §2 default under
//! the controlled `$HOME` [`dir_with_config`] seeds. Captures are piped (non-TTY), so
//! colour is auto-stripped and the asserted bytes are the plain aligned block.

mod common;

use common::*;

/// `afkd validate` over the seeded default config, returning `(stdout, stderr, code)`.
fn validate(dir: &std::path::Path) -> (String, String, Option<i32>) {
    let out = run_subcommand(dir, "validate");
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code(),
    )
}

/// The byte index of `needle` in `haystack`, or a panic naming the missing text.
fn at(haystack: &str, needle: &str) -> usize {
    haystack
        .find(needle)
        .unwrap_or_else(|| panic!("expected to find {needle:?} in:\n{haystack}"))
}

#[test]
fn exhaustive_multi_error_reports_every_finding_and_a_count_verdict() {
    // AC A: several independent recoverable mistakes are ALL reported — a parse-phase
    // unknown step and a semantic required-block gap — with the fault-count verdict,
    // exit 1, and NO stopped-early suffix (the scan reached EOF cleanly).
    let dir = dir_with_config(
        "workflow w {\n  frobnicate\n  run_cmd \"true\"\n}\n\
         service s {\n  trigger interval { }\n}\n",
    );
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(1), "any error ⇒ exit 1");
    // A parse-phase unknown step (the workflow recovers and keeps its other step) and a
    // semantic required-block gap both surface.
    assert!(
        stderr.contains("unknown step `frobnicate` in workflow `w`"),
        "{stderr}"
    );
    assert!(
        stderr.contains("service `s` has no `run` block"),
        "{stderr}"
    );
    assert!(
        stdout.contains(": invalid — 2 errors, 0 warnings"),
        "{stdout}"
    );
    assert!(
        !stdout.contains("stopped early") && !stderr.contains("stopped early"),
        "a clean-EOF scan is exhaustive, never stopped early: {stdout}{stderr}"
    );
}

#[test]
fn an_included_files_error_is_attributed_to_the_include_not_the_main_config() {
    // A well-formed main config that `include`s a broken file must locate the
    // fault at the INCLUDED file (with an `(included by <root>)` trail) and must NOT
    // brand the main config invalid — the verdict names the include instead. The main
    // `afkd.conf` here only carries the `include`; the triggerless service lives wholly
    // in `broken.conf`.
    let dir = dir_with_config("include \"broken.conf\"\n");
    write_sibling(
        dir.path(),
        "broken.conf",
        "service s { run { run_cmd \"true\" } }\n",
    );
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(1), "an include-only break still fails overall");
    // The card row is located at the included file + its per-file line, with the fault
    // wording flowing from the config core, and trails `(included by <…>/afkd.conf)`.
    assert!(stderr.contains("broken.conf:1"), "{stderr}");
    assert!(stderr.contains("service `s` has no trigger"), "{stderr}");
    assert!(
        stderr.contains("(included by ") && stderr.contains("afkd.conf)"),
        "the row trails the including root: {stderr}"
    );
    // The verdict names the INCLUDE, and never brands the clean main config invalid.
    assert!(stdout.contains("broken.conf: invalid"), "{stdout}");
    assert!(
        !stdout.contains("afkd.conf: invalid"),
        "the main config is clean and must not be branded invalid: {stdout}"
    );
}

#[test]
fn a_fatal_structural_fault_reports_one_finding_stopped_early() {
    // AC B: a file missing one `}` reports EXACTLY ONE finding plus `(stopped early;
    // fix and re-run)`, exit 1 — the card carries a single `✗` (no `expected …`
    // cascade), and the verdict never reads a bare `1 error`.
    let dir = dir_with_config("workflow w {\n  run_cmd \"true\"\n");
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(1));
    assert!(stderr.contains("unclosed block opened here"), "{stderr}");
    assert!(
        stdout.contains(": invalid — 1 error (stopped early; fix and re-run)"),
        "{stdout}"
    );
    // The card (stderr) holds exactly one `✗` finding — no cascade of phantoms.
    assert_eq!(
        stderr.matches('✗').count(),
        1,
        "exactly one finding, no cascade: {stderr}"
    );
    assert!(!stderr.contains("expected"), "no phantom errors: {stderr}");
}

#[test]
fn errors_and_warnings_interleave_in_source_order() {
    // AC C: errors (`✗`) and warnings (`⚠`) render in ONE block sorted by `file:line`,
    // NOT "all errors then all warnings". A deprecation on line 3 sits BETWEEN the two
    // empty-sandbox errors on lines 1 and 7.
    let dir = dir_with_config(
        "sandbox a { }\n\
         service s {\n  root \"/tmp\"\n  trigger interval { }\n  run { }\n}\n\
         sandbox b { }\n",
    );
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(1));
    // Interleaved by source line: sandbox a (1) < deprecated `root` (3) < sandbox b (7).
    let a = at(&stderr, "sandbox `a` is empty");
    let b = at(&stderr, "deprecated key `root`");
    let c = at(&stderr, "sandbox `b` is empty");
    assert!(a < b && b < c, "not interleaved by source order:\n{stderr}");
    assert!(
        stdout.contains(": invalid — 2 errors, 1 warning"),
        "{stdout}"
    );
}

#[test]
fn required_block_gaps_are_each_reported() {
    // AC F: service-without-`run`, agent-without-`worker`, and an empty `sandbox` are
    // each an error (the sandbox fix names the explicit `network none` deny form).
    let svc = dir_with_config("service s { trigger interval { } }\n");
    assert!(validate(svc.path())
        .1
        .contains("service `s` has no `run` block"));

    let agent = dir_with_config("agent a { }\n");
    assert!(validate(agent.path())
        .1
        .contains("agent `a` has no `worker` block"));

    let sandbox = dir_with_config("sandbox x { }\n");
    let (_out, stderr, code) = validate(sandbox.path());
    assert_eq!(code, Some(1));
    assert!(stderr.contains("sandbox `x` is empty"), "{stderr}");
    assert!(
        stderr.contains("write `network none`"),
        "the fix names the deny form: {stderr}"
    );
}

#[test]
fn an_empty_workflow_is_a_warning_and_the_config_stays_valid() {
    // AC F: an empty workflow is a NUDGE — a `⚠` line, but the config is still valid
    // (exit 0, `✓ … valid`).
    let dir = dir_with_config("workflow w { }\n");
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "a warnings-only config is valid");
    assert!(stderr.contains("empty workflow `w`"), "{stderr}");
    assert!(stdout.contains(": valid"), "{stdout}");
}

#[test]
fn an_unrecognized_model_is_a_warning_and_the_config_stays_valid() {
    // An unrecognized `worker claude { model … }` is a NUDGE, not a fault — the
    // value forwards to claude as-is and earns one aligned `⚠` line with a "did you
    // mean" hint, but the config is still valid (exit 0, `✓ … valid`).
    let dir = dir_with_config(
        "agent bot { worker claude { model fable } }\n\
         service s { trigger interval { } run { run_agent bot { prompt \"x\" } } }\n",
    );
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "a warning never changes the exit code");
    assert!(
        stderr.contains(
            "unrecognized model `fable` in agent `bot` — forwarded to the worker as-is  \
             → did you mean `claude-fable-5`?"
        ),
        "{stderr}"
    );
    assert!(
        stderr.trim_start().starts_with('⚠'),
        "an aligned ⚠ line: {stderr}"
    );
    assert!(stdout.contains(": valid"), "{stdout}");
}

#[test]
fn doctor_emits_the_unknown_model_warning_without_failing_on_it() {
    // The same warning surfaces on `doctor` — emitted to stderr before the
    // readiness pass — and never turns the exit into an error (a warning alone is not
    // a fault). The readiness verdict may be ready/not-ready depending on the host, so
    // the exit is only asserted to be non-error (never 1).
    let dir = dir_with_config(
        "agent bot { worker claude { model fable } }\n\
         service s { trigger interval { } run { run_agent bot { prompt \"x\" } } }\n",
    );
    let out = run_subcommand(dir.path(), "doctor");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr
            .contains("unrecognized model `fable` in agent `bot` — forwarded to the worker as-is"),
        "{stderr}"
    );
    assert_ne!(
        out.status.code(),
        Some(1),
        "a warning alone never makes doctor exit 1: {stderr}"
    );
}

#[test]
fn a_recognized_model_prints_no_unknown_model_warning() {
    // A recognized model (an alias here) loads silently — no `⚠` line, clean
    // `✓ … valid`, nothing on stderr.
    let dir = dir_with_config(
        "agent bot { worker claude { model opus } }\n\
         service s { trigger interval { } run { run_agent bot { prompt \"x\" } } }\n",
    );
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0));
    assert!(stdout.contains(": valid"), "{stdout}");
    assert!(
        !stderr.contains("unrecognized model"),
        "a recognized model is silent: {stderr:?}"
    );
}

#[test]
fn monthly_day_31_is_a_warning_and_stays_valid() {
    // ADR-0048: a `day 31` overshoot is a NUDGE, not a fault — one aligned `⚠`
    // line naming the overshoot and the skipped months, but the config is still valid
    // (exit 0, `✓ … valid`). This exercises the no-error render path end-to-end.
    let dir = dir_with_config(
        "service month_end { trigger monthly { day 31; at \"09:00\" } run { run_cmd \"true\" } }\n",
    );
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(
        code,
        Some(0),
        "an overshoot warning never changes the exit code"
    );
    assert!(
        stderr.contains(
            "monthly day `31` in `month_end` overshoots short months  \
             → day 31 does not occur in Feb/Apr/Jun/Sep/Nov; those months are skipped"
        ),
        "{stderr}"
    );
    assert!(
        stderr.trim_start().starts_with('⚠'),
        "an aligned ⚠ line: {stderr}"
    );
    assert!(stdout.contains(": valid"), "{stdout}");
}

#[test]
fn monthly_fifth_ordinal_is_a_warning_and_stays_valid() {
    // ADR-0054: a `fifth-mon` overshoot is a NUDGE, not a fault — one
    // aligned `⚠` line naming the token and the month-independent skip, and the config
    // is still valid (exit 0, `✓ … valid`). The sibling of the `day 31` case above.
    let dir = dir_with_config(
        "service sweep { trigger monthly { day fifth-mon; at \"09:00\" } run { run_cmd \"true\" } }\n",
    );
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(
        code,
        Some(0),
        "an overshoot warning never changes the exit code"
    );
    assert!(
        stderr.contains(
            "monthly day `fifth-mon` in `sweep` overshoots short months  \
             → a fifth weekday does not occur in every month; those months are skipped"
        ),
        "{stderr}"
    );
    assert!(
        stderr.trim_start().starts_with('⚠'),
        "an aligned ⚠ line: {stderr}"
    );
    assert!(stdout.contains(": valid"), "{stdout}");
}

#[test]
fn monthly_ordinal_weekdays_parse_and_stay_silent() {
    let dir = dir_with_config(
        "service reports { trigger monthly { day 1 last first-mon last-fri; at \"09:00\" } \
         run { run_cmd \"true\" } }\n",
    );
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0));
    assert!(stdout.contains(": valid"), "{stdout}");
    assert!(
        !stderr.contains("overshoots"),
        "an ordinal monthly with no fifth is silent: {stderr:?}"
    );
}

#[test]
fn monthly_misspelled_ordinal_is_an_error_with_a_hint() {
    // ADR-0054: the spelling is one way only — `1st-mon` faults with an aligned `✗`,
    // exit 1, and a "did you mean …?" hint naming the valid token.
    let dir = dir_with_config(
        "service s { trigger monthly { day 1st-mon; at \"09:00\" } run { run_cmd \"true\" } }\n",
    );
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(1), "a misspelled ordinal is a fault");
    assert!(stderr.contains("did you mean `first-mon`?"), "{stderr}");
    assert!(stderr.contains('✗'), "an aligned ✗ line: {stderr}");
    assert!(stdout.contains(": invalid"), "{stdout}");
}

#[test]
fn monthly_day_32_is_an_error() {
    // ADR-0048: an out-of-range `day 32` is a hard fault (not an overshoot warning) —
    // it faults at wiring with an aligned `✗`, exit 1, `✗ … invalid`.
    let dir = dir_with_config(
        "service s { trigger monthly { day 32; at \"09:00\" } run { run_cmd \"true\" } }\n",
    );
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(1), "an out-of-range day is a fault");
    assert!(stderr.contains("day-of-month"), "{stderr}");
    assert!(stderr.contains('✗'), "an aligned ✗ line: {stderr}");
    assert!(stdout.contains(": invalid"), "{stdout}");
}

#[test]
fn monthly_day_1_is_silent() {
    // ADR-0048: a `day 1` monthly (no overshoot) loads silently — no `⚠` line, clean
    // `✓ … valid`, nothing about a monthly overshoot on stderr.
    let dir = dir_with_config(
        "service s { trigger monthly { day 1; at \"09:00\" } run { run_cmd \"true\" } }\n",
    );
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0));
    assert!(stdout.contains(": valid"), "{stdout}");
    assert!(
        !stderr.contains("overshoots"),
        "a non-overshoot monthly is silent: {stderr:?}"
    );
}

#[test]
fn an_empty_trello_trigger_block_is_now_rejected() {
    // AC F: the `trigger trello { }` hole is closed — a cred-less block faults at
    // wiring (the required `board` is missing), exit 1.
    let dir = dir_with_config("service s { trigger trello { } run { } }\n");
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(1));
    assert!(stderr.contains("trello"), "{stderr}");
    assert!(
        stderr.contains("board"),
        "the missing required cred: {stderr}"
    );
    assert!(stdout.contains(": invalid"), "{stdout}");
}

#[test]
fn a_clean_config_prints_exactly_the_valid_verdict() {
    // AC D regression lock: a clean config prints exactly `✓ <path>: valid` to stdout,
    // nothing to stderr, exit 0.
    let dir = dir_with_config("workflow w { run_cmd \"true\" }\n");
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0));
    assert!(
        stdout.starts_with("✓ ") && stdout.trim_end().ends_with(": valid"),
        "{stdout}"
    );
    assert!(
        stderr.is_empty(),
        "no notices on a clean config: {stderr:?}"
    );
}

#[test]
fn a_config_with_includes_names_every_file_it_checked() {
    // The verdict names the root, but the check covered the whole include closure. Both
    // files are named, by full path, under a `checked N files:` header — so an edit to a
    // fragment the root does not include can no longer hide behind a `✓ valid`. Exit 0.
    let dir = dir_with_config("include \"extra.conf\"\nworkflow w { run_cmd \"true\" }\n");
    write_sibling(
        dir.path(),
        "extra.conf",
        "workflow x { run_cmd \"true\" }\n",
    );
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "the listing is purely additive: {stdout}");
    let root = dir.path().join(".afkd/afkd.conf");
    let extra = dir.path().join(".afkd/extra.conf");
    assert!(
        stdout.starts_with(&format!("✓ {}: valid\n", root.display())),
        "the verdict line is unchanged: {stdout}"
    );
    assert!(stdout.contains("  checked 2 files:\n"), "{stdout}");
    assert!(
        stdout.contains(&format!("    {}\n", root.display())),
        "the root is part of the closure it lists: {stdout}"
    );
    assert!(
        stdout.contains(&format!("    {}\n", extra.display())),
        "the included fragment is named, so its coverage is visible: {stdout}"
    );
    assert!(
        stderr.is_empty(),
        "no notices on a clean config: {stderr:?}"
    );
}

#[test]
fn an_unreadable_include_is_never_listed_as_checked() {
    // A missing include is a recoverable *error*, so the run renders the findings card
    // (exit 1) — and no `checked` header, because nothing may claim coverage of a file
    // that was never read.
    let dir = dir_with_config("include \"gone.conf\"\nworkflow w { run_cmd \"true\" }\n");
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(1), "a missing include is still an error");
    assert!(stderr.contains("gone.conf"), "{stderr}");
    assert!(stdout.contains(": invalid"), "{stdout}");
    assert!(
        !stdout.contains("checked") && !stderr.contains("checked"),
        "the ✗ path grew no file listing: {stdout}{stderr}"
    );
}

#[test]
fn doctor_names_the_same_closure_under_the_verdict_it_shares() {
    // `doctor` shares `validate`'s config verdict line, so it shares the listing — and it
    // is the real binary, not the renderer, that has to hand its own closure over. The
    // listing sits under the verdict it qualifies and above the (unrelated) host
    // readiness line. Exit 0: a probe-free config is vacuously ready.
    let dir = dir_with_config("include \"extra.conf\"\nworkflow w { run_cmd \"true\" }\n");
    write_sibling(
        dir.path(),
        "extra.conf",
        "workflow x { run_cmd \"true\" }\n",
    );
    let out = run_subcommand(dir.path(), "doctor");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{stdout}");
    let root = dir.path().join(".afkd/afkd.conf");
    let extra = dir.path().join(".afkd/extra.conf");
    assert!(stdout.contains("  checked 2 files:\n"), "{stdout}");
    assert!(
        stdout.contains(&format!("    {}\n", root.display())),
        "the root is part of the closure it lists: {stdout}"
    );
    assert!(
        stdout.contains(&format!("    {}\n", extra.display())),
        "the included fragment is named, so its coverage is visible: {stdout}"
    );
    assert!(
        at(&stdout, "checked 2 files:") > at(&stdout, ": valid"),
        "the listing qualifies the verdict above it: {stdout}"
    );
    assert!(
        at(&stdout, "checked 2 files:") < at(&stdout, "ready — "),
        "…and belongs to the config verdict, not the host probes: {stdout}"
    );
}

#[test]
fn a_warnings_only_config_keeps_the_deprecation_card_and_stays_valid() {
    // AC D regression lock: a deprecation-only config still verdicts `✓ valid` (exit 0)
    // with the aligned deprecation card + caveat on stderr — the byte-for-byte path.
    let dir =
        dir_with_config("service s { trigger interval { } on_trigger { run_cmd \"true\" } }\n");
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0));
    assert!(stdout.contains(": valid"), "{stdout}");
    assert!(
        stderr.contains("deprecated key `on_trigger` in `s`") && stderr.contains("→ use `run`"),
        "{stderr}"
    );
    assert!(stderr.contains("deprecated keys"), "the caveat: {stderr}");
}

#[test]
fn exit_codes_are_zero_clean_one_on_error_and_doctor_still_surfaces_faults() {
    // AC I: 0 on a clean config, 1 on any error; and `doctor` (which shares the load
    // front-half, unchanged) still surfaces a structured fault and exits non-zero on an
    // invalid config.
    let clean = dir_with_config("workflow w { run_cmd \"true\" }\n");
    assert_eq!(validate(clean.path()).2, Some(0));

    let broken = dir_with_config("service s { trigger interval { } }\n");
    assert_eq!(validate(broken.path()).2, Some(1));

    // `doctor` over a wire-time-invalid config (an unknown trigger kind) still fails.
    let doc = dir_with_config("service s { trigger bogus { } on_trigger { run_cmd \"true\" } }\n");
    let out = run_subcommand(doc.path(), "doctor");
    assert_ne!(
        out.status.code(),
        Some(0),
        "doctor fails on an invalid config"
    );
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        combined.contains("bogus"),
        "doctor names the fault: {combined}"
    );
}

#[test]
fn validate_is_static_and_creates_no_run_artifacts() {
    // ADR-0050 §4 (as amended): the per-run file-log tee rides the run path only. The
    // `validate` build constructs each service's trigger to read its warnings and drops
    // it without ever firing, so it stays `run_log: None` — and, more broadly, static:
    // a successful `validate` over a real service must leave no `.afkd/runs` behind.
    let dir = dir_with_config(
        "service worker { trigger interval { every 1s } run { run_cmd \"true\" } }\n",
    );
    let (_, _, code) = validate(dir.path());
    assert_eq!(code, Some(0), "the config is valid");
    assert!(
        !dir.path().join(".afkd").join("runs").exists(),
        "`validate` touched the filesystem — it must be config-only"
    );
    assert!(run_logs(dir.path(), "worker").is_empty());
}

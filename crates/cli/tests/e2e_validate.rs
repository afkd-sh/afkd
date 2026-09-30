//! End-to-end `afkd validate` tests: the aligned findings card — multiple errors
//! and warnings collected per run, interleaved in source order, with a
//! severity-coloured glyph and a fault-count verdict — plus the fatal cascade guard,
//! the required/optional matrix, the regression locks, and the exit codes (AC A–J).
//!
//! `validate` is a non-interactive read-only mode, so each case is a straight
//! spawn-and-capture (no PTY): `afkd validate` resolves the ADR-0020 §2 default under
//! the controlled `$HOME` [`v1::dir_with_config`] seeds. Captures are piped (non-TTY), so
//! colour is auto-stripped and the asserted bytes are the plain aligned block.

mod common;

use std::path::{Path, PathBuf};

use common::*;

/// The shipped example corpus, reached from this crate the way the doc manuals are.
const EXAMPLES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../examples");

/// The number of entry files (`daemon.afkd`) `examples/` holds today — the tour and 25
/// gallery lessons. A floor, not an equality: a new example must be *covered*, not
/// counted, and the walk finds it the day it lands.
const MIN_SHIPPED_EXAMPLES: usize = 26;

/// `afkd validate` over the seeded default config, returning `(stdout, stderr, code)`.
fn validate(dir: &std::path::Path) -> (String, String, Option<i32>) {
    let out = run_subcommand(dir, "validate");
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code(),
    )
}

/// Every file under `dir`, recursively, appended to `into` — except the `plugins/`
/// directory directly under `root`, which holds an installable plugin, not a config.
fn example_files(root: &Path, dir: &Path, into: &mut Vec<PathBuf>) {
    let entries = std::fs::read_dir(dir).unwrap_or_else(|e| panic!("read {}: {e}", dir.display()));
    for entry in entries {
        let path = entry.expect("a readable dir entry").path();
        if path.is_dir() {
            if path != root.join("plugins") {
                example_files(root, &path, into);
            }
        } else {
            into.push(path);
        }
    }
}

/// The files `afkd validate` says it read, from its `Checked N files under <dir>:` list,
/// as paths joined onto that directory. A load that read only its entry file prints no
/// list, so that one file is the whole answer.
fn checked_files(entry: &Path, stdout: &str) -> Vec<PathBuf> {
    let dir = entry.parent().expect("an entry file has a directory");
    let mut lines = stdout
        .lines()
        .skip_while(|l| !l.trim_start().starts_with("Checked "));
    if lines.next().is_none() {
        return vec![entry.to_path_buf()];
    }
    lines
        .take_while(|l| l.starts_with("    "))
        .map(|l| dir.join(l.trim()))
        .collect()
}

#[test]
fn every_shipped_example_passes_the_real_validate_binary() {
    // `examples/README.md` promises the reader "Every example passes `afkd validate`" —
    // the *binary*. The app-side `every_shipped_example_config_is_a_tested_contract`
    // asserts the trigger kinds through the in-process `load`; this is the binary-oracle
    // layer, and it owns the files: every `daemon.afkd` validates clean by its own
    // absolute path, with no warning (so no unreachable package and no stray file), and
    // every other `.afkd` is one of those loads' files, or a `top.afkd` beside an entry,
    // which only `afkd top` reads.
    let root = std::fs::canonicalize(EXAMPLES).expect("examples/ resolves");
    let mut files = Vec::new();
    example_files(&root, &root, &mut files);
    files.sort();
    let relative = |p: &Path| p.strip_prefix(&root).unwrap_or(p).display().to_string();

    // Only config and the README live here: a leftover v1 `.conf` is a failure, not
    // something the walk skips.
    let strays: Vec<String> = files
        .iter()
        .filter(|p| !p.extension().is_some_and(|ext| ext == "afkd"))
        .map(|p| relative(p))
        .filter(|p| !p.ends_with("README.md"))
        .collect();
    assert!(
        strays.is_empty(),
        "examples/ holds files that are neither config nor a README: {strays:?}"
    );

    let is_named = |p: &PathBuf, name: &str| p.file_name().is_some_and(|n| n == name);
    let entries: Vec<&PathBuf> = files
        .iter()
        .filter(|p| is_named(p, "daemon.afkd"))
        .collect();
    // Non-vacuity, in the idiom of `the_sweep_guards_are_not_vacuous`: the walk found a
    // corpus, and it reached the package files that are the reason it recurses.
    assert!(
        entries.len() >= MIN_SHIPPED_EXAMPLES,
        "the walk found only {} `daemon.afkd` under examples/ — at least \
         {MIN_SHIPPED_EXAMPLES} ship today, so the walk is broken",
        entries.len()
    );
    for nested in [
        "tour/agents/agents.afkd",
        "gallery/28-drop-in-directory/jobs/backup.afkd",
    ] {
        assert!(
            files.iter().any(|p| relative(p) == nested),
            "the walk never reached {nested}:\n  {}",
            files
                .iter()
                .map(|p| relative(p))
                .collect::<Vec<_>>()
                .join("\n  ")
        );
    }

    // The positional path overrides the `$HOME` default, so the seeded config is
    // irrelevant — the temp dir is only there to keep `$HOME` off the developer's own.
    let dir = v1::dir_with_config("");
    let mut read = std::collections::BTreeSet::new();
    for entry in &entries {
        let out = run_subcommand_args(dir.path(), &["validate", &entry.display().to_string()]);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.code() == Some(0) && !stderr.contains("warning") && !stdout.contains('⚠'),
            "examples/{}: a shipped example does not validate clean.\n{stdout}{stderr}",
            relative(entry),
        );
        read.extend(checked_files(entry, &stdout));
        let top = entry.with_file_name("top.afkd");
        if top.exists() {
            afkd_config::load_top(&top, &|_| None).unwrap_or_else(|findings| {
                panic!(
                    "examples/{} does not read clean: {findings:?}",
                    relative(&top)
                )
            });
            read.insert(top);
        }
    }

    let unread: Vec<String> = files
        .iter()
        .filter(|p| p.extension().is_some_and(|ext| ext == "afkd") && !read.contains(*p))
        .map(|p| relative(p))
        .collect();
    assert!(
        unread.is_empty(),
        "no example's load reads these files, so nothing proves they validate: {unread:?}"
    );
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
    let dir = v1::dir_with_config(
        "workflow w {\n  frobnicate\n  run_cmd \"true\"\n}\n\
         service s {\n  trigger interval { }\n}\n",
    );
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(1), "any error ⇒ exit 1");
    // A parse-phase unknown step (the workflow recovers and keeps its other step) and a
    // semantic required-block gap both surface.
    assert!(
        stderr.contains("Unknown step `frobnicate` in workflow `w`"),
        "{stderr}"
    );
    assert!(
        stderr.contains("`service` `s` has no `run` block"),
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
fn a_leading_tilde_in_fswatch_paths_fails_the_real_validate_binary() {
    // afkd expands no tilde, so `paths "~/.local/bin"` is a literal directory named `~`
    // under the service root and the watch can only ever fail to arm — silently, since a
    // relative entry is legal. `validate` catches it offline, names the entry, and points
    // at the one spelling that works. Two shipped gallery configs had exactly this.
    let dir = v1::dir_with_config(
        "service selfrestart {\n\
         \x20 trigger fswatch { paths \"~/.local/bin\" glob \"afkd\" }\n\
         \x20 run { run_cmd \"true\" }\n\
         }\n",
    );
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(
        code,
        Some(1),
        "a leading `~` is a load error\n{stdout}{stderr}"
    );
    assert!(stderr.contains("`~/.local/bin`"), "{stderr}");
    assert!(stderr.contains("never expands"), "{stderr}");
    assert!(stderr.contains("`@{env:HOME}/.local/bin`"), "{stderr}");
    assert!(stderr.contains("`./~`"), "{stderr}");

    // The control: the spelling the message teaches, and an absolute entry, both
    // validate — and so does an interior `~`, which is an ordinary file-name character.
    let ok = v1::dir_with_config(
        "service selfrestart {\n\
         \x20 trigger fswatch { paths \"@{env:HOME}/.local/bin\" \"/srv/data\" \"docs/backup~\" }\n\
         \x20 run { run_cmd \"true\" }\n\
         }\n",
    );
    let (stdout, stderr, code) = validate(ok.path());
    assert_eq!(code, Some(0), "{stdout}{stderr}");
}

#[test]
fn an_included_files_error_is_attributed_to_the_include_not_the_main_config() {
    // A well-formed main config that `include`s a broken file must locate the
    // fault at the INCLUDED file (with an `(included by <root>)` trail) and must NOT
    // brand the main config invalid — the verdict names the include instead. The main
    // `afkd.conf` here only carries the `include`; the triggerless service lives wholly
    // in `broken.conf`.
    let dir = v1::dir_with_config("include \"broken.conf\"\n");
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
    assert!(stderr.contains("Service `s` has no trigger"), "{stderr}");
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
    let dir = v1::dir_with_config("workflow w {\n  run_cmd \"true\"\n");
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(1));
    assert!(stderr.contains("Unclosed block opened here"), "{stderr}");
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
    // NOT "all errors then all warnings". An empty-workflow warning on line 2 sits
    // BETWEEN the two empty-sandbox errors on lines 1 and 3.
    let dir = v1::dir_with_config(
        "sandbox a { }\n\
         workflow w { }\n\
         sandbox b { }\n",
    );
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(1));
    // Interleaved by source line: sandbox a (1) < empty workflow (2) < sandbox b (3).
    let a = at(&stderr, "Sandbox `a` is empty");
    let b = at(&stderr, "Workflow `w` has no steps");
    let c = at(&stderr, "Sandbox `b` is empty");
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
    let svc = v1::dir_with_config("service s { trigger interval { } }\n");
    assert!(validate(svc.path())
        .1
        .contains("`service` `s` has no `run` block"));

    let agent = v1::dir_with_config("agent a { }\n");
    assert!(validate(agent.path())
        .1
        .contains("`agent` `a` has no `worker` block"));

    let sandbox = v1::dir_with_config("sandbox x { }\n");
    let (_out, stderr, code) = validate(sandbox.path());
    assert_eq!(code, Some(1));
    assert!(stderr.contains("Sandbox `x` is empty"), "{stderr}");
    assert!(
        stderr.contains("write `network none`"),
        "the fix names the deny form: {stderr}"
    );
}

#[test]
fn an_empty_workflow_is_a_warning_and_the_config_stays_valid() {
    // AC F: an empty workflow is a NUDGE — a `⚠` line, but the config is still valid
    // (exit 0, `✓ … valid`).
    let dir = v1::dir_with_config("workflow w { }\n");
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "a warnings-only config is valid");
    assert!(
        stderr.contains(
            "Workflow `w` has no steps — invoking it does nothing  \
                         → Add a step, or delete the workflow"
        ),
        "{stderr}"
    );
    assert!(stdout.contains(": valid"), "{stdout}");
}

#[test]
fn an_unrecognized_model_is_a_warning_and_the_config_stays_valid() {
    // An unrecognized `worker claude { model … }` is a NUDGE, not a fault — the
    // value forwards to claude as-is and earns one aligned `⚠` line with a "did you
    // mean" hint, but the config is still valid (exit 0, `✓ … valid`).
    let dir = v1::dir_with_config(
        "agent bot { worker claude { model opus-4-8 } }\n\
         service s { trigger interval { } run { run_agent bot { prompt \"x\" } } }\n",
    );
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "a warning never changes the exit code");
    assert!(
        stderr.contains(
            "Unrecognized model `opus-4-8` in agent `bot` — forwarded to the worker as \
             written  → Did you mean `claude-opus-4-8`?"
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
fn an_open_bind_is_a_warning_and_the_config_stays_valid() {
    // ADR-0060 §6 amendment + ADR-0074: a `bind { password none }` is legal and
    // validates (exit 0, `✓ … valid`) but is never silent — EXACTLY ONE aligned `⚠` row
    // whose body names the unauthenticated endpoint and the sentinel, and whose `→` names
    // something the reader can do. What it must NOT carry is the product's plaintext
    // position or "keep it on a trusted network" advice: that lives in ADR-0060 and
    // `llms.txt`, not stapled to every run. The `listen` here is a routable LAN address;
    // the warning is address-blind, so naming the
    // non-loopback address is the daemon's startup line's job, not this one's.
    let dir = v1::dir_with_config("bind {\n  listen \"198.51.100.4:7777\"\n  password none\n}\n");
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "an opted-out bind is valid, not a fault");
    assert_eq!(stderr.matches('⚠').count(), 1, "exactly one row: {stderr}");
    assert!(
        stderr.contains(
            "Unauthenticated TCP endpoint — `password none` waives the shared secret  \
             → Restrict `listen` to a trusted address, or set a `password`"
        ),
        "{stderr}"
    );
    assert!(
        !stderr.contains("plaintext"),
        "no product position: {stderr}"
    );
    assert!(
        !stderr.contains("trusted network"),
        "no network advice: {stderr}"
    );
    assert!(
        stderr.trim_start().starts_with('⚠'),
        "an aligned ⚠ line: {stderr}"
    );
    assert!(stdout.contains(": valid"), "{stdout}");
}

#[test]
fn a_gated_bind_validates_silently() {
    // The mirror: a password-ful `bind` — and a quoted `password "none"`, which is a
    // literal four-letter secret, not the sentinel — validate with NO warning line, so a
    // gated endpoint's output is byte-for-byte what it was before the opt-out existed.
    for src in [
        "bind {\n  listen \"127.0.0.1:8787\"\n  password \"s3cret\"\n}\n",
        "bind {\n  listen \"127.0.0.1:8787\"\n  password \"none\"\n}\n",
    ] {
        let dir = v1::dir_with_config(src);
        let (stdout, stderr, code) = validate(dir.path());
        assert_eq!(code, Some(0), "{src}: {stderr}");
        assert!(!stderr.contains('⚠'), "{src} must not warn: {stderr}");
        assert!(stdout.contains(": valid"), "{stdout}");
    }
}

#[test]
fn doctor_emits_the_unknown_model_warning_without_failing_on_it() {
    // The same warning surfaces on `doctor` — emitted to stderr before the
    // readiness pass — and never turns the exit into an error (a warning alone is not
    // a fault). The readiness verdict may be ready/not-ready depending on the host, so
    // the exit is only asserted to be non-error (never 1).
    let dir = v1::dir_with_config(
        "agent bot { worker claude { model opus-4-8 } }\n\
         service s { trigger interval { } run { run_agent bot { prompt \"x\" } } }\n",
    );
    let out = run_subcommand(dir.path(), "doctor");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(
            "Unrecognized model `opus-4-8` in agent `bot` — forwarded to the worker as written"
        ),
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
    let dir = v1::dir_with_config(
        "agent bot { worker claude { model opus } }\n\
         service s { trigger interval { } run { run_agent bot { prompt \"x\" } } }\n",
    );
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0));
    assert!(stdout.contains(": valid"), "{stdout}");
    assert!(
        !stderr.contains("Unrecognized model"),
        "a recognized model is silent: {stderr:?}"
    );
}

#[test]
fn monthly_day_31_is_a_warning_and_stays_valid() {
    // ADR-0048: a `day 31` overshoot is a NUDGE, not a fault — one aligned `⚠`
    // line naming the overshoot and the skipped months, but the config is still valid
    // (exit 0, `✓ … valid`). This exercises the no-error render path end-to-end.
    let dir = v1::dir_with_config(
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
            "Monthly `day 31` in `month_end` never runs in Feb/Apr/Jun/Sep/Nov — those \
             months are shorter  → Use `day last` to run on the final day of every month"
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
fn instances_auto_without_claims_is_a_warning_and_stays_valid() {
    // ADR-0047's `auto` amendment, through the real binary: an elastic pool behind a
    // trigger that claims no work is a NUDGE, not a fault — one aligned `⚠` line naming
    // the service and the kind, exit 0, and `✓ … valid`. The pool still loads and runs;
    // the copies just double the schedule instead of adding capacity.
    let dir = v1::dir_with_config(
        "service bosse { instances auto
  trigger interval { every \"1m\" }
           run { run_cmd \"true\" } }
",
    );
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "a pool warning never changes the exit code");
    assert!(
        stderr.contains(
            "Service `bosse` grows an `instances auto` pool behind a `interval` trigger — \
             a minted copy runs its own schedule, adding runs, not capacity  → Drop \
             `instances auto`, or set a fixed count"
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
fn instances_auto_on_a_queue_is_a_warning_and_stays_valid() {
    // The sibling nudge: the lane serializes the pool's runs, and the controller never
    // mints against a copy parked at the lane's door, so the pool stops there rather than
    // walking to the ceiling and buys no capacity. Bad, but it breaks nothing — a warning,
    // exit 0, still valid. The lane crosses **resolved** (the namespace walk's canonical
    // name), which is what the operator sees everywhere else.
    let dir = v1::dir_with_config(
        "queue ops::lane
service ops::bosse { instances auto
  queue lane
           trigger linear {
    api_key \"REPLACE_ME\"
             team \"Ops — 東京\"
    label \"ready\"
  }
           run { run_cmd \"true\" } }
",
    );
    plant_linear_plugin(dir.path());
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "a pool warning never changes the exit code");
    assert!(
        stderr.contains(
            "Service `ops::bosse` grows an `instances auto` pool on queue `ops::lane` — \
             the lane serializes the copies, so the pool never grows past its base  → Drop \
             `queue ops::lane`, or drop `instances auto`"
        ),
        "{stderr}"
    );
    // The claim-bearing (plugin) trigger earns no second warning: this pool would grow
    // capacity if the lane were not there.
    assert!(
        !stderr.contains("adding runs, not capacity")
            && !stderr.contains("adding firing, not capacity"),
        "a claim-bearing trigger must not earn the claims warning: {stderr}"
    );
    assert!(stdout.contains(": valid"), "{stdout}");
}

#[test]
fn instances_auto_on_a_paused_queue_earns_only_the_pause_nudge() {
    // A lane declared `parallelism 0` is a hold the operator opens at run time (an
    // `afkd_queue` step), not a narrow lane: the pool waits at its base until then, so
    // "the lane serializes the copies" would be false. Only the lane's own pause nudge
    // speaks, and the config stays valid.
    let dir = v1::dir_with_config(
        "queue ops::lane { parallelism 0 }
service ops::bosse { instances auto
  queue lane
           trigger linear {
    api_key \"REPLACE_ME\"
             team \"Ops — 東京\"
    label \"ready\"
  }
           run { run_cmd \"true\" } }
",
    );
    plant_linear_plugin(dir.path());
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "{stderr}");
    assert!(
        !stderr.contains("serializes the copies"),
        "a paused lane is a hold, not a narrow lane: {stderr}"
    );
    assert!(
        stderr.contains("Queue `ops::lane` is paused at `parallelism 0`"),
        "{stderr}"
    );
    assert!(stdout.contains(": valid"), "{stdout}");
}

#[test]
fn a_paused_queue_is_a_warning_and_stays_valid() {
    // `parallelism 0` is a **pause**, not a fault. The config
    // loads, `afkd validate` exits 0 and prints `: valid`, and one aligned `⚠` line names
    // the lane and says its runs will wait — a deliberate hold reported, never refused.
    //
    // The member on the lane is there so the pause has something to hold; the lane crosses
    // **resolved** (`ops::heavy`), which is what the operator sees everywhere else.
    let dir = v1::dir_with_config(
        "queue ops::heavy { parallelism 0 }
service ops::媒体-ingest {
  queue heavy
  trigger interval { every \"1s\" }
  run { run_cmd \"true\" }
}
",
    );
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "a pause warning never changes the exit code");
    assert!(
        stderr.contains(
            "Queue `ops::heavy` is paused at `parallelism 0` — every run on it waits \
             until the lane is widened  → Set `parallelism` to 1 or more to release it"
        ),
        "{stderr}"
    );
    assert!(
        stderr.trim_start().starts_with('⚠'),
        "an aligned ⚠ line: {stderr}"
    );
    assert!(stdout.contains(": valid"), "{stdout}");

    // …and a lane of one is not a pause, so it says nothing at all.
    let running = v1::dir_with_config(
        "queue ops::heavy { parallelism 1 }
service ops::媒体-ingest {
  queue heavy
  trigger interval { every \"1s\" }
  run { run_cmd \"true\" }
}
",
    );
    let (stdout, stderr, code) = validate(running.path());
    assert_eq!(code, Some(0));
    assert!(!stderr.contains("is paused at"), "{stderr}");
    assert!(stdout.contains(": valid"), "{stdout}");
}

#[test]
fn monthly_fifth_ordinal_is_a_warning_and_stays_valid() {
    // ADR-0054: a `fifth-mon` overshoot is a NUDGE, not a fault — one
    // aligned `⚠` line naming the token and the month-independent skip, and the config
    // is still valid (exit 0, `✓ … valid`). The sibling of the `day 31` case above.
    let dir = v1::dir_with_config(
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
            "Monthly `day fifth-mon` in `sweep` never runs in a month with no fifth \
             Monday  → Use `day last-mon` to run in every month"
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
    let dir = v1::dir_with_config(
        "service reports { trigger monthly { day 1 last first-mon last-fri; at \"09:00\" } \
         run { run_cmd \"true\" } }\n",
    );
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0));
    assert!(stdout.contains(": valid"), "{stdout}");
    assert!(
        !stderr.contains("never runs") && !stderr.contains("never fires"),
        "an ordinal monthly with no fifth is silent: {stderr:?}"
    );
}

#[test]
fn monthly_weekday_class_is_valid_and_never_warns() {
    // ADR-0078: a `weekday`-class `day` list loads and validates, and — unlike
    // `fifth-mon` above — `fifth-weekday` raises **no** `⚠` at all, because every month
    // holds 20 business days. The list mixes all four token kinds so the class travels
    // beside the tokens it is confusable with (`last`, `last-fri`).
    let dir = v1::dir_with_config(
        "service kickoff { trigger monthly { day 1 last first-weekday fifth-weekday \
         last-fri last-weekday; at \"08:30\" } run { run_cmd \"true\" } }\n",
    );
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stdout.contains(": valid"), "{stdout}");
    assert!(
        !stderr.contains('⚠'),
        "a weekday-class monthly warns about nothing: {stderr:?}"
    );
}

#[test]
fn monthly_misspelled_weekday_class_is_an_error_with_a_hint() {
    // ADR-0078: the class spelling is one way only. A two-word `first-business-day`
    // — three parts once split, the shape the structural suggester would otherwise miss
    // — faults with an aligned `✗`, exit 1, and a hint naming `first-weekday`.
    let dir = v1::dir_with_config(
        "service s { trigger monthly { day first-business-day; at \"09:00\" } \
         run { run_cmd \"true\" } }\n",
    );
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("did you mean `first-weekday`?"), "{stderr}");
    assert!(
        stderr.trim_start().starts_with('✗'),
        "an aligned ✗ line: {stderr}"
    );
    assert!(!stdout.contains(": valid"), "{stdout}");
}

#[test]
fn daily_days_still_rejects_the_monthly_weekday_class() {
    // ADR-0078: the class word did not leak into `daily`'s shared `days` vocabulary
    // — `days weekday` is still a load fault, driven end to end through `afkd validate`.
    let dir = v1::dir_with_config(
        "service s { trigger daily { at \"09:00\"; days weekday } run { run_cmd \"true\" } }\n",
    );
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(1), "{stderr}");
    assert!(
        stderr.contains("`weekday` is not a weekday (mon tue wed thu fri sat sun)"),
        "{stderr}"
    );
    assert!(!stdout.contains(": valid"), "{stdout}");
}

#[test]
fn monthly_misspelled_ordinal_is_an_error_with_a_hint() {
    // ADR-0054: the spelling is one way only — `1st-mon` faults with an aligned `✗`,
    // exit 1, and a "did you mean …?" hint naming the valid token.
    let dir = v1::dir_with_config(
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
    let dir = v1::dir_with_config(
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
    let dir = v1::dir_with_config(
        "service s { trigger monthly { day 1; at \"09:00\" } run { run_cmd \"true\" } }\n",
    );
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0));
    assert!(stdout.contains(": valid"), "{stdout}");
    assert!(
        !stderr.contains("never runs") && !stderr.contains("never fires"),
        "a non-overshoot monthly is silent: {stderr:?}"
    );
}

/// Hand-place the shared `linear` provider manifest under `home`'s plugins root, so a
/// `trigger linear { … }` resolves — a claim-bearing kind, which no compiled-in trigger is.
fn plant_linear_plugin(home: &Path) {
    let path = manifest_path(home, "linear");
    std::fs::create_dir_all(path.parent().expect("has parent")).expect("mk the plugin dir");
    std::fs::write(&path, v1::manifest()).expect("write the manifest");
}

/// A realistic tracker block — a board URL, credentials from the environment, a
/// wide-glyph list name, and a lifecycle body — opening on line 4, under a service on
/// line 3.
const TRACKER_CONFIG: &str = "# selfdev board\n\
agent coder { worker claude { model \"opus\" } }\n\
service afkd::develop {\n\
  trigger kanban {\n\
    board \"https://kanban.test/b/IZBI0GeQ/afkd\"\n\
    api_key \"REPLACE_ME\"\n\
    token \"REPLACE_ME\"\n\
    pick_from \"Up for Grabs — 未着手\"\n\
    on_done { move_to \"Done\" { at top } }\n\
  }\n\
  run { run_agent coder { prompt \"ship it\" } }\n\
}\n";

#[test]
fn a_tracker_kind_with_no_plugin_is_an_unknown_kind_at_its_block_line() {
    // The trackers are plugins now: with none installed, a tracker kind like
    // `trigger kanban { … }` is an unknown kind like any other, reported on the block's own
    // line (4) — never at the service header, never at an inner setting — and the config
    // is invalid.
    let dir = v1::dir_with_config(TRACKER_CONFIG);
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(1), "{stderr}");
    assert!(
        stderr.contains("afkd.conf:4"),
        "on the block's line: {stderr}"
    );
    assert!(
        stderr.contains("Unknown trigger kind `kanban`"),
        "the unknown-kind fault: {stderr}"
    );
    assert!(stdout.contains(": invalid — 1 error"), "{stdout}");

    // The control: the same config with a plugin providing the kind installed validates,
    // so the fault above is the plugin's absence and nothing else in the block.
    let manifest = "name = \"kanban\"\nversion = \"0.1.0\"\nproto = 1\nshape = \"provider\"\n\
                    source = \"/srv/kanban\"\nexec = \"afkd-kanban\"\n\
                    \n[[trigger]]\nkind = \"kanban\"\n\
                    settings = [\"board\", \"api_key\", \"token\", \"pick_from\", \"on_done\"]\n\
                    required = [\"board\"]\n\
                    \n[[trigger.block]]\npath = \"on_done\"\nsettings = [\"move_to\"]\n\
                    \n[[trigger.block]]\npath = \"on_done.move_to\"\nsettings = [\"at\"]\n";
    let path = manifest_path(dir.path(), "kanban");
    std::fs::create_dir_all(path.parent().expect("has parent")).expect("mk the plugin dir");
    std::fs::write(&path, manifest).expect("write the manifest");
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stdout.contains(": valid"), "{stdout}");
}

#[test]
fn a_clean_config_prints_exactly_the_valid_verdict() {
    // AC D regression lock: a clean config prints exactly `✓ <path>: valid` to stdout,
    // nothing to stderr, exit 0.
    let dir = v1::dir_with_config("workflow w { run_cmd \"true\" }\n");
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
    // The verdict names the root, but the check covered the whole include closure. Every
    // file is named under a `Checked N files under <dir>:` header — the root config's own
    // directory, said ONCE — so an edit to a fragment the root does not include can no
    // longer hide behind a `✓ valid`, without 26 repetitions of the same prefix. The
    // nested fragment keeps its directories, so two same-named copies stay distinct.
    // Exit 0.
    let dir = v1::dir_with_config(
        "include \"extra.conf\"\ninclude \"services/nested.conf\"\nworkflow w { run_cmd \"true\" }\n",
    );
    write_sibling(
        dir.path(),
        "extra.conf",
        "workflow x { run_cmd \"true\" }\n",
    );
    write_sibling(
        dir.path(),
        "services/nested.conf",
        "workflow y { run_cmd \"true\" }\n",
    );
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "the listing is purely additive: {stdout}");
    let afkd_dir = config_dir(dir.path());
    let root = afkd_dir.join("afkd.conf");
    assert!(
        stdout.starts_with(&format!("✓ {}: valid\n", root.display())),
        "the verdict line is unchanged: {stdout}"
    );
    assert!(
        stdout.contains(&format!(
            "  Checked 3 files under {}:\n",
            afkd_dir.display()
        )),
        "{stdout}"
    );
    // Each entry is relative to that dir — the root, the sibling, and the nested
    // fragment with its directory kept.
    for entry in [
        "    afkd.conf\n",
        "    extra.conf\n",
        "    services/nested.conf\n",
    ] {
        assert!(stdout.contains(entry), "missing {entry:?} in: {stdout}");
    }
    assert!(
        !stdout.contains(&format!("    {}\n", root.display())),
        "the absolute prefix is said once, in the header: {stdout}"
    );
    assert!(
        stderr.is_empty(),
        "no notices on a clean config: {stderr:?}"
    );
}

#[test]
fn an_unreadable_include_is_never_listed_as_checked() {
    // A missing include is a recoverable *error*, so the run renders the findings card
    // (exit 1) — and no `Checked` header, because nothing may claim coverage of a file
    // that was never read. The closure carries a *readable* include as well, so it holds
    // two files: the single-file guard cannot be what suppresses the listing here, and
    // the assertion below discriminates on the `✗` path alone.
    let dir = v1::dir_with_config(
        "include \"extra.conf\"\ninclude \"gone.conf\"\nworkflow w { run_cmd \"true\" }\n",
    );
    write_sibling(
        dir.path(),
        "extra.conf",
        "workflow x { run_cmd \"true\" }\n",
    );
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(1), "a missing include is still an error");
    assert!(stderr.contains("gone.conf"), "{stderr}");
    assert!(stdout.contains(": invalid"), "{stdout}");
    assert!(
        !stdout.contains("Checked ") && !stderr.contains("Checked "),
        "the ✗ path grew no file listing: {stdout}{stderr}"
    );
}

#[test]
fn doctor_reports_host_readiness_only_without_the_config_verdict() {
    // The card's split: `doctor` no longer shares `validate`'s config verdict/closure
    // listing — that block is `validate`'s alone. Even a multi-file config that
    // `validate` WOULD list drops straight to the host readiness section under `doctor`:
    // no `✓ valid`, no `Checked N files`. Exit 0: a probe-free config is vacuously ready.
    let dir = v1::dir_with_config("include \"extra.conf\"\nworkflow w { run_cmd \"true\" }\n");
    write_sibling(
        dir.path(),
        "extra.conf",
        "workflow x { run_cmd \"true\" }\n",
    );
    let out = run_subcommand(dir.path(), "doctor");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{stdout}");
    assert!(
        stdout.contains("ready — 0 of 0 checks passed"),
        "the host readiness section stands alone: {stdout}"
    );
    assert!(
        !stdout.contains(": valid"),
        "no config verdict under doctor: {stdout}"
    );
    assert!(
        !stdout.contains("Checked "),
        "no checked-files listing under doctor: {stdout}"
    );
}

#[test]
fn validate_and_doctor_accept_a_described_service() {
    // `afkd validate` and `afkd doctor` accept a
    // service carrying a `description`, and a band-hostile value is a load error naming
    // the property, the value and the line, with a fix note — never a silent trim.
    let described = "service ops::digest {\n  \
                       description \"mails the 每日 listing summary ✓ to the ops list\"\n  \
                       icon \"📬\"\n  \
                       trigger interval { every \"1h\" }\n  \
                       run { run_cmd \"true\" }\n\
                     }\n";
    let dir = v1::dir_with_config(described);
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "a described service loads: {stderr}");
    assert!(stdout.contains(": valid"), "{stdout}");
    assert!(
        stderr.is_empty(),
        "no notices on a described service: {stderr:?}"
    );

    // `doctor` reads the same config through the same loader — a probe-free config is
    // vacuously ready, so the new key must not make it fault.
    let out = run_subcommand(dir.path(), "doctor");
    let doctor = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{doctor}");
    assert!(doctor.contains("ready — 0 of 0 checks passed"), "{doctor}");

    // A tab inside the sentence is a control character: the band is one wrapped line, not
    // a document. Exit 1, with the property, the offending value and the line all named.
    let dir = v1::dir_with_config(
        "service ops::digest {\n  \
           description \"mails the digest\\tto the ops list\"\n  \
           trigger interval { every \"1h\" }\n  \
           run { run_cmd \"true\" }\n\
         }\n",
    );
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(1), "a control char is a load error: {stdout}");
    assert!(
        stderr.contains("Description") && stderr.contains("control character"),
        "the card names the property and the fault: {stderr}"
    );
    assert!(
        stderr.contains("mails the digest"),
        "…and echoes the value as written: {stderr}"
    );
    assert!(
        stderr.contains(":1") || stderr.contains("line 1"),
        "…and locates it at the service's line: {stderr}"
    );
    assert!(
        stderr.contains("Write one sentence"),
        "…and carries the fix note: {stderr}"
    );
}

#[test]
fn a_warnings_only_config_keeps_the_warning_card_and_stays_valid() {
    // A warnings-only config still verdicts `✓ valid` (exit 0) with the `⚠` card on
    // stderr. An empty workflow is a non-fatal nudge, so the load stays clean of errors.
    let dir = v1::dir_with_config("workflow w { }\n");
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0));
    assert!(stdout.contains(": valid"), "{stdout}");
    assert!(
        stderr.contains("⚠") && stderr.contains("Workflow `w` has no steps"),
        "{stderr}"
    );
}

#[test]
fn a_warnings_only_config_prints_one_aligned_source_sorted_card() {
    // ADR-0074 AC: with zero errors the warnings render through the SAME aligned card the
    // `✗` path renders — sorted by `file:line` and sharing one `→` column across the whole
    // set — where they used to be grouped by enum variant and unaligned. Three different
    // kinds, deliberately written out of "variant order": a `map env` shadow (line 1), an
    // empty workflow (line 2) and an open bind (line 3), plus a sandbox that never names
    // the run scratch dir, defined in an included file so its row trails
    // `(included by <root>)` like any other card row.
    let dir = v1::dir_with_config(
        "map env { a b }\n         workflow w { }\n         bind {\n  listen \"127.0.0.1:8787\"\n  password none\n}\n         include \"extra.conf\"\n",
    );
    write_sibling(
        dir.path(),
        "extra.conf",
        "sandbox tight { network none; read_only \"/repo\" }\n",
    );
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(
        code,
        Some(0),
        "warnings never change the exit code: {stderr}"
    );
    assert!(stdout.contains(": valid"), "{stdout}");

    let rows: Vec<&str> = stderr.lines().collect();
    assert_eq!(rows.len(), 4, "one row per warning: {stderr}");
    assert!(
        rows.iter().all(|r| r.starts_with("  ⚠ ")),
        "every row carries the glyph in a fixed column: {stderr}"
    );

    // Source order by `file:line`, NOT enum-variant order (which would have put the
    // widening-family rows first and the bind last).
    let order = [
        "Map `env` shadows",
        "Workflow `w` has no steps",
        "Unauthenticated TCP endpoint",
    ];
    let positions: Vec<usize> = order.iter().map(|needle| at(&stderr, needle)).collect();
    assert!(
        positions.windows(2).all(|w| w[0] < w[1]),
        "rows are not in source order:\n{stderr}"
    );

    // One shared `→` column across the whole set, measured the way a terminal lays it
    // out (the rows carry em dashes and non-ASCII glyphs, so bytes would disagree).
    let arrow_columns: Vec<usize> = rows
        .iter()
        .map(|row| {
            let (head, _) = row.split_once('→').expect("each row carries a fix");
            head.chars().count()
        })
        .collect();
    assert!(
        arrow_columns.windows(2).all(|w| w[0] == w[1]),
        "the `→` column is ragged across the warnings-only card:\n{stderr}"
    );

    // The sandbox nudge comes from the include, so its row trails the root — the same
    // trail an error row from an include carries.
    assert!(
        stderr.contains("(included by ") && stderr.contains("afkd.conf)"),
        "an included warning names its root: {stderr}"
    );
}

#[test]
fn exit_codes_are_zero_clean_one_on_error_and_doctor_still_surfaces_faults() {
    // AC I: 0 on a clean config, 1 on any error; and `doctor` (which shares the load
    // front-half, unchanged) still surfaces a structured fault and exits non-zero on an
    // invalid config.
    let clean = v1::dir_with_config("workflow w { run_cmd \"true\" }\n");
    assert_eq!(validate(clean.path()).2, Some(0));

    let broken = v1::dir_with_config("service s { trigger interval { } }\n");
    assert_eq!(validate(broken.path()).2, Some(1));

    // `doctor` over a wire-time-invalid config (an unknown trigger kind) still fails.
    let doc = v1::dir_with_config("service s { trigger bogus { } run { run_cmd \"true\" } }\n");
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
    // ADR-0050 §4 (as amended) / ADR-0068: the per-run file-log tee AND the JSONL trace
    // sink both ride the run path only.
    let dir = v1::dir_with_config(
        "service worker { trigger interval { every 1s } run { run_cmd \"true\" } }\n",
    );
    let (_, _, code) = validate(dir.path());
    assert_eq!(code, Some(0), "the config is valid");
    assert!(
        !runs_root(dir.path()).exists(),
        "`validate` touched the filesystem — it must be config-only"
    );
    assert!(run_logs(dir.path(), "worker").is_empty());
}

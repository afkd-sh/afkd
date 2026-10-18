//! End-to-end `afkd validate` tests: the findings — errors and warnings collected per
//! run, interleaved by file and line, under a fault-count verdict — plus the package-tree
//! listing, the regression locks, and the exit codes (AC A–J).
//!
//! `validate` is a non-interactive read-only mode, so each case is a straight
//! spawn-and-capture (no PTY): `afkd validate` resolves the default entry under the
//! controlled `$HOME` [`dir_with_config`] seeds. Captures are piped (non-TTY), so colour is
//! auto-stripped and the asserted bytes are the plain text.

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

/// The run warned exactly once: one §18.1 `warning:` headline, and no wiring pass's
/// aligned `⚠` row repeating it in either stream.
#[track_caller]
fn assert_warns_once(stdout: &str, stderr: &str) {
    assert_eq!(stderr.matches("warning: ").count(), 1, "{stderr}");
    assert!(
        !stderr.contains('⚠') && !stdout.contains('⚠'),
        "{stdout}{stderr}"
    );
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
    // absolute path, with no warning (so no stray file), and every other `.afkd` is one of
    // those loads' files, or a `top.afkd` beside an entry, which only `afkd top` reads.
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
    let dir = dir_with_config("");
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

/// `body` (already indented for the slot) as the `on_run` of a `service(kind)` named `name`
/// holding `settings` (each line indented two spaces) — the shape most fixtures here share,
/// spelled once.
fn service(name: &str, kind: &str, settings: &str, body: &str) -> String {
    let on_run = match kind {
        "fswatch" => "on_run(run: core.Run, changes: list[string])",
        "linear" => "on_run(run: core.Run, issue: linear.Issue)",
        _ => "on_run(run: core.Run)",
    };
    format!("{name} :: service({kind}) {{\n{settings}\n  {on_run} {{\n{body}  }}\n}}\n")
}

/// A `daemon.afkd` holding `rest`, with the std imports `rest` uses on its first line.
fn main(rest: &str) -> String {
    format!("{}\n\n{rest}", std_imports(rest))
}

#[test]
fn a_package_line_fails_validate() {
    // A file's directory names its package, so a `package` line is a load error, matching
    // its directory or not: a self-update to this build refuses a config that kept one.
    let dir = dir_with_config(
        "#!/usr/bin/env afkd\n// 監視: the entry\nimport \"shared\"; import \"core\"; import \"core:manual\"\n\n\
         welcome :: service(manual) {\n  on_run(run: core.Run) {\n    shared.greet()\n  }\n}\n",
    );
    write_sibling(
        dir.path(),
        "shared/shared.afkd",
        "package shared // 名前 🦀\n\ngreet :: proc() {\n  $ echo hi\n}\n",
    );
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(
        code,
        Some(1),
        "a `package` line is a load error\n{stdout}{stderr}"
    );
    assert!(
        stderr.contains(
            "shared/shared.afkd:1:1: error: a file's package is its directory; delete this line\n\
             package shared // 名前 🦀\n\
             ^^^^^^^^^^^^^^\n  \
             hint: without it, the file goes on with `greet :: proc() {` (shared/shared.afkd:3)\n"
        ),
        "{stderr}"
    );
    assert!(stdout.contains(": invalid — 1 error, "), "{stdout}");

    // The control: the same tree without the line validates.
    write_sibling(
        dir.path(),
        "shared/shared.afkd",
        "greet :: proc() {\n  $ echo hi\n}\n",
    );
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "{stdout}{stderr}");
}

#[test]
fn a_slot_short_of_its_signature_fails_validate() {
    // A slot writes its kind's whole signature, typed: an untyped parameter and a missing
    // one are each a load error whose hint is the signature to copy, and a self-update to
    // this build refuses a config that kept the short form.
    let short = "import \"core\"; import \"core:fswatch\"; import \"core:interval\"\n\nwatch :: service(fswatch) {\n  paths [ \"docs/設計 ノート\" ]\n  \
                 on_run(run) {\n    $ echo rebuilt in #{run.id} → 本番 ✓\n    $ make docs\n  }\n}\n\n\
                 tick :: service(interval) {\n  every 1h\n  on_run() {\n    $ echo tick\n  }\n}\n";
    let dir = dir_with_config(short);
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(
        code,
        Some(1),
        "a short slot is a load error\n{stdout}{stderr}"
    );
    assert!(
        stderr.contains(
            "daemon.afkd:5:10: error: parameter \"run\" of on_run under service(fswatch) has \
             no type\n  on_run(run) {\n         ^^^\n  \
             hint: write on_run(run: core.Run, changes: list[string])\n"
        ),
        "{stderr}"
    );
    assert!(
        stderr.contains(
            "daemon.afkd:13:9: error: on_run under service(interval) is missing parameter \
             \"run\"\n  on_run() {\n        ^^\n  hint: write on_run(run: core.Run)\n"
        ),
        "{stderr}"
    );
    assert!(stdout.contains(": invalid — 2 errors, "), "{stdout}");

    // The control: each slot written as its hint says validates.
    let full = short
        .replace(
            "on_run(run) {",
            "on_run(run: core.Run, changes: list[string]) {",
        )
        .replace("on_run() {", "on_run(run: core.Run) {");
    write_sibling(dir.path(), "daemon.afkd", &full);
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "{stdout}{stderr}");
}

#[test]
fn a_leading_tilde_in_fswatch_paths_fails_the_real_validate_binary() {
    // afkd expands no tilde, so `paths [ "~/.local/bin" ]` names a literal directory called
    // `~` under the service root and the watch can only ever fail to arm — silently, since
    // a relative entry is legal. `validate` catches it offline, names the entry, and points
    // at the one spelling that works. Two shipped gallery configs had exactly this.
    let dir = dir_with_config(&main(&service(
        "selfrestart",
        "fswatch",
        "  paths [ \"~/.local/bin\" ]\n  match [ \"afkd\" ]\n",
        "    $ true\n",
    )));
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(
        code,
        Some(1),
        "a leading `~` is a load error\n{stdout}{stderr}"
    );
    assert!(
        stderr.contains("daemon.afkd:4:11: error: a path in paths cannot start with ~"),
        "{stderr}"
    );
    assert!(stderr.contains("\"~/.local/bin\""), "{stderr}");
    assert!(
        stderr.contains("hint: write \"#{HOME}/…\", with HOME :: env.get(\"HOME\") ?? \"/root\""),
        "{stderr}"
    );
    assert!(stdout.contains(": invalid — 1 error, "), "{stdout}");

    // The control: the spelling the message teaches, and an absolute entry, both
    // validate — and so does an interior `~`, which is an ordinary file-name character.
    let ok = dir_with_config(&main(&format!(
        "HOME :: env.get(\"HOME\") ?? \"/root\"\n\n{}",
        service(
            "selfrestart",
            "fswatch",
            "  paths [ \"#{HOME}/.local/bin\", \"/srv/data\", \"docs/backup~\" ]\n  \
             match [ \"afkd\" ]\n",
            "    $ true\n",
        )
    )));
    let (stdout, stderr, code) = validate(ok.path());
    assert_eq!(code, Some(0), "{stdout}{stderr}");
}

#[test]
fn an_interval_service_without_every_fails_validate() {
    // `every` has no default: a forgotten one used to validate and then run the service
    // every second, forever. Its absence is a load error on the service — the location
    // and excerpt name the service, the message names the key, the hint is the fix — and
    // a `catch_up` beside it does not stand in for it.
    let body = "    $ echo still alive — 生きてる ✓\n";
    let dir = dir_with_config(&main(&service(
        "heartbeat",
        "interval",
        "  catch_up true",
        body,
    )));
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(
        code,
        Some(1),
        "an interval without `every` is a load error\n{stdout}{stderr}"
    );
    assert!(
        stderr.contains(
            "daemon.afkd:3:1: error: missing required setting \"every\" for service(interval)\n\
             heartbeat :: service(interval) {\n\
             ^^^^^^^^^\n  \
             hint: add every 5m\n"
        ),
        "{stderr}"
    );
    assert!(stdout.contains(": invalid — 1 error, "), "{stdout}");

    // A misspelt `every` is one error, the did-you-mean, not a second "missing" one.
    let typo = dir_with_config(&main(&service("heartbeat", "interval", "  evry 30m", body)));
    let (stdout, stderr, code) = validate(typo.path());
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    assert!(stderr.contains("hint: did you mean \"every\"?"), "{stderr}");
    assert!(!stderr.contains("missing required setting"), "{stderr}");
    assert!(stdout.contains(": invalid — 1 error, "), "{stdout}");

    // The control: the service as the hint writes it validates.
    let ok = dir_with_config(&main(&service(
        "heartbeat",
        "interval",
        "  every    30m\n  catch_up true",
        body,
    )));
    let (stdout, stderr, code) = validate(ok.path());
    assert_eq!(code, Some(0), "{stdout}{stderr}");
}

/// The card's config: an `every` of `0s`, and a `timezone` no zone database knows.
const BACK_TO_BACK_ON_MARS: &str = "import \"core\"
import \"core:interval\"
import \"core:daily\"

busy :: service(interval) {
  every 0s

  on_run(run: core.Run) {
    $ echo tick
  }
}

nightly :: service(daily) {
  at       \"02:30\"
  timezone \"Mars/Olympus\"

  on_run(run: core.Run) {
    $ echo 夜
  }
}
";

#[test]
fn an_every_of_0s_and_an_unknown_timezone_fail_the_real_validate_binary() {
    // Both used to load clean: `every 0s` ran the service back to back, and a zone the
    // database does not know ran the schedule in the system's zone. Each is an error at
    // its line, judged against the host's real zone database.
    let dir = dir_with_config(BACK_TO_BACK_ON_MARS);
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    assert!(
        stderr.contains(
            "daemon.afkd:6:9: error: every must be longer than 0s
  every 0s
        ^^
  \
             hint: write a duration above 0s, such as 30m\n"
        ),
        "{stderr}"
    );
    assert!(
        stderr.contains(
            "daemon.afkd:15:12: error: unknown timezone \"Mars/Olympus\"\n  \
             timezone \"Mars/Olympus\"\n           ^^^^^^^^^^^^^^\n  \
             hint: write an IANA zone name such as \"Europe/Oslo\", or drop the setting to \
             use the system's zone\n"
        ),
        "{stderr}"
    );
    assert!(stdout.contains(": invalid — 2 errors, "), "{stdout}");

    // A typo of a real zone names it, and a jittered gap from 0s is the same error.
    let near = BACK_TO_BACK_ON_MARS
        .replace("Mars/Olympus", "Europe/Olso")
        .replace("every 0s", "every 0s~1s");
    write_sibling(dir.path(), "daemon.afkd", &near);
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    assert!(
        stderr.contains("daemon.afkd:6:9: error: every must be longer than 0s\n  every 0s~1s\n"),
        "{stderr}"
    );
    assert!(
        stderr.contains(
            "daemon.afkd:15:12: error: unknown timezone \"Europe/Olso\"\n  \
             timezone \"Europe/Olso\"\n           ^^^^^^^^^^^^^\n  \
             hint: did you mean \"Europe/Oslo\"?\n"
        ),
        "{stderr}"
    );
    assert!(stdout.contains(": invalid — 2 errors, "), "{stdout}");

    // The controls: a gap above 0s with a known zone, the zone in any case, and no
    // `timezone` at all each validate.
    let known = BACK_TO_BACK_ON_MARS
        .replace("every 0s", "every 30m")
        .replace("Mars/Olympus", "Asia/Tokyo");
    let lower = known.replace("Asia/Tokyo", "asia/tokyo");
    let local = known.replace("  timezone \"Asia/Tokyo\"\n", "");
    for ok in [known, lower, local] {
        write_sibling(dir.path(), "daemon.afkd", &ok);
        let (stdout, stderr, code) = validate(dir.path());
        assert_eq!(code, Some(0), "{ok}\n{stdout}{stderr}");
    }
}

#[test]
fn errors_and_warnings_interleave_in_source_order() {
    // AC C: errors and warnings render in ONE run sorted by `file:line`, NOT "all errors
    // then all warnings". A paused-queue warning on line 9 sits BETWEEN the two
    // empty-sandbox errors on lines 5 and 12, and a second package's warning — written in
    // a file that sorts after the entry — comes last, so the order is by file and then by
    // line, never by severity or by kind.
    let dir = dir_with_config(&main(
        r#"import "extra"

a :: sandbox {
}

held :: queue {
  capacity 0
}

b :: sandbox {
}
"#,
    ));
    write_sibling(
        dir.path(),
        "extra/extra.afkd",
        "\n\nlane :: queue {\n  capacity 0\n}\n",
    );
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(1));
    let a = at(
        &stderr,
        "daemon.afkd:5:1: error: sandbox \"a\" sets none of network, read_only and read_write",
    );
    let held = at(
        &stderr,
        "daemon.afkd:9:12: warning: queue \"held\" is paused at capacity 0",
    );
    let b = at(
        &stderr,
        "daemon.afkd:12:1: error: sandbox \"b\" sets none of network, read_only and read_write",
    );
    let lane = at(
        &stderr,
        "extra/extra.afkd:4:12: warning: queue \"lane\" is paused at capacity 0",
    );
    assert!(
        a < held && held < b && b < lane,
        "not interleaved by file and line:\n{stderr}"
    );
    assert!(
        stdout.contains(": invalid — 2 errors, 2 warnings"),
        "{stdout}"
    );
}

#[test]
fn an_unused_call_value_warns_and_validate_still_passes() {
    // §7.9, §18.3: no call fails the run by itself, so a call or send whose value is never
    // used is a load warning in the §18.1 shape, its hint naming the check and `_ =`, and
    // a warning never changes the exit code. Checked or dropped with `_ =`, nothing warns.
    let bare = main(&format!(
        "bot :: agent(claude) {{\n  model \"opus\"\n}}\n\n{}",
        service(
            "s",
            "manual",
            "",
            "    git.fetch(\"origin\", \"feat/日本 — ünï\")\n    bot <- `\n      review the tree ✓\n      `\n    $ echo after\n",
        )
    ));
    let dir = dir_with_config(&bare);
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(
        code,
        Some(0),
        "a warning never changes the exit code:\n{stderr}"
    );
    assert!(stdout.contains(": valid"), "{stdout}");
    assert_eq!(
        stderr,
        "daemon.afkd:10:5: warning: the core.Process_Result that git.fetch returns is never used\n    \
         git.fetch(\"origin\", \"feat/日本 — ünï\")\n    \
         ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^\n  \
         hint: check it, as in r := git.fetch(…) then if !r.ok { fail(r.error) }, or drop it with _ = git.fetch(…)\n\
         daemon.afkd:11:5: warning: the claude.Reply that bot <- … returns is never used\n    \
         bot <- `\n    \
         ^^^^^^^^\n  \
         hint: check it, as in r := bot <- … then if !r.ok { fail(r.error) }, or drop it with _ = bot <- …\n"
    );

    let checked = bare
        .replace("    git.fetch(", "    _ = git.fetch(")
        .replace("    bot <- `", "    reply := bot <- `")
        .replace(
            "      `\n    $ echo after",
            "      `\n    if !reply.ok { fail(\"bot: #{reply.error}\") }\n    $ echo after",
        );
    assert_ne!(checked, bare);
    std::fs::write(daemon_afkd(dir.path()), &checked).expect("rewrite");
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    assert_eq!(stderr, "", "a used value warns nothing:\n{checked}");
}

#[test]
fn an_as_equal_to_the_default_name_warns_and_validate_and_fmt_pass() {
    // §3.4, §18.3: `as` on any import, and one that names the import's default renames
    // nothing: a warning at the `as` name, once per import, from name resolution, so
    // validate passes and `afkd fmt` formats the file, keeping each `as`. (A plugin's is
    // pinned beside these in the lang crate's conformance case
    // `names/an_as_equal_to_the_default_name_warns_once_at_the_as_name`.)
    let src = r#"import "shared" as shared
import "core:fs" as fs
import "core"; import "core:manual"

NOTE :: "上限 #{shared.QUOTA} — ✓"

tidy :: service(manual) {
  on_run(run: core.Run) {
    _ = fs.make_dir("/srv/キャッシュ/#{run.id}")
    $ echo #{NOTE}
  }
}
"#;
    let dir = dir_with_config(src);
    write_sibling(dir.path(), "shared/quota.afkd", "QUOTA :: 3\n");
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(
        code,
        Some(0),
        "a warning never changes the exit code:\n{stderr}"
    );
    assert!(stdout.contains(": valid"), "{stdout}");
    assert_eq!(
        stderr,
        "daemon.afkd:1:20: warning: \"as shared\" renames nothing: the import binds shared without it\n\
         import \"shared\" as shared\n                   \
         ^^^^^^\n  \
         hint: drop `as shared`\n\
         daemon.afkd:2:21: warning: \"as fs\" renames nothing: the import binds fs without it\n\
         import \"core:fs\" as fs\n                    \
         ^^\n  \
         hint: drop `as fs`\n"
    );

    let entry = daemon_afkd(dir.path());
    let out = run_subcommand_args(dir.path(), &["fmt", entry.to_str().expect("a UTF-8 path")]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "fmt formats a file that only warns:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let formatted = std::fs::read_to_string(&entry).expect("read the formatted file");
    assert!(
        formatted.starts_with(
            "import \"core\"\nimport \"core:fs\" as fs\nimport \"core:manual\"\nimport \"shared\" as shared\n\n"
        ),
        "the imports sort and keep their `as`:\n{formatted}"
    );
    assert_ne!(formatted, src, "fmt rewrote the file");
}

#[test]
fn a_lone_interpolation_validates_silently_and_fmt_keeps_it() {
    // `"#{x}"` of a string loads with no error and no warning, in a setting and in code
    // (lang-v2 §2.6), and `afkd fmt` leaves it as written rather than rewriting it to `x`.
    let src = main(&format!(
        "MODEL :: \"opus\"\n\nbot :: agent(claude) {{\n  model   \"#{{MODEL}}\"\n}}\n\n{}",
        service(
            "s",
            "manual",
            "",
            "    name := \"it's ünï 日本 — ✓\"\n    label :=  \"#{name}\"\n    \
             reply := bot <- label\n    if !reply.ok { fail(\"bot: #{reply.error}\") }\n",
        )
    ));
    let dir = dir_with_config(&src);
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    assert!(stdout.contains(": valid"), "{stdout}");
    assert_eq!(stderr, "", "no error and no warning");

    let entry = daemon_afkd(dir.path());
    let out = run_subcommand_args(dir.path(), &["fmt", entry.to_str().expect("a UTF-8 path")]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let formatted = std::fs::read_to_string(&entry).expect("read the formatted file");
    assert_ne!(formatted, src, "fmt rewrote the file's spacing");
    for kept in ["  model \"#{MODEL}\"\n", "    label := \"#{name}\"\n"] {
        assert!(formatted.contains(kept), "fmt kept {kept:?}:\n{formatted}");
    }
}

/// An agent `bot` on `model`, and a manual service sending to it.
fn agent_on_model(model: &str) -> String {
    main(&format!(
        "bot :: agent(claude) {{\n  model \"{model}\"\n}}\n\n{}",
        service("s", "manual", "", "    _ = bot <- \"x\"\n")
    ))
}

#[test]
fn an_unrecognized_model_is_a_warning_and_the_config_stays_valid() {
    // An unrecognized `model` on a claude agent is a NUDGE, not a fault — the
    // value forwards to claude as-is and earns one aligned `⚠` line with a "did you mean"
    // hint, but the config is still valid (exit 0, `✓ … valid`). The row is the provider's
    // own, so it keeps the aligned `⚠` form rather than a §18.1 block.
    let dir = dir_with_config(&agent_on_model("opus-4-8"));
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
    // ADR-0060 §6 amendments + ADR-0074: a `password nil` endpoint is legal and
    // validates (exit 0, `✓ … valid`) but is never silent — EXACTLY ONE warning naming the
    // unauthenticated endpoint, a note on what that means, and a hint on how to close it.
    // What it must NOT carry is the product's plaintext position or "keep it on a trusted
    // network" advice: that lives in ADR-0060 and `llms.txt`, not stapled to every run.
    // The `listen` here is a routable LAN address; the warning is address-blind, so naming the non-loopback address is the daemon's
    // startup line's job, not this one's.
    let dir = dir_with_config(&main(
        "daemon {\n  listen   \"198.51.100.4:7777\"\n  password nil\n}\n",
    ));
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "an opted-out endpoint is valid, not a fault");
    assert_eq!(
        stderr.matches("warning:").count() + stderr.matches('⚠').count(),
        1,
        "exactly one warning: {stderr}"
    );
    assert!(
        stderr.contains(
            "daemon.afkd:5:12: warning: password nil binds the TCP endpoint unauthenticated"
        ),
        "{stderr}"
    );
    assert!(
        stderr.contains("note: anyone who reaches the listen address controls afkd"),
        "{stderr}"
    );
    assert!(
        stderr.contains("hint: restrict listen to a trusted address, or set a password"),
        "{stderr}"
    );
    assert!(!stderr.contains("quoted"), "no quoting rule: {stderr}");
    assert!(
        !stderr.contains("plaintext"),
        "no product position: {stderr}"
    );
    assert!(
        !stderr.contains("trusted network"),
        "no network advice: {stderr}"
    );
    assert!(stdout.contains(": valid"), "{stdout}");
}

#[test]
fn password_none_fails_and_its_json_hint_writes_nil() {
    // `password none` is the old opt-out: one error whose JSON record spans exactly the
    // word and whose hint is the text for that span. Written over it, as a config rewrite
    // does, the config validates with the one `password nil` warning.
    let src = r##"// 夜間メモ — the daemon on the LAN ✓
import "core"
import "core:manual"

daemon {
  listen   "0.0.0.0:8788"
  password none
}

notes :: service(manual) {
  on_run(run: core.Run) {
    $ echo "メモ — notes ✓"
  }
}
"##;
    let dir = dir_with_config(src);
    let out = run_subcommand_args(dir.path(), &["validate", "--log-format", "json"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    let records: Vec<serde_json::Value> = stderr
        .lines()
        .filter(|l| l.starts_with('{'))
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("{e}: {l}")))
        .collect();
    let [none] = records.as_slice() else {
        panic!("one record:\n{stderr}");
    };
    assert_eq!(none["message"], "password takes a string or nil, not none");
    assert_eq!(
        (&none["line"], &none["col"], &none["end_col"]),
        (&7.into(), &12.into(), &16.into()),
        "the word none"
    );
    let hint = none["hints"][0].as_str().expect("a hint");
    assert_eq!(hint, "write nil");

    let line = src.lines().nth(6).expect("the password line");
    let (col, end) = (12 - 1, 16 - 1);
    assert_eq!(&line[col..end], "none");
    let written = hint.strip_prefix("write ").expect("write");
    let fixed_line = format!("{}{written}{}", &line[..col], &line[end..]);
    let fixed = src.replacen(line, &fixed_line, 1);
    let dir = dir_with_config(&fixed);
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    assert_eq!(stderr.matches("warning:").count(), 1, "{stderr}");
    assert!(
        stderr.contains(
            "daemon.afkd:7:12: warning: password nil binds the TCP endpoint unauthenticated"
        ),
        "{stderr}"
    );
}

#[test]
fn an_empty_password_variable_fails_validate_naming_it() {
    // The real binary reads the process environment: a variable that is set but empty is
    // no password, and the error names it. Unset, the fallback gates the endpoint.
    let dir = dir_with_config(&main(
        "daemon {\n  listen   \"0.0.0.0:8788\"\n  password env.get(\"AFKD_TEST_PW\") ?? \"s3cret ✓ 日本\"\n}\n",
    ));
    let out = run_subcommand_args_with_env(dir.path(), &["validate"], &[("AFKD_TEST_PW", "")]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("error: password is empty: AFKD_TEST_PW is set but empty"),
        "{stderr}"
    );
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    assert!(!stderr.contains("warning:"), "{stderr}");
}

#[test]
fn code_that_never_runs_is_a_warning_and_the_config_stays_valid() {
    // lang-v2 §18.3: a statement after a `fail(…)` that ends its block never runs. It is a
    // warning, once per block with a note at the `fail`, and the config stays valid.
    let dir = dir_with_config(&main(&service(
        "triage",
        "manual",
        "",
        "    branch := env.get(\"BRANCH\") ?? fail(\"no branch — 日本 ✓\")\n    \
         fail(\"blocked on #{branch} — 日本\")\n    $ echo never\n    $ echo twice\n",
    )));
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(
        code,
        Some(0),
        "a warning never changes the exit code: {stderr}"
    );
    assert_eq!(
        stderr.matches("warning:").count(),
        1,
        "exactly one warning for the block: {stderr}"
    );
    let warning = at(
        &stderr,
        "warning: code after fail(…) never runs\n    $ echo never",
    );
    let note = at(&stderr, "note: fail(…) ends the run here (daemon.afkd:");
    assert!(warning < note, "{stderr}");
    assert!(stdout.contains(": valid"), "{stdout}");
}

#[test]
fn a_gated_bind_validates_silently() {
    // The mirror: a password-ful endpoint — and a quoted `password "none"`, which is a
    // literal four-letter secret, not the sentinel — validate with NO warning, so a gated
    // endpoint's output is byte-for-byte what it was before the opt-out existed.
    for src in [
        "daemon {\n  listen   \"127.0.0.1:8787\"\n  password \"s3cret\"\n}\n",
        "daemon {\n  listen   \"127.0.0.1:8787\"\n  password \"none\"\n}\n",
    ] {
        let dir = dir_with_config(&main(src));
        let (stdout, stderr, code) = validate(dir.path());
        assert_eq!(code, Some(0), "{src}: {stderr}");
        assert!(stderr.is_empty(), "{src} must not warn: {stderr}");
        assert!(stdout.contains(": valid"), "{stdout}");
    }
}

#[test]
fn validate_never_reads_top_afkd() {
    // lang-v2 §17.2, §18.2: only `afkd top` reads and checks the client file, so a root
    // `top.afkd` full of faults — `password none`, an unknown setting, a bad `color` —
    // leaves `afkd validate` passing and silent about it. The control moves the same
    // `password none` into the `daemon` block, where validate does check it.
    let notes = service("notes", "manual", "", "    $ echo \"夜間メモ — notes ✓\"\n");
    let dir = dir_with_config(&main(&notes));
    write_sibling(
        dir.path(),
        "top.afkd",
        "// 夜間 — the laptop's client ✓\nendpoint \"orion:8788\"\npassword none\n\
         colour   truecolor\ncolor    rainbow\n",
    );
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    assert!(stdout.contains(": valid"), "{stdout}");
    assert!(
        !stdout.contains("top.afkd") && !stderr.contains("top.afkd"),
        "validate never reads top.afkd:\n{stdout}{stderr}"
    );

    let gated = format!("daemon {{\n  listen   \"0.0.0.0:8788\"\n  password none\n}}\n\n{notes}");
    let dir = dir_with_config(&main(&gated));
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    assert!(
        stderr.contains("error: password takes a string or nil, not none"),
        "{stderr}"
    );
}

#[test]
fn doctor_emits_the_unknown_model_warning_without_failing_on_it() {
    // The same warning surfaces on `doctor` — emitted to stderr before the
    // readiness pass — and never turns the exit into an error (a warning alone is not
    // a fault). The readiness verdict may be ready/not-ready depending on the host, so
    // the exit is only asserted to be non-error (never 1).
    let dir = dir_with_config(&agent_on_model("opus-4-8"));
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
    // A recognized model (an alias here) loads silently — clean `✓ … valid`,
    // nothing on stderr.
    let dir = dir_with_config(&agent_on_model("opus"));
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0));
    assert!(stdout.contains(": valid"), "{stdout}");
    assert!(
        stderr.is_empty(),
        "a recognized model is silent: {stderr:?}"
    );
}

/// A `service(monthly)` named `name` on the `day` list `days`, at nine.
fn monthly(name: &str, days: &str) -> String {
    main(&service(
        name,
        "monthly",
        &format!("  day [ {days} ]\n  at  [ \"09:00\" ]\n"),
        "    $ true\n",
    ))
}

#[test]
fn monthly_day_31_is_a_warning_and_stays_valid() {
    // ADR-0048: a `day 31` overshoot is a NUDGE, not a fault — a warning naming the
    // overshoot and the skipped months, but the config is still valid (exit 0,
    // `✓ … valid`). This exercises the no-error render path end-to-end.
    let dir = dir_with_config(&monthly("month_end", "31"));
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(
        code,
        Some(0),
        "an overshoot warning never changes the exit code"
    );
    assert!(
        stderr.contains(
            "daemon.afkd:4:9: warning: day 31 never runs in a month shorter than 31 days"
        ),
        "{stderr}"
    );
    assert!(
        stderr.contains("hint: use last or a last_<weekday> token for the end of every month"),
        "{stderr}"
    );
    assert_warns_once(&stdout, &stderr);
    assert!(stdout.contains(": valid"), "{stdout}");
}

#[test]
fn instances_auto_without_claims_is_a_warning_and_stays_valid() {
    // ADR-0047's `auto` amendment, through the real binary: an elastic pool behind a
    // trigger that claims no work is a NUDGE, not a fault — a warning naming the kind,
    // exit 0, and `✓ … valid`. The pool still loads and runs; the copies just double the
    // schedule instead of adding capacity.
    let dir = dir_with_config(&main(&service(
        "bosse",
        "interval",
        "  every     1m\n  instances auto\n",
        "    $ true\n",
    )));
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "a pool warning never changes the exit code");
    assert!(
        stderr.contains(
            "daemon.afkd:5:13: warning: instances auto behind service(interval) adds runs, \
             not capacity"
        ),
        "{stderr}"
    );
    assert_warns_once(&stdout, &stderr);
    assert!(stdout.contains(": valid"), "{stdout}");
}

/// Hand-place the shared `linear` provider manifest under `home`'s plugins root as
/// `@local/linear`, where `afkd install` puts it, so a `service(linear)` resolves — a
/// claim-bearing kind, which no compiled-in trigger is.
fn plant_linear_plugin(home: &Path) {
    let path = manifest_path(home, "@local/linear");
    std::fs::create_dir_all(path.parent().expect("has parent")).expect("mk the plugin dir");
    std::fs::write(&path, manifest()).expect("write the manifest");
}

/// A home whose `ops` package holds a `lane` queue at `capacity` and an `instances auto`
/// `linear` pool `bosse` on it, with the plugin placed.
fn auto_pool_on_lane(capacity: u32) -> tempfile::TempDir {
    let ops = format!(
        "import \"@local/linear\"\n\nlane :: queue {{\n  capacity {capacity}\n}}\n\n{}",
        service(
            "bosse",
            "linear",
            "  instances auto\n  queue     lane\n  api_key   \"REPLACE_ME\"\n  \
             team      \"Ops — 東京\"\n  label     [ \"ready\" ]\n",
            "    $ true\n",
        )
    );
    let dir = dir_with_tree("", &[("ops", &ops)]);
    plant_linear_plugin(dir.path());
    dir
}

#[test]
fn instances_auto_on_a_queue_is_a_warning_and_stays_valid() {
    // The sibling nudge: the lane serializes the pool's runs, and the controller never
    // mints against a copy parked at the lane's door, so the pool stops there rather than
    // walking to the ceiling and buys no capacity. Bad, but it breaks nothing — a warning,
    // exit 0, still valid. The note names the lane where it is declared.
    let dir = auto_pool_on_lane(1);
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "a pool warning never changes the exit code");
    assert!(
        stderr.contains(
            "ops/ops.afkd:10:13: warning: instances auto on a lane of capacity 1 never grows"
        ),
        "{stderr}"
    );
    assert!(
        stderr.contains("note: queue \"lane\" (ops/ops.afkd:5) admits one run at a time"),
        "{stderr}"
    );
    // The claim-bearing (plugin) trigger earns no second warning: this pool would grow
    // capacity if the lane were not there.
    assert!(
        !stderr.contains("not capacity"),
        "a claim-bearing trigger must not earn the claims warning: {stderr}"
    );
    assert!(stdout.contains(": valid"), "{stdout}");
}

#[test]
fn instances_auto_on_a_paused_queue_earns_only_the_pause_nudge() {
    // A lane declared `capacity 0` is a hold the operator opens at run time (a
    // `daemon.set_capacity` call), not a narrow lane: the pool waits at its base until then,
    // so "the pool never grows" would be false. Only the lane's own pause nudge speaks, and
    // the config stays valid.
    let dir = auto_pool_on_lane(0);
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "{stderr}");
    assert!(
        !stderr.contains("never grows"),
        "a paused lane is a hold, not a narrow lane: {stderr}"
    );
    assert!(
        stderr.contains("ops/ops.afkd:6:12: warning: queue \"lane\" is paused at capacity 0"),
        "{stderr}"
    );
    assert_eq!(stderr.matches("warning:").count(), 1, "{stderr}");
    assert!(stdout.contains(": valid"), "{stdout}");
}

/// A `heavy` queue at `capacity`, and a wide-described interval service on it.
fn ingest_on_heavy(capacity: u32) -> String {
    main(&format!(
        "heavy :: queue {{\n  capacity {capacity}\n}}\n\n{}",
        service(
            "media_ingest",
            "interval",
            "  every       1s\n  queue       heavy\n  description \"媒体 — the ingest lane\"\n",
            "    $ true\n",
        )
    ))
}

#[test]
fn a_lane_written_with_slots_is_invalid_with_errors_naming_capacity() {
    // A config's shape before the rename (lang-v2 §11.1, §11.3), over the real
    // binary: a `shared` package pausing its lanes with `slots 0`, and an entry opening one
    // at run time with `daemon.set_slots`. It is refused — each old name an error whose
    // hint writes the new one — and the paused lanes still say they are paused.
    let dir = dir_with_config(
        "import \"shared\"\nimport \"core\"\nimport \"core:daemon\"\nimport \"core:manual\"\n\n\
         // 夜間: let the develop lane take one card at a time — 一枚ずつ\n\
         open_develop :: service(manual) {\n  on_run(run: core.Run) {\n    \
         daemon.set_slots(shared.develop, 1)\n  }\n}\n",
    );
    write_sibling(
        dir.path(),
        "shared/queues.afkd",
        "// The lanes every card's run takes ✓\n\
         develop :: queue { slots 0 } // paused until a human opens it\n\
         discuss :: queue {\n  slots 0\n}\n",
    );
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stdout.contains(": invalid — 3 errors"), "{stdout}");
    for (at, error) in [
        ("shared/queues.afkd:2:20", "slots is now capacity"),
        ("shared/queues.afkd:4:3", "slots is now capacity"),
        (
            "daemon.afkd:9:5",
            "daemon.set_slots is now daemon.set_capacity",
        ),
    ] {
        assert!(
            stderr.contains(&format!("{at}: error: {error}")),
            "no `{error}` at {at}: {stderr}"
        );
    }
    assert_eq!(
        stderr.matches("hint: write capacity").count(),
        2,
        "{stderr}"
    );
    assert_eq!(
        stderr.matches("hint: write daemon.set_capacity").count(),
        1,
        "{stderr}"
    );
    assert_eq!(
        stderr.matches("is paused at capacity 0").count(),
        2,
        "{stderr}"
    );
    assert_eq!(stderr.matches("error:").count(), 3, "{stderr}");
    assert_eq!(stderr.matches("warning:").count(), 2, "{stderr}");
}

#[test]
fn a_paused_queue_is_a_warning_and_stays_valid() {
    // `capacity 0` is a **pause**, not a fault. The config loads,
    // `afkd validate` exits 0 and prints `: valid`, and one warning names the lane and says
    // its runs will wait — a deliberate hold reported, never refused. The member on the
    // lane is there so the pause has something to hold.
    let dir = dir_with_config(&ingest_on_heavy(0));
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "a pause warning never changes the exit code");
    assert!(
        stderr.contains("daemon.afkd:4:12: warning: queue \"heavy\" is paused at capacity 0"),
        "{stderr}"
    );
    assert!(
        stderr.contains("note: every run on it waits until the lane gets capacity")
            && stderr.contains(
                "hint: give it capacity, or open it at run time with daemon.set_capacity"
            ),
        "{stderr}"
    );
    assert!(stdout.contains(": valid"), "{stdout}");

    // …and a lane of one is not a pause, so it says nothing at all.
    let running = dir_with_config(&ingest_on_heavy(1));
    let (stdout, stderr, code) = validate(running.path());
    assert_eq!(code, Some(0));
    assert!(stderr.is_empty(), "{stderr}");
    assert!(stdout.contains(": valid"), "{stdout}");
}

#[test]
fn monthly_fifth_ordinal_is_a_warning_and_stays_valid() {
    // ADR-0054: a `fifth_mon` overshoot is a NUDGE, not a fault — a
    // warning naming the token and the month-independent skip, and the config is still
    // valid (exit 0, `✓ … valid`). The sibling of the `day 31` case above.
    let dir = dir_with_config(&monthly("sweep", "fifth_mon"));
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(
        code,
        Some(0),
        "an overshoot warning never changes the exit code"
    );
    assert!(
        stderr.contains(
            "daemon.afkd:4:9: warning: fifth_mon never runs in a month with only four Mondays"
        ),
        "{stderr}"
    );
    assert_warns_once(&stdout, &stderr);
    assert!(stdout.contains(": valid"), "{stdout}");
}

#[test]
fn monthly_ordinal_weekdays_parse_and_stay_silent() {
    let dir = dir_with_config(&monthly("reports", "1, last, first_mon, last_fri"));
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0));
    assert!(stdout.contains(": valid"), "{stdout}");
    assert!(
        stderr.is_empty(),
        "an ordinal monthly with no fifth is silent: {stderr:?}"
    );
}

#[test]
fn monthly_weekday_class_is_valid_and_never_warns() {
    // ADR-0078: a `weekday`-class `day` list loads and validates, and — unlike
    // `fifth_mon` above — `fifth_weekday` raises **no** warning at all, because every
    // month holds 20 business days. The list mixes all four token kinds so the class
    // travels beside the tokens it is confusable with (`last`, `last_fri`).
    let dir = dir_with_config(&monthly(
        "kickoff",
        "1, last, first_weekday, fifth_weekday, last_fri, last_weekday",
    ));
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stdout.contains(": valid"), "{stdout}");
    assert!(
        stderr.is_empty(),
        "a weekday-class monthly warns about nothing: {stderr:?}"
    );
}

#[test]
fn monthly_misspelled_weekday_class_is_an_error_with_a_note() {
    // ADR-0078: the class spelling is one way only. A two-word `first_business_day`
    // faults, exit 1. v2 offers no did-you-mean this far from a value, so the `note:`
    // listing the values the setting takes is the pointer, and it names the class.
    let dir = dir_with_config(&monthly("s", "first_business_day"));
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(1), "{stderr}");
    assert!(
        stderr.contains("daemon.afkd:4:9: error: day has no value \"first_business_day\""),
        "{stderr}"
    );
    assert!(
        stderr.contains("note: day takes int or last, first_mon,")
            && stderr.contains("first_weekday"),
        "{stderr}"
    );
    assert!(stdout.contains(": invalid — 1 error, "), "{stdout}");
}

#[test]
fn daily_days_still_rejects_the_monthly_weekday_class() {
    // ADR-0078: the class word did not leak into `daily`'s `days` vocabulary —
    // `days [ weekday ]` is still a load fault, driven end to end through `afkd validate`.
    let dir = dir_with_config(&main(&service(
        "s",
        "daily",
        "  at   [ \"09:00\" ]\n  days [ weekday ]\n",
        "    $ true\n",
    )));
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(1), "{stderr}");
    assert!(
        stderr.contains("daemon.afkd:5:10: error: days has no value \"weekday\"")
            && stderr.contains("note: days takes mon, tue, wed, thu, fri, sat or sun"),
        "{stderr}"
    );
    assert!(stdout.contains(": invalid — 1 error, "), "{stdout}");
}

#[test]
fn monthly_misspelled_ordinal_is_an_error_with_a_hint() {
    // ADR-0054: the spelling is one way only — `frist_mon` faults, exit 1, with a
    // "did you mean …?" hint naming the valid token.
    let dir = dir_with_config(&monthly("s", "frist_mon"));
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(1), "a misspelled ordinal is a fault");
    assert!(
        stderr.contains("daemon.afkd:4:9: error: day has no value \"frist_mon\""),
        "{stderr}"
    );
    assert!(
        stderr.contains("hint: did you mean \"first_mon\"?"),
        "{stderr}"
    );
    assert!(stdout.contains(": invalid — 1 error, "), "{stdout}");
}

#[test]
fn monthly_day_32_is_an_error() {
    // ADR-0048: an out-of-range `day 32` is a hard fault (not an overshoot warning) —
    // exit 1, `✗ … invalid`, naming the range and the value.
    let dir = dir_with_config(&monthly("s", "32"));
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(1), "an out-of-range day is a fault");
    assert!(
        stderr.contains("daemon.afkd:4:9: error: day must be 1 to 31 or last,")
            && stderr.contains(", not 32"),
        "{stderr}"
    );
    assert!(stdout.contains(": invalid — 1 error, "), "{stdout}");
}

/// A manual service `name` running `$ true`.
fn noop(name: &str) -> String {
    service(name, "manual", "", "    $ true\n")
}

#[test]
fn a_package_tree_names_every_file_it_checked() {
    // The verdict names the entry, but the check covered the whole package tree. Every
    // file is named under a `Checked N files under <dir>:` header — the entry's own
    // directory, said ONCE — so an edit to a package the entry does not reach can no
    // longer hide behind a `✓ valid`, without 26 repetitions of the same prefix. The
    // nested package keeps its directories, so two same-named files stay distinct.
    //
    // Written against a real `read_dir` (which on ext4 hands entries back in hash order):
    // the packages are created in an order that disagrees with the listing's, so the
    // loader's own sort is the only thing that can produce it, and a hidden `.afkd` file and
    // a non-`.afkd` file sit beside them, neither of which may ever be read. The nested
    // package is imported by its path from the root. Exit 0.
    let dir = dir_with_config(&main(&format!(
        "import \"extra\"\nimport \"services/nested\"\n\n{}",
        noop("w")
    )));
    write_sibling(dir.path(), "services/nested/nested.afkd", &main(&noop("y")));
    write_sibling(dir.path(), "extra/extra.afkd", &main(&noop("x")));
    write_sibling(dir.path(), ".draft.afkd", &main(&noop("d")));
    write_sibling(dir.path(), "notes.md", "not a config at all\n");

    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "the listing is purely additive: {stdout}");
    let afkd_dir = config_dir(dir.path());
    let root = afkd_dir.join("daemon.afkd");
    assert!(
        stdout.starts_with(&format!("✓ {}: valid\n", root.display())),
        "the verdict line is unchanged: {stdout}"
    );
    // The whole listing, in order: the entry, then each package relative to that dir.
    let listing = format!(
        "  Checked 3 files under {}:\n    daemon.afkd\n    extra/extra.afkd\n    \
         services/nested/nested.afkd\n",
        afkd_dir.display()
    );
    assert!(
        stdout.contains(&listing),
        "expected the sorted closure\n{listing}\nin:\n{stdout}"
    );
    for skipped in ["draft", "notes.md"] {
        assert!(
            !stdout.contains(skipped) && !stderr.contains(skipped),
            "`{skipped}` must never be read: {stdout}{stderr}"
        );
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
fn a_package_imported_from_two_packages_loads_once() {
    // A diamond over a shared package — `main` imports `a` and `b`, and both import
    // `shared` — loads it ONCE: its constant and its definitions never collide with
    // themselves, and the listing names it once. Reached twice, read once, `✓ valid`.
    let dir = dir_with_config(&main(&format!(
        "import \"a\"\nimport \"b\"\n\n{}",
        noop("w")
    )));
    for leaf in ["a", "b"] {
        write_sibling(
            dir.path(),
            &format!("{leaf}/{leaf}.afkd"),
            "import \"shared\"\n",
        );
    }
    write_sibling(
        dir.path(),
        "shared/shared.afkd",
        r#"import "core"; import "core:interval"

HELPER :: "/opt/helper"

run_helper :: proc() {
  $ #{HELPER}
}

shared_svc :: service(interval) {
  every 1h

  on_run(run: core.Run) {
    run_helper()
  }
}
"#,
    );

    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "the diamond loads clean: {stderr}");
    assert!(
        stderr.is_empty(),
        "the shared package must load once: {stderr}"
    );
    assert!(
        stdout.contains("Checked 4 files") && stdout.matches("shared/shared.afkd").count() == 1,
        "the shared package is listed once: {stdout}"
    );
}

#[test]
fn an_unknown_import_is_never_listed_as_checked() {
    // An import of a directory that does not exist is a recoverable *error*, so the run
    // renders the findings (exit 1) — and no `Checked` header, because nothing may claim
    // coverage of a file that was never read. The tree carries a *readable* package as
    // well, so it holds two files: the single-file guard cannot be what suppresses the
    // listing here, and the assertion below discriminates on the error path alone.
    let dir = dir_with_config(&main(&format!(
        "import \"extra\"\nimport \"gone\"\n\n{}",
        noop("w")
    )));
    write_sibling(dir.path(), "extra/extra.afkd", &main(&noop("x")));
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(1), "an unknown import is an error");
    assert!(
        stderr.contains(
            "daemon.afkd:4:8: error: no package directory \"gone\" under the config root"
        ) && stderr.contains("note: importable directories: extra"),
        "{stderr}"
    );
    assert!(stdout.contains(": invalid"), "{stdout}");
    assert!(
        !stdout.contains("Checked ") && !stderr.contains("Checked "),
        "the error path grew no file listing: {stdout}{stderr}"
    );
}

#[test]
fn doctor_reports_host_readiness_only_without_the_config_verdict() {
    // The card's split: `doctor` no longer shares `validate`'s config verdict/closure
    // listing — that block is `validate`'s alone. Even a two-package tree that `validate`
    // WOULD list drops straight to the host readiness section under `doctor`: no
    // `✓ valid`, no `Checked N files`. Exit 0: a probe-free config is vacuously ready.
    let dir = dir_with_tree(&noop("w"), &[("extra", &noop("x"))]);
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
    // …while `validate` over the very same tree does list it, so the absence is doctor's.
    assert!(validate(dir.path()).0.contains("Checked 2 files"));
}

/// The `digest` package's one service, described by `description`.
fn described(description: &str) -> String {
    service(
        "digest",
        "interval",
        &format!("  every       1h\n  description \"{description}\"\n  icon        \"📬\"\n"),
        "    $ true\n",
    )
}

#[test]
fn validate_and_doctor_accept_a_described_service() {
    // `afkd validate` and `afkd doctor` accept a
    // service carrying a `description`, and a band-hostile value is a load error naming
    // the setting, the offending character and the line — never a silent trim.
    let dir = dir_with_tree(
        "",
        &[(
            "digest",
            &described("mails the 每日 listing summary ✓ to the ops list"),
        )],
    );
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "a described service loads: {stderr}");
    assert!(stdout.contains(": valid"), "{stdout}");
    assert!(
        stderr.is_empty(),
        "no notices on a described service: {stderr:?}"
    );

    // `doctor` reads the same config through the same loader — a probe-free config is
    // vacuously ready, so the setting must not make it fault.
    let out = run_subcommand(dir.path(), "doctor");
    let doctor = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{doctor}");
    assert!(doctor.contains("ready — 0 of 0 checks passed"), "{doctor}");

    // A tab inside the sentence is a control character: the band is one wrapped line, not
    // a document. Exit 1, with the setting, the character and the line all named, in the
    // package's own file.
    let dir = dir_with_tree(
        "",
        &[("digest", &described("mails the digest\\tto the ops list"))],
    );
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(1), "a control char is a load error: {stdout}");
    assert!(
        stderr.contains(
            "digest/digest.afkd:5:15: error: description holds the control character \\t"
        ),
        "the error names the setting, the character and the line: {stderr}"
    );
    assert!(
        stderr.contains("mails the digest"),
        "…and echoes the value as written: {stderr}"
    );
    assert!(stdout.contains("digest/digest.afkd: invalid"), "{stdout}");
}

#[test]
fn exit_codes_are_zero_clean_one_on_error_and_doctor_still_surfaces_faults() {
    // AC I: 0 on a clean config, 1 on any error; and `doctor` (which shares the load
    // front-half, unchanged) still surfaces a structured fault and exits non-zero on an
    // invalid config.
    let clean = dir_with_config(&main(&noop("w")));
    assert_eq!(validate(clean.path()).2, Some(0));

    let broken = dir_with_config(&main(&service("s", "bogus", "", "    $ true\n")));
    let (_, stderr, code) = validate(broken.path());
    assert_eq!(code, Some(1), "{stderr}");
    assert!(
        stderr.contains("daemon.afkd:3:14: error: unknown service kind \"bogus\""),
        "{stderr}"
    );

    // `doctor` over the same invalid config still fails, and names the fault.
    let out = run_subcommand(broken.path(), "doctor");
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
        combined.contains("unknown service kind \"bogus\""),
        "doctor names the fault: {combined}"
    );
}

#[test]
fn validate_is_static_and_creates_no_run_artifacts() {
    // ADR-0050 §4 (as amended) / ADR-0068: the per-run file-log tee AND the JSONL trace
    // sink both ride the run path only.
    let dir = dir_with_config(&main(&service(
        "worker",
        "interval",
        "  every 1s\n",
        "    $ true\n",
    )));
    let (_, _, code) = validate(dir.path());
    assert_eq!(code, Some(0), "the config is valid");
    assert!(
        !runs_root(dir.path()).exists(),
        "`validate` touched the filesystem — it must be config-only"
    );
    assert!(run_logs(dir.path(), "worker").is_empty());
}

#[test]
fn an_empty_environment_variable_validates() {
    // Only an unset variable is absent: `NAME=""` is the value "", which `??` keeps.
    let dir = dir_with_config(&main(&format!(
        "LABEL :: env.get(\"AFKD_E2E_EMPTY_LABEL\") ?? \"未設定\"\n\n{}",
        service("greet", "manual", "", "    $ echo \"[#{LABEL}] 挨拶 ✓\"\n"),
    )));
    let empty = [("AFKD_E2E_EMPTY_LABEL", "")];
    let out = run_subcommand_with_env(dir.path(), "validate", &empty);
    let (stdout, stderr) = (
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert_eq!(out.status.code(), Some(0), "{stdout}{stderr}");
    assert!(!stderr.contains("AFKD_E2E_EMPTY_LABEL"), "{stderr}");

    // Unset, the same read falls back: a variable is never required at load.
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "{stdout}{stderr}");

    // A deliberately emptied webhook secret is read as "" and still refused: the
    // trigger's own guard, not the variable's absence, keeps the door shut.
    let hook = dir_with_config(&main(
        &service(
            "hook",
            "webhook",
            "  secret env.get(\"AFKD_E2E_EMPTY_LABEL\") ?? \"unset — 0123456789abcdef0123456789\"\n",
            "    $ make\n",
        )
        .replace(
            "on_run(run: core.Run)",
            "on_run(run: core.Run, request: webhook.Request)",
        ),
    ));
    let out = run_subcommand_with_env(hook.path(), "validate", &empty);
    let (stdout, stderr) = (
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert_eq!(out.status.code(), Some(1), "{stdout}{stderr}");
    assert!(
        stderr.contains("setting `id` must not be empty"),
        "{stdout}{stderr}"
    );
    assert!(
        stderr.contains("warning: webhook secret is shorter than 32 characters"),
        "{stderr}"
    );
}

#[test]
fn env_name_and_env_index_are_load_errors() {
    // `env.NAME` is gone, set or not: one error at each read, its hint the read it is now.
    let set = [("AFKD_E2E_FIELD", "/srv/フィールド ✓")];
    let field = dir_with_config(&main(&service(
        "field",
        "manual",
        "  work_dir env.AFKD_E2E_FIELD",
        "    $ echo \"#{env.AFKD_E2E_FIELD}\"\n",
    )));
    let out = run_subcommand_with_env(field.path(), "validate", &set);
    let (stdout, stderr) = (
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert_eq!(out.status.code(), Some(1), "{stdout}{stderr}");
    let error = "error: env.AFKD_E2E_FIELD is now env.get(\"AFKD_E2E_FIELD\")";
    assert_eq!(stderr.matches(error).count(), 2, "{stderr}");
    assert_eq!(
        stderr
            .matches("hint: write env.get(\"AFKD_E2E_FIELD\")")
            .count(),
        2,
        "{stderr}"
    );
    assert!(!stderr.contains("is not set"), "{stderr}");

    // `env[…]` is gone, its hint the same name as `env.get(…)`.
    let index = dir_with_config(&main(&service(
        "indexed",
        "manual",
        "",
        "    hook := env[\"HOOK_#{run.id}\"] ?? \"none\"\n    $ echo #{hook}\n",
    )));
    let (stdout, stderr, code) = validate(index.path());
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    assert!(
        stderr.contains("error: env[…] is now env.get(…)"),
        "{stderr}"
    );
    assert!(
        stderr.contains("hint: write env.get(\"HOOK_#{run.id}\")"),
        "{stderr}"
    );
}

/// The std imports card's example (lang-v2 §3.4), as a reader would save it.
const STD_IMPORTS_EXAMPLE: &str = r##"import "core"
import "core:fs"
import "core:daily"

nightly :: service(daily) {
  at [ "02:00" ]

  on_run(run: core.Run) {
    notes, _ := fs.read_file("#{run.scratch_dir}/notes.md")
    $ echo #{notes}
  }
}
"##;

#[test]
fn the_std_imports_example_validates_and_each_missing_import_is_an_error() {
    // With its imports: valid, and silent.
    let dir = dir_with_config(STD_IMPORTS_EXAMPLE);
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    assert!(stdout.contains(": valid"), "{stdout}");
    assert!(!stderr.contains("warning:"), "{stderr}");

    // Without them: invalid, with one error per import it lacks, each naming it, and
    // nothing else.
    let bare: String = STD_IMPORTS_EXAMPLE
        .lines()
        .skip(4)
        .map(|line| format!("{line}\n"))
        .collect();
    let dir = dir_with_config(&bare);
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    assert!(stdout.contains(": invalid — 3 errors"), "{stdout}");
    assert_eq!(stderr.matches(": error: ").count(), 3, "{stderr}");
    assert!(!stderr.contains(": warning: "), "{stderr}");
    for import in ["core", "core:fs", "core:daily"] {
        assert!(
            stderr.contains(&format!("add import \"{import}\" at the top of the file")),
            "{import}: {stderr}"
        );
    }
}

#[test]
fn fs_read_file_without_its_import_fails_to_load_with_the_hint() {
    let src = r##"// 夜間メモ — the operator's nightly notes
import "core"
import "core:manual"

nightly :: service(manual) {
  on_run(run: core.Run) {
    notes, err := fs.read_file("#{run.scratch_dir}/メモ — notes ✓.md")
    if err != nil {
      fail("unreadable: #{err.message}")
    }
    $ printf '%s\n' #{notes}
  }
}
"##;
    let dir = dir_with_config(src);
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    assert!(stdout.contains(": invalid — 1 error"), "{stdout}");
    assert_eq!(stderr.matches(": error: ").count(), 1, "{stderr}");
    assert!(
        stderr.contains(
            "daemon.afkd:7:19: error: fs is not imported in this file\n    \
             notes, err := fs.read_file(\"#{run.scratch_dir}/メモ — notes ✓.md\")\n                  \
             ^^\n  hint: add import \"core:fs\" at the top of the file\n  \
             note: a name from a std collection needs its import in each file that uses it\n"
        ),
        "{stderr}"
    );

    // Written as the hint says, it validates clean.
    let fixed = src.replacen(
        "import \"core:manual\"",
        "import \"core:fs\"\nimport \"core:manual\"",
        1,
    );
    let dir = dir_with_config(&fixed);
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    assert!(!stderr.contains("warning:"), "{stderr}");
}

#[test]
fn validate_json_carries_the_schedule_split_hint() {
    // `import "core:schedule"` is one error whose JSON record spans the import and whose
    // hint is the text for that span: written over it, as a config rewrite does, the
    // config validates with no warning.
    let src = r##"// 夜間ジョブ — the nightly build and an on-demand deploy
import "core"
import "core:schedule"
import "vendor:claude"

builder :: agent(claude) {
  model "opus"
}

nightly :: service(daily) {
  at [ "02:00" ]

  on_run(run: core.Run) {
    r := builder <- "build #{run.id} — 夜 ✓"
    if !r.ok {
      fail(r.error)
    }
  }
}

deploy :: service(manual) {
  on_run(run: core.Run) {
    $ ./deploy.sh
  }
}
"##;
    let dir = dir_with_config(src);
    let out = run_subcommand_args(dir.path(), &["validate", "--log-format", "json"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    let records: Vec<serde_json::Value> = stderr
        .lines()
        .filter(|l| l.starts_with('{'))
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("{e}: {l}")))
        .collect();
    let [split] = records.as_slice() else {
        panic!("one record:\n{stderr}");
    };
    assert_eq!(
        split["message"],
        "\"core:schedule\" was split so that each schedule kind is its own package"
    );
    assert_eq!(
        (&split["line"], &split["col"], &split["end_col"]),
        (&3.into(), &1.into(), &23.into()),
        "the whole import"
    );
    let hint = split["hints"][0].as_str().expect("a hint");
    assert_eq!(hint, "write import \"core:daily\"; import \"core:manual\"");

    let line = src.lines().nth(2).expect("the import line");
    let fixed = src.replacen(line, hint.strip_prefix("write ").expect("write"), 1);
    let dir = dir_with_config(&fixed);
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    assert!(!stderr.contains("warning:"), "{stderr}");
}

#[test]
fn a_package_named_fs_beside_core_fs_as_std_fs_validates() {
    // Nothing reserves `fs`: a package of your own takes it, and the std package comes in
    // under another name.
    let dir = dir_with_config(
        "import \"core\"\nimport \"core:fs\" as std_fs\nimport \"core:daily\"\nimport \"fs\"\n\n\
         tidy :: service(daily) {\n  at [ \"03:00\" ]\n\n  on_run(run: core.Run) {\n    \
         fs.archive(\"#{run.scratch_dir}/ログ\")\n    \
         text, err := std_fs.read_file(\"#{run.scratch_dir}/notes.md\")\n    \
         if err != nil {\n      fail(\"unreadable: #{err.message}\")\n    }\n    \
         $ echo #{text}\n  }\n}\n",
    );
    write_sibling(
        dir.path(),
        "fs/fs.afkd",
        "archive :: proc(path: string) {\n  $ tar czf #{path}.tgz #{path}\n}\n",
    );
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    assert!(stdout.contains(": valid"), "{stdout}");
    assert!(!stderr.contains("warning:"), "{stderr}");
}

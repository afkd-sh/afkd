//! End-to-end `afk validate` tests: every shipped example passes the real binary, the webhook
//! lesson fails its load naming `DEPLOY_HOOK_SECRET` while that variable is unset, the
//! package-tree listing names every file checked, and `validate` stays static (no run
//! artifacts). A `network` written as an old word is one error whose hint says how to write it,
//! and a jail's `env` takes a name that starts with `_`. A trigger's bad time, minute, window
//! or address, and an empty webhook `secret`, is one error naming the kind, the key and the
//! setting's line. An `effort` or a `permission_mode` the claude CLI refuses is still an error.
//! A proc a constant calls runs at load on the validating host, and so does one a setting
//! calls, `doctor` reporting its failure as `validate` does, and a `work_dir` it gives is
//! judged against the jail's binds by `afk lint` alone. A dotted value is no expression, in a
//! config's setting or a provider's settings file. A load that a missing variable fails,
//! through a proc a setting calls or a computed password that is `nil`, hints at setting the
//! variable first, in the text and both JSON forms.
//!
//! `validate` is a non-interactive read-only mode, so each case is a straight
//! spawn-and-capture (no PTY): `afk validate` resolves the default entry under the
//! controlled `$HOME` [`dir_with_config`] seeds. Captures are piped (non-TTY), so colour is
//! auto-stripped and the asserted bytes are the plain text.

use std::path::{Path, PathBuf};

use crate::common::*;

/// The shipped example corpus, reached from this crate the way the doc manuals are.
const EXAMPLES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../examples");

/// The number of entry files (`daemon.afk`) `examples/` holds today — the tour and 25
/// gallery lessons. A floor, not an equality: a new example must be *covered*, not
/// counted, and the walk finds it the day it lands.
const MIN_SHIPPED_EXAMPLES: usize = 26;

/// `afk validate` over the seeded default config, returning `(stdout, stderr, code)`.
fn validate(dir: &Path) -> (String, String, Option<i32>) {
    let out = run_subcommand(dir, "validate");
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code(),
    )
}

/// The records of a `--log-format=json` stderr, one JSON object a line.
fn json_records(stderr: &str) -> Vec<serde_json::Value> {
    stderr
        .lines()
        .map(|line| {
            serde_json::from_str(line)
                .unwrap_or_else(|e| panic!("not one JSON object ({e}): {line}"))
        })
        .collect()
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

/// The files `afk validate` says it read, from its `Checked N files under <dir>:` list,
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
    // `examples/README.md` promises the reader "Every example passes `afk validate`" —
    // the *binary*. The app-side `every_shipped_example_config_is_a_tested_contract`
    // asserts the trigger kinds through the in-process `load`; this is the binary-oracle
    // layer, and it owns the files: every `daemon.afk` validates clean by its own
    // absolute path, with no warning (so no stray file), and every other `.afk` is one of
    // those loads' files.
    let root = std::fs::canonicalize(EXAMPLES).expect("examples/ resolves");
    let mut files = Vec::new();
    example_files(&root, &root, &mut files);
    files.sort();
    let relative = |p: &Path| p.strip_prefix(&root).unwrap_or(p).display().to_string();

    // Only config and the README live here: a leftover `.conf` is a failure, not
    // something the walk skips.
    let strays: Vec<String> = files
        .iter()
        .filter(|p| p.extension().is_none_or(|ext| ext != "afk"))
        .map(|p| relative(p))
        .filter(|p| !p.ends_with("README.md"))
        .collect();
    assert!(
        strays.is_empty(),
        "examples/ holds files that are neither config nor a README: {strays:?}"
    );

    let is_named = |p: &PathBuf, name: &str| p.file_name().is_some_and(|n| n == name);
    let entries: Vec<&PathBuf> = files.iter().filter(|p| is_named(p, "daemon.afk")).collect();
    // Non-vacuity, in the idiom of `the_sweep_guards_are_not_vacuous`: the walk found a
    // corpus, and it reached the package files that are the reason it recurses.
    assert!(
        entries.len() >= MIN_SHIPPED_EXAMPLES,
        "the walk found only {} `daemon.afk` under examples/ — at least \
         {MIN_SHIPPED_EXAMPLES} ship today, so the walk is broken",
        entries.len()
    );
    for nested in [
        "tour/agents/agents.afk",
        "gallery/28-drop-in-directory/jobs/backup.afk",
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
    // irrelevant — the temp dir is only there to keep `$HOME` off the developer's own. The
    // docs' check environment sets the secrets an example reads at load, as the machine that
    // runs it does.
    let dir = dir_with_config("");
    let secrets = doc_secret_env();
    let mut read = std::collections::BTreeSet::new();
    for entry in &entries {
        let out = run_subcommand_args_with_env(
            dir.path(),
            &["validate", &entry.display().to_string()],
            &secrets,
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.code() == Some(0) && !stderr.contains("warning") && !stdout.contains('⚠'),
            "examples/{}: a shipped example does not validate clean.\n{stdout}{stderr}",
            relative(entry),
        );
        read.extend(checked_files(entry, &stdout));
    }

    // Non-vacuity: the walk found the examples' config files, so an empty `unread` says each
    // was read rather than that none was found.
    assert!(
        files
            .iter()
            .filter(|p| p.extension().is_some_and(|ext| ext == "afk"))
            .count()
            > 10,
        "examples/ holds almost no .afk file: {files:?}"
    );
    let unread: Vec<String> = files
        .iter()
        .filter(|p| p.extension().is_some_and(|ext| ext == "afk") && !read.contains(*p))
        .map(|p| relative(p))
        .collect();
    assert!(
        unread.is_empty(),
        "no example's load reads these files, so nothing proves they validate: {unread:?}"
    );
}

#[test]
fn the_webhook_lesson_fails_its_load_without_its_secret() {
    // The webhook lesson reads its secret from the environment rather than writing it in the
    // file, so a reader who copies it commits no credential. With the variable unset the load
    // fails at the read, naming the variable; with it set the lesson validates clean.
    const SECRET: &str = "DEPLOY_HOOK_SECRET";
    let lesson =
        std::fs::canonicalize(format!("{EXAMPLES}/gallery/21-webhook-doorbell/daemon.afk"))
            .expect("the webhook lesson resolves");
    let text = std::fs::read_to_string(&lesson).expect("read the webhook lesson");
    let read = format!("secret env.get(\"{SECRET}\") ?? fail(\"{SECRET} is unset\")");
    let (line, col) = text
        .lines()
        .enumerate()
        .find_map(|(idx, l)| {
            l.contains(&read)
                .then(|| (idx + 1, l.find("fail(").expect("the read fails") + 1))
        })
        .unwrap_or_else(|| panic!("the webhook lesson has no `{read}` line:\n{text}"));
    let lesson = lesson.display().to_string();
    let dir = dir_with_config("");

    let mut unset = std::process::Command::new(afk_path());
    let out = clear_layout_env(&mut unset)
        .env_remove(SECRET)
        .current_dir(dir.path())
        .envs(home_env(dir.path()))
        .args(["validate", &lesson])
        .output()
        .expect("run afk validate");
    let (stdout, stderr) = (
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert_eq!(out.status.code(), Some(1), "{stdout}{stderr}");
    let failed = format!("daemon.afk:{line}:{col}: error: failed at load: {SECRET} is unset");
    assert_eq!(
        stderr.lines().filter(|l| l.contains(": error: ")).count(),
        1,
        "{stderr}"
    );
    assert!(stderr.contains(&failed), "{failed}\n{stdout}{stderr}");

    let out = run_subcommand_args_with_env(
        dir.path(),
        &["validate", &lesson],
        &[(SECRET, "0123456789abcdef-秘密 ✓-0123456789abcdef")],
    );
    let (stdout, stderr) = (
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert_eq!(out.status.code(), Some(0), "{stdout}{stderr}");
    assert!(!stderr.contains("warning"), "{stderr}");
    assert!(stdout.contains(": valid"), "{stdout}");
}

/// `body` (already indented for the slot) as the `on_run` of a `service(kind)` named `name`
/// holding `settings` (each line indented two spaces) — the shape most fixtures here share,
/// spelled once.
fn service(name: &str, kind: &str, settings: &str, body: &str) -> String {
    let on_run = match kind {
        "webhook" => "on_run proc(_run: afkd.Run, _request: webhook.Request)",
        _ => "on_run proc(_run: afkd.Run)",
    };
    // An agent call needs a jail: `jail unconfined` unless the settings name one.
    let jail = if body.contains("ask ") && !settings.contains("jail") {
        "  jail unconfined\n"
    } else {
        ""
    };
    format!("{name} :: service({kind}) {{\n{jail}{settings}\n  {on_run} {{\n{body}  }}\n}}\n")
}

/// A `daemon.afk` holding `rest`, with the std imports `rest` uses on its first line.
fn main(rest: &str) -> String {
    format!("{}\n\n{rest}", std_imports(rest))
}

#[test]
fn a_network_written_as_an_old_word_says_how_to_write_it() {
    // reference §8.1: `network` lists the `name:port` entries a jail reaches, and takes none
    // of its old words: each is one error whose hint says how to write it.
    let jail = |network: &str| {
        main(&format!(
            "work_jail :: jail {{\n  network    {network}\n  read_write \"/srv/リポジトリ\"\n}}\n\n{}",
            service(
                "notes",
                "manual",
                "",
                "    jailed work_jail {\n      $ echo \"夜間メモ — notes ✓\"\n    }\n    $ echo done\n",
            )
        ))
    };
    for (network, lines) in [
        (
            "off",
            &[
                "error: network has no value \"off\"",
                "hint: nothing to reach is written network []",
            ][..],
        ),
        (
            "loopback",
            &["hint: list the localhost ports it uses, as network [ \"localhost:8080\" ]"],
        ),
    ] {
        let dir = dir_with_config(&jail(network));
        let (stdout, stderr, code) = validate(dir.path());
        assert_eq!(code, Some(1), "{network}: {stdout}{stderr}");
        for line in lines {
            assert!(stderr.contains(line), "{network}: {line}:\n{stderr}");
        }
        assert_eq!(stderr.matches("error: ").count(), 1, "{network}: {stderr}");
    }
}

#[test]
fn a_jail_env_name_may_start_with_an_underscore() {
    // reference §8.1: a name is letters, digits and `_`, not starting with a digit.
    let dir = dir_with_config(&main(
        "work_jail :: jail {\n  network [ ]\n  env     [ \"_private2\" ]\n}\n",
    ));
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    assert!(stdout.contains(": valid"), "{stdout}");
}

#[test]
fn a_triggers_format_errors_name_the_kind_the_key_and_the_line() {
    // Reference §11.1, §11.7: the checker judges a time, a minute, a window and an address in
    // the words of the trigger's reader, and an empty secret, and names the file, the line, the
    // kind and the key. Each service holds one bad value, its last setting, so each error is
    // reported once at its own line: the checker's, and not the trigger factory's again. The
    // same services with the bad values put right validate clean, so a validator that refused
    // every trigger could not pass.
    let services = [
        (
            "nightly",
            "daily",
            "",
            "at \"25:00\"",
            "at \"02:30\"",
            "Invalid daily setting `at`: `25:00` is not a `HH:MM` time",
        ),
        (
            "sweep",
            "hourly",
            "",
            "at \"09:15\"",
            "at \":15\"",
            "Invalid hourly setting `at`: `09:15` is not a `:MM` minute past the hour",
        ),
        (
            "office",
            "hourly",
            "  at      \":15\"\n",
            "between \"08:00\"",
            "between \"08:00\", \"18:00\"",
            "Invalid hourly setting `between`: `between` expects two `HH:MM` times (start and end)",
        ),
        (
            "overnight",
            "hourly",
            "  at      \":45\"\n",
            "between \"18:00\", \"08:00\"",
            "between \"08:00\", \"18:00\"",
            "Invalid hourly setting `between`: `between` start must be before end",
        ),
        (
            "invoices",
            "monthly",
            "  day 1\n",
            "at \"6pm\"",
            "at \"18:00\"",
            "Invalid monthly setting `at`: `6pm` is not a `HH:MM` time",
        ),
        (
            "deploy",
            "webhook",
            "  secret \"0123456789abcdef0123456789abcdef\"\n",
            "listen \"localhost\"",
            "listen \"127.0.0.1:8787\"",
            "Invalid webhook setting `listen`: `localhost` is not a valid `host:port` address",
        ),
        (
            "doorbell",
            "webhook",
            "",
            "secret \"\"",
            "secret \"fedcba9876543210fedcba9876543210\"",
            "Invalid webhook setting `secret`: setting `secret` must not be empty (an empty \
             secret is an open door any request runs)",
        ),
    ];
    let config = |bad: bool| {
        main(
            &services
                .iter()
                .map(|(name, kind, settings, wrong, right, _)| {
                    let last = if bad { wrong } else { right };
                    service(
                        name,
                        kind,
                        &format!("{settings}  {last}\n"),
                        &format!("    $ echo \"夜間ビルド — {name} ✓\"\n"),
                    )
                })
                .collect::<Vec<_>>()
                .join("\n"),
        )
    };

    let bad = config(true);
    let dir = dir_with_config(&bad);
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    for (_, _, _, wrong, _, message) in &services {
        let lines: Vec<usize> = bad
            .lines()
            .enumerate()
            .filter(|(_, line)| line.trim() == *wrong)
            .map(|(index, _)| index + 1)
            .collect();
        let [line] = lines[..] else {
            panic!("one line holds {wrong}: {lines:?}\n{bad}");
        };
        let reported: Vec<&str> = stderr.lines().filter(|l| l.contains(message)).collect();
        assert_eq!(reported.len(), 1, "{message} once:\n{stderr}");
        assert!(
            reported[0].contains(&format!("daemon.afk:{line}:")),
            "{message} at line {line}:\n{stderr}"
        );
    }

    let dir = dir_with_config(&config(false));
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    assert!(stdout.contains(": valid"), "{stdout}");
}

/// A manual service `name` running `$ true`.
fn noop(name: &str) -> String {
    service(name, "manual", "", "    $ true\n")
}

#[test]
fn a_package_tree_names_every_file_it_checked() {
    // The verdict names the entry, but the check covered the whole package tree. Every
    // file is named under a `Checked N files under <dir>:` header — the entry's own
    // directory, said ONCE — so an edit to a package the entry does not reach cannot
    // hide behind a `✓ valid`, without 26 repetitions of the same prefix. The
    // nested package keeps its directories, so two same-named files stay distinct.
    //
    // Written against a real `read_dir` (which on ext4 hands entries back in hash order):
    // the packages are created in an order that disagrees with the listing's, so the
    // loader's own sort is the only thing that can produce it, and a hidden `.afk` file and
    // a non-`.afk` file sit beside them, neither of which may ever be read. The nested
    // package is imported by its path from the root. Exit 0.
    let dir = dir_with_config(&main(&format!(
        "import \"extra\"\nimport \"services/nested\"\n\n{}",
        noop("w")
    )));
    write_sibling(dir.path(), "services/nested/nested.afk", &main(&noop("y")));
    write_sibling(dir.path(), "extra/extra.afk", &main(&noop("x")));
    write_sibling(dir.path(), ".draft.afk", &main(&noop("d")));
    write_sibling(dir.path(), "notes.md", "not a config at all\n");

    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "the listing is purely additive: {stdout}");
    let afkd_dir = config_dir(dir.path());
    let root = afkd_dir.join("daemon.afk");
    assert!(
        stdout.starts_with(&format!("✓ {}: valid\n", root.display())),
        "the verdict line is unchanged: {stdout}"
    );
    // The whole listing, in order: the entry, then each package relative to that dir.
    let listing = format!(
        "  Checked 3 files under {}:\n    daemon.afk\n    extra/extra.afk\n    \
         services/nested/nested.afk\n",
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
fn validate_is_static_and_creates_no_run_artifacts() {
    // ADR-0050 §4, ADR-0068: the per-run file-log tee AND the JSONL trace
    // sink both ride the run path only. The `validate` build constructs each service's
    // trigger to read its faults and drops it without ever running, so it stays
    // `run_log: None` / `trace_sink: None` — and, more broadly, static: a successful
    // `validate` over a real service must leave no `<state dir>/runs` behind (so neither
    // `run.log` nor `trace.jsonl`).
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
    assert_eq!(run_logs(dir.path(), "worker"), [] as [PathBuf; 0]);
}

#[test]
fn a_bad_effort_or_permission_mode_still_fails() {
    // What keeps a config from running stays an error while warnings leave `validate`: an
    // `effort` or a `permission_mode` the claude CLI refuses fails at its value.
    for (setting, refusal) in [
        ("effort ludicrous", "effort has no value \"ludicrous\""),
        (
            "permission_mode yolo",
            "permission_mode has no value \"yolo\"",
        ),
    ] {
        let dir = dir_with_config(&main(&format!(
            "critic :: agent(claude) {{ model \"sonnet\"; {setting} }}\n\n{}",
            service(
                "review",
                "manual",
                "",
                "    _ = ask critic(\"レビュー — review ✓\")\n"
            )
        )));
        let (stdout, stderr, code) = validate(dir.path());
        assert_eq!(code, Some(1), "{setting}:\n{stdout}{stderr}");
        assert!(
            stderr.contains("daemon.afk:3:") && stderr.contains(refusal),
            "{setting}:\n{stderr}"
        );
        assert_eq!(
            stdout,
            format!(
                "✗ {}: invalid — 1 error\n",
                daemon_afk(dir.path()).display()
            ),
            "{setting}"
        );
    }
}

#[test]
fn a_constant_runs_a_proc_on_the_loading_host() {
    // reference §5.2: a proc a constant calls runs at load, on the machine that loads the
    // config, so `os.hostname()` in it is the validating host's own name, which a `fail`
    // at load carries into its one error.
    let host = std::process::Command::new("uname")
        .arg("-n")
        .output()
        .expect("run uname -n");
    let host = String::from_utf8_lossy(&host.stdout).trim().to_owned();
    let dir = dir_with_config(
        "import \"std:os\"\n\n/// Where this machine keeps the repo.\n///\n/// Returns its dir.\nrepo_dir :: proc() -> str {\n  \
         fail(\"no repo on #{os.hostname()} — 日本 ✓\")\n}\n\nDIR :: repo_dir()\n",
    );
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    let failed = format!("error: repo_dir() failed at load: no repo on {host} — 日本 ✓");
    assert_eq!(stderr.matches(&failed).count(), 1, "{failed}:\n{stderr}");
    assert_eq!(stderr.matches("error: ").count(), 1, "{stderr}");
}

#[test]
fn a_setting_runs_a_proc_on_the_loading_host() {
    // reference §5.3: a setting calls a proc as a constant does, at load on the machine that
    // loads the config. Its `fail` carries `os.hostname()`, the validating host's own name,
    // into one error, and `doctor`, whose front half is `validate`'s, reports it byte for
    // byte. A config that loads is judged on what the proc gave: its work_dir, named after
    // this host, is not under the jail's binds: `validate` passes it with no warning, and
    // `afk lint` finds it once, under `work-dir-unbound`, with the dir.
    let host = std::process::Command::new("uname")
        .arg("-n")
        .output()
        .expect("run uname -n");
    let host = String::from_utf8_lossy(&host.stdout).trim().to_owned();
    let dir = dir_with_config(&main(&format!(
        "import \"std:os\"\n\n/// Where this machine keeps the site.\n///\n/// Returns its dir.\n\
         site_dir :: proc() -> str {{\n  \
         fail(\"no work dir on #{{os.hostname()}} — 日本 ✓\")\n}}\n\n{}",
        service(
            "site",
            "manual",
            "  work_dir site_dir()",
            "    $ echo \"日本 ✓\"\n"
        ),
    )));
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    let failed = format!("error: site_dir() failed at load: no work dir on {host} — 日本 ✓");
    assert_eq!(stderr.matches(&failed).count(), 1, "{failed}:\n{stderr}");
    assert_eq!(stderr.matches("error: ").count(), 1, "{stderr}");
    let doctor = run_subcommand(dir.path(), "doctor");
    assert_eq!(doctor.status.code(), Some(1), "{doctor:?}");
    assert_eq!(
        String::from_utf8_lossy(&doctor.stdout),
        stdout,
        "doctor's card stdout must equal validate's"
    );
    assert_eq!(
        String::from_utf8_lossy(&doctor.stderr),
        stderr,
        "doctor's card stderr must equal validate's"
    );

    let dir = dir_with_config(&main(&format!(
        "import \"std:os\"\n\n/// Where this machine keeps the site.\n///\n/// Returns its dir.\n\
         site_dir :: proc() -> str {{\n  \"/srv/#{{os.hostname()}}\"\n}}\n\n\
         work_jail :: jail {{\n  read_write \"/srv/日本 ✓\"\n}}\n\n{}",
        service(
            "site",
            "manual",
            "  work_dir site_dir()\n  jail     work_jail",
            "    $ echo \"日本 ✓\"\n"
        ),
    )));
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    assert!(
        !stderr.contains("warning"),
        "validate prints no warning:\n{stderr}"
    );
    let lint = run_subcommand(dir.path(), "lint");
    assert_eq!(lint.status.code(), Some(1), "a finding exits 1: {lint:?}");
    let found = String::from_utf8_lossy(&lint.stderr);
    let warned = format!(
        "warning: work-dir-unbound: work_dir \"/srv/{host}\" is not under a path the \
         jail binds"
    );
    assert_eq!(found.matches(&warned).count(), 1, "{warned}:\n{found}");
    assert_eq!(found.matches("warning: ").count(), 1, "{found}");
}

#[test]
fn a_dotted_value_is_refused_in_a_setting_and_in_a_providers_settings_file() {
    // reference §2.4, §13.9: a setting takes a word bare, and a dotted one is no expression at
    // all, in a config's own setting or in any shape of a provider's settings file.
    const OPT: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../lang/tests/conformance/config_files/",
        "a_provider_config_file_takes_each_word_bare/plugins/@local/opt/afkd-plugin.toml"
    ));
    for (dotted, setting, file) in [
        ("keep_runs .Always", "  keep_runs .Always", ""),
        ("floor .High", "", "floor .High\n"),
        ("mode .Fast", "", "mode .Fast\n"),
        ("level .High, Low", "", "level .High, Low\n"),
        ("weights { web: .Urgent }", "", "weights { web: .Urgent }\n"),
    ] {
        let dir = dir_with_config(&main(&format!(
            "import \"@local/opt\"\n\n{}",
            service("site", "manual", setting, "    _ = opt.rank(High)\n")
        )));
        write_sibling(dir.path(), "plugins/@local/opt/afkd-plugin.toml", OPT);
        write_sibling(dir.path(), "plugins/@local/opt.afk", file);
        let (stdout, stderr, code) = validate(dir.path());
        assert_eq!(code, Some(1), "{dotted}:\n{stdout}{stderr}");
        assert!(
            stderr.contains("error: expected an expression, found `.`"),
            "{dotted}:\n{stderr}"
        );
        assert_eq!(stderr.matches("error: ").count(), 1, "{dotted}:\n{stderr}");
    }
}

#[test]
fn a_load_a_missing_variable_fails_hints_at_setting_it() {
    // A load that fails because a variable is unset hints at setting it before anything else
    // (reference §5.2, §5.3, §15.1): a webhook `secret` that calls a top-level proc reaching
    // `fail(…)` on the unset variable, and a `daemon` block whose computed password is `nil`.
    // Each is one error, with the same hint in the text form and in both spellings of the JSON
    // form.
    const CALL_HINT: &str = "a call at load fails the load where it would fail a run; set what \
                             it reads where the config loads, give what it reads a fallback, \
                             or call it in a slot";
    const PASSWORD_HINT: &str = "set the variable the password reads and drop the ?? nil, or \
                                 write password nil to bind unauthenticated";
    const PASSWORD_NOTE: &str = "only password nil, written as the value, binds \
                                 unauthenticated, so no environment variable can open the \
                                 endpoint";
    const REQUIRED_ENV: &str = "/// Reads the environment variable `name`, failing the load \
                                when it is unset.\n\
                                required_env :: proc(name: str) -> str {\n  \
                                env.get(name) ?? fail(\"#{name} is unset — 日本 ✓\")\n}\n";

    /// The one JSON record each spelling of the JSON form prints for `dir`'s config, once
    /// both exit 1 with the same records.
    fn one_json_record(dir: &Path) -> serde_json::Value {
        let mut forms = Vec::new();
        for args in [
            &["validate", "--log-format=json"][..],
            &["--log-format", "json", "validate"][..],
        ] {
            let out = run_subcommand_args(dir, args);
            let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
            assert_eq!(out.status.code(), Some(1), "{args:?}:\n{stderr}");
            forms.push(json_records(&stderr));
        }
        assert_eq!(forms[0], forms[1], "both spellings print the same records");
        let [record] = &forms[0][..] else {
            panic!("one record: {:?}", forms[0]);
        };
        assert_eq!(record["severity"], "error", "{record}");
        record.clone()
    }

    let dir = dir_with_config(&main(&format!(
        "{REQUIRED_ENV}\n{}",
        service(
            "deploy",
            "webhook",
            "  secret required_env(\"AFKD_E2E_PROC_HOOK_SECRET\")",
            "    $ echo \"デプロイ ✓\"\n"
        )
    )));
    let secret = [(
        "AFKD_E2E_PROC_HOOK_SECRET",
        "0123456789abcdef-秘密 ✓-0123456789abcdef",
    )];
    let out = run_subcommand_with_env(dir.path(), "validate", &secret);
    let (stdout, stderr) = (
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert_eq!(out.status.code(), Some(0), "{stdout}{stderr}");
    assert!(!stderr.contains("error: "), "{stderr}");
    assert!(stdout.contains(": valid"), "{stdout}");

    let message = "required_env() failed at load: AFKD_E2E_PROC_HOOK_SECRET is unset — 日本 ✓";
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    assert_eq!(stderr.matches("error: ").count(), 1, "{stderr}");
    let failed = format!("daemon.afk:9:10: error: {message}");
    assert_eq!(stderr.matches(&failed).count(), 1, "{failed}:\n{stderr}");
    let hint = format!("hint: {CALL_HINT}");
    assert_eq!(stderr.matches(&hint).count(), 1, "{hint}:\n{stderr}");
    let record = one_json_record(dir.path());
    assert_eq!(record["message"], message, "{record}");
    assert_eq!(
        (&record["line"], &record["col"]),
        (&9.into(), &10.into()),
        "{record}"
    );
    assert_eq!(record["hints"], serde_json::json!([CALL_HINT]), "{record}");

    let dir = dir_with_config(&main(
        "daemon {\n  listen   \"127.0.0.1:8788\"\n  \
         password env.get(\"AFKD_E2E_PASSWORD\") ?? nil\n}\n",
    ));
    let message = "a computed password cannot be nil";
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    assert_eq!(stderr.matches("error: ").count(), 1, "{stderr}");
    let failed = format!("daemon.afk:5:44: error: {message}");
    assert_eq!(stderr.matches(&failed).count(), 1, "{failed}:\n{stderr}");
    let hint = format!("hint: {PASSWORD_HINT}");
    assert_eq!(stderr.matches(&hint).count(), 1, "{hint}:\n{stderr}");
    let record = one_json_record(dir.path());
    assert_eq!(record["message"], message, "{record}");
    assert_eq!(
        (&record["line"], &record["col"]),
        (&5.into(), &44.into()),
        "{record}"
    );
    assert_eq!(
        record["hints"],
        serde_json::json!([PASSWORD_HINT]),
        "{record}"
    );
    assert_eq!(
        record["notes"],
        serde_json::json!([PASSWORD_NOTE]),
        "{record}"
    );
}

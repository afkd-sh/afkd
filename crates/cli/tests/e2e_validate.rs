//! End-to-end `afkd validate` tests: every shipped example passes the real binary, the
//! package-tree listing names every file checked, `validate` stays static (no run
//! artifacts), and `none` is no setting's word while `password nil` stays valid, and `daily`
//! and `hourly` take `day`, with `days` an unknown setting, and a service kind
//! imported from `core` is one error whose hint is its `svc` import. An empty webhook
//! `secret` is one error, the checker's, with no warning beside it. A jail's `env` entry
//! that is not a variable's name is one error whose hint writes the name. An `effort` or a
//! `permission_mode` the claude CLI refuses is still an error. A trigger's bad time, minute,
//! window or address is one error naming the kind, the key and the setting's line. A positional
//! argument past an agent call's prompt is hinted by the setting of its type, and one no setting
//! takes by a list of the settings; an empty list or map by the setting that takes a collection
//! of its kind, or by a list of the settings when none does. A proc a constant calls runs at
//! load on the validating host, one that reaches `sh` is one error naming it and where, and a
//! constant that reaches itself through procs is one cycle error naming them. A proc a
//! setting calls runs there too, `doctor` reporting its failure as `validate` does, and a
//! `work_dir` it gives is judged against the jail's binds by `afkd lint` alone. A chain of
//! 8 000 type aliases is one error where its type first passes 256 types, reported in seconds.
//! A setting takes a word bare, `keep_runs Always`, and a struct's enum field takes a member in
//! full, bare or a constant of it, while code writes `effort=High` the same way and the dotted
//! form is gone. A member is written bare wherever its enum is expected and is an unknown name
//! where none is, with the hint that writes its enum in full or types a result's local. A
//! provider's settings file takes the bare word only, and takes `nil` for an optional key, and
//! refuses it, with the nil hint, for any other. A `fail(…)` on the right of `??` in a constant,
//! a setting or a plugin's settings file fails the load at the `fail` only when its variable is
//! unset. A setting's `ok(int.from_str(…)) ?? fallback` is range-checked as the `Ok` value it
//! loads to, and as its fallback on `Err`. The webhook lesson fails its load naming
//! `DEPLOY_HOOK_SECRET` while that variable is unset. A load that a missing variable fails,
//! through a proc a setting calls or a computed password that is `nil`, hints at setting the
//! variable first, in the text and both JSON forms. A hook a plugin's trigger kind declares and
//! afkd runs at no moment is one error citing the reference.
//!
//! `validate` is a non-interactive read-only mode, so each case is a straight
//! spawn-and-capture (no PTY): `afkd validate` resolves the default entry under the
//! controlled `$HOME` [`dir_with_config`] seeds. Captures are piped (non-TTY), so colour is
//! auto-stripped and the asserted bytes are the plain text.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::common::*;

/// The shipped example corpus, reached from this crate the way the doc manuals are.
const EXAMPLES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../examples");

/// The number of entry files (`daemon.afk`) `examples/` holds today — the tour and 25
/// gallery lessons. A floor, not an equality: a new example must be *covered*, not
/// counted, and the walk finds it the day it lands.
const MIN_SHIPPED_EXAMPLES: usize = 26;

/// `afkd validate` over the seeded default config, returning `(stdout, stderr, code)`.
fn validate(dir: &Path) -> (String, String, Option<i32>) {
    let out = run_subcommand(dir, "validate");
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code(),
    )
}

/// `afkd validate --log-format=json` over the seeded default config, returning `(stdout,
/// stderr, code)`: each finding is one JSON object on a stderr line of its own.
fn validate_json(dir: &Path) -> (String, String, Option<i32>) {
    let out = run_subcommand_args(dir, &["validate", "--log-format=json"]);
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
    // layer, and it owns the files: every `daemon.afk` validates clean by its own
    // absolute path, with no warning (so no stray file), and every other `.afk` is one of
    // those loads' files.
    let root = std::fs::canonicalize(EXAMPLES).expect("examples/ resolves");
    let mut files = Vec::new();
    example_files(&root, &root, &mut files);
    files.sort();
    let relative = |p: &Path| p.strip_prefix(&root).unwrap_or(p).display().to_string();

    // Only config and the README live here: a leftover v1 `.conf` is a failure, not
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
        "fswatch" => "on_run proc(_run: afkd.Run, changes: list[str])",
        "linear" => "on_run proc(_run: afkd.Run, _issue: linear.Issue)",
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
fn a_bare_member_validates_and_one_where_no_enum_is_expected_is_an_unknown_name() {
    // reference §5.2: a member is written bare wherever its enum is expected, a config's own
    // enum's, a std enum's and a result's in a return, an argument, a setting and a match arm,
    // and where no enum is expected it is an unknown name, whose hint writes the member in full
    // or, for a result, types the local.
    let config = |body: &str| {
        let ship = "ship :: proc(t: Target = Staging) -> result[Target, str] {\n  \
                    if t == Production {\n    return Err(\"本番は不可 — no production\")\n  }\n  \
                    Ok(Staging)\n}\n";
        let notes = service("notes", "manual", "  queue heavy(priority=High)\n", body);
        main(&format!(
            "heavy :: queue {{ capacity 2 }}\n\nTarget :: enum {{ Staging, Production }}\n\n{ship}\n{notes}"
        ))
    };

    let dir = dir_with_config(&config(
        "    day: time.Weekday = Fri\n    match ship(Production) {\n      Ok(_) => $ echo ok #{str.from_enum(day)}\n      \
         Err(why) => $ echo #{why}\n    }\n",
    ));
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    assert!(!stderr.contains("error: "), "{stderr}");
    assert!(stdout.contains(": valid"), "{stdout}");

    let dir = dir_with_config(&config(
        "    e := \"no lane — 日本\"\n    x := Err(e)\n    $ echo #{x}\n",
    ));
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    assert!(stderr.contains("error: unknown name \"Err\""), "{stderr}");
    assert!(
        stderr.contains("hint: type the local: x: result[…, str] = Err(e)"),
        "{stderr}"
    );

    let (stdout, stderr, code) = validate_json(dir.path());
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    let records = json_records(&stderr);
    let unknown: Vec<_> = records
        .iter()
        .filter(|record| record["message"] == "unknown name \"Err\"")
        .collect();
    let [record] = &unknown[..] else {
        panic!("one unknown name \"Err\": {stderr}");
    };
    assert_eq!(record["severity"], "error", "{record}");
    assert_eq!(
        record["hints"][0], "type the local: x: result[…, str] = Err(e)",
        "{record}"
    );
}

#[test]
fn none_is_no_settings_word_and_password_nil_stays() {
    // reference §7.5, §8.1, §15.1: `nil` is the one spelling of an absent value, so a jail
    // with no network is an empty list, an agent that starts a new conversation every send
    // is `session Fresh`, and a written `none` for either is an error whose hint names the
    // word to write. `password nil` stays valid.
    let config = |network: &str, session: &str| {
        let jail = format!(
            "work_jail :: jail {{\n  network    {network}\n  read_write \"/srv/リポジトリ\"\n}}\n"
        );
        let cold = format!("cold :: agent(claude) {{ model \"opus\"; session {session} }}\n");
        let notes = service(
            "notes",
            "manual",
            "",
            "    jailed work_jail {\n      $ echo \"夜間メモ — notes ✓\"\n    }\n    \
             _ = ok(ask cold(\"summarise the notes — 日本語 ✓\\nthen list the risks\")) ?? fail(\"no summary\")\n",
        );
        let daemon = "daemon {\n  listen   \"0.0.0.0:8788\"\n  password nil\n}\n";
        main(&format!("{daemon}\n{jail}\n{cold}\n{notes}"))
    };

    let dir = dir_with_config(&config("none", "none"));
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    for line in [
        "error: network has no value \"none\"",
        "hint: nothing to reach is written network []",
        "note: network takes a list of name:port entries",
        "error: session has no value \"none\"",
        "hint: write session Fresh",
        "note: session takes Fresh, Per_Item or Shared",
    ] {
        assert!(stderr.contains(line), "{line}:\n{stderr}");
    }
    assert_eq!(stderr.matches("error: ").count(), 2, "{stderr}");

    let dir = dir_with_config(&config("[]", "Fresh"));
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    assert!(!stderr.contains("error: "), "{stderr}");
    assert!(stdout.contains(": valid"), "{stdout}");
}

#[test]
fn a_network_takes_name_and_port_entries_and_says_how_to_write_one() {
    // reference §8.1: `network` lists the `name:port` entries a jail reaches. Each old
    // word, and each entry that is not one, is an error whose hint says how to write it.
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
        (
            "host",
            &["hint: list the names and ports it reaches, as network [ \"github.com:443\" ]"],
        ),
        (
            "[ \"api.anthropic.com:443\", \"github.com\" ]",
            &[
                "error: \"github.com\" is not a network entry: the entry has no port",
                "hint: add one, as \"github.com:443\"",
            ],
        ),
        (
            "\"github.com:https\"",
            &[
                "error: \"github.com:https\" is not a network entry: the port is not a number",
                "hint: write it as a number, as \"github.com:443\"",
            ],
        ),
        (
            "\"github.com:*\"",
            &[
                "error: \"github.com:*\" is not a network entry: only localhost takes * as its port",
                "hint: name the port, as \"github.com:443\"",
            ],
        ),
        (
            "\"127.0.0.1:5432\"",
            &[
                "error: \"127.0.0.1:5432\" is not a network entry: the loopback is written localhost",
                "hint: write \"localhost:5432\"",
            ],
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
    let dir = dir_with_config(&jail(
        "[ \"api.anthropic.com:443\", \"*.crates.io:443\", \"192.0.2.10:22\", \"localhost:*\" ]",
    ));
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "{stdout}{stderr}");
}

#[test]
fn a_jail_env_lists_variable_names_and_says_how_to_write_one() {
    // reference §8.1: `env` lists the names of the daemon's variables a jail passes on.
    // Each entry that is not a name is one error whose hint writes the name it meant.
    let jail = |env: &str| {
        main(&format!(
            "work_jail :: jail {{\n  network    [ \"api.anthropic.com:443\" ]\n  \
             read_write \"/srv/リポジトリ\"\n  env        {env}\n}}\n\n{}",
            service(
                "notes",
                "manual",
                "",
                "    jailed work_jail {\n      $ env\n    }\n    $ echo \"夜間メモ — notes ✓\"\n",
            )
        ))
    };
    for (env, lines) in [
        (
            "[ \"HOME\", \"GH-TOKEN\" ]",
            &[
                "error: \"GH-TOKEN\" is not an environment variable name",
                "note: a name is letters, digits and _, not starting with a digit",
                "hint: write \"GH_TOKEN\"",
            ][..],
        ),
        (
            "\"1PASSWORD\"",
            &[
                "error: \"1PASSWORD\" is not an environment variable name",
                "hint: write \"_1PASSWORD\"",
            ],
        ),
        (
            "[ \"PATH\", \"$HOME\" ]",
            &[
                "error: \"$HOME\" is not an environment variable name",
                "hint: write \"HOME\"",
            ],
        ),
        (
            "[ \"\" ]",
            &[
                "error: \"\" is not an environment variable name",
                "hint: write a name, as \"HOME\"",
            ],
        ),
        (
            "[ \"LC ALL\" ]",
            &[
                "error: \"LC ALL\" is not an environment variable name",
                "hint: write \"LC_ALL\"",
            ],
        ),
        (
            "[ HOME ]",
            &[
                "error: unknown name \"HOME\"",
                "hint: a string is quoted: \"HOME\"",
            ],
        ),
    ] {
        let dir = dir_with_config(&jail(env));
        let (stdout, stderr, code) = validate(dir.path());
        assert_eq!(code, Some(1), "{env}: {stdout}{stderr}");
        for line in lines {
            assert!(stderr.contains(line), "{env}: {line}:\n{stderr}");
        }
        assert_eq!(stderr.matches("error: ").count(), 1, "{env}: {stderr}");
    }
    let dir = dir_with_config(&jail(
        "[ \"HOME\", \"PATH\", \"CLAUDE_CODE_OAUTH_TOKEN\", \"LC_ALL\", \"_private\" ]",
    ));
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    assert!(stdout.contains(": valid"), "{stdout}");
}

#[test]
fn continue_outside_a_for_is_a_load_error_and_inside_one_validates() {
    // reference §4.7: `continue` goes on with the innermost `for`'s next iteration, so outside
    // one it is one error with its hint, and moved into the loop the same tree validates.
    let config = |body: &str| main(&service("notes", "manual", "", body));
    let dir = dir_with_config(&config(
        "    for word in [ \"夜間\", \"\", \"✓\" ] {\n      $ echo #{word}\n    }\n    continue\n",
    ));
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    for line in [
        "error: continue outside a for",
        "hint: remove it: continue goes on with the innermost for's next iteration",
    ] {
        assert!(stderr.contains(line), "{line}:\n{stderr}");
    }
    assert_eq!(stderr.matches("error: ").count(), 1, "{stderr}");

    let dir = dir_with_config(&config(
        "    for word in [ \"夜間\", \"\", \"✓\" ] {\n      if word == \"\" {\n        continue\n      }\n      $ echo #{word}\n    }\n",
    ));
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    assert!(stdout.contains(": valid"), "{stdout}");
}

#[test]
fn an_int_in_a_dollar_line_is_a_load_error_naming_int_to_str_and_validates_once_written_so() {
    // reference §1.8: `#{…}` takes only a `str`, so an int is written through `int.to_str`,
    // which the error's hint names with the value as it is written.
    let config = |line: &str| {
        main(&service(
            "notes",
            "manual",
            "",
            &format!("    n := 3\n    {line}\n"),
        ))
    };
    let dir = dir_with_config(&config("$ echo #{n} 日本"));
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    for line in [
        "error: cannot interpolate an int",
        "hint: write #{int.to_str(n)}",
    ] {
        assert!(stderr.contains(line), "{line}:\n{stderr}");
    }
    assert_eq!(stderr.matches("error: ").count(), 1, "{stderr}");

    let dir = dir_with_config(&config("$ echo #{int.to_str(n)} 日本"));
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    assert!(stdout.contains(": valid"), "{stdout}");
}

#[test]
fn a_service_kind_from_core_is_one_error_naming_its_service_import() {
    // reference §12.5: the service kinds are the `svc` collection, so `import
    // "core:daily"` is one error at the import whose hint is the `svc` import, and the
    // file's `service(daily)` still resolves through it, with no missing-import error.
    // Rewritten as the hint says, the same tree validates.
    let nightly = service(
        "nightly",
        "daily",
        "  at \"02:00\"\n",
        "    $ echo \"夜間ビルド — nightly ✓\"\n",
    );
    let config = |import: &str| format!("import \"afkd\"\n{import}\n\n{nightly}");

    let dir = dir_with_config(&config("import \"core:daily\""));
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    assert_eq!(
        stderr.matches("error: unknown collection \"core\"").count(),
        1,
        "{stderr}"
    );
    assert!(
        stderr.contains("hint: write import \"svc:daily\""),
        "{stderr}"
    );
    assert_eq!(stderr.matches("error: ").count(), 1, "{stderr}");
    assert!(!stderr.contains("not imported"), "{stderr}");

    let dir = dir_with_config(&config("import \"svc:daily\""));
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    assert!(stdout.contains(": valid"), "{stdout}");
}

#[test]
fn days_is_unknown_and_day_validates() {
    // reference §11.3, §11.4: `daily` and `hourly` name the days they run on `day`, as
    // `monthly` does, so a `days` list is an unknown setting whose hint names `day`.
    let config = |key: &str| {
        let digest = service(
            "digest",
            "daily",
            &format!("  at       \"09:00\", \"17:30\"\n  {key:<8} Mon, Tue\n"),
            "    $ echo \"朝のまとめ — digest ✓\"\n",
        );
        let sweep = service(
            "sweep",
            "hourly",
            &format!(
                "  at       \":15\"\n  between  \"08:00\", \"20:00\"\n  {key:<8} Sat, Sun\n  \
                 timezone \"Asia/Tokyo\"\n"
            ),
            "    $ echo \"週末の掃除 — sweep ✓\"\n",
        );
        main(&format!("{digest}\n{sweep}"))
    };

    let dir = dir_with_config(&config("days"));
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    for line in [
        "error: unknown setting \"days\" for service(daily)",
        "error: unknown setting \"days\" for service(hourly)",
    ] {
        assert!(stderr.contains(line), "{line}:\n{stderr}");
    }
    assert_eq!(
        stderr.matches("hint: did you mean \"day\"?").count(),
        2,
        "{stderr}"
    );
    assert_eq!(stderr.matches("error: ").count(), 2, "{stderr}");

    let dir = dir_with_config(&config("day"));
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    assert!(!stderr.contains("error: "), "{stderr}");
    assert!(stdout.contains(": valid"), "{stdout}");
}

#[test]
fn icon_is_an_unknown_setting_like_any_other() {
    // reference §10.2: a service takes no `icon`, so it is refused the way a word afkd never
    // knew is, here `logo`, of the same width and with no did-you-mean: the same message,
    // hint and rendering, with nothing that tells the two words apart.
    let run = |key: &str| {
        let dir = dir_with_config(&main(&service(
            "launch",
            "manual",
            &format!("  {key} \"🚀\"\n"),
            "    $ echo \"打ち上げ — launch ✓\"\n",
        )));
        let (stdout, stderr, code) = validate(dir.path());
        let path = dir.path().display().to_string();
        (stdout, stderr.replace(&path, "<dir>"), code)
    };

    let (stdout, icon, code) = run("icon");
    assert_eq!(code, Some(1), "{stdout}{icon}");
    assert_eq!(icon.matches("error: ").count(), 1, "{icon}");
    assert!(
        icon.contains("error: unknown setting \"icon\" for service(manual)"),
        "{icon}"
    );

    let (stdout, logo, code) = run("logo");
    assert_eq!(code, Some(1), "{stdout}{logo}");
    assert_eq!(
        icon.replace("\"icon\"", "\"logo\"")
            .replace("icon ", "logo "),
        logo,
        "icon is refused as logo is"
    );
}

#[test]
fn an_empty_webhook_secret_is_one_error_in_text_and_json() {
    // Reference §11.7: an empty `secret` is the checker's error at its span, so `afkd validate`
    // stops there and never builds the trigger, whose own fault would say it again; and the
    // short-secret warning does not join it.
    const MESSAGE: &str = "Invalid webhook setting `secret`: setting `secret` must not be \
                           empty (an empty secret is an open door any request runs)";
    let dir = dir_with_config(&main(&service(
        "deploy",
        "webhook",
        "  secret \"\"\n",
        "    $ echo \"デプロイ — deploy ✓\"\n",
    )));

    let (stdout, stderr, code) = validate(dir.path());
    let both = format!("{stdout}{stderr}");
    assert_eq!(code, Some(1), "{both}");
    assert_eq!(both.matches("must not be empty").count(), 1, "{both}");
    assert!(
        stderr.contains(&format!("daemon.afk:4:10: error: {MESSAGE}")),
        "{both}"
    );
    assert!(!both.contains("shorter than 32"), "{both}");

    let (stdout, stderr, code) = validate_json(dir.path());
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    let records = json_records(&stderr);
    let [record] = &records[..] else {
        panic!("one record: {stderr}");
    };
    assert_eq!(record["severity"], "error", "{record}");
    assert_eq!(
        (&record["line"], &record["col"]),
        (&4.into(), &10.into()),
        "{record}"
    );
    assert_eq!(record["message"], MESSAGE, "{record}");
}

#[test]
fn a_triggers_format_errors_name_the_kind_the_key_and_the_line() {
    // Reference §11.1: the checker judges a time, a minute, a window and an address in the
    // words of the trigger's reader, and names the file, the line, the kind and the key. Each
    // service holds one bad value, its last setting, so each error is reported once at its own
    // line: the checker's, and not the trigger factory's again. The same services with the bad
    // values put right validate clean, so a validator that refused every trigger could not
    // pass.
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
    // ADR-0050 §4 (as amended) / ADR-0068: the per-run file-log tee AND the JSONL trace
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
fn an_agent_called_without_ask_is_refused_with_the_call_written_with_it() {
    // reference §7.3: an agent is asked, `ask critic(prompt)`, and a call to one that stands
    // bare is the one error, whose hint writes the call with `ask`, the prompt and the
    // settings for the one call as written, wide glyphs included.
    let dir = dir_with_config(&main(&format!(
        "critic :: agent(claude) {{ model \"sonnet\" }}\n\n{}",
        service(
            "review",
            "manual",
            "",
            "    _ = critic(\"review — 査読\", model=\"opus\")\n"
        )
    )));
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    assert!(
        stderr.contains("error: critic is an agent, call it with ask"),
        "{stderr}"
    );
    assert!(
        stderr.contains("hint: ask critic(\"review — 査読\", model=\"opus\")"),
        "{stderr}"
    );
    assert_eq!(stderr.matches("error: ").count(), 1, "{stderr}");
}

#[test]
fn a_positional_setting_is_hinted_by_the_setting_of_its_type() {
    // reference §3.7, §7.1, §7.3: a positional argument past an agent call's prompt, or any
    // positional one to `claude.agent`, is the error of the first setting that takes its
    // type, so a string names `model` and a duration `timeout`. A list no setting takes
    // counts the positional parameters, and its hint lists the settings and writes no fix.
    let reviewer = "reviewer :: agent(claude) { model \"sonnet\" }\n";
    let review = service(
        "review",
        "manual",
        "",
        "    _fast := claude.agent(\"opus\")\n    \
         _ = ask reviewer(\"review the diff — 差分 ✓\", \"opus\")\n    \
         _ = ask reviewer(\"review the diff — 差分 ✓\", 5m)\n    \
         _ = ask reviewer(\"review the diff — 差分 ✓\", [ 1 ])\n",
    );
    let dir = dir_with_config(&main(&format!("{reviewer}\n{review}")));
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    for (line, times) in [
        ("error: model is named-only", 2),
        ("hint: pass it by name: model=\"opus\"", 2),
        ("error: timeout is named-only", 1),
        ("hint: pass it by name: timeout=5m", 1),
        ("error: reviewer takes 1 positional argument", 1),
        (
            "hint: its named-only parameters are timeout, model, effort and tools, and none takes a \
             list[int]",
            1,
        ),
    ] {
        assert_eq!(stderr.matches(line).count(), times, "{line}:\n{stderr}");
    }
    assert_eq!(stderr.matches("error: ").count(), 4, "{stderr}");
    assert!(
        !stderr.contains("timeout=\"opus\"") && !stderr.contains("timeout=["),
        "no hint writes a wrong-typed fix:\n{stderr}"
    );
}

#[test]
fn a_positional_empty_collection_is_hinted_by_the_setting_of_its_kind() {
    // reference §3.7, §7.1, §7.3: an empty `[ ]` or `{ }` past the positional parameters is the
    // error of the first setting that takes a list or a map, typed against it, so
    // `claude.agent([ ])` names `skills` and adds no error for the literal's type. When no
    // setting takes one, the error counts the positional parameters, and its hint lists the
    // settings and writes no fix.
    let decls = "reviewer :: agent(claude) { model \"sonnet\" }\n\
                 ping :: proc(~at := 0) { }\n";
    let review = service(
        "review",
        "manual",
        "",
        "    _listed := claude.agent([ ])\n    \
         ping([ ])\n    \
         ping({ })\n    \
         _ = ask reviewer(\"review the diff — 差分 ✓\", [ ])\n",
    );
    let dir = dir_with_config(&main(&format!("{decls}\n{review}")));
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    for (line, times) in [
        ("error: skills is named-only", 1),
        ("hint: pass it by name: skills=[ ]", 1),
        ("error: ping takes 0 positional arguments", 2),
        (
            "hint: its named-only parameter is at, which does not take a list",
            1,
        ),
        (
            "hint: its named-only parameter is at, which does not take a map",
            1,
        ),
        ("error: reviewer takes 1 positional argument", 1),
        (
            "hint: its named-only parameters are timeout, model, effort and tools, and none takes a \
             list",
            1,
        ),
    ] {
        assert_eq!(stderr.matches(line).count(), times, "{line}:\n{stderr}");
    }
    assert_eq!(stderr.matches("error: ").count(), 4, "{stderr}");
    assert!(
        !stderr.contains("cannot infer"),
        "the literal is typed against the parameters:\n{stderr}"
    );
    assert!(
        !stderr.contains("timeout=[") && !stderr.contains("at=[") && !stderr.contains("at={"),
        "no hint writes a wrong-typed fix:\n{stderr}"
    );
}

#[test]
fn a_constant_runs_a_proc_on_the_loading_host() {
    // reference §5.2: a proc a constant calls runs at load, on the machine that loads the
    // config, so `os.hostname()` in it is the validating host's own name, which a `fail`
    // at load carries into its one error. A proc that reaches `sh`, through another, does
    // not run: its one error names `sh`, its file and line, and the procs in between.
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

    let dir = dir_with_config(
        "probe :: proc() -> str {\n  r := ok(sh(\"uname -n\")) ?? fail(\"no host\")\n  r.stdout\n}\n\n\
         host_name :: proc() -> str {\n  probe()\n}\n\nHOST :: host_name()\n",
    );
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    assert!(
        stderr.contains(
            "error: host_name() cannot run at load: it reaches sh at daemon.afk:2, through \
             host_name -> probe"
        ),
        "{stderr}"
    );
    assert!(
        stderr.contains(
            "hint: a proc called at load computes from its arguments, constants and the std \
             functions that run at load; run sh in a slot"
        ),
        "{stderr}"
    );
    assert_eq!(stderr.matches("error: ").count(), 1, "{stderr}");

    let dir = dir_with_config(
        "cache_dir :: proc() -> str {\n  \"#{base_dir()}/.cache\"\n}\n\n\
         base_dir :: proc() -> str {\n  CACHE_ROOT\n}\n\n\
         CACHE      :: cache_dir()\nCACHE_ROOT :: \"#{CACHE}/..\"\n",
    );
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    assert!(
        stderr.contains(
            "daemon.afk:9:1: error: constant cycle: CACHE -> cache_dir -> base_dir -> \
             CACHE_ROOT -> CACHE"
        ),
        "{stderr}"
    );
    assert_eq!(stderr.matches("error: ").count(), 1, "{stderr}");
}

#[test]
fn a_setting_runs_a_proc_on_the_loading_host() {
    // reference §5.3: a setting calls a proc as a constant does, at load on the machine that
    // loads the config. Its `fail` carries `os.hostname()`, the validating host's own name,
    // into one error, and `doctor`, whose front half is `validate`'s, reports it byte for
    // byte. A config that loads is judged on what the proc gave: its work_dir, named after
    // this host, is not under the jail's binds: `validate` passes it with no warning, and
    // `afkd lint` finds it once, under `work-dir-unbound`, with the dir.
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
fn a_chain_of_8000_type_aliases_is_one_error_not_a_crash() {
    let lines: Vec<String> = (0..8000)
        .map(|i| format!("A{i} :: list[A{}]", i + 1))
        .chain(["A8000 :: int".to_owned()])
        .collect();
    let dir = dir_with_config(&(lines.join("\n\n") + "\n"));
    let started = Instant::now();
    let (stdout, stderr, code) = validate(dir.path());
    let took = started.elapsed();
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    assert!(!stderr.contains("overflowed"), "{stderr}");
    assert!(
        stderr.contains(":15489:10: error: list[A7745] is a type made of more than 256 types"),
        "{stderr}"
    );
    assert_eq!(stderr.matches("error: ").count(), 1, "{stderr}");
    assert!(
        took < Duration::from_secs(30),
        "validate took {took:?} on the chain"
    );
}

#[test]
fn a_setting_and_code_write_a_member_bare_and_no_dotted_form_is_left() {
    // A setting takes a word bare, `Always`, and an enum field of a struct takes a member in
    // full, bare or a constant of it (reference §2.4, §5.3); code writes `effort=High` the same
    // way, a word that is no member of the enum is an unknown name hinted with the nearest
    // member, and the dotted form is no expression at all.
    let lane = "heavy :: queue { capacity 2 }\n";
    let ship = service(
        "ship",
        "manual",
        "  queue     heavy\n  keep_runs Always",
        "    $ echo \"出荷 — ship ✓\"\n",
    );
    let docs = service(
        "docs",
        "fswatch",
        "  paths  \"docs — 日本\"\n  events [ Create ]",
        "    $ echo \"#{int.to_str(len(changes))}\"\n",
    );
    let stages = "Stage :: enum { Canary, Stable }\n\nTarget :: struct {\n  stage: Stage,\n  order: list[Stage],\n}\n\nLIVE :: Stage.Canary\n\nSTAGING :: Target {\n  stage Stage.Canary\n  order [ Canary, LIVE ]\n}\n";
    let dir = dir_with_config(&main(&format!("{lane}\n{ship}\n{docs}\n{stages}")));
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    assert!(!stderr.contains("error: "), "{stderr}");
    assert_eq!(
        stdout,
        format!("✓ {}: valid\n", daemon_afk(dir.path()).display()),
        "{stderr}"
    );

    let dotted = service(
        "ship",
        "manual",
        "  queue     heavy\n  keep_runs .Always",
        "    $ echo \"出荷 — ship ✓\"\n",
    );
    let dir = dir_with_config(&main(&format!("{lane}\n{dotted}")));
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    assert!(
        stderr.contains("error: expected an expression, found `.`"),
        "{stderr}"
    );

    let review = |effort: &str| {
        main(&service(
            "review",
            "manual",
            "",
            &format!(
                "    critic := claude.agent(model=\"sonnet\", effort={effort})\n    \
                 _ = ask critic(\"レビュー — review ✓\")\n"
            ),
        ))
    };
    let dir = dir_with_config(&review("High"));
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    assert!(!stderr.contains("error: "), "{stderr}");

    let dir = dir_with_config(&review("Hihg"));
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    for line in ["error: unknown name \"Hihg\"", "hint: did you mean High?"] {
        assert!(stderr.contains(line), "{line}:\n{stderr}");
    }
    assert_eq!(stderr.matches("error: ").count(), 1, "{stderr}");
}

#[test]
fn a_provider_settings_file_takes_each_word_bare_and_no_dot() {
    // A provider's settings file takes the bare word, and loads it (reference §2.4, §13.9): an
    // optional key of the plugin's enum or of an `enum` of words, an optional list of the enum,
    // lone, bare or in brackets, and a map's entries.
    const OPT: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../lang/tests/conformance/config_files/",
        "a_provider_config_file_takes_each_word_bare/plugins/@local/opt/afkd-plugin.toml"
    ));
    let config = main(&format!(
        "import \"@local/opt\"\n\n{}",
        service("site", "manual", "", "    _ = opt.rank(High)\n")
    ));
    for line in [
        "floor High",
        "mode Fast",
        "level High",
        "level High, Low",
        "level [ High ]",
        "weights { web: Urgent, \"docs — 日本\": Low }",
    ] {
        let dir = dir_with_config(&config);
        write_sibling(dir.path(), "plugins/@local/opt/afkd-plugin.toml", OPT);
        write_sibling(dir.path(), "plugins/@local/opt.afk", &format!("{line}\n"));
        let (stdout, stderr, code) = validate(dir.path());
        assert_eq!(code, Some(0), "{line}:\n{stdout}{stderr}");
        assert!(!stderr.contains("error: "), "{line}:\n{stderr}");
        assert!(stdout.contains(": valid"), "{line}:\n{stdout}");
    }
    for line in [
        "floor .High",
        "mode .Fast",
        "level .High, Low",
        "weights { web: .Urgent }",
    ] {
        let dir = dir_with_config(&config);
        write_sibling(dir.path(), "plugins/@local/opt/afkd-plugin.toml", OPT);
        write_sibling(dir.path(), "plugins/@local/opt.afk", &format!("{line}\n"));
        let (stdout, stderr, code) = validate(dir.path());
        assert_eq!(code, Some(1), "{line}:\n{stdout}{stderr}");
        assert!(
            stderr.contains("error: expected an expression, found `.`"),
            "{line}:\n{stderr}"
        );
    }
}

#[test]
fn a_provider_settings_file_takes_nil_for_an_optional_key() {
    // A provider's settings file takes `nil` for a key whose type is optional, and loads it
    // (reference §2.6, §13.9): an optional key of the plugin's enum, an `enum?` of words with a
    // default and an optional list of the enum, each alone and all three together. For a key
    // that is not optional, `nil` is one error with the hint that names the optional type.
    const OPT: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../lang/tests/conformance/config_files/",
        "a_provider_config_file_takes_nil_for_an_optional_key/plugins/@local/opt/afkd-plugin.toml"
    ));
    let config = main(&format!(
        "import \"@local/opt\"\n\n{}",
        service("site", "manual", "", "    _ = opt.rank(High)\n")
    ));
    let validate_file = |file: &str| {
        let dir = dir_with_config(&config);
        write_sibling(dir.path(), "plugins/@local/opt/afkd-plugin.toml", OPT);
        write_sibling(dir.path(), "plugins/@local/opt.afk", file);
        validate(dir.path())
    };
    for file in [
        "floor nil\n",
        "mode nil\n",
        "level nil\n",
        "floor nil\nmode  nil\nlevel nil\n",
    ] {
        let (stdout, stderr, code) = validate_file(file);
        assert_eq!(code, Some(0), "{file}:\n{stdout}{stderr}");
        assert!(!stderr.contains("error: "), "{file}:\n{stderr}");
        assert!(stdout.contains(": valid"), "{file}:\n{stdout}");
    }
    for (file, error, hint) in [
        (
            "retries nil\n",
            "error: expected int, found nil",
            "hint: only an int? holds nil; an int never does",
        ),
        (
            "ceiling nil\n",
            "error: expected opt.Priority, found nil",
            "hint: only an opt.Priority? holds nil; an opt.Priority never does",
        ),
    ] {
        let (stdout, stderr, code) = validate_file(file);
        assert_eq!(code, Some(1), "{file}:\n{stdout}{stderr}");
        for line in [error, hint] {
            assert!(stderr.contains(line), "{file}: {line}:\n{stderr}");
        }
        assert_eq!(stderr.matches("error: ").count(), 1, "{file}:\n{stderr}");
    }
}

#[test]
fn a_plugin_kinds_setting_takes_each_word_bare() {
    // A plugin trigger kind's setting takes each of its words bare, and builds it (reference
    // §2.4, §11.9): in an optional key of the plugin's enum or of an `enum` of words, in an
    // optional list of the enum (lone, as a comma list or in brackets) and in a map's
    // entries.
    const PROBE: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../lang/tests/conformance/services/",
        "a_plugin_kinds_setting_takes_its_words_bare/plugins/@local/probe/afkd-plugin.toml"
    ));
    for line in [
        "floor High",
        "mode Fast",
        "level High",
        "level High, Low",
        "level [ High ]",
        "weights { web: Urgent, \"docs — 日本\": Low }",
    ] {
        let config = main(&format!(
            "import \"@local/probe\"\n\n{}",
            service("one", "probe", &format!("  {line}"), "")
        ));
        let dir = dir_with_config(&config);
        write_sibling(dir.path(), "plugins/@local/probe/afkd-plugin.toml", PROBE);
        let (stdout, stderr, code) = validate(dir.path());
        assert_eq!(code, Some(0), "{line}:\n{stdout}{stderr}");
        assert!(!stderr.contains("error: "), "{line}:\n{stderr}");
        assert!(stdout.contains(": valid"), "{line}:\n{stdout}");
    }
}

#[test]
fn a_hook_afkd_runs_at_no_moment_cites_the_reference() {
    // A plugin trigger kind may declare a hook afkd never runs, and a config that fills it is
    // one load error whose citation is the language reference's section on trigger kinds
    // (reference §11.9), not the design record.
    const KANBAN: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../lang/tests/conformance_plugins/@test/kanban/afkd-plugin.toml"
    ));
    let config = main(
        "import \"afkd\"\n\nimport \"@test/kanban\"\n\n\
         review :: service(kanban.pr) {\n  repo \"acme/web — 日本\"\n  \
         on_run proc(run: afkd.Run, pr: kanban.Pull_Request) {\n    $ true\n  }\n  \
         on_merged proc(run: afkd.Run, pr: kanban.Pull_Request, outcome: afkd.Outcome) {\n    \
         $ true\n  }\n}\n",
    );
    let dir = dir_with_config(&config);
    // An installed manifest names its source, which the conformance harness's does not.
    let manifest = format!("source = \"https://example.com/afkd-test-kanban\"\n{KANBAN}");
    write_sibling(
        dir.path(),
        "plugins/@test/kanban/afkd-plugin.toml",
        &manifest,
    );
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    assert_eq!(stderr.matches("error: ").count(), 1, "{stderr}");
    assert!(
        stderr.contains(
            "trigger hook `on_merged` has no moment the daemon runs; the daemon runs on_claim, on_done, \
             on_park and on_fail (reference §11.9)"
        ),
        "{stderr}"
    );
    assert!(!stderr.contains("lang-v2"), "{stderr}");
}

#[test]
fn a_fail_fallback_fails_the_load_only_when_its_variable_is_unset() {
    // A `fail(…)` on the right of `??` fails the load at the `fail` when its variable is
    // unset, with its reason, and gives the variable's value when it is set (reference §5.2,
    // §13.9). It does so in a constant, which the resolver reports, in a plugin's settings
    // file, which the check reports, and in a setting, which the IR build reports, so each
    // layer is driven through the real binary, one variable left out at a time.
    const WEB_UI: &str = "name = \"@examples/web_ui\"\nversion = \"0.1.0\"\nproto = 2\n\
                          shape = \"companion\"\nsource = \"https://example.com/afkd-web-ui\"\n\
                          exec = \"web_ui\"\n\n[[config.setting]]\nname = \"token\"\n\
                          type = \"str\"\nrequired = true\n";
    let config = main(&format!(
        "TOKEN :: env.get(\"AFKD_E2E_TOKEN\") ?? fail(\"AFKD_E2E_TOKEN is unset — 日本 ✓\")\n\n{}",
        service(
            "deploy",
            "webhook",
            "  secret env.get(\"AFKD_E2E_HOOK_SECRET\") ?? fail(\"AFKD_E2E_HOOK_SECRET is unset\")",
            "    $ echo \"#{TOKEN}\"\n"
        )
    ));
    let dir = dir_with_config(&config);
    write_sibling(
        dir.path(),
        "plugins/@examples/web_ui/afkd-plugin.toml",
        WEB_UI,
    );
    write_sibling(
        dir.path(),
        "plugins/@examples/web_ui.afk",
        "token env.get(\"AFKD_E2E_WEB_UI_TOKEN\") ?? fail(\"AFKD_E2E_WEB_UI_TOKEN is unset\")\n",
    );
    let set = [
        ("AFKD_E2E_TOKEN", "トークン ✓ 0123"),
        (
            "AFKD_E2E_HOOK_SECRET",
            "0123456789abcdef-秘密 ✓-0123456789abcdef",
        ),
        ("AFKD_E2E_WEB_UI_TOKEN", "d6f1c0de-web-ui — 監視"),
    ];
    let validate_with = |vars: &[(&str, &str)]| {
        let out = run_subcommand_with_env(dir.path(), "validate", vars);
        (
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
            out.status.code(),
        )
    };
    let (stdout, stderr, code) = validate_with(&set);
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    assert!(!stderr.contains("error: "), "{stderr}");
    assert!(stdout.contains(": valid"), "{stdout}");

    let hint = "hint: the fail(…) after ?? runs when the left side is nil at load; \
                set what the left side reads, or give ?? a value to fall back on";
    for (unset, failed) in [
        (
            "AFKD_E2E_TOKEN",
            "daemon.afk:3:39: error: failed at load: AFKD_E2E_TOKEN is unset — 日本 ✓",
        ),
        (
            "AFKD_E2E_HOOK_SECRET",
            "daemon.afk:6:45: error: failed at load: AFKD_E2E_HOOK_SECRET is unset",
        ),
        (
            "AFKD_E2E_WEB_UI_TOKEN",
            "plugins/@examples/web_ui.afk:1:43: error: failed at load: \
             AFKD_E2E_WEB_UI_TOKEN is unset",
        ),
    ] {
        let vars: Vec<(&str, &str)> = set
            .iter()
            .copied()
            .filter(|(name, _)| *name != unset)
            .collect();
        let (stdout, stderr, code) = validate_with(&vars);
        assert_eq!(code, Some(1), "{unset}:\n{stdout}{stderr}");
        assert_eq!(stderr.matches(failed).count(), 1, "{failed}:\n{stderr}");
        assert_eq!(stderr.matches(hint).count(), 1, "{unset}:\n{stderr}");
        assert_eq!(stderr.matches("error: ").count(), 1, "{unset}:\n{stderr}");
    }
}

#[test]
fn a_settings_range_check_reads_a_results_ok_value() {
    // A setting whose value is `ok(result) ?? fallback` is checked as the value it loads to,
    // as a run's `ok(…) ??` gives it (reference §3.5, §9.1): an unset variable's `"99"` parses
    // to an `Ok(99)`, out of a lane's range, and is one error at the value; a variable in
    // range, and one that is no number, whose `Err` takes the fallback, are valid.
    let config = "import \"std:env\"; import \"std:int\"\n\n\
                  // 夜間 — the hand lanes, off the environment\n\
                  wide :: queue { capacity \
                  ok(int.from_str(env.get(\"AFKD_E2E_HAND_LANES\") ?? \"99\")) ?? 1 }\n";
    let dir = dir_with_config(config);
    let validate_with = |vars: &[(&str, &str)]| {
        let out = run_subcommand_with_env(dir.path(), "validate", vars);
        (
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
            out.status.code(),
        )
    };

    let (stdout, stderr, code) = validate_with(&[]);
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    let errors: Vec<&str> = stderr.lines().filter(|l| l.contains("error: ")).collect();
    assert_eq!(
        errors,
        ["daemon.afk:4:26: error: capacity must be 0 to 32, not 99"],
        "{stderr}"
    );

    for set in ["7", "två — 日本 ✓"] {
        let (stdout, stderr, code) = validate_with(&[("AFKD_E2E_HAND_LANES", set)]);
        assert_eq!(code, Some(0), "{set}:\n{stdout}{stderr}");
        assert!(!stderr.contains("error: "), "{set}:\n{stderr}");
        assert!(stdout.contains(": valid"), "{set}:\n{stdout}");
    }
}

#[test]
fn a_result_on_the_left_of_a_fallback_is_refused_and_ok_drops_it() {
    // `??` takes a `T?` alone (reference §3.5): a result there is one error at the left side,
    // with the hint to read the error with `match` or to drop it with `ok(…)`, and the same
    // config written with `ok(…)` is valid.
    let config = |left: &str| {
        format!(
            "import \"afkd\"; import \"svc:manual\"; import \"std:fs\"; import \"std:int\"\n\n\
             site :: service(manual) {{\n  on_run proc(run: afkd.Run) {{\n    \
             x := {left} ?? [ ]\n    $ echo \"記録 #{{int.to_str(len(x))}}\"\n  }}\n}}\n"
        )
    };
    let dir = dir_with_config(&config("fs.glob(\"*\")"));
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    let error = "daemon.afk:5:10: error: ?? takes a T?, found result[list[str], fs.Error]";
    assert_eq!(stderr.matches(error).count(), 1, "{stderr}");
    let hint =
        "hint: read the error with match: match fs.glob(\"*\") { Ok(v) => …; Err(e) => … }, \
                or drop it where it shows: ok(fs.glob(\"*\")) ?? …";
    assert_eq!(stderr.matches(hint).count(), 1, "{stderr}");
    assert_eq!(stderr.matches("error: ").count(), 1, "{stderr}");

    let dir = dir_with_config(&config("ok(fs.glob(\"*\"))"));
    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    assert!(!stderr.contains("error: "), "{stderr}");
    assert!(stdout.contains(": valid"), "{stdout}");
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

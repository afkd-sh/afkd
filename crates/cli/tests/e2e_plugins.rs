//! End-to-end `afkd plugins` and plugin-kind resolution against the **real binary**
//! (ADR-0082): a hand-placed `<config dir>/plugins/<name>/` with a valid manifest, and
//! the four surfaces that have to agree about it — `validate`, `doctor`, a run, and the
//! listing verb itself.
//!
//! Every case is a straight spawn-and-capture under a controlled `$HOME`, like
//! `e2e_validate.rs`, and **no** case starts a supervisor — which is the point of this
//! slice: the manifest is read, never run, so `validate` and `doctor` answer without ever
//! spawning a stranger's binary.
//!
//! Each positive assertion carries its own **negative control** in the same test: the
//! identical config with the plugin directory absent still fails, so a pass can never be
//! vacuous (afkd's own house rule for a negative assertion).

mod common;

use std::path::Path;

use common::*;

/// A realistic provider manifest: a forge-shaped trigger with a required credential, a
/// repeatable filter, a duration-typed poll interval and a host tool, plus a worker kind.
/// `exec` names `<plugin dir>/afkd-linear`, which the sentinel test makes executable.
fn manifest() -> String {
    r#"
name = "linear"
version = "0.3.1"
proto = 1
shape = "provider"
source = "https://github.com/example/afkd-linear"
exec = "afkd-linear"

[[trigger]]
kind = "linear"
settings = ["api_key", "team", "poll_interval", "label"]
required = ["api_key", "team"]
repeatable = ["label"]
durations = ["poll_interval"]
[[trigger.requires]]
executable = "linear-cli"
probe_args = ["--version"]

[[worker]]
kind = "linear-bot"
settings = ["model"]
"#
    .to_string()
}

/// The installed-plugin root under a temp `$HOME` — `<config dir>/plugins` (ADR-0082 §9).
fn plugins_root(home: &Path) -> std::path::PathBuf {
    config_dir(home).join("plugins")
}

/// The manifest path of the plugin named `name` under a temp `$HOME`.
fn manifest_path(home: &Path, name: &str) -> std::path::PathBuf {
    plugins_root(home).join(name).join("afkd-plugin.toml")
}

/// Hand-place `<config dir>/plugins/<name>/afkd-plugin.toml` holding `body` — exactly
/// what an operator does before the install verbs exist.
fn install(home: &Path, name: &str, body: &str) {
    let dir = plugins_root(home).join(name);
    std::fs::create_dir_all(&dir).expect("mk the plugin dir");
    std::fs::write(dir.join("afkd-plugin.toml"), body).expect("write the manifest");
}

/// A config naming the plugin trigger kind, with `body` as its settings block.
fn trigger_config(body: &str) -> String {
    format!(
        "agent coder {{ worker claude {{ }} }}\n\
         service cards {{\n\
         \x20 trigger linear {{\n\
         {body}\n\
         \x20 }}\n\
         \x20 run {{ run_agent coder {{ prompt \"hi\" }} }}\n\
         }}\n"
    )
}

/// `(stdout, stderr, code)` of one subcommand run under `dir`.
fn run(dir: &Path, args: &[&str]) -> (String, String, Option<i32>) {
    let out = run_subcommand_args(dir, args);
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code(),
    )
}

#[test]
fn a_config_naming_a_plugin_trigger_kind_validates() {
    // The identical config
    // with the plugin removed still fails "Unknown trigger kind", so the pass is earned.
    let dir = dir_with_config(&trigger_config(
        "    api_key \"lin_api_abc123\"\n    team \"media\"\n    poll_interval 2m\n    label \"bug\"\n    label \"ops\"",
    ));

    let (out, err, code) = run(dir.path(), &["validate"]);
    assert_eq!(code, Some(1), "without the plugin: {out}{err}");
    assert!(
        format!("{out}{err}").contains("Unknown trigger kind"),
        "{out}{err}"
    );

    install(dir.path(), "linear", &manifest());
    let (out, err, code) = run(dir.path(), &["validate"]);
    assert_eq!(code, Some(0), "with the plugin installed: {out}{err}");
    assert!(out.contains("valid"), "{out}{err}");
}

#[test]
fn a_config_naming_a_plugin_worker_kind_validates() {
    let config = "agent bot { worker linear-bot { model \"fast\" } }\n\
                  service cards {\n\
                  \x20 trigger interval { }\n\
                  \x20 run { run_agent bot { prompt \"hi\" } }\n\
                  }\n";
    let dir = dir_with_config(config);

    let (out, err, code) = run(dir.path(), &["validate"]);
    assert_eq!(code, Some(1), "without the plugin: {out}{err}");
    assert!(
        format!("{out}{err}").contains("Unknown worker kind"),
        "{out}{err}"
    );

    install(dir.path(), "linear", &manifest());
    let (out, err, code) = run(dir.path(), &["validate"]);
    assert_eq!(code, Some(0), "with the plugin installed: {out}{err}");
}

#[test]
fn an_unknown_setting_in_a_plugin_block_is_reported_by_validate() {
    let dir = dir_with_config(&trigger_config(
        "    api_key \"k\"\n    team \"media\"\n    poll_intervl 2m",
    ));
    install(dir.path(), "linear", &manifest());

    let (out, err, code) = run(dir.path(), &["validate"]);
    let card = format!("{out}{err}");
    assert_eq!(code, Some(1), "{card}");
    assert!(
        card.contains("unknown setting `poll_intervl`"),
        "the key is named: {card}"
    );
    assert!(
        card.contains("did you mean `poll_interval`"),
        "the manifest's vocabulary feeds the hint: {card}"
    );
    assert!(
        card.contains("afkd.conf:6"),
        "located at the offending line: {card}"
    );

    // And a missing required key points at the block's own line, never a `:0`.
    let dir = dir_with_config(&trigger_config("    api_key \"k\""));
    install(dir.path(), "linear", &manifest());
    let (out, err, code) = run(dir.path(), &["validate"]);
    let card = format!("{out}{err}");
    assert_eq!(code, Some(1), "{card}");
    assert!(card.contains("afkd.conf:3"), "the block line: {card}");
    assert!(card.contains("team"), "the missing key is named: {card}");
}

#[test]
fn a_malformed_manifest_is_the_same_named_fault_in_validate_doctor_and_a_run() {
    // One broken manifest, three invocations, the same
    // sentence — so an operator cannot fix it on one surface and be surprised by another.
    let dir = dir_with_config(&trigger_config("    api_key \"k\"\n    team \"media\""));
    install(
        dir.path(),
        "linear",
        &manifest().replace("proto = 1", "proto = 2"),
    );
    let path = manifest_path(dir.path(), "linear");

    for args in [
        &["validate"][..],
        &["doctor"][..],
        // The run path's own up-front gate, which renders the identical card and never
        // starts the supervisor.
        &[][..],
    ] {
        let (out, err, code) = run(dir.path(), args);
        let card = format!("{out}{err}");
        assert_eq!(code, Some(1), "afkd {args:?}: {card}");
        assert!(
            card.contains("declares plugin protocol 2; this afkd speaks 1"),
            "afkd {args:?} does not name the skew: {card}"
        );
        assert!(
            card.contains(&path.display().to_string()),
            "afkd {args:?} does not locate the fault at the manifest: {card}"
        );
    }
}

#[test]
fn a_manifest_naming_a_builtin_kind_names_the_collision() {
    // A config that means `trigger interval` must never silently get someone else's,
    // and the refusal says which kind collided so the author can rename it.
    let dir = dir_with_config("service tick {\n  trigger interval { }\n  run { }\n}\n");
    install(
        dir.path(),
        "linear",
        &manifest().replace("kind = \"linear\"", "kind = \"interval\""),
    );

    let (out, err, code) = run(dir.path(), &["validate"]);
    let card = format!("{out}{err}");
    assert_eq!(code, Some(1), "{card}");
    assert!(
        card.contains("declares trigger kind `interval`, which is built in"),
        "{card}"
    );
}

#[test]
fn validate_and_doctor_never_spawn_the_plugin() {
    let dir = dir_with_config(&trigger_config("    api_key \"k\"\n    team \"media\""));
    install(dir.path(), "linear", &manifest());
    let exec = plugins_root(dir.path()).join("linear").join("afkd-linear");
    let sentinel = dir.path().join("spawned.marker");
    std::fs::write(&exec, format!("#!/bin/sh\ntouch {}\n", sentinel.display()))
        .expect("write the plugin executable");
    set_executable(&exec);

    // The positive control: the script works when run.
    let status = std::process::Command::new(&exec)
        .status()
        .expect("run the plugin executable directly");
    assert!(status.success(), "the probe script itself must run");
    assert!(
        sentinel.exists(),
        "the probe script must write its sentinel"
    );
    std::fs::remove_file(&sentinel).expect("clear the sentinel");

    for args in [&["validate"][..], &["doctor"][..]] {
        let (out, err, _code) = run(dir.path(), args);
        assert!(
            !sentinel.exists(),
            "afkd {args:?} spawned the plugin: {out}{err}"
        );
    }
}

#[test]
fn doctor_probes_the_manifests_declared_host_tool() {
    // The manifest's `requires` reaches the readiness pass as a row
    // of its own — the plumbing that did not exist before, since no built-in trigger
    // declares a requirement. The negative control is the same `doctor` without the
    // plugin, where no such row can appear.
    let dir = dir_with_config(&trigger_config("    api_key \"k\"\n    team \"media\""));

    let (out, err, _) = run(dir.path(), &["doctor"]);
    assert!(
        !format!("{out}{err}").contains("linear-cli"),
        "without the plugin there is no such probe: {out}{err}"
    );

    install(dir.path(), "linear", &manifest());
    let (out, err, _) = run(dir.path(), &["doctor"]);
    assert!(
        format!("{out}{err}").contains("linear-cli"),
        "the manifest's declared tool is probed: {out}{err}"
    );
}

#[test]
fn afkd_plugins_lists_what_is_installed() {
    // Name, version, shape, the kinds it provides, and where it came from — all on
    // the plugin's own line, with a header naming the count.
    let dir = dir_with_config("");
    install(dir.path(), "linear", &manifest());
    install(
        dir.path(),
        "web",
        "name = \"web\"\nversion = \"1.0.0\"\nproto = 1\nshape = \"front-end\"\n\
         source = \"/home/u/src/afkd-web\"\nexec = \"afkd-web\"\n",
    );

    let (out, err, code) = run(dir.path(), &["plugins"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(err.is_empty(), "no faults, so nothing on stderr: {err}");
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines[0], "afkd: 2 plugins installed");
    assert!(lines[1].starts_with("NAME"), "a header row: {lines:?}");

    let linear = lines
        .iter()
        .find(|l| l.starts_with("linear"))
        .unwrap_or_else(|| panic!("no `linear` row: {lines:?}"));
    for cell in [
        "0.3.1",
        "provider",
        "trigger linear, worker linear-bot",
        "https://github.com/example/afkd-linear",
    ] {
        assert!(linear.contains(cell), "the row drops {cell:?}: {linear:?}");
    }
    // A shape that provides no kinds says so rather than leaving a hole.
    let web = lines
        .iter()
        .find(|l| l.starts_with("web"))
        .unwrap_or_else(|| panic!("no `web` row: {lines:?}"));
    assert!(web.contains("front-end") && web.contains('—'), "{web:?}");
}

#[test]
fn afkd_plugins_exits_0_with_none_installed() {
    // With a config directory that has no `plugins` root at all, and
    // with an empty one. Neither is a fault; the tier is opt-in and nothing creates it.
    let dir = dir_with_config("");
    let (out, err, code) = run(dir.path(), &["plugins"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert_eq!(out, "afkd: no plugins installed\n");
    assert!(err.is_empty(), "{err}");

    std::fs::create_dir_all(plugins_root(dir.path())).expect("mk an empty plugins root");
    let (out, err, code) = run(dir.path(), &["plugins"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert_eq!(out, "afkd: no plugins installed\n");
    assert!(err.is_empty(), "{err}");
}

#[test]
fn afkd_plugins_reports_a_broken_manifest_and_exits_1() {
    // "Never a silent skip", at the verb: the good plugin still lists on stdout, the
    // broken one is named on stderr with its path and problem, and the exit is 1 — a
    // listing that hid the fault behind exit 0 would be exactly the silent skip.
    let dir = dir_with_config("");
    install(dir.path(), "linear", &manifest());
    install(dir.path(), "zed", "this is not toml at all {{{");

    let (out, err, code) = run(dir.path(), &["plugins"]);
    assert_eq!(code, Some(1), "{out}{err}");
    assert!(out.contains("afkd: 1 plugin installed"), "{out}");
    assert!(out.lines().any(|l| l.starts_with("linear")), "{out}");
    assert!(
        err.starts_with("afkd plugins: "),
        "the verb names itself: {err}"
    );
    assert!(
        err.contains(&manifest_path(dir.path(), "zed").display().to_string()),
        "the fault locates at the manifest: {err}"
    );
    assert!(err.lines().count() == 1, "one line per fault: {err}");
}

#[test]
fn afkd_plugins_ignores_a_directory_that_is_not_a_plugin() {
    // ADR-0082 §9: an editor backup or a stray checkout under the root is not a plugin
    // and not a fault — only a directory holding a manifest is either.
    let dir = dir_with_config("");
    install(dir.path(), "linear", &manifest());
    std::fs::create_dir_all(plugins_root(dir.path()).join("linear.bak")).expect("mk a backup dir");
    std::fs::write(plugins_root(dir.path()).join("NOTES.md"), "not a plugin")
        .expect("write a file");

    let (out, err, code) = run(dir.path(), &["plugins"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("afkd: 1 plugin installed"), "{out}");
    assert!(err.is_empty(), "{err}");
}

/// Set the owner-execute bit on `path` — the plugin `exec` fixture needs to be runnable
/// for the spawn-nothing test's positive control to mean anything.
fn set_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(path).expect("stat").permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(path, perms).expect("chmod");
}

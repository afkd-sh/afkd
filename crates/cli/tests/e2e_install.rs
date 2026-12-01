//! End-to-end `afkd install` / `update` / `uninstall` against the **real binary**
//! (ADR-0082 §10/§11): a controlled `$HOME`, a source on disk or on loopback, and the three
//! surfaces that have to agree afterwards — the listing, `validate`, and the placed tree.
//!
//! `e2e_plugins.rs` hand-places a plugin and asks whether discovery finds it; this suite
//! drives the verbs that do the placing. The two share their manifest fixture through
//! `common::manifest` deliberately: the install test asserts the *recorded* source against what
//! `afkd plugins` prints, so both suites must be talking about one plugin or the assertion
//! drifts into a tautology.
//!
//! Every leg is hermetic. The tarball leg is served by a one-shot `TcpListener` on
//! `127.0.0.1:0`, or by a [`ReleaseHost`] standing in for a forge's releases and the index
//! together, and every other source is a path on disk, so nothing reaches a network and this
//! suite is green on a blocked runner.
//!
//! Each positive assertion carries its **negative control** — the same invocation with the
//! thing under test removed still fails — which is the house rule for a claim about an
//! absence.
//!
//! The plugins are proto 2 and the configs v2 (reference §13): a config imports what it uses,
//! and the in-use refusals read what it uses — a service on a plugin's trigger kind, and a
//! file that imports a plugin, whatever its shape.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::common::*;

/// `(stdout, stderr, code)` of one subcommand run under `dir`, with `$HOME` pinned there.
fn run(dir: &Path, args: &[&str]) -> (String, String, Option<i32>) {
    run_env(dir, args, &[])
}

/// [`run`] with `env` set on top: the index override, or a `PATH` with no toolchain on it.
fn run_env(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> (String, String, Option<i32>) {
    let out = run_subcommand_args_with_env(dir, args, env);
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code(),
    )
}

/// A config that imports no plugin — the neutral background most of these tests want,
/// since the in-use refusal is a separate leg with its own config.
const NEUTRAL_CONFIG: &str =
    "import \"afkd\"; import \"svc:manual\"\n\nnoop :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    $ true\n  }\n}\n";

/// The shared `linear` manifest, re-badged for a second or third plugin.
///
/// Only the header's `name` and the `version` turn: a proto 2 kind is named under its
/// plugin's leaf (`notify.linear`), so two installed plugins declaring a kind of one name
/// never collide, and the main kind keeps its own `name = "linear"` line.
fn plugin_manifest(name: &str, version: &str) -> String {
    manifest()
        .replacen("name = \"linear\"", &format!("name = \"{name}\""), 1)
        .replace("version = \"0.3.1\"", &format!("version = \"{version}\""))
}

/// Plants a plugin **source** tree at `<root>/sources/<name>`: a manifest and the `+x`
/// executable it names. What an author's checkout looks like, and what `install` is pointed
/// at.
fn plant_source(root: &Path, name: &str, manifest_body: &str) -> PathBuf {
    let home = root.join("sources").join(name);
    std::fs::create_dir_all(&home).expect("mk source dir");
    std::fs::write(home.join("afkd-plugin.toml"), manifest_body).expect("write manifest");
    let exec = home.join("afkd-linear");
    write_executable(&exec, "#!/bin/sh\nexec cat\n");
    home
}

/// Re-writes a planted source's manifest — how a test makes an update have something to do.
fn edit_source(source: &Path, manifest_body: &str) {
    std::fs::write(source.join("afkd-plugin.toml"), manifest_body).expect("rewrite manifest");
}

/// The version `afkd plugins` reports for `name`, or `None` when it lists no such plugin.
///
/// Read out of the **listing** rather than off disk on purpose: install and update are both about
/// what the operator is told, and a test that read the manifest directly would pass over a
/// listing that had stopped reflecting it.
fn listed_version(dir: &Path, name: &str) -> Option<String> {
    let (out, _, _) = run(dir, &["plugins"]);
    out.lines()
        .find(|line| line.split_whitespace().next() == Some(name))
        .and_then(|line| line.split_whitespace().nth(1).map(str::to_owned))
}

/// The `SOURCE` cell `afkd plugins` reports for `name` — the last column, so it survives a
/// `SUPPLIES` cell holding a comma-separated list.
fn listed_source(dir: &Path, name: &str) -> Option<String> {
    let (out, _, _) = run(dir, &["plugins"]);
    out.lines()
        .find(|line| line.split_whitespace().next() == Some(name))
        .and_then(|line| line.split_whitespace().last().map(str::to_owned))
}

/// The staging root a verb works in — absent between verbs, and the thing every
/// "nothing was half-placed" assertion checks alongside the plugins root.
fn staging_root(home: &Path) -> PathBuf {
    config_dir(home).join(".plugin-staging")
}

#[test]
fn installs_from_a_local_path_and_records_the_source_it_resolved() {
    // The local-path leg. The source is named **relatively** from the run's cwd, so
    // the canonicalisation the recorded source depends on is actually exercised: a verbatim
    // record would leave `update` resolving against whatever directory it was run from.
    let dir = dir_with_config(NEUTRAL_CONFIG);
    let source = plant_source(dir.path(), "linear", &manifest());

    let (out, err, code) = run(dir.path(), &["install", "sources/linear"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(
        out.contains("Installed @local/linear 0.3.1 (provider)"),
        "{out}"
    );

    // The discovery slice then finds it, with its version and the source as resolved.
    assert_eq!(
        listed_version(dir.path(), "@local/linear").as_deref(),
        Some("0.3.1")
    );
    assert_eq!(
        listed_source(dir.path(), "@local/linear").as_deref(),
        Some(
            source
                .canonicalize()
                .expect("abs")
                .to_string_lossy()
                .as_ref()
        ),
        "a local path is recorded absolute, so `update` does not depend on a cwd"
    );
    let (list, _, code) = run(dir.path(), &["plugins"]);
    assert_eq!(code, Some(0), "{list}");
    assert!(
        list.contains("service linear, agent linear.bot"),
        "the listing shows the kinds it provides: {list}"
    );

    // The tree that was placed is the tree that was fetched, exec bit and all.
    let placed = plugins_root(dir.path()).join("@local/linear");
    let mode = std::fs::metadata(placed.join("afkd-linear"))
        .expect("stat the exec")
        .permissions()
        .mode();
    assert_eq!(
        mode & 0o111,
        0o111,
        "the exec bit survives the install: {mode:o}"
    );
    assert!(
        !staging_root(dir.path()).exists(),
        "staging is cleared after a success"
    );
}

/// Plants the shared `linear` source under `root` and packs it as a forge would serve it —
/// inside the tag-bearing wrapper directory, so the unwrap is exercised. Returns the
/// `.tar.gz` bytes. Needs [`tar_available`].
fn linear_tarball(root: &Path) -> Vec<u8> {
    plant_source(root, "linear", &manifest());
    let staged = root.join("archive");
    std::fs::create_dir_all(&staged).expect("mk");
    copy_into(
        &root.join("sources").join("linear"),
        &staged.join("linear-0.3.1"),
    );
    let packed = Command::new("tar")
        .current_dir(&staged)
        .args(["czf", "linear.tar.gz", "linear-0.3.1"])
        .status()
        .expect("run tar");
    assert!(packed.success(), "tar refused to pack the fixture");
    std::fs::read(staged.join("linear.tar.gz")).expect("read the archive")
}

/// Whether `tar` is on `PATH` — the [`git_available`] idiom, so a `tar`-less host skips
/// loudly rather than failing. The extraction itself is afkd's own and is proved
/// hermetically in `crates/plugin-host/src/fetch.rs`; `tar` here only *builds* the fixture.
fn tar_available() -> bool {
    Command::new("tar")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Copies `src` onto `dst`, recursively — the fixture's own copier, so the archive is built
/// from a tree rather than from the source directory in place.
fn copy_into(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).expect("mk dst");
    for entry in std::fs::read_dir(src).expect("read src") {
        let entry = entry.expect("entry");
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if from.is_dir() {
            copy_into(&from, &to);
        } else {
            std::fs::copy(&from, &to).expect("copy");
        }
    }
}

/// Serves `body` once as `/<leaf>` on a loopback port, and hands back the URL plus the
/// server's join handle. One response, then the thread ends — nothing outlives the test.
fn serve_once(leaf: &str, body: Vec<u8>) -> (String, std::thread::JoinHandle<()>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("addr").port();
    let server = std::thread::spawn(move || {
        if let Ok((mut socket, _)) = listener.accept() {
            let mut request = [0u8; 2048];
            let _ = socket.read(&mut request);
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/gzip\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = socket.write_all(head.as_bytes());
            let _ = socket.write_all(&body);
            let _ = socket.flush();
        }
    });
    (format!("http://127.0.0.1:{port}/{leaf}"), server)
}

#[test]
fn installing_over_an_installed_plugin_refuses_and_names_update() {
    // The refusal must also be a **no-op**: the manifest already placed is byte
    // identical afterwards, so a refused install is not a half-swap.
    let dir = dir_with_config(NEUTRAL_CONFIG);
    let source = plant_source(dir.path(), "linear", &manifest());
    let (out, err, code) = run(dir.path(), &["install", "sources/linear"]);
    assert_eq!(code, Some(0), "{out}{err}");
    let placed = manifest_path(dir.path(), "@local/linear");
    let before = std::fs::read(&placed).expect("read the placed manifest");

    // The source has moved on — which is exactly the case a silent upgrade would swallow.
    edit_source(&source, &plugin_manifest("linear", "0.4.0"));
    let (out, err, code) = run(dir.path(), &["install", "sources/linear"]);
    assert_eq!(code, Some(1), "{out}{err}");
    assert!(err.contains("already installed"), "{err}");
    assert!(
        err.contains("afkd update @local/linear"),
        "the refusal names `update`: {err}"
    );
    assert_eq!(
        std::fs::read(&placed).expect("re-read"),
        before,
        "a refused install must not touch the plugin that is there"
    );
    assert_eq!(
        listed_version(dir.path(), "@local/linear").as_deref(),
        Some("0.3.1")
    );
    assert!(!staging_root(dir.path()).exists());
}

#[test]
fn update_advances_every_installed_plugin_and_by_name_only_one() {
    // The update's first two legs together, because they are the same fixture read two ways: two
    // plugins, both sources bumped, once swept and once named. An index is up and listing
    // both names the whole time, and is never asked: an ordinary update follows the
    // recorded source alone.
    let dir = dir_with_config(NEUTRAL_CONFIG);
    let host = ReleaseHost::new();
    host.stock_index(&[
        ("@local/linear", host.url("/decoy/linear.tar.gz")),
        ("@local/notify", host.url("/decoy/notify.tar.gz")),
    ]);
    let index = host.url(INDEX_PATH);
    let env = [("AFKD_PLUGIN_INDEX_URL", index.as_str())];
    let run = |dir: &Path, args: &[&str]| run_env(dir, args, &env);
    let linear = plant_source(dir.path(), "linear", &plugin_manifest("linear", "0.3.1"));
    let notify = plant_source(dir.path(), "notify", &plugin_manifest("notify", "1.2.0"));
    for name in ["linear", "notify"] {
        let (out, err, code) = run(dir.path(), &["install", &format!("sources/{name}")]);
        assert_eq!(code, Some(0), "installing {name}: {out}{err}");
    }

    // Both sources move on, and each gains a file — so "advanced" means the whole tree was
    // replaced, not just a version string rewritten in place.
    edit_source(&linear, &plugin_manifest("linear", "0.4.0"));
    edit_source(&notify, &plugin_manifest("notify", "1.3.0"));
    std::fs::write(linear.join("CHANGELOG.md"), "# 0.4.0\n").expect("write");

    // Named: only that one moves.
    let (out, err, code) = run(dir.path(), &["update", "@local/linear"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("linear: 0.3.1 → 0.4.0"), "{out}");
    assert!(
        out.contains("1 advanced"),
        "the summary counts the sweep: {out}"
    );
    assert_eq!(
        listed_version(dir.path(), "@local/linear").as_deref(),
        Some("0.4.0")
    );
    assert_eq!(
        listed_version(dir.path(), "@local/notify").as_deref(),
        Some("1.2.0"),
        "a named update leaves every other plugin exactly where it was"
    );
    assert!(
        plugins_root(dir.path())
            .join("@local/linear")
            .join("CHANGELOG.md")
            .is_file(),
        "the whole tree is replaced, not patched"
    );

    // Bare: the rest catch up, and the already-current one says so rather than re-fetching.
    let (out, err, code) = run(dir.path(), &["update"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("notify: 1.2.0 → 1.3.0"), "{out}");
    assert!(out.contains("linear: already current at 0.4.0"), "{out}");
    assert!(out.contains("1 advanced, 1 already current"), "{out}");
    assert_eq!(
        listed_version(dir.path(), "@local/notify").as_deref(),
        Some("1.3.0")
    );
    assert_eq!(host.total(), 0, "an ordinary update never reads the index");
}

#[test]
fn a_state_dir_outlives_an_update_and_goes_with_uninstall() {
    // Under `$AFKD_HOME` both of afkd's directories are one, so the plugins' state sits beside
    // `plugins/` rather than in it: an update swaps the plugin's tree whole and leaves its
    // state, and an uninstall takes the plugin's state and no other plugin's.
    let dir = tempfile::TempDir::new().expect("tempdir");
    let afkd_home = dir.path().join("afkd");
    std::fs::create_dir_all(&afkd_home).expect("mk $AFKD_HOME");
    std::fs::write(afkd_home.join("daemon.afk"), NEUTRAL_CONFIG).expect("write the config");
    let flat = afkd_home.to_string_lossy().into_owned();
    let env = [("AFKD_HOME", flat.as_str())];
    let run = |args: &[&str]| run_env(dir.path(), args, &env);
    let linear = plant_source(dir.path(), "linear", &plugin_manifest("linear", "0.3.1"));
    plant_source(dir.path(), "notify", &plugin_manifest("notify", "1.2.0"));
    for name in ["linear", "notify"] {
        let (out, err, code) = run(&["install", &format!("sources/{name}")]);
        assert_eq!(code, Some(0), "installing {name}: {out}{err}");
    }
    let installed = afkd_home.join("plugins").join("@local");
    assert!(installed.join("linear").is_dir() && installed.join("notify").is_dir());

    // What each plugin's children kept, as a token cache would.
    let state = afkd_home.join("plugin-state").join("@local");
    let token = |name: &str| state.join(name).join("token.json");
    for name in ["linear", "notify"] {
        std::fs::create_dir_all(state.join(name)).expect("mk the state directory");
        std::fs::write(token(name), format!("{{\"token\":\"{name} — トークン\"}}"))
            .expect("keep a token");
    }

    edit_source(&linear, &plugin_manifest("linear", "0.4.0"));
    let (out, err, code) = run(&["update", "@local/linear"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("linear: 0.3.1 → 0.4.0"), "{out}");
    assert_eq!(
        std::fs::read_to_string(token("linear")).expect("the token outlived the update"),
        "{\"token\":\"linear — トークン\"}"
    );

    let (out, err, code) = run(&["uninstall", "@local/linear"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert_eq!(out.trim(), "Uninstalled @local/linear", "{err}");
    assert!(!installed.join("linear").exists(), "the plugin went");
    assert!(!state.join("linear").exists(), "its state went with it");
    assert!(
        token("notify").is_file(),
        "another plugin's state, and the scope holding it, stay"
    );

    let (out, err, code) = run(&["uninstall", "@local/notify"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(
        !afkd_home.join("plugin-state").exists(),
        "the last plugin's state leaves no empty directory behind"
    );
    assert!(afkd_home.join("daemon.afk").is_file(), "the config stays");
}

// --- in use: `uninstall` refuses a plugin the config uses, `update` one it would break ---
//
// Each refusal is asserted by its exact sentence, so the wording an operator reads is
// pinned here and in `docs/cli.md` alike. A trigger kind is held by the service on it, and
// any plugin by the file that imports it.

/// The sentence a refusal names `cards` with, holding `@local/linear`'s trigger kind.
const CARDS_HOLDS_LINEAR: &str = "trigger linear is held by service cards";

/// The line `update` refuses `@local/linear` 0.4.0 with when that version drops the `team`
/// setting [`holding_config`] sets: the line `docs/cli.md` quotes, byte for byte.
const LINEAR_BREAKS_REFUSAL: &str = "afkd update: @local/linear: refused — trigger linear is \
                                     held by service cards, and 0.4.0 breaks the config: \
                                     daemon.afk:15:3: error: unknown setting \"team\" for \
                                     service(linear)";

/// `manifest` without its `team` setting: a new version that breaks [`holding_config`],
/// which sets it.
fn without_team(manifest: &str) -> String {
    let team = "  [[kind.setting]]\n  name = \"team\"\n  type = \"str\"\n  required = true\n\n";
    assert!(manifest.contains(team), "the fixture declares `team`");
    manifest.replacen(team, "", 1)
}

/// A config that holds `@local/linear`: `cards` runs on its trigger kind, inside a jail,
/// through a proc — a realistic whole rather than a bare `service(linear)` line.
fn holding_config() -> String {
    r#"import "afkd"

import "@local/linear"

locked :: jail {
  network []
}

deep :: proc(run: afkd.Run) {
  $ echo deep
}

cards :: service(linear) {
  api_key "lin_api_abc123"
  team    "media"
  jail    locked

  on_run proc(run: afkd.Run, issue: linear.Issue) {
    deep(run)
  }
}
"#
    .to_owned()
}

#[test]
fn update_advances_a_plugin_a_service_holds_while_the_config_still_loads() {
    // `cards` holds the trigger kind, and 0.4.0 still loads the config, so the
    // named update advances the held plugin. An afkd that refused every held plugin exits 1.
    let dir = dir_with_config(NEUTRAL_CONFIG);
    let source = plant_source(dir.path(), "linear", &manifest());
    let (out, err, code) = run(dir.path(), &["install", "sources/linear"]);
    assert_eq!(code, Some(0), "{out}{err}");
    std::fs::write(daemon_afk(dir.path()), holding_config()).expect("write the config");
    let (out, err, code) = run(dir.path(), &["validate"]);
    assert_eq!(
        code,
        Some(0),
        "the holding config is a valid one: {out}{err}"
    );

    edit_source(&source, &plugin_manifest("linear", "0.4.0"));
    let (out, err, code) = run(dir.path(), &["update", "@local/linear"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("@local/linear: 0.3.1 → 0.4.0"), "{out}");
    assert_eq!(
        listed_version(dir.path(), "@local/linear").as_deref(),
        Some("0.4.0")
    );
    assert!(!staging_root(dir.path()).exists());
    let (out, err, code) = run(dir.path(), &["validate"]);
    assert_eq!(
        code,
        Some(0),
        "the config loads against what was placed: {out}{err}"
    );

    // `uninstall` still refuses the plugin `update` just advanced.
    let (_, err, code) = run(dir.path(), &["uninstall", "@local/linear"]);
    assert_eq!(code, Some(1), "held: {err}");
    assert!(
        err.contains(&format!(
            "plugin `@local/linear` provides a kind the config still names — \
             {CARDS_HOLDS_LINEAR}; stop the service and remove the block, or edit the \
             config, then try again"
        )),
        "held by `cards`: {err}"
    );
    assert_eq!(
        listed_version(dir.path(), "@local/linear").as_deref(),
        Some("0.4.0")
    );
}

#[test]
fn update_refuses_a_held_plugin_whose_new_version_breaks_the_config() {
    // The named form: 0.4.0 drops the `team` setting `cards` sets. Exit 1, the holder
    // and the error named, and the plugin still installed at the version it was.
    let dir = dir_with_config(&holding_config());
    let source = plant_source(dir.path(), "linear", &manifest());
    let (out, err, code) = run(dir.path(), &["install", "sources/linear"]);
    assert_eq!(code, Some(0), "{out}{err}");

    edit_source(&source, &without_team(&plugin_manifest("linear", "0.4.0")));
    let (out, err, code) = run(dir.path(), &["update", "@local/linear"]);
    assert_eq!(code, Some(1), "{out}{err}");
    assert!(
        err.contains(LINEAR_BREAKS_REFUSAL),
        "the refusal names the service and the error: {err}"
    );
    assert!(out.contains("1 refused"), "{out}");
    assert_eq!(
        listed_version(dir.path(), "@local/linear").as_deref(),
        Some("0.3.1"),
        "a refused update leaves the plugin exactly where it was"
    );
    assert!(!staging_root(dir.path()).exists());
    let (out, err, code) = run(dir.path(), &["validate"]);
    assert_eq!(code, Some(0), "the config still loads: {out}{err}");

    // The line the manual quotes is the line the binary prints.
    assert!(
        include_str!("../../../docs/cli.md").contains(LINEAR_BREAKS_REFUSAL),
        "docs/cli.md quotes the refusal: {LINEAR_BREAKS_REFUSAL}"
    );
}

#[test]
fn the_refusal_lifts_once_the_config_stops_naming_the_kind() {
    // The refusal must not be a constant: the same `uninstall`, over the same plugin,
    // succeeds the moment the config stops using the kind.
    let dir = dir_with_config(&holding_config());
    plant_source(dir.path(), "linear", &manifest());
    let (out, err, code) = run(dir.path(), &["install", "sources/linear"]);
    assert_eq!(code, Some(0), "{out}{err}");

    let (_, err, code) = run(dir.path(), &["uninstall", "@local/linear"]);
    assert_eq!(code, Some(1), "held: {err}");
    assert!(
        err.contains(&format!(
            "plugin `@local/linear` provides a kind the config still names — \
             {CARDS_HOLDS_LINEAR}; stop the service and remove the block, or edit the \
             config, then try again"
        )),
        "held by `cards`: {err}"
    );

    std::fs::write(daemon_afk(dir.path()), NEUTRAL_CONFIG).expect("rewrite the config");
    let (out, err, code) = run(dir.path(), &["uninstall", "@local/linear"]);
    assert_eq!(code, Some(0), "released: {out}{err}");
    assert!(out.contains("Uninstalled @local/linear"), "{out}");
    assert_eq!(listed_version(dir.path(), "@local/linear"), None);
    let (list, _, code) = run(dir.path(), &["plugins"]);
    assert_eq!(code, Some(0), "{list}");
    assert!(list.contains("no plugins installed"), "{list}");
}

#[test]
fn a_bare_update_skips_a_held_plugin_and_advances_the_rest() {
    // The held one is skipped and named, the other two still advance, and the sweep is 1.
    let dir = dir_with_config(NEUTRAL_CONFIG);
    let sources: Vec<(String, PathBuf)> = ["linear", "notify", "pager"]
        .iter()
        .map(|name| {
            let source = plant_source(dir.path(), name, &plugin_manifest(name, "0.3.1"));
            let (out, err, code) = run(dir.path(), &["install", &format!("sources/{name}")]);
            assert_eq!(code, Some(0), "installing {name}: {out}{err}");
            (name.to_string(), source)
        })
        .collect();
    for (name, source) in &sources {
        let next = plugin_manifest(name, "0.4.0");
        match name.as_str() {
            "linear" => edit_source(source, &without_team(&next)),
            _ => edit_source(source, &next),
        }
    }
    // Only `linear` is imported and used by the config — `notify` and `pager` declare a
    // kind of the very same name, which under their own leaves is a different kind.
    std::fs::write(daemon_afk(dir.path()), holding_config()).expect("write the config");

    let (out, err, code) = run(dir.path(), &["update"]);
    assert_eq!(
        code,
        Some(1),
        "a sweep that refused anything is exit 1: {out}{err}"
    );
    assert!(
        err.contains(LINEAR_BREAKS_REFUSAL),
        "…naming the kind, the service and the error: {err}"
    );
    for name in ["@local/notify", "@local/pager"] {
        assert!(
            !err.contains(&format!("{name}: refused")),
            "a same-named kind under {name}'s leaf is a different kind: {err}"
        );
    }
    assert!(
        out.contains("2 advanced, 1 refused"),
        "the summary says both: {out}"
    );

    assert_eq!(
        listed_version(dir.path(), "@local/linear").as_deref(),
        Some("0.3.1"),
        "the held plugin did not move"
    );
    for name in ["@local/notify", "@local/pager"] {
        assert_eq!(
            listed_version(dir.path(), name).as_deref(),
            Some("0.4.0"),
            "{name} still advanced — one held plugin does not veto the sweep"
        );
    }
    assert!(!staging_root(dir.path()).exists());
}

/// The companion fixture: a plugin whose executable sits one directory down, which is the
/// shape both the `exec`-inside-the-plugin validation and the child's working directory have
/// to get right.
fn companion_manifest(version: &str) -> String {
    format!(
        "name = \"web\"\n\
         version = \"{version}\"\n\
         proto = 2\n\
         shape = \"companion\"\n\
         source = \"https://example.com/afkd-web\"\n\
         exec = \"bin/afkd-web\"\n"
    )
}

/// Plants a `companion` source tree at `<root>/sources/web`.
fn plant_companion(root: &Path, version: &str) -> PathBuf {
    let home = root.join("sources").join("web");
    std::fs::create_dir_all(home.join("bin")).expect("mk source");
    std::fs::write(home.join("afkd-plugin.toml"), companion_manifest(version)).expect("manifest");
    let exec = home.join("bin").join("afkd-web");
    write_executable(&exec, "#!/bin/sh\necho the web companion\n");
    home
}

#[test]
fn a_companion_is_installed_and_uninstalled_with_nothing_placed_on_path() {
    // `install` puts **nothing** in `~/.local/bin`, which afkd never writes to
    // (ADR-0082 §10/§12) — installing
    // a companion is what runs it (reference §13.1), not a command on `PATH`.
    let dir = dir_with_config(NEUTRAL_CONFIG);
    plant_companion(dir.path(), "1.0.0");

    let (out, err, code) = run(dir.path(), &["install", "sources/web"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(
        out.contains("Installed @local/web 1.0.0 (companion)"),
        "{out}"
    );
    // Installing is what runs it (reference §13.1), so the hint points at its settings file
    // (§13.9) rather than at a `plugin` block, which a v2 config has none of.
    assert!(
        out.contains(
            "\n  → the daemon runs it from its next start or reload, configured by \
             plugins/@local/web.afk\n"
        ),
        "{out}"
    );
    assert!(!out.contains("`plugin` block"), "{out}");
    assert!(
        !out.contains("afkd-web") && !err.contains("afkd-web"),
        "no command is named, because none is placed: {out}{err}"
    );
    assert!(
        !err.contains("$PATH"),
        "and nothing is said about `$PATH`, which this verb no longer touches: {err}"
    );
    let placed = read_dir_names(&dir.path().join(".local").join("bin"));
    assert!(
        placed.is_empty(),
        "`afkd install` placed {placed:?} in ~/.local/bin"
    );
    // The plugin itself is there, with its nested executable intact.
    let exec = plugins_root(dir.path())
        .join("@local/web")
        .join("bin")
        .join("afkd-web");
    assert!(exec.is_file(), "the placed tree keeps its nested exec");

    let (out, err, code) = run(dir.path(), &["uninstall", "@local/web"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert_eq!(
        out.trim(),
        "Uninstalled @local/web",
        "one line: the directory went, and there was nothing else to remove"
    );
    assert!(
        !plugins_root(dir.path()).join("@local/web").exists(),
        "the directory went with it"
    );
    let (list, _, code) = run(dir.path(), &["plugins"]);
    assert_eq!(code, Some(0), "{list}");
    assert!(list.contains("no plugins installed"), "{list}");
}

/// Every entry directly under `dir`, sorted — an **absent** directory reads as empty, so a
/// host that never had `~/.local/bin` and one afkd left alone both answer the same.
fn read_dir_names(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn a_failed_update_leaves_the_previous_plugin_in_place() {
    // The other half of the swap's guarantee: "either the previous plugin or nothing" means the
    // plugin that was already there survives a failed swap intact and still resolves.
    let dir = dir_with_config(NEUTRAL_CONFIG);
    let source = plant_source(dir.path(), "linear", &manifest());
    let (out, err, code) = run(dir.path(), &["install", "sources/linear"]);
    assert_eq!(code, Some(0), "{out}{err}");
    let placed = plugins_root(dir.path()).join("@local/linear");
    let before = std::fs::read(placed.join("afkd-plugin.toml")).expect("read");

    // The source bumps its version and declares a `build`, which is refused: the update
    // gets past the fetch and the version check before it aborts, and the line never runs.
    let ran = dir.path().join("the build ran");
    edit_source(
        &source,
        &with_build(
            &plugin_manifest("linear", "0.4.0"),
            &format!("touch {}", ran.display()),
        ),
    );

    let (out, err, code) = run(dir.path(), &["update", "@local/linear"]);
    assert_eq!(code, Some(1), "{out}{err}");
    assert!(err.contains(BUILD_REFUSAL), "{err}");
    assert!(!ran.exists(), "the declared build never ran");
    assert_eq!(
        std::fs::read(placed.join("afkd-plugin.toml")).expect("re-read"),
        before,
        "the plugin that was installed is byte-identical after the failed swap"
    );
    assert_eq!(
        listed_version(dir.path(), "@local/linear").as_deref(),
        Some("0.3.1")
    );
    assert!(placed.join("afkd-linear").is_file(), "…and still whole");
    assert!(!staging_root(dir.path()).exists());
}

/// Plants a **conf-pack** source tree at `<root>/sources/notes`: a manifest and the two
/// `.afk` files that are its whole payload. No executable — that is the shape.
fn plant_conf_pack(root: &Path) -> PathBuf {
    let home = root.join("sources").join("notes");
    std::fs::create_dir_all(&home).expect("mk source dir");
    std::fs::write(home.join("afkd-plugin.toml"), conf_pack_manifest()).expect("write manifest");
    for (name, body) in CONF_PACK_FILES {
        std::fs::write(home.join(name), body).expect("write a pack file");
    }
    home
}

/// [`NEUTRAL_CONFIG`] with the pack imported — the one line an operator writes to load it.
fn config_importing_the_pack() -> String {
    NEUTRAL_CONFIG.replacen("\n\n", "\n\nimport \"@local/notes\"\n\n", 1)
}

#[test]
fn installing_a_conf_pack_places_files_an_import_loads() {
    // The pack's files land where `import "@local/notes"` loads them from, and a config
    // that writes that line loads and validates. Plus, asserted as bytes: the operator's
    // own config is byte-identical across the install — the only thing that ever writes to
    // it is this test.
    let dir = dir_with_config(NEUTRAL_CONFIG);
    plant_conf_pack(dir.path());
    let conf = daemon_afk(dir.path());
    let before = std::fs::read(&conf).expect("read the config");

    let (out, err, code) = run(dir.path(), &["install", "sources/notes"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(
        out.contains("Installed @local/notes 1.2.0 (conf-pack)"),
        "the shape is named in the confirmation: {out}"
    );
    assert!(
        std::fs::read(&conf).expect("re-read the config") == before,
        "afkd wrote to the operator's own config"
    );

    // The files — and only the files plus the manifest — are under the plugin's own
    // directory in the plugins root, which is what the import names.
    let placed = plugins_root(dir.path()).join("@local/notes");
    for (name, body) in CONF_PACK_FILES {
        assert_eq!(
            std::fs::read_to_string(placed.join(name)).expect("placed file"),
            body,
            "{name} did not arrive verbatim"
        );
    }
    assert!(placed.join("afkd-plugin.toml").is_file());

    // The negative control for the import itself: before the line is written, the config
    // loads nothing of the pack.
    let (out, err, code) = run(dir.path(), &["validate"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(
        !format!("{out}{err}").contains("plugins/@local/notes/"),
        "the pack's files are not loaded until the operator imports them: {out}{err}"
    );

    // The import, written by the operator (never by afkd): the config loads and validates
    // with the pack's files in it.
    std::fs::write(&conf, config_importing_the_pack()).expect("write the import");
    let (out, err, code) = run(dir.path(), &["validate"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("valid"), "{out}{err}");
    assert!(
        out.contains("plugins/@local/notes/services.afk"),
        "the pack's files are among those checked: {out}{err}"
    );

    // …and the files are genuinely READ, not merely present: a fault planted in one of them
    // surfaces at THAT file's own path.
    let broken = placed.join("services.afk");
    std::fs::write(&broken, format!("{}frobnicate yes\n", CONF_PACK_FILES[1].1))
        .expect("break the file");
    let (out, err, code) = run(dir.path(), &["validate"]);
    let card = format!("{out}{err}");
    assert_eq!(code, Some(1), "{card}");
    assert!(
        card.contains("plugins/@local/notes/services.afk:"),
        "the fault locates at the pack's file itself: {card}"
    );
}

#[test]
fn uninstall_refuses_while_a_file_imports_the_pack() {
    // From two depths. Each round: the refusal names the importing file and its line;
    // the pack is still installed; and `validate` still exits 0 — the refusal left the
    // config loadable, which is the guarantee. And the config is
    // byte-identical across every refused uninstall.
    let dir = dir_with_config(NEUTRAL_CONFIG);
    plant_conf_pack(dir.path());
    let (out, err, code) = run(dir.path(), &["install", "sources/notes"]);
    assert_eq!(code, Some(0), "{out}{err}");

    let conf = daemon_afk(dir.path());
    let package = config_dir(dir.path()).join("ops").join("ops.afk");

    // Each round: (what it is, the entry, the `ops` package file if it has one, the file
    // the refusal must name, the line of the import in it).
    let rounds: [(&str, String, Option<&str>, &Path, usize); 2] = [
        // The import in the entry itself.
        (
            "the entry",
            config_importing_the_pack(),
            None,
            conf.as_path(),
            3,
        ),
        // …and one level down, in a package the entry imports. The refusal must name the
        // package file, not the entry: that is what separates "names the importing file"
        // from "names the file that led there".
        (
            "a package one level down",
            NEUTRAL_CONFIG.replacen("\n\n", "\n\nimport \"ops\"\n\n", 1),
            Some(
                "import \"afkd\"; import \"svc:manual\"\n\nimport \"@local/notes\"\n\n\
                 standup :: service(manual) {\n  jail unconfined\n  on_run proc(run: afkd.Run) {\n    \
                 _ = ask notes.scribe(\"write up the standup\")\n  }\n}\n",
            ),
            package.as_path(),
            3,
        ),
    ];

    for (label, entry, ops, importer, line) in rounds {
        std::fs::write(&conf, &entry).expect("write the config");
        match ops {
            Some(text) => write_sibling(dir.path(), "ops/ops.afk", text),
            None => {
                let _ = std::fs::remove_file(&package);
            }
        }
        let (out, err, code) = run(dir.path(), &["validate"]);
        assert_eq!(
            code,
            Some(0),
            "{label}: the importing config is valid: {out}{err}"
        );
        let before = std::fs::read(&conf).expect("read the config");

        let (out, err, code) = run(dir.path(), &["uninstall", "@local/notes"]);
        assert_eq!(code, Some(1), "{label}: {out}{err}");
        let at = format!("`{}:{line}` imports `@local/notes`", importer.display());
        let refusal = format!(
            "afkd uninstall: plugin `@local/notes` is still imported by the config — {at}; \
             take the `import` out first, then try again"
        );
        assert!(
            err.contains(&refusal),
            "{label}: the refusal must name {at:?}: {err}"
        );
        if importer != conf.as_path() {
            assert!(
                !err.contains(&format!("{}:", conf.display())),
                "{label}: the refusal names the importing file, not the entry that led \
                 there: {err}"
            );
            // The line the manual shows, under its `/home/you`.
            let quoted = refusal.replace(&dir.path().display().to_string(), "/home/you");
            assert!(
                include_str!("../../../docs/cli.md").contains(&quoted),
                "docs/cli.md quotes the refusal: {quoted}"
            );
        }
        assert!(
            plugins_root(dir.path()).join("@local/notes").is_dir(),
            "{label}: a refused uninstall removed the plugin anyway"
        );
        assert_eq!(
            listed_version(dir.path(), "@local/notes").as_deref(),
            Some("1.2.0"),
            "{label}: the listing must still carry it"
        );
        // The guarantee in full: the config the refusal protected still loads.
        let (out, err, code) = run(dir.path(), &["validate"]);
        assert_eq!(code, Some(0), "{label}: {out}{err}");
        assert_eq!(
            std::fs::read(&conf).expect("re-read the config"),
            before,
            "{label}: afkd wrote to the operator's own config"
        );
    }
    let _ = std::fs::remove_file(&package);

    // The refusal is not a constant: take the import out, and the same verb succeeds.
    std::fs::write(&conf, NEUTRAL_CONFIG).expect("drop the import");
    let before = std::fs::read(&conf).expect("read the config");
    let (out, err, code) = run(dir.path(), &["uninstall", "@local/notes"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("Uninstalled @local/notes"), "{out}");
    assert!(!plugins_root(dir.path()).join("@local/notes").exists());
    assert_eq!(listed_version(dir.path(), "@local/notes"), None);
    assert_eq!(
        std::fs::read(&conf).expect("re-read the config"),
        before,
        "a successful uninstall does not touch the config either"
    );
    let (out, err, code) = run(dir.path(), &["validate"]);
    assert_eq!(code, Some(0), "{out}{err}");
}

/// A provider with no kind at all, only an action: nothing of it can be held by a service,
/// so only an import ties a config to it.
fn relay_manifest() -> String {
    "# afkd-relay — posts a note to the team's channel.\n\
     name = \"relay\"\n\
     version = \"0.1.0\"\n\
     proto = 2\n\
     shape = \"provider\"\n\
     source = \"https://github.com/example/afkd-relay\"\n\
     exec = \"afkd-relay\"\n\
     \n\
     [[action]]\n\
     name = \"note\"\n\
     \n  [[action.param]]\n  name = \"text\"\n  type = \"str\"\n  required = true\n"
        .to_owned()
}

/// Plants the `relay` source tree at `<root>/sources/relay`.
fn plant_relay(root: &Path) -> PathBuf {
    let home = root.join("sources").join("relay");
    std::fs::create_dir_all(&home).expect("mk source");
    std::fs::write(home.join("afkd-plugin.toml"), relay_manifest()).expect("manifest");
    write_executable(&home.join("afkd-relay"), "#!/bin/sh\nexec cat\n");
    home
}

/// A config that imports `@local/relay` on line 3 and calls its action from a slot.
const RELAY_CONFIG: &str = r#"import "afkd"; import "svc:manual"

import "@local/relay"

standup :: service(manual) {
  on_run proc(run: afkd.Run) {
    _ = relay.note("write up the standup — 記録 ✓")
  }
}
"#;

#[test]
fn uninstall_refuses_an_action_only_provider_while_the_config_imports_it() {
    // No service holds anything of `relay`, so only the import stands between the verb and a
    // config whose next load fails. Under `$AFKD_HOME`, so the plugin's state directory sits
    // beside `plugins/`, and a refusal must leave both.
    let dir = tempfile::TempDir::new().expect("tempdir");
    let afkd_home = dir.path().join("afkd");
    std::fs::create_dir_all(&afkd_home).expect("mk $AFKD_HOME");
    let conf = afkd_home.join("daemon.afk");
    std::fs::write(&conf, RELAY_CONFIG).expect("write the config");
    let flat = afkd_home.to_string_lossy().into_owned();
    let env = [("AFKD_HOME", flat.as_str())];
    let run = |args: &[&str]| run_env(dir.path(), args, &env);
    plant_relay(dir.path());

    let (out, err, code) = run(&["install", "sources/relay"]);
    assert_eq!(code, Some(0), "{out}{err}");
    let (out, err, code) = run(&["validate"]);
    assert_eq!(code, Some(0), "the importing config is valid: {out}{err}");
    let installed = afkd_home.join("plugins").join("@local").join("relay");
    let token = afkd_home.join("plugin-state/@local/relay/token.json");
    std::fs::create_dir_all(token.parent().expect("has parent")).expect("mk the state dir");
    std::fs::write(&token, "{\"token\":\"relay — トークン\"}").expect("keep a token");
    let before = std::fs::read(&conf).expect("read the config");

    let (out, err, code) = run(&["uninstall", "@local/relay"]);
    assert_eq!(code, Some(1), "{out}{err}");
    let refusal = format!(
        "afkd uninstall: plugin `@local/relay` is still imported by the config — `{}:3` \
         imports `@local/relay`; take the `import` out first, then try again",
        conf.display()
    );
    assert!(
        err.contains(&refusal),
        "the refusal names the import: {err}"
    );
    assert!(
        installed.is_dir(),
        "a refused uninstall removed the plugin anyway"
    );
    assert!(
        token.is_file(),
        "a refused uninstall removed its state anyway"
    );
    let (out, err, code) = run(&["validate"]);
    assert_eq!(
        code,
        Some(0),
        "the config the refusal protected still loads: {out}{err}"
    );
    assert_eq!(
        std::fs::read(&conf).expect("re-read the config"),
        before,
        "afkd wrote to the operator's own config"
    );

    // The refusal is not a constant: take the import out, and the same verb succeeds.
    std::fs::write(&conf, NEUTRAL_CONFIG).expect("drop the import");
    let (out, err, code) = run(&["uninstall", "@local/relay"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert_eq!(out.trim(), "Uninstalled @local/relay", "{err}");
    assert!(!installed.exists(), "the plugin went");
    assert!(
        !afkd_home.join("plugin-state").exists(),
        "its state went with it"
    );
}

#[test]
fn usage_and_exit_codes_follow_the_documented_table() {
    // The exit codes, driven: 2 for a usage error, 1 for a fault, and no new code
    // minted for either.
    let dir = dir_with_config(NEUTRAL_CONFIG);
    plant_source(dir.path(), "linear", &manifest());
    let (_, _, code) = run(dir.path(), &["install", "sources/linear"]);
    assert_eq!(code, Some(0));

    // A required positional that is missing is a usage line and exit 2, like `trace`'s.
    let (_, err, code) = run(dir.path(), &["install"]);
    assert_eq!(code, Some(2), "{err}");
    assert!(err.contains("install needs a source"), "{err}");
    let (_, err, code) = run(dir.path(), &["uninstall"]);
    assert_eq!(code, Some(2), "{err}");
    assert!(err.contains("uninstall needs a plugin"), "{err}");

    // A real fault is a 1, never a 2.
    let (_, err, code) = run(dir.path(), &["uninstall", "nope"]);
    assert_eq!(code, Some(1), "{err}");
    let (_, err, code) = run(dir.path(), &["install", "sources/linear"]);
    assert_eq!(code, Some(1), "{err}");

    // A bare `update` with nothing left to do is still a success, and says so rather than
    // printing an empty table.
    let (_, _, code) = run(dir.path(), &["uninstall", "@local/linear"]);
    assert_eq!(code, Some(0));
    let (out, err, code) = run(dir.path(), &["update"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("no plugins installed"), "{out}");
}

// ---- Progress on a terminal -------------------------------------------------------------
//
// `install` and `update` draw each step on stderr — a header, and under it a live line
// frozen once the step ends — but only when stderr is a terminal. These run the binary with
// stderr on a PTY (`run_with_stderr_on_pty`) and read the final screen; the piped leg is
// the rest of this suite, byte-for-byte unchanged, plus the one test that says so outright.

/// `manifest_body` with the retired `build` line declared, as an older plugin's still is.
fn with_build(manifest_body: &str, line: &str) -> String {
    manifest_body.replace(
        "exec = \"afkd-linear\"",
        &format!("exec = \"afkd-linear\"\nbuild = \"{line}\""),
    )
}

/// The screen's rows, trailing blanks trimmed.
fn rows(screen: &str) -> Vec<&str> {
    screen.lines().map(str::trim_end).collect()
}

/// The row right under the one reading exactly `header`.
fn row_under<'a>(screen: &'a str, header: &str) -> &'a str {
    let rows = rows(screen);
    let at = rows
        .iter()
        .position(|row| *row == header)
        .unwrap_or_else(|| panic!("no `{header}` row on the screen:\n{screen}"));
    rows.get(at + 1).copied().unwrap_or("")
}

#[test]
fn a_tarball_install_on_a_terminal_draws_a_full_bar() {
    if !tar_available() {
        eprintln!("SKIP: tar is not on PATH");
        return;
    }
    let dir = dir_with_config(NEUTRAL_CONFIG);
    let body = linear_tarball(dir.path());
    // Under 1 KiB, so the figure the bar prints is the exact byte count.
    assert!(body.len() < 1024, "the fixture is {} bytes", body.len());
    let size = format!("{} B", body.len());

    // `serve_once` states a `Content-Length`: that is the total the bar is drawn against.
    let (url, server) = serve_once("linear-0.3.1.tar.gz", body);
    let run = run_with_stderr_on_pty(dir.path(), &["install", &url]);
    let _ = server.join();
    assert_eq!(run.code, Some(0), "{}\n{}", run.stdout, run.screen);

    assert_eq!(
        row_under(&run.screen, &format!("Downloading {url}")),
        format!("  {} 100%  {size} / {size}", "█".repeat(24)),
        "the bar freezes full once the whole body has arrived:\n{}",
        run.screen
    );
    assert!(
        run.stdout.contains(&format!(
            "Installed @local/linear 0.3.1 (provider) from {url}"
        )),
        "{}",
        run.stdout
    );
    assert!(
        !run.screen.contains("Installed"),
        "the report stays on stdout:\n{}",
        run.screen
    );
}

#[test]
fn a_piped_install_writes_nothing_to_stderr() {
    // The negative control for the terminal test above: the same served tarball, whose
    // download draws a bar on a terminal, draws nothing once stderr is a pipe.
    if !tar_available() {
        eprintln!("SKIP: tar is not on PATH");
        return;
    }
    let dir = dir_with_config(NEUTRAL_CONFIG);
    let (url, server) = serve_once("linear-0.3.1.tar.gz", linear_tarball(dir.path()));
    let (out, err, code) = run(dir.path(), &["install", &url]);
    let _ = server.join();
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("Installed @local/linear 0.3.1"), "{out}");
    assert!(
        err.is_empty(),
        "stderr is a pipe, so nothing is drawn: {err:?}"
    );
}

// ---- Finished releases: nothing is built ------------------------------------------------
//
// A plugin arrives finished, holding only what it runs (ADR-0082 §10), and a compiled one
// publishes an archive per platform behind one `{platform}` URL. These drive the real binary
// against a [`ReleaseHost`], which serves the index and the release assets from one loopback
// port and counts every request by path, so a test can say which address was never asked.

/// The `build` refusal, as install and update word it.
const BUILD_REFUSAL: &str = "declares `build`, but afkd never builds a plugin: publish the \
                             finished tree, holding only what it runs, and drop the line";

/// Where a [`ReleaseHost`] serves the index.
const INDEX_PATH: &str = "/plugins.json";

/// This host's platform as afkd fills `{platform}`: the test binary is built for the same
/// target as the afkd under test.
fn platform() -> String {
    format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS)
}

/// A loopback forge: whatever has been stocked at a path is served 200, anything else 404,
/// and every request is counted by its path, kept up until [`Drop`].
struct ReleaseHost {
    port: u16,
    assets: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
    hits: Arc<Mutex<BTreeMap<String, usize>>>,
    stop: Arc<AtomicBool>,
    server: Option<std::thread::JoinHandle<()>>,
}

impl ReleaseHost {
    fn new() -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().expect("addr").port();
        let assets: Arc<Mutex<BTreeMap<String, Vec<u8>>>> = Arc::default();
        let hits: Arc<Mutex<BTreeMap<String, usize>>> = Arc::default();
        let stop = Arc::new(AtomicBool::new(false));
        let (stock, counts, flag) = (Arc::clone(&assets), Arc::clone(&hits), Arc::clone(&stop));
        let server = std::thread::spawn(move || {
            while let Ok((mut socket, _)) = listener.accept() {
                if flag.load(Ordering::SeqCst) {
                    return;
                }
                let mut request = [0u8; 4096];
                let read = socket.read(&mut request).unwrap_or(0);
                let head = String::from_utf8_lossy(&request[..read]);
                let path = head.split_whitespace().nth(1).unwrap_or("").to_owned();
                *counts
                    .lock()
                    .expect("hits lock")
                    .entry(path.clone())
                    .or_default() += 1;
                let body = stock.lock().expect("assets lock").get(&path).cloned();
                let (status, body) = match body {
                    Some(body) => ("200 OK", body),
                    None => ("404 Not Found", Vec::new()),
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(head.as_bytes());
                let _ = socket.write_all(&body);
                let _ = socket.flush();
            }
        });
        Self {
            port,
            assets,
            hits,
            stop,
            server: Some(server),
        }
    }

    /// The URL of `path` on this host, verbatim: a `{platform}` stays a placeholder.
    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    /// Serves `body` at `path` from now on, replacing whatever was there.
    fn stock(&self, path: &str, body: Vec<u8>) {
        self.assets
            .lock()
            .expect("assets lock")
            .insert(path.to_owned(), body);
    }

    /// Serves an index listing each `(name, source)` at [`INDEX_PATH`].
    fn stock_index(&self, entries: &[(&str, String)]) {
        let plugins: Vec<String> = entries
            .iter()
            .map(|(name, source)| format!("\"{name}\": {{\"source\": \"{source}\"}}"))
            .collect();
        let body = format!("{{\"index\": 1, \"plugins\": {{{}}}}}", plugins.join(", "));
        self.stock(INDEX_PATH, body.into_bytes());
    }

    /// How many requests asked for `path`.
    fn hits(&self, path: &str) -> usize {
        self.hits
            .lock()
            .expect("hits lock")
            .get(path)
            .copied()
            .unwrap_or(0)
    }

    /// How many requests arrived at all.
    fn total(&self) -> usize {
        self.hits.lock().expect("hits lock").values().sum()
    }
}

impl Drop for ReleaseHost {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // `accept` blocks, so the flag alone would never be read. One connection wakes it.
        let _ = std::net::TcpStream::connect(("127.0.0.1", self.port));
        if let Some(server) = self.server.take() {
            let _ = server.join();
        }
    }
}

/// The skill a finished release of the fixture plugin ships.
const SKILL: &str =
    "---\nname: linear\ndescription: Comment on a Linear issue — 課題にコメントする.\n\
                     requires-executables: [afkd-linear]\n---\n\n# linear\n\nRun `afkd-linear \
                     comment` with the issue id.\n";

/// What `afkd plugins` places for a finished release of the fixture: the manifest, the
/// binary and its skill, and nothing else.
const FINISHED_TREE: [&str; 5] = [
    "afkd-linear",
    "afkd-plugin.toml",
    "skills",
    "skills/linear",
    "skills/linear/SKILL.md",
];

/// Packs a finished release of plugin `name` at `version` the way the release workflows do:
/// one `afkd-linear/` holding the manifest (no `build`), the `+x` binary it names and
/// `skills/linear/SKILL.md`. Needs [`tar_available`].
fn finished_release(root: &Path, name: &str, version: &str) -> Vec<u8> {
    let pack = root.join(format!("pack-{}-{version}", name.replace('/', "_")));
    let tree = pack.join("afkd-linear");
    std::fs::create_dir_all(tree.join("skills/linear")).expect("mk the release tree");
    std::fs::write(
        tree.join("afkd-plugin.toml"),
        plugin_manifest(name, version),
    )
    .expect("write manifest");
    std::fs::write(tree.join("skills/linear/SKILL.md"), SKILL).expect("write skill");
    let exec = tree.join("afkd-linear");
    write_executable(&exec, "#!/bin/sh\nexec cat\n");
    let packed = Command::new("tar")
        .current_dir(&pack)
        .args(["czf", "release.tar.gz", "afkd-linear"])
        .status()
        .expect("run tar");
    assert!(packed.success(), "tar refused to pack the release");
    std::fs::read(pack.join("release.tar.gz")).expect("read the archive")
}

/// Every path under `dir`, relative and sorted, directories included.
fn tree_of(dir: &Path) -> Vec<String> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).expect("read dir").flatten() {
            let path = entry.path();
            let rel = path.strip_prefix(root).expect("under root");
            out.push(rel.to_string_lossy().into_owned());
            if path.is_dir() {
                walk(root, &path, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

/// Places plugin `name` as an older afkd left it after building from source: the manifest
/// at `version` still declaring `build = "touch <ran>"` with `source` at `recorded`, and
/// beside it the crate and its `target/`, the exec under it.
fn plant_legacy(home: &Path, name: &str, version: &str, recorded: &str, ran: &Path) -> PathBuf {
    let placed = plugins_root(home).join(name);
    std::fs::create_dir_all(placed.join("src")).expect("mk src");
    std::fs::create_dir_all(placed.join("target/release")).expect("mk target");
    let manifest = plugin_manifest(name, version)
        .replace(
            "source = \"https://github.com/example/afkd-linear\"",
            &format!("source = \"{recorded}\""),
        )
        .replace(
            "exec = \"afkd-linear\"",
            &format!(
                "build = \"touch {}\"\nexec = \"target/release/afkd-linear\"",
                ran.display()
            ),
        );
    std::fs::write(placed.join("afkd-plugin.toml"), manifest).expect("write manifest");
    std::fs::write(
        placed.join("Cargo.toml"),
        "[package]\nname = \"afkd-linear\"\n",
    )
    .expect("write Cargo.toml");
    std::fs::write(placed.join("src/main.rs"), "fn main() {}\n").expect("write main.rs");
    let exec = placed.join("target/release/afkd-linear");
    write_executable(&exec, "#!/bin/sh\nexec cat\n");
    placed
}

/// The `source` a placed plugin records, read off its manifest.
fn placed_source(home: &Path, name: &str) -> String {
    let manifest = std::fs::read_to_string(manifest_path(home, name)).expect("read manifest");
    manifest
        .lines()
        .find_map(|line| line.strip_prefix("source = \""))
        .and_then(|rest| rest.strip_suffix('"'))
        .expect("a source line")
        .to_owned()
}

/// A directory to stand for `PATH` with nothing on it: no `cargo`, no `rustc`, no `sh`.
fn empty_path(dir: &Path) -> String {
    let bare = dir.join("bare-path");
    std::fs::create_dir_all(&bare).expect("mk the empty PATH");
    bare.display().to_string()
}

#[test]
fn a_named_install_downloads_the_host_platform_archive_with_no_toolchain() {
    // The index lists the plugin at a `{platform}` URL; afkd fills in this host's
    // platform, downloads the finished archive and places it as it is, with no toolchain
    // on `PATH`. What lands is exactly the archive: manifest, binary, skill.
    if !tar_available() {
        eprintln!("SKIP: tar is not on PATH");
        return;
    }
    let dir = dir_with_config(NEUTRAL_CONFIG);
    let host = ReleaseHost::new();
    let template = host.url("/releases/linear/afkd-linear-{platform}.tar.gz");
    host.stock_index(&[("@acme/linear", template.clone())]);
    let asset = format!("/releases/linear/afkd-linear-{}.tar.gz", platform());
    host.stock(
        &asset,
        finished_release(dir.path(), "@acme/linear", "0.3.1"),
    );
    let index = host.url(INDEX_PATH);
    let bare = empty_path(dir.path());
    let env = [("AFKD_PLUGIN_INDEX_URL", index.as_str()), ("PATH", &bare)];

    let (out, err, code) = run_env(dir.path(), &["install", "@acme/linear"], &env);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(
        out.contains(&format!(
            "Installed @acme/linear 0.3.1 (provider) from {template}"
        )),
        "{out}"
    );
    let placed = plugins_root(dir.path()).join("@acme/linear");
    assert_eq!(
        tree_of(&placed),
        FINISHED_TREE,
        "only what it runs is placed"
    );
    let mode = std::fs::metadata(placed.join("afkd-linear"))
        .expect("stat the binary")
        .permissions()
        .mode();
    assert_eq!(mode & 0o111, 0o111, "the binary arrives runnable: {mode:o}");
    assert_eq!(
        (host.hits(INDEX_PATH), host.hits(&asset)),
        (1, 1),
        "one lookup, one download of this host's archive"
    );
    // The template is recorded, so `update` asks the same address for the next version.
    assert_eq!(
        listed_source(dir.path(), "@acme/linear").as_deref(),
        Some(template.as_str())
    );
    let (list, _, _) = run(dir.path(), &["plugins"]);
    assert!(
        list.contains(", skill linear "),
        "its skill is supplied: {list}"
    );
}

#[test]
fn a_platform_with_no_archive_is_refused_and_places_nothing() {
    // The release publishes archives for other platforms only. Named or as a URL, the
    // install fails with a sentence naming the plugin, this host's platform and the 404,
    // and nothing is placed.
    if !tar_available() {
        eprintln!("SKIP: tar is not on PATH");
        return;
    }
    let dir = dir_with_config(NEUTRAL_CONFIG);
    let host = ReleaseHost::new();
    let template = host.url("/releases/linear/afkd-linear-{platform}.tar.gz");
    host.stock_index(&[("@acme/linear", template.clone())]);
    host.stock(
        "/releases/linear/afkd-linear-riscv64-plan9.tar.gz",
        finished_release(dir.path(), "@acme/linear", "0.3.1"),
    );
    let index = host.url(INDEX_PATH);
    let env = [("AFKD_PLUGIN_INDEX_URL", index.as_str())];
    let filled = template.replace("{platform}", &platform());

    for word in ["@acme/linear", template.as_str()] {
        let (out, err, code) = run_env(dir.path(), &["install", word], &env);
        assert_eq!(code, Some(1), "{word}: {out}{err}");
        assert!(
            err.contains(&format!(
                "`{word}` publishes no archive for {}, this host's platform (GET {filled} \
                 answered HTTP 404); nothing was placed",
                platform()
            )),
            "{word}: {err}"
        );
        assert!(
            !plugins_root(dir.path()).exists(),
            "{word}: nothing is placed"
        );
        assert!(
            !staging_root(dir.path()).exists(),
            "{word}: staging is cleared"
        );
    }
    assert_eq!(host.hits(INDEX_PATH), 1, "only the name asked the index");
}

#[test]
fn installing_a_manifest_that_declares_build_is_refused() {
    // The install half through the CLI: a source whose manifest still declares
    // `build` is refused with the sentence saying why, the line never runs, and nothing is
    // placed.
    let dir = dir_with_config(NEUTRAL_CONFIG);
    let ran = dir.path().join("the build ran");
    plant_source(
        dir.path(),
        "linear",
        &with_build(&manifest(), &format!("touch {}", ran.display())),
    );
    let (out, err, code) = run(dir.path(), &["install", "sources/linear"]);
    assert_eq!(code, Some(1), "{out}{err}");
    assert!(err.contains(BUILD_REFUSAL), "{err}");
    assert!(!ran.exists(), "the declared build never ran");
    assert!(!plugins_root(dir.path()).exists(), "nothing is placed");
    assert!(!staging_root(dir.path()).exists());
}

#[test]
fn installs_a_plugin_whose_handle_type_is_cased_as_a_type() {
    // A handle type only has to start with a capital and hold a small letter (reference
    // §1.5): `Http_request` is neither `Ada_Case` nor `PascalCase`, and installs, and a config
    // names it as `linear.Http_request`. Renamed whole, so the handle, the slots' parameters
    // and the actions' `issue` parameters keep naming it.
    let renamed = manifest().replace("\"Issue\"", "\"Http_request\"");
    assert!(!renamed.contains("\"Issue\""), "every `Issue` is renamed");
    let dir = dir_with_config(NEUTRAL_CONFIG);
    plant_source(dir.path(), "linear", &renamed);
    let (out, err, code) = run(dir.path(), &["install", "sources/linear"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(
        out.contains("Installed @local/linear 0.3.1 (provider)"),
        "{out}"
    );
    assert_eq!(
        listed_version(dir.path(), "@local/linear").as_deref(),
        Some("0.3.1")
    );
    let config = holding_config().replace("linear.Issue", "linear.Http_request");
    assert!(
        config.contains("linear.Http_request"),
        "the config names it"
    );
    std::fs::write(daemon_afk(dir.path()), config).expect("write the config");
    let (out, err, code) = run(dir.path(), &["validate"]);
    assert_eq!(code, Some(0), "the config loads against it: {out}{err}");

    // The negative control, in a fresh dir: the same rename to a name in the constants' case
    // is refused for its case, not for a dangling type, and nothing is placed.
    let dir = dir_with_config(NEUTRAL_CONFIG);
    let loud = manifest().replace("\"Issue\"", "\"HTTP_REQUEST\"");
    assert!(!loud.contains("\"Issue\""), "every `Issue` is renamed");
    plant_source(dir.path(), "linear", &loud);
    let (out, err, code) = run(dir.path(), &["install", "sources/linear"]);
    assert_eq!(code, Some(1), "{out}{err}");
    assert!(
        err.contains(
            "declares handle type `HTTP_REQUEST`, which is not cased as a type; a type's name \
             starts with a capital and holds a small letter: name it `Http_Request`"
        ),
        "{err}"
    );
    assert!(!plugins_root(dir.path()).exists(), "nothing is placed");
    assert!(!staging_root(dir.path()).exists());
}

#[test]
fn updating_a_plugin_installed_as_source_lands_the_finished_release() {
    // An older afkd built this plugin from a source tarball, whose address is gone now
    // that the release is per platform. It still loads; `update`, with no toolchain on
    // `PATH`, looks its name up once, finds the template in the same release directory,
    // and lands the finished archive in place of the whole source tree. From then on it
    // updates from the recorded template and never asks the index again.
    if !tar_available() {
        eprintln!("SKIP: tar is not on PATH");
        return;
    }
    let dir = dir_with_config(NEUTRAL_CONFIG);
    let host = ReleaseHost::new();
    let ran = dir.path().join("the build ran");
    let recorded = host.url("/releases/afkd-linear.tar.gz");
    plant_legacy(dir.path(), "@acme/linear", "0.3.1", &recorded, &ran);
    assert_eq!(
        listed_version(dir.path(), "@acme/linear").as_deref(),
        Some("0.3.1"),
        "a placed manifest declaring `build` still loads"
    );

    let template = host.url("/releases/afkd-linear-{platform}.tar.gz");
    host.stock_index(&[("@acme/linear", template.clone())]);
    let asset = format!("/releases/afkd-linear-{}.tar.gz", platform());
    host.stock(
        &asset,
        finished_release(dir.path(), "@acme/linear", "0.4.0"),
    );
    let index = host.url(INDEX_PATH);
    let bare = empty_path(dir.path());
    let env = [("AFKD_PLUGIN_INDEX_URL", index.as_str()), ("PATH", &bare)];

    let (out, err, code) = run_env(dir.path(), &["update", "@acme/linear"], &env);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("@acme/linear: 0.3.1 → 0.4.0"), "{out}");
    assert!(!ran.exists(), "the old `build` line never ran");
    let placed = plugins_root(dir.path()).join("@acme/linear");
    assert_eq!(
        tree_of(&placed),
        FINISHED_TREE,
        "the source tree is gone; what lands is exactly the archive"
    );
    assert_eq!(placed_source(dir.path(), "@acme/linear"), template);
    assert_eq!(
        (
            host.hits(INDEX_PATH),
            host.hits("/releases/afkd-linear.tar.gz")
        ),
        (1, 0),
        "one lookup, and the dead address is never asked"
    );

    host.stock(
        &asset,
        finished_release(dir.path(), "@acme/linear", "0.5.0"),
    );
    let (out, err, code) = run_env(dir.path(), &["update", "@acme/linear"], &env);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("@acme/linear: 0.4.0 → 0.5.0"), "{out}");
    assert_eq!(
        host.hits(INDEX_PATH),
        1,
        "a finished plugin updates from its recorded template alone"
    );
}

#[test]
fn a_legacy_update_never_follows_the_index_out_of_its_release_directory() {
    // The bound on that one lookup: an index entry pointing anywhere but the recorded URL's
    // own release directory — another path on the same host, or another host — is ignored,
    // the decoy is never fetched, and the recorded source is followed. Here its author now
    // ships finished at the old address, so the update still advances, from there.
    if !tar_available() {
        eprintln!("SKIP: tar is not on PATH");
        return;
    }
    let elsewhere = ReleaseHost::new();
    for decoy_host in ["same", "other"] {
        let dir = dir_with_config(NEUTRAL_CONFIG);
        let host = ReleaseHost::new();
        let ran = dir.path().join("the build ran");
        let old = "/releases/linear/afkd-linear.tar.gz";
        let recorded = host.url(old);
        plant_legacy(dir.path(), "@acme/linear", "0.3.1", &recorded, &ran);
        host.stock(old, finished_release(dir.path(), "@acme/linear", "0.4.0"));

        let decoy = format!("/decoy/afkd-linear-{}.tar.gz", platform());
        let decoy_at = match decoy_host {
            "same" => &host,
            _ => &elsewhere,
        };
        decoy_at.stock(
            &decoy,
            finished_release(dir.path(), "@acme/linear", "0.9.0"),
        );
        host.stock_index(&[(
            "@acme/linear",
            decoy_at.url("/decoy/afkd-linear-{platform}.tar.gz"),
        )]);
        let index = host.url(INDEX_PATH);
        let env = [("AFKD_PLUGIN_INDEX_URL", index.as_str())];

        let (out, err, code) = run_env(dir.path(), &["update", "@acme/linear"], &env);
        assert_eq!(code, Some(0), "{decoy_host}: {out}{err}");
        assert!(
            out.contains("@acme/linear: 0.3.1 → 0.4.0"),
            "{decoy_host}: {out}"
        );
        assert_eq!(placed_source(dir.path(), "@acme/linear"), recorded);
        assert!(
            !ran.exists(),
            "{decoy_host}: the old `build` line never ran"
        );
        assert_eq!(host.hits(INDEX_PATH), 1, "{decoy_host}");
        assert_eq!(
            host.hits(&decoy),
            0,
            "{decoy_host}: the decoy is never fetched"
        );
    }
    assert_eq!(elsewhere.total(), 0, "the other host is never asked");
}

#[test]
fn a_legacy_update_from_a_path_or_git_never_touches_the_index() {
    // The other half of the bound: a plugin an older afkd installed as source from a path
    // or a git URL is never looked up, however its manifest reads, so the index cannot hand
    // a private plugin to whoever later publishes its name. Installing from a path or a git
    // URL asks it nothing either; only a bare name does.
    if !git_available() || !tar_available() {
        eprintln!("SKIP: git or tar is not on PATH");
        return;
    }
    let dir = dir_with_config(NEUTRAL_CONFIG);
    let host = ReleaseHost::new();
    let ran = dir.path().join("the build ran");
    host.stock(
        &format!("/decoy/afkd-linear-{}.tar.gz", platform()),
        finished_release(dir.path(), "@acme/pager", "0.9.0"),
    );
    let decoy = host.url("/decoy/afkd-linear-{platform}.tar.gz");
    host.stock_index(&[
        ("@acme/linear", decoy.clone()),
        ("@acme/jira", decoy.clone()),
        ("@acme/pager", decoy.clone()),
    ]);
    let index = host.url(INDEX_PATH);
    let env = [("AFKD_PLUGIN_INDEX_URL", index.as_str())];

    let linear = plant_source(
        dir.path(),
        "linear",
        &plugin_manifest("@acme/linear", "0.4.0"),
    );
    let jira = plant_source(dir.path(), "jira", &plugin_manifest("@acme/jira", "0.4.0"));
    git_init_repo(&jira);
    let jira_url = format!("file://{}", jira.display());
    plant_legacy(
        dir.path(),
        "@acme/linear",
        "0.3.1",
        &linear.display().to_string(),
        &ran,
    );
    plant_legacy(dir.path(), "@acme/jira", "0.3.1", &jira_url, &ran);

    let (out, err, code) = run_env(dir.path(), &["update"], &env);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("@acme/linear: 0.3.1 → 0.4.0"), "{out}");
    assert!(out.contains("@acme/jira: 0.3.1 → 0.4.0"), "{out}");
    assert!(!ran.exists(), "the old `build` lines never ran");
    assert_eq!(host.total(), 0, "neither legacy plugin asked the index");

    let pager = plant_source(
        dir.path(),
        "pager",
        &plugin_manifest("@acme/pager", "0.1.0"),
    );
    let pager_git = dir.path().join("pager.git");
    copy_into(&pager, &pager_git);
    git_init_repo(&pager_git);
    for word in [
        pager.display().to_string(),
        format!("file://{}", pager_git.display()),
    ] {
        let (out, err, code) = run_env(dir.path(), &["install", &word], &env);
        assert_eq!(code, Some(0), "{word}: {out}{err}");
        let (out, err, code) = run_env(dir.path(), &["uninstall", "@acme/pager"], &env);
        assert_eq!(code, Some(0), "{word}: {out}{err}");
        assert_eq!(host.total(), 0, "installing {word} asked the index");
    }
    let (out, err, code) = run_env(dir.path(), &["install", "@acme/pager"], &env);
    assert_eq!(code, Some(0), "{out}{err}");
    assert_eq!(host.hits(INDEX_PATH), 1, "a bare name asks the index once");
}

// ---- A plugin whose manifest this afkd refuses ------------------------------------------
//
// After a type was renamed, every installed manifest still writing the old one is refused by
// discovery. The plugin is still *installed*, by its directory, so `install` says so and
// `update` restores it rather than answering that no such plugin exists. A manifest that
// cannot be read at all records no source, so only a name the operator typed to `update` goes
// to the index; a bare sweep reports the plugin instead.

/// Rewrites the placed manifest of `name` so this afkd refuses it: the setting type `string`,
/// which only `str` replaced.
fn refuse_placed_manifest(dir: &Path, name: &str) -> PathBuf {
    let path = plugins_root(dir).join(name).join("afkd-plugin.toml");
    let text = std::fs::read_to_string(&path).expect("read the placed manifest");
    let refused = text.replace("type = \"str\"", "type = \"string\"");
    assert_ne!(refused, text, "the fixture has a `str` to turn");
    std::fs::write(&path, refused).expect("rewrite the placed manifest");
    path
}

#[test]
fn a_plugin_whose_manifest_does_not_load_is_listed_kept_by_install_and_restored_by_update() {
    // The whole brief at the real binary: `plugins` lists it with the error, `install` still
    // refuses and points at `update`, and `update` replaces it from the source its old
    // manifest records — read for that line alone — without asking the index, which is up
    // and listing the name at a decoy the whole time.
    let dir = dir_with_config(NEUTRAL_CONFIG);
    let host = ReleaseHost::new();
    host.stock_index(&[("@local/linear", host.url("/decoy/linear.tar.gz"))]);
    let index = host.url(INDEX_PATH);
    let env = [("AFKD_PLUGIN_INDEX_URL", index.as_str())];
    let source = plant_source(dir.path(), "linear", &manifest());
    let (out, err, code) = run_env(dir.path(), &["install", "sources/linear"], &env);
    assert_eq!(code, Some(0), "{out}{err}");
    let placed = refuse_placed_manifest(dir.path(), "@local/linear");

    // Listed, with the reason on stderr and exit 1.
    let (out, err, code) = run_env(dir.path(), &["plugins"], &env);
    assert_eq!(code, Some(1), "{out}{err}");
    assert!(
        out.contains("afkd: 1 plugin installed, 1 does not load"),
        "{out}"
    );
    assert!(
        out.lines()
            .any(|line| line.split_whitespace().next() == Some("@local/linear")),
        "its row is listed: {out}"
    );
    assert!(!out.contains("no plugins installed"), "{out}");
    assert!(
        err.contains(&placed.display().to_string()) && err.contains("string"),
        "stderr names the manifest and the refusal: {err}"
    );

    // Still installed, by its directory.
    let (out, err, code) = run_env(dir.path(), &["install", "sources/linear"], &env);
    assert_eq!(code, Some(1), "{out}{err}");
    assert!(err.contains("already installed"), "{err}");
    assert!(err.contains("afkd update @local/linear"), "{err}");

    // Restored from the source its refused manifest records.
    edit_source(&source, &plugin_manifest("linear", "0.4.0"));
    let (out, err, code) = run_env(dir.path(), &["update", "@local/linear"], &env);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("@local/linear: did not load → 0.4.0"), "{out}");
    let (out, err, code) = run_env(dir.path(), &["plugins"], &env);
    assert_eq!(code, Some(0), "{out}{err}");
    assert_eq!(
        listed_version(dir.path(), "@local/linear").as_deref(),
        Some("0.4.0")
    );
    assert!(!staging_root(dir.path()).exists());
    // The negative control: a source that can be read never asks the index.
    assert_eq!(host.total(), 0, "the index was never asked");
}

#[test]
fn a_manifest_that_cannot_be_read_is_restored_through_the_index_by_name_and_never_by_a_sweep() {
    // Not even a `source` can be read from garbage. A bare sweep fails the plugin with the
    // hint and leaves it, never asking the index; `afkd update NAME` is the operator naming it,
    // as `afkd install NAME` would, so its name goes through the index once more than the
    // install did.
    if !tar_available() {
        eprintln!("SKIP: tar is not on PATH");
        return;
    }
    let dir = dir_with_config(NEUTRAL_CONFIG);
    let host = ReleaseHost::new();
    let template = host.url("/releases/linear/afkd-linear-{platform}.tar.gz");
    host.stock_index(&[("@acme/linear", template)]);
    let asset = format!("/releases/linear/afkd-linear-{}.tar.gz", platform());
    host.stock(
        &asset,
        finished_release(dir.path(), "@acme/linear", "0.3.1"),
    );
    let index = host.url(INDEX_PATH);
    let env = [("AFKD_PLUGIN_INDEX_URL", index.as_str())];
    let (out, err, code) = run_env(dir.path(), &["install", "@acme/linear"], &env);
    assert_eq!(code, Some(0), "{out}{err}");
    assert_eq!(host.hits(INDEX_PATH), 1);

    let placed = plugins_root(dir.path()).join("@acme/linear/afkd-plugin.toml");
    let garbage = "this is not toml at all {{{";
    std::fs::write(&placed, garbage).expect("overwrite the manifest");
    host.stock(
        &asset,
        finished_release(dir.path(), "@acme/linear", "0.4.0"),
    );

    // The sweep reports it and asks nothing.
    let (out, err, code) = run_env(dir.path(), &["update"], &env);
    assert_eq!(code, Some(1), "{out}{err}");
    assert!(
        err.lines().any(|line| {
            line.starts_with("afkd update: @acme/linear:")
                && line.contains("afkd update @acme/linear")
        }),
        "{err}"
    );
    assert!(out.contains("1 failed"), "{out}");
    assert_eq!(host.hits(INDEX_PATH), 1, "a sweep never asks the index");
    assert_eq!(
        std::fs::read_to_string(&placed).expect("read the manifest"),
        garbage
    );

    // Typed by name, it is restored through the index.
    let (out, err, code) = run_env(dir.path(), &["update", "@acme/linear"], &env);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("@acme/linear: did not load → 0.4.0"), "{out}");
    assert_eq!(host.hits(INDEX_PATH), 2, "its name went through the index");
    assert_eq!(
        listed_version(dir.path(), "@acme/linear").as_deref(),
        Some("0.4.0")
    );
    assert!(!staging_root(dir.path()).exists());
}

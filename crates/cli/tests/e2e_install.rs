//! End-to-end `afkd install` / `update` / `uninstall` against the **real binary**
//! (ADR-0082 §10/§11): a controlled `$HOME`, a source on disk or on loopback, and the three
//! surfaces that have to agree afterwards — the listing, `validate`, and the placed tree.
//!
//! `e2e_plugins.rs` hand-places a plugin and asks whether discovery finds it; this suite
//! drives the verbs that do the placing.
//!
//! Every leg is hermetic. The tarball leg is served by a one-shot `TcpListener` on
//! `127.0.0.1:0`, and every other source is a path on disk, so nothing reaches a network
//! and this suite is green on a blocked runner.
//!
//! Each positive assertion carries its **negative control** — the same invocation with the
//! thing under test removed still fails — which is the house rule for a claim about an
//! absence.
//!
//! The plugins are proto 2 and the configs v2 (lang-v2 §16): a config imports what it uses,
//! and the in-use refusals read what it uses — a service on a plugin's trigger kind, and a
//! file that imports a conf pack.

mod common;

use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use common::*;

/// `(stdout, stderr, code)` of one subcommand run under `dir`, with `$HOME` pinned there.
fn run(dir: &Path, args: &[&str]) -> (String, String, Option<i32>) {
    let out = run_subcommand_args(dir, args);
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code(),
    )
}

/// A config that imports no plugin — the neutral background most of these tests want,
/// since the in-use refusal is a separate leg with its own config.
const NEUTRAL_CONFIG: &str =
    "import \"core\"; import \"core:manual\"\n\nnoop :: service(manual) {\n  on_run(run: core.Run) {\n    $ true\n  }\n}\n";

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

/// Plant a plugin **source** tree at `<root>/sources/<name>`: a manifest and the `+x`
/// executable it names. What an author's checkout looks like, and what `install` is pointed
/// at.
fn plant_source(root: &Path, name: &str, manifest_body: &str) -> PathBuf {
    let home = root.join("sources").join(name);
    std::fs::create_dir_all(&home).expect("mk source dir");
    std::fs::write(home.join("afkd-plugin.toml"), manifest_body).expect("write manifest");
    let exec = home.join("afkd-linear");
    std::fs::write(&exec, "#!/bin/sh\nexec cat\n").expect("write exec");
    std::fs::set_permissions(&exec, std::fs::Permissions::from_mode(0o755)).expect("+x");
    home
}

/// Re-write a planted source's manifest — how a test makes an update have something to do.
fn edit_source(source: &Path, manifest_body: &str) {
    std::fs::write(source.join("afkd-plugin.toml"), manifest_body).expect("rewrite manifest");
}

/// The version `afkd plugins` reports for `name`, or `None` when it lists no such plugin.
fn listed_version(dir: &Path, name: &str) -> Option<String> {
    let (out, _, _) = run(dir, &["plugins"]);
    out.lines()
        .find(|line| line.split_whitespace().next() == Some(name))
        .and_then(|line| line.split_whitespace().nth(1).map(str::to_string))
}

/// The `SOURCE` cell `afkd plugins` reports for `name` — the last column, so it survives a
/// `SUPPLIES` cell holding a comma-separated list.
fn listed_source(dir: &Path, name: &str) -> Option<String> {
    let (out, _, _) = run(dir, &["plugins"]);
    out.lines()
        .find(|line| line.split_whitespace().next() == Some(name))
        .and_then(|line| line.split_whitespace().last().map(str::to_string))
}

/// The staging root a verb works in — absent between verbs, and the thing every
/// "nothing was half-placed" assertion checks alongside the plugins root.
fn staging_root(home: &Path) -> PathBuf {
    config_dir(home).join(".plugin-staging")
}

#[test]
fn installs_from_a_local_path_and_records_the_source_it_resolved() {
    // The source is named **relatively** from the run's cwd, so the canonicalisation the
    // recorded source depends on is actually exercised: a verbatim record would leave
    // `update` resolving against whatever directory it was run from.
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

/// Plant the shared `linear` source under `root` and pack it as a forge would serve it —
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
/// hermetically in `crates/app/src/fetch.rs`; `tar` here only *builds* the fixture.
fn tar_available() -> bool {
    Command::new("tar")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Copy `src` onto `dst`, recursively — the fixture's own copier, so the archive is built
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

/// Serve `body` once as `/<leaf>` on a loopback port, and hand back the URL plus the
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
    let dir = dir_with_config(NEUTRAL_CONFIG);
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
}

// --- in use: `update` and `uninstall` refuse a plugin the config uses ------------------
//
// Each refusal is asserted by its exact sentence, so the wording an operator reads is
// pinned here and in `docs/cli.md` alike. A trigger kind is held by the service on it, and
// a conf pack by the file that imports it.

/// The sentence a refusal names `cards` with, holding `@local/linear`'s trigger kind.
const CARDS_HOLDS_LINEAR: &str = "trigger linear is held by service cards";

/// A config that holds `@local/linear`: `cards` runs on its trigger kind, inside a sandbox,
/// through a proc — a realistic whole rather than a bare `service(linear)` line.
fn holding_config() -> String {
    r#"import "core"

import "@local/linear"

locked :: sandbox {
  network none
}

deep :: proc(run: core.Run) {
  $ echo deep
}

cards :: service(linear) {
  api_key "lin_api_abc123"
  team    "media"
  sandbox locked

  on_run(run: core.Run, issue: linear.Issue) {
    deep(run)
  }
}
"#
    .to_string()
}

#[test]
fn update_refuses_while_a_service_names_the_trigger_kind() {
    // Exit 1, the holder named, and the plugin still installed at the
    // version it was.
    let dir = dir_with_config(NEUTRAL_CONFIG);
    let source = plant_source(dir.path(), "linear", &manifest());
    let (out, err, code) = run(dir.path(), &["install", "sources/linear"]);
    assert_eq!(code, Some(0), "{out}{err}");
    edit_source(&source, &plugin_manifest("linear", "0.4.0"));

    // The negative control: with the neutral config the same update advances.
    let (out, err, code) = run(dir.path(), &["update", "@local/linear"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert_eq!(
        listed_version(dir.path(), "@local/linear").as_deref(),
        Some("0.4.0")
    );

    // …and once the config runs a service on the kind, it does not.
    std::fs::write(daemon_afkd(dir.path()), holding_config()).expect("write the config");
    let (out, err, code) = run(dir.path(), &["validate"]);
    assert_eq!(
        code,
        Some(0),
        "the holding config is a valid one: {out}{err}"
    );
    edit_source(&source, &plugin_manifest("linear", "0.5.0"));
    let (out, err, code) = run(dir.path(), &["update", "@local/linear"]);
    assert_eq!(code, Some(1), "{out}{err}");
    assert!(
        err.contains(&format!(
            "afkd update: @local/linear: refused — {CARDS_HOLDS_LINEAR}"
        )),
        "the refusal names the kind and the service that holds it: {err}"
    );
    assert_eq!(
        listed_version(dir.path(), "@local/linear").as_deref(),
        Some("0.4.0"),
        "a refused update leaves the plugin exactly where it was"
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

    std::fs::write(daemon_afkd(dir.path()), NEUTRAL_CONFIG).expect("rewrite the config");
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
        edit_source(source, &plugin_manifest(name, "0.4.0"));
    }
    // Only `linear` is imported and used by the config — `notify` and `pager` declare a
    // kind of the very same name, which under their own leaves is a different kind.
    std::fs::write(daemon_afkd(dir.path()), holding_config()).expect("write the config");

    let (out, err, code) = run(dir.path(), &["update"]);
    assert_eq!(
        code,
        Some(1),
        "a sweep that refused anything is exit 1: {out}{err}"
    );
    assert!(
        err.contains(&format!(
            "afkd update: @local/linear: refused — {CARDS_HOLDS_LINEAR}"
        )),
        "…naming the kind and the service: {err}"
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

/// Plant a `companion` source tree at `<root>/sources/web`.
fn plant_companion(root: &Path, version: &str) -> PathBuf {
    let home = root.join("sources").join("web");
    std::fs::create_dir_all(home.join("bin")).expect("mk source");
    std::fs::write(home.join("afkd-plugin.toml"), companion_manifest(version)).expect("manifest");
    let exec = home.join("bin").join("afkd-web");
    std::fs::write(&exec, "#!/bin/sh\necho the web companion\n").expect("exec");
    std::fs::set_permissions(&exec, std::fs::Permissions::from_mode(0o755)).expect("+x");
    home
}

#[test]
fn a_companion_is_installed_and_uninstalled_with_nothing_placed_on_path() {
    // `install` puts **nothing** in
    // `~/.local/bin`, which afkd no longer writes to at all (ADR-0082 §10/§12) — installing
    // a companion is what runs it (lang-v2 §16.1), not a command on `PATH`.
    let dir = dir_with_config(NEUTRAL_CONFIG);
    plant_companion(dir.path(), "1.0.0");

    let (out, err, code) = run(dir.path(), &["install", "sources/web"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(
        out.contains("Installed @local/web 1.0.0 (companion)"),
        "{out}"
    );
    // Installing is what runs it (lang-v2 §16.1), so the hint points at its settings file
    // (§16.4) rather than at a `plugin` block, which a v2 config has none of.
    assert!(
        out.contains(
            "\n  → the daemon runs it from its next start or reload, configured by \
             plugins/@local/web.afkd\n"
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
    let dir = dir_with_config(NEUTRAL_CONFIG);
    let source = plant_source(dir.path(), "linear", &manifest());
    let (out, err, code) = run(dir.path(), &["install", "sources/linear"]);
    assert_eq!(code, Some(0), "{out}{err}");
    let placed = plugins_root(dir.path()).join("@local/linear");
    let before = std::fs::read(placed.join("afkd-plugin.toml")).expect("read");

    // The source bumps its version and then fails its build — so the update gets all the
    // way to the last step before it aborts.
    edit_source(
        &source,
        &plugin_manifest("linear", "0.4.0").replace(
            "exec = \"afkd-linear\"",
            "exec = \"afkd-linear\"\nbuild = \"echo half way; exit 3\"",
        ),
    );

    let (out, err, code) = run(dir.path(), &["update", "@local/linear"]);
    assert_eq!(code, Some(1), "{out}{err}");
    assert!(err.contains("exit 3"), "{err}");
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

/// Plant a **conf-pack** source tree at `<root>/sources/notes`: a manifest and the two
/// `.afkd` files that are its whole payload. No executable — that is the shape.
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
    // The pack's files land where `import "@local/notes"` loads them from, and a config that
    // writes that line loads and validates.
    let dir = dir_with_config(NEUTRAL_CONFIG);
    plant_conf_pack(dir.path());
    let conf = daemon_afkd(dir.path());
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
        out.contains("plugins/@local/notes/services.afkd"),
        "the pack's files are among those checked: {out}{err}"
    );

    // …and the files are genuinely READ, not merely present: a fault planted in one of them
    // surfaces at THAT file's own path.
    let broken = placed.join("services.afkd");
    std::fs::write(&broken, format!("{}frobnicate yes\n", CONF_PACK_FILES[1].1))
        .expect("break the file");
    let (out, err, code) = run(dir.path(), &["validate"]);
    let card = format!("{out}{err}");
    assert_eq!(code, Some(1), "{card}");
    assert!(
        card.contains("plugins/@local/notes/services.afkd:"),
        "the fault locates at the pack's file itself: {card}"
    );
}

#[test]
fn uninstall_refuses_while_a_file_imports_the_pack() {
    // Each round: the refusal names the importing file and its line; the pack is still
    // installed; and `validate` still exits 0 — the refusal left the config loadable,
    // which is the guarantee.
    let dir = dir_with_config(NEUTRAL_CONFIG);
    plant_conf_pack(dir.path());
    let (out, err, code) = run(dir.path(), &["install", "sources/notes"]);
    assert_eq!(code, Some(0), "{out}{err}");

    let conf = daemon_afkd(dir.path());
    let package = config_dir(dir.path()).join("ops").join("ops.afkd");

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
                "import \"core\"; import \"core:manual\"\n\nimport \"@local/notes\"\n\n\
                 standup :: service(manual) {\n  on_run(run: core.Run) {\n    \
                 notes.scribe <- \"write up the standup\"\n  }\n}\n",
            ),
            package.as_path(),
            3,
        ),
    ];

    for (label, entry, ops, importer, line) in rounds {
        std::fs::write(&conf, &entry).expect("write the config");
        match ops {
            Some(text) => write_sibling(dir.path(), "ops/ops.afkd", text),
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
        assert!(
            err.contains(&format!(
                "afkd uninstall: plugin `@local/notes` is a conf pack the config still \
                 imports — {at}; take the `import` out first, then try again"
            )),
            "{label}: the refusal must name {at:?}: {err}"
        );
        if importer != conf.as_path() {
            assert!(
                !err.contains(&format!("{}:", conf.display())),
                "{label}: the refusal names the importing file, not the entry that led \
                 there: {err}"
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

#[test]
fn usage_and_exit_codes_follow_the_documented_table() {
    // 2 for a usage error, 1 for a fault, and no new code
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

/// `manifest_body` with a `build` line declared.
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
    // The negative control for the terminal test above: an install, with a build long
    // enough for the spinner to have turned, draws nothing once stderr is a pipe.
    let dir = dir_with_config(NEUTRAL_CONFIG);
    plant_source(dir.path(), "linear", &with_build(&manifest(), "sleep 1"));

    let (out, err, code) = run(dir.path(), &["install", "sources/linear"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("Installed @local/linear 0.3.1"), "{out}");
    assert!(
        err.is_empty(),
        "stderr is a pipe, so nothing is drawn: {err:?}"
    );
}

//! End-to-end `afkd install` / `update` / `uninstall` against the **real binary**
//! (ADR-0082 §10/§11): a controlled `$HOME`, a source on disk or on loopback, and the three
//! surfaces that have to agree afterwards — the listing, `validate`, and the placed tree.
//!
//! `e2e_plugins.rs` hand-places a plugin and asks whether discovery finds it; this suite
//! drives the verbs that do the placing.
//!
//! Every leg is hermetic. The git leg clones a `file://` URL at a repository the test just
//! made — `git clone` treats it as a real remote, and nothing leaves the box. The tarball
//! leg is served by a one-shot `TcpListener` on `127.0.0.1:0`. Neither reaches a network,
//! so this suite is green on a blocked runner.
//!
//! Each positive assertion carries its **negative control** — the same invocation with the
//! thing under test removed still fails — which is the house rule for a claim about an
//! absence.
//!
//! The plugins are proto 2 and the configs v2 (lang-v2 §16): a config imports what it uses,
//! and the in-use refusals read what it uses — a service on a plugin's trigger kind, an
//! agent on its worker kind a service reaches, and a file that imports a conf pack.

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

/// [`run`] with extra environment — the `PATH`-scrubbed toolchain legs need it.
fn run_with_env(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> (String, String, Option<i32>) {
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

/// A `daemon.afkd` that imports `@local/linear` and runs `cards` on its main trigger kind,
/// sending each issue to a `claude` agent — a config that genuinely uses the plugin, not
/// one that merely names it.
const CONFIG_USING_LINEAR: &str = r#"import "core"; import "vendor:claude"

import "@local/linear"

coder :: agent(claude) {
  timeout 30m
}

cards :: service(linear) {
  api_key       "lin_api_abc123"
  team          "media"
  poll_interval 2m
  label         [ "bug" ]

  on_run(run: core.Run, issue: linear.Issue) {
    coder <- "triage #{issue.key}"
  }
}
"#;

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

/// Assert that a failed verb left the tree exactly as it was: no plugin of that name, and
/// no staging tree.
fn nothing_was_placed(home: &Path, name: &str) {
    assert!(
        !plugins_root(home).join(name).exists(),
        "{name} reached the plugins root despite the failure"
    );
    assert!(
        !staging_root(home).exists(),
        "a staging tree survived the failure at {}",
        staging_root(home).display()
    );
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

#[test]
fn a_placed_plugin_resolves_as_a_kind() {
    let dir = dir_with_config(CONFIG_USING_LINEAR);
    plant_source(dir.path(), "linear", &manifest());

    // The negative control first: with nothing installed the same config is refused.
    let (out, err, code) = run(dir.path(), &["validate"]);
    assert_eq!(code, Some(1), "without the plugin: {out}{err}");
    assert!(
        format!("{out}{err}").contains("plugin \"@local/linear\" is not installed"),
        "{out}{err}"
    );

    let (out, err, code) = run(dir.path(), &["install", "sources/linear"]);
    assert_eq!(code, Some(0), "{out}{err}");

    let (out, err, code) = run(dir.path(), &["validate"]);
    assert_eq!(code, Some(0), "with the plugin installed: {out}{err}");
    assert!(out.contains("valid"), "{out}{err}");
}

#[test]
fn installs_from_a_git_url() {
    // A repository the test just made, cloned over `file://`,
    // which `git clone` treats as a real remote.
    if !git_available() {
        eprintln!("SKIP: git is not on PATH");
        return;
    }
    let dir = dir_with_config(NEUTRAL_CONFIG);
    let source = plant_source(dir.path(), "linear", &manifest());
    git_repo(&source);
    let url = format!("file://{}", source.display());

    let (out, err, code) = run(dir.path(), &["install", &url]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert_eq!(
        listed_version(dir.path(), "@local/linear").as_deref(),
        Some("0.3.1")
    );
    assert_eq!(
        listed_source(dir.path(), "@local/linear").as_deref(),
        Some(url.as_str()),
        "a URL is recorded exactly as it was typed"
    );

    let placed = plugins_root(dir.path()).join("@local/linear");
    assert!(
        !placed.join(".git").exists(),
        "a checkout must not be carried into the operator's config directory"
    );
    assert!(placed.join("afkd-linear").is_file());

    // The negative control: a `file://` URL at a directory that is not a repository fails
    // with git's own words, and places nothing.
    let bare = dir.path().join("sources").join("not-a-repo");
    std::fs::create_dir_all(&bare).expect("mk");
    let (out, err, code) = run(
        dir.path(),
        &["install", &format!("file://{}", bare.display())],
    );
    assert_eq!(code, Some(1), "{out}{err}");
    assert!(
        err.contains("git clone"),
        "the fault names the clone: {err}"
    );
}

#[test]
fn installs_from_a_tarball_url() {
    // A real `.tar.gz` served once over loopback, with the one
    // wrapper directory every forge's archive endpoint produces.
    if !tar_available() {
        eprintln!("SKIP: tar is not on PATH");
        return;
    }
    let dir = dir_with_config(NEUTRAL_CONFIG);
    let body = linear_tarball(dir.path());

    let (url, server) = serve_once("linear-0.3.1.tar.gz", body);
    let (out, err, code) = run(dir.path(), &["install", &url]);
    let _ = server.join();
    assert_eq!(code, Some(0), "{out}{err}");

    assert_eq!(
        listed_version(dir.path(), "@local/linear").as_deref(),
        Some("0.3.1")
    );
    assert_eq!(
        listed_source(dir.path(), "@local/linear").as_deref(),
        Some(url.as_str()),
        "a URL is recorded verbatim, archive or not"
    );
    let placed = plugins_root(dir.path()).join("@local/linear");
    assert!(
        placed.join("afkd-plugin.toml").is_file(),
        "the wrapper directory is stepped through, not placed"
    );
    assert!(!placed.join(".git").exists());
    assert!(!placed.join("linear-0.3.1").exists());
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

#[test]
fn update_of_a_current_plugin_is_a_no_op_success() {
    // A source edited without
    // a version bump does not advance, and the placed tree is not touched at all.
    let dir = dir_with_config(NEUTRAL_CONFIG);
    let source = plant_source(dir.path(), "linear", &manifest());
    let (out, err, code) = run(dir.path(), &["install", "sources/linear"]);
    assert_eq!(code, Some(0), "{out}{err}");

    let placed = plugins_root(dir.path()).join("@local/linear");
    let before = std::fs::read(placed.join("afkd-plugin.toml")).expect("read");
    // The source gains a file but keeps its version — the documented surprise.
    std::fs::write(source.join("NEW.md"), "# not yet released\n").expect("write");

    let (out, err, code) = run(dir.path(), &["update"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("already current at 0.3.1"), "{out}");
    assert!(out.contains("1 already current"), "{out}");
    assert_eq!(
        std::fs::read(placed.join("afkd-plugin.toml")).expect("re-read"),
        before,
        "an already-current plugin's tree is not touched"
    );
    assert!(
        !placed.join("NEW.md").exists(),
        "…and the un-bumped edit is deliberately not picked up"
    );
    assert!(!staging_root(dir.path()).exists());
}

#[test]
fn update_of_a_source_that_renamed_itself_is_refused_and_spares_the_other_plugin() {
    // A source an author renamed is a *different* plugin. Advancing it would write under a
    // name this verb was never asked about, and the swap would take out whatever is
    // installed there — so the fixture puts a real plugin at that name, to be spared.
    //
    // Both plugins are `companion`s, the shape that declares **no kinds**, so nothing but
    // the rename guard stands between the sweep and the clobber.
    let dir = dir_with_config(NEUTRAL_CONFIG);
    plant_named_companion(dir.path(), "web", "1.0.0");
    plant_named_companion(dir.path(), "docs", "2.0.0");
    for name in ["web", "docs"] {
        let (out, err, code) = run(dir.path(), &["install", &format!("sources/{name}")]);
        assert_eq!(code, Some(0), "installing {name}: {out}{err}");
    }
    // `web`'s source is now `docs` 9.9.9 — the shape that would clobber.
    edit_source(
        &dir.path().join("sources").join("web"),
        &named_companion_manifest("docs", "9.9.9"),
    );

    let (out, err, code) = run(dir.path(), &["update", "@local/web"]);
    assert_eq!(code, Some(1), "{out}{err}");
    assert!(
        err.contains("declares plugin `@local/docs`, not `@local/web`"),
        "{err}"
    );

    assert_eq!(
        listed_version(dir.path(), "@local/web").as_deref(),
        Some("1.0.0"),
        "the plugin that was asked about is untouched"
    );
    assert_eq!(
        listed_version(dir.path(), "@local/docs").as_deref(),
        Some("2.0.0"),
        "and the plugin that shares the declared name is not overwritten"
    );
    assert!(!staging_root(dir.path()).exists());
}

/// The [`companion_manifest`] fixture under an arbitrary name, for the pair of companions
/// the rename guard is driven over.
fn named_companion_manifest(name: &str, version: &str) -> String {
    companion_manifest(version).replace("name = \"web\"", &format!("name = \"{name}\""))
}

/// Plant a `companion` source tree at `<root>/sources/<name>`.
fn plant_named_companion(root: &Path, name: &str, version: &str) -> PathBuf {
    let home = root.join("sources").join(name);
    std::fs::create_dir_all(home.join("bin")).expect("mk source");
    std::fs::write(
        home.join("afkd-plugin.toml"),
        named_companion_manifest(name, version),
    )
    .expect("manifest");
    let exec = home.join("bin").join("afkd-web");
    std::fs::write(&exec, format!("#!/bin/sh\necho the {name} companion\n")).expect("exec");
    std::fs::set_permissions(&exec, std::fs::Permissions::from_mode(0o755)).expect("+x");
    home
}

#[test]
fn update_of_a_name_that_is_not_installed_is_a_named_failure() {
    // An unknown name is `uninstall`'s own fault and hint, not a second
    // vocabulary for the same mistake.
    let dir = dir_with_config(NEUTRAL_CONFIG);
    plant_source(dir.path(), "linear", &manifest());
    let (out, err, code) = run(dir.path(), &["install", "sources/linear"]);
    assert_eq!(code, Some(0), "{out}{err}");

    let (out, err, code) = run(dir.path(), &["update", "@local/linaer"]);
    assert_eq!(code, Some(1), "{out}{err}");
    assert!(err.contains("no plugin named `@local/linaer`"), "{err}");
    assert!(
        err.contains("did you mean `@local/linear`"),
        "the hint names the near miss: {err}"
    );

    // `uninstall` words it identically — one fault, one sentence.
    let (_, uninstall_err, code) = run(dir.path(), &["uninstall", "@local/linaer"]);
    assert_eq!(code, Some(1), "{uninstall_err}");
    assert_eq!(
        uninstall_err.replace("afkd uninstall:", ""),
        err.replace("afkd update:", ""),
        "the two verbs must not grow two vocabularies for one mistake"
    );
}

// --- in use: `update` and `uninstall` refuse a plugin the config uses ------------------
//
// Each refusal is asserted by its exact sentence, so the wording an operator reads is
// pinned here and in `docs/cli.md` alike. A trigger kind is held by the service on it, and
// a worker kind by the service that reaches an agent on it — through a proc, which is how
// a v2 slot most often reaches one.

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

/// A config that holds `@local/linear` through its **worker** kind alone: `standup` runs on
/// `manual`, and reaches the `bot` agent only through the proc its slot calls.
const WORKER_HOLDING_CONFIG: &str = r#"import "core"; import "core:manual"

import "@local/linear"

bot :: agent(linear.bot) {
  timeout 30m
  model   "fast"
}

deep :: proc(run: core.Run) {
  bot <- "write up the standup — 議事録をまとめて"
}

standup :: service(manual) {
  description "朝会 — the morning standup"

  on_run(run: core.Run) {
    deep(run)
  }
}
"#;

#[test]
fn uninstall_and_update_refuse_while_a_service_reaches_an_agent_on_its_worker_kind() {
    // No service runs on the plugin's trigger kind, so this is the worker leg alone: the
    // holder is the service, named with the agent on the kind, which is the block to edit.
    let dir = dir_with_config(WORKER_HOLDING_CONFIG);
    let source = plant_source(dir.path(), "linear", &manifest());
    let (out, err, code) = run(dir.path(), &["install", "sources/linear"]);
    assert_eq!(code, Some(0), "{out}{err}");
    let (out, err, code) = run(dir.path(), &["validate"]);
    assert_eq!(
        code,
        Some(0),
        "the holding config is a valid one: {out}{err}"
    );
    let conf = daemon_afkd(dir.path());
    let before = std::fs::read(&conf).expect("read the config");
    let held = "worker bot is held by service standup (agent bot)";

    let (out, err, code) = run(dir.path(), &["uninstall", "@local/linear"]);
    assert_eq!(code, Some(1), "{out}{err}");
    assert!(
        err.contains(&format!(
            "afkd uninstall: plugin `@local/linear` provides a kind the config still names — \
             {held}; stop the service and remove the block, or edit the config, then try again"
        )),
        "{err}"
    );
    assert_eq!(
        listed_version(dir.path(), "@local/linear").as_deref(),
        Some("0.3.1"),
        "a refused uninstall leaves the plugin listed"
    );

    edit_source(&source, &plugin_manifest("linear", "0.4.0"));
    let (out, err, code) = run(dir.path(), &["update", "@local/linear"]);
    assert_eq!(code, Some(1), "{out}{err}");
    assert!(
        err.contains(&format!("afkd update: @local/linear: refused — {held}")),
        "{err}"
    );
    assert_eq!(
        listed_version(dir.path(), "@local/linear").as_deref(),
        Some("0.3.1"),
        "a refused update leaves the plugin where it was"
    );

    // The guarantee in full: the config is byte-identical and still loads.
    assert_eq!(
        std::fs::read(&conf).expect("re-read the config"),
        before,
        "afkd wrote to the operator's own config"
    );
    let (out, err, code) = run(dir.path(), &["validate"]);
    assert_eq!(code, Some(0), "{out}{err}");

    // The negative control: once nothing reaches the agent, the same verb succeeds.
    std::fs::write(&conf, NEUTRAL_CONFIG).expect("rewrite the config");
    let (out, err, code) = run(dir.path(), &["uninstall", "@local/linear"]);
    assert_eq!(code, Some(0), "released: {out}{err}");
    assert_eq!(listed_version(dir.path(), "@local/linear"), None);
}

#[test]
fn a_bare_update_that_fails_on_one_plugin_still_advances_the_others() {
    // The other half of the sweep decision: a plugin whose source has gone is a named
    // failure for that plugin alone. It is left exactly as it was — still listable, still
    // at its old version — and the plugins on either side of it in the sweep both advance.
    let dir = dir_with_config(NEUTRAL_CONFIG);
    let mut planted = Vec::new();
    for name in ["linear", "notify", "pager"] {
        planted.push((
            name,
            plant_source(dir.path(), name, &plugin_manifest(name, "0.3.1")),
        ));
        let (out, err, code) = run(dir.path(), &["install", &format!("sources/{name}")]);
        assert_eq!(code, Some(0), "installing {name}: {out}{err}");
    }
    for (name, source) in &planted {
        edit_source(source, &plugin_manifest(name, "0.4.0"));
    }
    // The middle plugin's source is taken away — a fetch that cannot resolve, which is what
    // an unreachable host looks like without needing one.
    std::fs::remove_dir_all(dir.path().join("sources").join("notify")).expect("drop the source");

    let (out, err, code) = run(dir.path(), &["update"]);
    assert_eq!(code, Some(1), "{out}{err}");
    assert!(
        err.contains("notify:"),
        "the failure names the plugin: {err}"
    );
    assert!(
        err.contains("not a directory on this host"),
        "…and says what went wrong: {err}"
    );
    assert!(out.contains("2 advanced, 1 failed"), "{out}");

    assert_eq!(
        listed_version(dir.path(), "@local/notify").as_deref(),
        Some("0.3.1"),
        "the failed plugin is left exactly as it was — nothing half-placed"
    );
    assert!(
        manifest_path(dir.path(), "@local/notify").is_file(),
        "…and still readable, so the listing has not lost it"
    );
    for name in ["@local/linear", "@local/pager"] {
        assert_eq!(
            listed_version(dir.path(), name).as_deref(),
            Some("0.4.0"),
            "{name} advanced — the sweep continued past the failure"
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
fn a_broken_manifest_aborts_and_places_nothing() {
    // Each must name the manifest path AND the problem.
    let cases: [(&str, String, &str); 4] = [
        (
            "unparsable",
            "name = \"linear\"\nversion = 0.3.1\nproto = 2\n".to_string(),
            "TOML parse error",
        ),
        (
            "skewed",
            manifest().replace("proto = 2", "proto = 3"),
            "plugin protocol 3",
        ),
        (
            "v1",
            manifest().replace("proto = 2", "proto = 1"),
            "declares plugin protocol 1; this afkd requires manifest v2",
        ),
        (
            "reserved",
            manifest().replace("name = \"api_key\"", "name = \"work_dir\""),
            "declares `work_dir` on kind `linear`, a key every service has",
        ),
    ];
    for (label, body, needle) in cases {
        let dir = dir_with_config(NEUTRAL_CONFIG);
        plant_source(dir.path(), "linear", &body);
        let (out, err, code) = run(dir.path(), &["install", "sources/linear"]);

        assert_eq!(code, Some(1), "{label}: {out}{err}");
        assert!(
            err.contains(needle),
            "{label}: the fault names the problem: {err}"
        );
        assert!(
            err.contains("afkd-plugin.toml"),
            "{label}: …and the manifest it read: {err}"
        );
        nothing_was_placed(dir.path(), "@local/linear");
        // A directory that never existed is the strongest form of "nothing half-placed".
        assert!(
            !plugins_root(dir.path()).exists()
                || std::fs::read_dir(plugins_root(dir.path()))
                    .expect("read plugins root")
                    .count()
                    == 0,
            "{label}: the plugins root is absent or empty"
        );
    }
}

#[test]
fn a_scoped_plugin_installs_from_a_path_into_a_created_scope() {
    // A scoped name is a real name *and* the verbs place it now: `@testplugs/webui` lands
    // two levels down, under a `@testplugs` directory the install itself made. This is the
    // exact inverse of the refusal that used to live here.
    let dir = dir_with_config(NEUTRAL_CONFIG);
    plant_scoped_companion(dir.path(), "webui", "@testplugs/webui", "1.0.0", "port");

    let (out, err, code) = run(dir.path(), &["install", "sources/webui"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(
        out.contains("Installed @testplugs/webui 1.0.0 (companion)"),
        "the report names the scoped spelling: {out}"
    );
    assert!(
        scope_dir(dir.path(), "@testplugs").is_dir(),
        "the install created the scope directory nobody else creates"
    );
    assert!(
        plugins_root(dir.path())
            .join("@testplugs")
            .join("webui")
            .join("bin")
            .join("afkd-webui")
            .is_file(),
        "the tree is placed two levels down, executable and all"
    );
    assert_eq!(
        listed_version(dir.path(), "@testplugs/webui").as_deref(),
        Some("1.0.0"),
        "…and the listing reads it back under its scoped name"
    );
    assert!(
        !staging_root(dir.path()).exists(),
        "staging is cleared after a success"
    );

    // The negative control: the same tree with the name **flattened** lands at the root and
    // makes no scope at all — so the `@testplugs` directory above is the scoped name's
    // doing, not something every install leaves behind.
    let flat = dir_with_config(NEUTRAL_CONFIG);
    plant_companion_at(
        &flat.path().join("sources").join("webui"),
        &scoped_companion_manifest("webui", "1.0.0", "port"),
    );
    let (out, err, code) = run(flat.path(), &["install", "sources/webui"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(plugins_root(flat.path()).join("@local/webui").is_dir());
    assert!(
        !scope_dir(flat.path(), "@testplugs").exists(),
        "a flat install invented a scope"
    );
}

#[test]
fn a_fetch_that_fails_aborts_and_places_nothing() {
    // A path that is not
    // there, and a URL that answers a status.
    let dir = dir_with_config(NEUTRAL_CONFIG);

    let (out, err, code) = run(dir.path(), &["install", "sources/nowhere"]);
    assert_eq!(code, Some(1), "{out}{err}");
    assert!(
        err.contains("sources/nowhere"),
        "the fault names what it tried: {err}"
    );
    assert!(err.contains("not a directory on this host"), "{err}");
    nothing_was_placed(dir.path(), "nowhere");

    // A loopback server that answers 404 — no network, no DNS, and a real HTTP status.
    let (url, server) = serve_status("linear-0.3.1.tar.gz", "404 Not Found");
    let (out, err, code) = run(dir.path(), &["install", &url]);
    let _ = server.join();
    assert_eq!(code, Some(1), "{out}{err}");
    assert!(err.contains("404"), "the fault carries the status: {err}");
    assert!(err.contains(&url), "…and the URL it asked: {err}");
    nothing_was_placed(dir.path(), "@local/linear");
}

/// Answer one request with `status` and an empty body — the failure twin of [`serve_once`].
fn serve_status(leaf: &str, status: &str) -> (String, std::thread::JoinHandle<()>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("addr").port();
    let head = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    let server = std::thread::spawn(move || {
        if let Ok((mut socket, _)) = listener.accept() {
            let mut request = [0u8; 2048];
            let _ = socket.read(&mut request);
            let _ = socket.write_all(head.as_bytes());
            let _ = socket.flush();
        }
    });
    (format!("http://127.0.0.1:{port}/{leaf}"), server)
}

#[test]
fn a_failing_build_aborts_and_places_nothing() {
    // The fault has to carry the line, the status and what the build **wrote** — a
    // compiler's diagnostic is the one thing the operator needs, and an install that
    // swallowed it would be worse than no message at all.
    let dir = dir_with_config(NEUTRAL_CONFIG);
    let body = manifest().replace(
        "exec = \"afkd-linear\"",
        "exec = \"afkd-linear\"\nbuild = \"echo compiling; echo 'no such target' >&2; exit 7\"",
    );
    plant_source(dir.path(), "linear", &body);

    let (out, err, code) = run(dir.path(), &["install", "sources/linear"]);
    assert_eq!(code, Some(1), "{out}{err}");
    assert!(err.contains("echo compiling"), "the line: {err}");
    assert!(err.contains("exit 7"), "the status: {err}");
    assert!(err.contains("compiling"), "its stdout: {err}");
    assert!(err.contains("no such target"), "its stderr: {err}");
    nothing_was_placed(dir.path(), "@local/linear");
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

#[test]
fn installs_a_plugin_that_declares_no_build_without_a_toolchain() {
    // The child's `PATH` holds `git` and
    // nothing else — no cargo, no cc — so "no build line means no toolchain is consulted"
    // is observed rather than assumed.
    let dir = dir_with_config(NEUTRAL_CONFIG);
    plant_source(dir.path(), "linear", &manifest());
    let bin = bin_dir_with_stubs(&["git"]);
    let scrubbed = bin.path().display().to_string();

    let (out, err, code) = run_with_env(
        dir.path(),
        &["install", "sources/linear"],
        &[("PATH", scrubbed.as_str())],
    );
    assert_eq!(code, Some(0), "{out}{err}");
    assert_eq!(
        listed_version(dir.path(), "@local/linear").as_deref(),
        Some("0.3.1")
    );
    let mode = std::fs::metadata(
        plugins_root(dir.path())
            .join("@local/linear")
            .join("afkd-linear"),
    )
    .expect("stat the exec")
    .permissions()
    .mode();
    assert_eq!(mode & 0o111, 0o111, "the exec bit survives: {mode:o}");

    // The negative control in the same test: the SAME source with a build line naming a
    // real toolchain fails under that same `PATH`, so the pass above is not vacuous.
    let dir = dir_with_config(NEUTRAL_CONFIG);
    plant_source(
        dir.path(),
        "linear",
        &manifest().replace(
            "exec = \"afkd-linear\"",
            "exec = \"afkd-linear\"\nbuild = \"cargo build --release\"",
        ),
    );
    let (out, err, code) = run_with_env(
        dir.path(),
        &["install", "sources/linear"],
        &[("PATH", scrubbed.as_str())],
    );
    assert_eq!(
        code,
        Some(1),
        "a declared build needs its toolchain: {out}{err}"
    );
    assert!(err.contains("cargo build --release"), "{err}");
    nothing_was_placed(dir.path(), "@local/linear");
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
fn a_conf_pack_that_declares_an_executable_or_kinds_is_refused_in_staging() {
    // The refusal lands in staging — `nothing_was_placed` — because `prepare` runs the
    // staged tree through discovery before the placing rename, so a manifest afkd will
    // not believe never reaches the plugins root at all.
    for (extra, needle) in [
        ("exec = \"afkd-notes\"\n", "declares `exec`"),
        ("build = \"cargo build --release\"\n", "declares `build`"),
        (
            "\n[[kind]]\nname = \"notes\"\nrole = \"trigger\"\nmain = true\n\
             \n  [[kind.slot]]\n  name = \"on_run\"\n  \
             param = [ { name = \"run\", type = \"afkd.Run\" } ]\n",
            "declares kinds",
        ),
    ] {
        let dir = dir_with_config(NEUTRAL_CONFIG);
        let source = plant_conf_pack(dir.path());
        std::fs::write(
            source.join("afkd-plugin.toml"),
            format!("{}{extra}", conf_pack_manifest()),
        )
        .expect("rewrite the manifest");

        let (out, err, code) = run(dir.path(), &["install", "sources/notes"]);
        assert_eq!(code, Some(1), "{extra}: {out}{err}");
        assert!(
            err.contains(needle) && err.contains("conf-pack"),
            "{extra}: the contradiction names both halves: {err}"
        );
        nothing_was_placed(dir.path(), "@local/notes");
    }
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

    // A surplus positional, a run-only flag behind a command word, and a target on a verb
    // that names no daemon are each unrecognized input — the grammar the other command
    // words already follow, inherited rather than re-implemented.
    for args in [
        vec!["install", "sources/linear", "extra"],
        vec!["uninstall", "linear", "extra"],
        vec!["update", "linear", "extra"],
        vec!["install", "--log-format", "json", "sources/linear"],
        vec!["@orion", "install", "sources/linear"],
        vec!["@orion", "update"],
        vec!["@orion", "uninstall", "linear"],
        vec!["install", "--managed", "sources/linear"],
    ] {
        let (out, err, code) = run(dir.path(), &args);
        assert_eq!(
            code,
            Some(2),
            "`afkd {}` must refuse: {out}{err}",
            args.join(" ")
        );
        assert!(
            err.contains("refusing unrecognized input"),
            "`afkd {}`: {err}",
            args.join(" ")
        );
    }

    // …and a real fault is a 1, never a 2.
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

#[test]
fn the_help_screen_and_the_manual_agree_on_the_three_verbs() {
    // The help screen is what an operator reads first, and the three verbs have to be on
    // it — the `--help` scrape in `config_manuals.rs` holds the *manual* to the binary, and
    // this holds the binary to having them at all.
    let dir = dir_with_config(NEUTRAL_CONFIG);
    let (out, err, code) = run(dir.path(), &["--help"]);
    assert_eq!(code, Some(0), "{err}");
    for label in ["install SOURCE", "update [NAME]", "uninstall NAME"] {
        assert!(
            out.contains(label),
            "the help screen omits `{label}`:\n{out}"
        );
    }
    assert!(
        out.contains("Not afkd's own update"),
        "the help screen must resolve the `update` hazard where a reader meets it:\n{out}"
    );
    // …and the binary's own words never name an `afkd-<name>` command, because there is no
    // longer one to name (ADR-0082 §10). The description column is the surface that carried
    // it and the only place `afkd-` ever appeared in `write_usage`, so a whole-output needle
    // is neither vacuous nor over-broad.
    assert!(
        !out.contains("afkd-"),
        "the help screen still names an `afkd-<name>` command:\n{out}"
    );
}

// --- `afkd install NAME`, through the index on afkd.sh (ADR-0082 §11) ---------------
//
// Four failure shapes have to stay four different sentences — "not listed", "the index did
// not answer", "the index did not parse", "the source the index named did not fetch" — so
// every leg below asserts its own phrase present **and** the other three's absent. And the
// claim these legs exist to protect ("a URL or a path never asks the index") is an
// *absence*, so the index server counts what reaches it: a zero is the only direct proof.

/// An index listing `name` at `source`, as an author's pull request would add it.
fn index_listing(name: &str, source: &str) -> String {
    format!(r#"{{"index": 1, "plugins": {{"{name}": {{"source": "{source}"}}}}}}"#)
}

/// The four faults' distinguishing phrases. Each leg asserts its own present and the other
/// three absent, which is what makes "a name that resolves to a source that then fails must
/// not read as *no such plugin*" a **structural** guarantee rather than a wording habit.
const FAULT_PHRASES: [&str; 4] = [
    "no plugin named",
    "could not be reached",
    "could not be read",
    "the index resolves",
];

/// Assert `err` says exactly one of [`FAULT_PHRASES`] — `mine` — and none of the others.
fn only_this_fault(err: &str, mine: &str) {
    assert!(
        err.contains(mine),
        "the fault does not say {mine:?}:\n{err}"
    );
    for other in FAULT_PHRASES.iter().filter(|phrase| **phrase != mine) {
        assert!(
            !err.contains(other),
            "the {mine:?} fault also reads as {other:?}, so the two are not distinct:\n{err}"
        );
    }
}

#[test]
fn installs_by_name_through_the_index() {
    // The index maps `linear` to a `file://` git remote the test just made, so the
    // whole resolution runs for real and nothing leaves the box.
    if !git_available() {
        eprintln!("SKIP: git is not on PATH");
        return;
    }
    let dir = dir_with_config(NEUTRAL_CONFIG);
    let source = plant_source(dir.path(), "linear", &manifest());
    git_repo(&source);
    let url = format!("file://{}", source.display());

    // The negative control first: the same word against an index that lists nothing is a
    // refusal that places nothing — so the success below is the *entry's* doing, not the
    // word's.
    let empty = serve_index(r#"{"index": 1, "plugins": {}}"#);
    let (out, err, code) = run_with_env(
        dir.path(),
        &["install", "linear"],
        &[("AFKD_PLUGIN_INDEX_URL", &empty.url)],
    );
    assert_eq!(code, Some(1), "{out}{err}");
    only_this_fault(&err, "no plugin named");
    nothing_was_placed(dir.path(), "@local/linear");
    assert_eq!(empty.hits(), 1, "the index is read once per install");

    let index = serve_index(&index_listing("linear", &url));
    let (out, err, code) = run_with_env(
        dir.path(),
        &["install", "linear"],
        &[("AFKD_PLUGIN_INDEX_URL", &index.url)],
    );
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(
        out.contains("Installed @local/linear 0.3.1 (provider)"),
        "{out}"
    );
    assert_eq!(
        index.hits(),
        1,
        "the index is read once, not per source leg"
    );

    // The plugin the entry pointed at is what was placed — and what is **recorded** is the
    // resolved URL, never the name, which is the whole reason `update` needs no index.
    assert_eq!(
        listed_version(dir.path(), "@local/linear").as_deref(),
        Some("0.3.1")
    );
    assert_eq!(
        listed_source(dir.path(), "@local/linear").as_deref(),
        Some(url.as_str()),
        "a name-installed plugin records the source it resolved to, not the name"
    );
    let placed = plugins_root(dir.path()).join("@local/linear");
    assert!(placed.join("afkd-linear").is_file(), "the tree was placed");
    assert!(
        !placed.join(".git").exists(),
        "a checkout must not be carried into the operator's config directory"
    );

    // …and it resolves as a kind, which is what installing it was for. The config is
    // rewritten in place so this is the same `$HOME` the install ran under.
    std::fs::write(daemon_afkd(dir.path()), CONFIG_USING_LINEAR).expect("rewrite the config");
    let (out, err, code) = run(dir.path(), &["validate"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("valid"), "{out}{err}");
}

#[test]
fn a_path_or_a_url_never_touches_the_index() {
    // Three legs that must resolve from the string plus one `exists` probe alone, with
    // a **live, counting** index server pointed at: the counter's zero is the assertion.
    if !git_available() {
        eprintln!("SKIP: git is not on PATH");
        return;
    }
    let dir = dir_with_config(NEUTRAL_CONFIG);
    let path_source = plant_source(dir.path(), "linear", &manifest());
    let git_source = plant_source(dir.path(), "notify", &plugin_manifest("notify", "1.2.0"));
    git_repo(&git_source);
    let git_url = format!("file://{}", git_source.display());

    // The index lists *both* names, at a source that would fail — so if a leg below did
    // consult it, that leg would fail rather than quietly pass on the same outcome.
    let index = serve_index(&format!(
        r#"{{"index": 1, "plugins": {{
             "linear": {{"source": "http://127.0.0.1:{closed}/decoy.tar.gz"}},
             "notify": {{"source": "http://127.0.0.1:{closed}/decoy.tar.gz"}}
           }}}}"#,
        closed = closed_port()
    ));
    let pointed = [("AFKD_PLUGIN_INDEX_URL", index.url.as_str())];

    // A relative path, an absolute path and a git URL.
    for source in [
        "sources/linear".to_string(),
        path_source.display().to_string(),
        git_url.clone(),
    ] {
        let (out, err, code) = run_with_env(dir.path(), &["install", &source], &pointed);
        assert_eq!(code, Some(0), "installing `{source}`: {out}{err}");
        let name = if source.ends_with("notify") || source == git_url {
            "@local/notify"
        } else {
            "@local/linear"
        };
        assert!(
            listed_version(dir.path(), name).is_some(),
            "`{source}` placed nothing"
        );
        let (_, _, code) = run(dir.path(), &["uninstall", name]);
        assert_eq!(code, Some(0));
    }
    assert_eq!(
        index.hits(),
        0,
        "a path or a URL asked the index {} time(s)",
        index.hits()
    );

    // …and the same with the network unavailable: the index URL points at a closed port, so
    // an install that so much as dialled it would fail.
    let offline = format!("http://127.0.0.1:{}/plugins.json", closed_port());
    let (out, err, code) = run_with_env(
        dir.path(),
        &["install", "sources/linear"],
        &[("AFKD_PLUGIN_INDEX_URL", offline.as_str())],
    );
    assert_eq!(
        code,
        Some(0),
        "an offline index blocked a path install: {out}{err}"
    );
    assert_eq!(
        listed_version(dir.path(), "@local/linear").as_deref(),
        Some("0.3.1")
    );

    // The negative control that stops the zero above being vacuous: against that same
    // closed port, a **bare name** does reach for the index, and says so.
    let (out, err, code) = run_with_env(
        dir.path(),
        &["install", "notify"],
        &[("AFKD_PLUGIN_INDEX_URL", offline.as_str())],
    );
    assert_eq!(code, Some(1), "{out}{err}");
    only_this_fault(&err, "could not be reached");
    nothing_was_placed(dir.path(), "@local/notify");
}

#[test]
fn a_mistyped_path_is_still_a_path_and_is_never_looked_up() {
    // A word that was an attempt
    // at a **path** keeps the path sentence, so `./nope` never reads as an unlisted plugin.
    let dir = dir_with_config(NEUTRAL_CONFIG);
    let index = serve_index(r#"{"index": 1, "plugins": {}}"#);
    let pointed = [("AFKD_PLUGIN_INDEX_URL", index.url.as_str())];
    for word in ["./nope", "../nope", "/srv/plugins/nope", "~/plugins/nope"] {
        let (out, err, code) = run_with_env(dir.path(), &["install", word], &pointed);
        assert_eq!(code, Some(1), "installing `{word}`: {out}{err}");
        assert!(
            err.contains("is not a directory on this host"),
            "`{word}` lost the path sentence: {err}"
        );
        for phrase in FAULT_PHRASES {
            assert!(
                !err.contains(phrase),
                "`{word}` was reported as an index fault ({phrase:?}): {err}"
            );
        }
    }
    assert_eq!(
        index.hits(),
        0,
        "a path-shaped word was looked up in the index"
    );
}

#[test]
fn each_index_failure_is_its_own_fault() {
    // Four shapes, four sentences, one exit code — ADR-0082 §10 mints no new code, so
    // what carries the distinction is the wording, and `only_this_fault` is what holds it:
    // every leg asserts the other three's phrases **absent**.
    let dir = dir_with_config(NEUTRAL_CONFIG);

    // (a) a name the index does not list.
    let listed = serve_index(&index_listing(
        "linear",
        "https://github.com/example/afkd-linear",
    ));
    let (out, err, code) = run_with_env(
        dir.path(),
        &["install", "linera"],
        &[("AFKD_PLUGIN_INDEX_URL", &listed.url)],
    );
    assert_eq!(code, Some(1), "{out}{err}");
    only_this_fault(&err, "no plugin named");
    assert!(
        err.contains("did you mean `linear`?"),
        "a near miss earns the nearest listed spelling: {err}"
    );
    nothing_was_placed(dir.path(), "linera");

    // (b) the index will not fetch — no listener at all, and a route that answers 404.
    let gone = format!("http://127.0.0.1:{}/plugins.json", closed_port());
    let (out, err, code) = run_with_env(
        dir.path(),
        &["install", "linear"],
        &[("AFKD_PLUGIN_INDEX_URL", gone.as_str())],
    );
    assert_eq!(code, Some(1), "{out}{err}");
    only_this_fault(&err, "could not be reached");
    assert!(err.contains(&gone), "…and names the index it asked: {err}");

    let missing = serve_index_with_status("not here\n", "404 Not Found");
    let (out, err, code) = run_with_env(
        dir.path(),
        &["install", "linear"],
        &[("AFKD_PLUGIN_INDEX_URL", &missing.url)],
    );
    assert_eq!(code, Some(1), "{out}{err}");
    only_this_fault(&err, "could not be reached");
    assert!(err.contains("404"), "…carrying the status: {err}");

    // (c) the index will not parse. Three real shapes: not JSON at all, a member afkd does
    // not know (a typo in somebody's pull request), and a format version from the future.
    for (body, problem) in [
        (
            "<!doctype html>\n<h1>afkd.sh</h1>\n",
            "not the index format",
        ),
        (
            r#"{"index": 1, "plugins": {"linear": {"sources": "https://example.com/x.git"}}}"#,
            "not the index format",
        ),
        (r#"{"index": 99, "plugins": {}}"#, "index format 99"),
        (
            r#"{"index": 1, "plugins": {"linear": {"source": "/srv/plugins/linear"}}}"#,
            "not a git or tarball URL",
        ),
    ] {
        let broken = serve_index(body);
        let (out, err, code) = run_with_env(
            dir.path(),
            &["install", "linear"],
            &[("AFKD_PLUGIN_INDEX_URL", &broken.url)],
        );
        assert_eq!(code, Some(1), "over {body}: {out}{err}");
        only_this_fault(&err, "could not be read");
        assert!(err.contains(problem), "…naming the problem: {err}");
        nothing_was_placed(dir.path(), "@local/linear");
    }

    // (d) the name IS listed, and the source it is listed at will not fetch. This is the
    // one the card singles out: it must not read as "no such plugin".
    let dead = format!(
        "http://127.0.0.1:{}/afkd-linear-0.3.1.tar.gz",
        closed_port()
    );
    let pointing_nowhere = serve_index(&index_listing("linear", &dead));
    let (out, err, code) = run_with_env(
        dir.path(),
        &["install", "linear"],
        &[("AFKD_PLUGIN_INDEX_URL", &pointing_nowhere.url)],
    );
    assert_eq!(code, Some(1), "{out}{err}");
    only_this_fault(&err, "the index resolves");
    assert!(
        err.contains("`linear`") && err.contains(&dead),
        "the fault names both the name that was found and the URL it resolved to: {err}"
    );
    nothing_was_placed(dir.path(), "@local/linear");
}

#[test]
fn update_advances_a_name_installed_plugin_from_its_recorded_source() {
    // So an entry that moves after the fact cannot re-point a live daemon's trigger
    // provider, and an index outage cannot break an update. Proved three ways at once — the
    // counter stays at its install-time 1, the version that arrives is the recorded
    // source's, and the whole thing runs with the index pointed at a re-written entry.
    if !git_available() {
        eprintln!("SKIP: git is not on PATH");
        return;
    }
    let dir = dir_with_config(NEUTRAL_CONFIG);
    // Both sides are `file://` git remotes, because an index may only list a URL — a local
    // path in a published index is nonsense on every host but its author's, and the parser
    // refuses one.
    let recorded = plant_source(dir.path(), "linear", &manifest());
    git_repo(&recorded);
    let recorded_url = format!("file://{}", recorded.display());
    let decoy = plant_source(dir.path(), "decoy", &plugin_manifest("linear", "9.9.9"));
    git_repo(&decoy);
    let decoy_url = format!("file://{}", decoy.display());

    let index = serve_index(&index_listing("linear", &recorded_url));
    let pointed = [("AFKD_PLUGIN_INDEX_URL", index.url.as_str())];
    let (out, err, code) = run_with_env(dir.path(), &["install", "linear"], &pointed);
    assert_eq!(code, Some(0), "{out}{err}");
    assert_eq!(index.hits(), 1);

    // The entry now points somewhere else entirely, at a higher version — exactly the
    // silent swap re-resolving would perform. (An index server is one-body, so this is a
    // second one; the first stays up so its counter keeps counting.)
    let moved = serve_index(&index_listing("linear", &decoy_url));
    let (out, err, code) = run_with_env(
        dir.path(),
        &["update", "@local/linear"],
        &[("AFKD_PLUGIN_INDEX_URL", moved.url.as_str())],
    );
    assert_eq!(code, Some(0), "{out}{err}");
    assert_eq!(
        moved.hits(),
        0,
        "`update` asked the index, which would let a third party re-point a live plugin"
    );
    assert_eq!(
        listed_version(dir.path(), "@local/linear").as_deref(),
        Some("0.3.1"),
        "`update` advanced to the index's entry rather than to the recorded source"
    );

    // The negative control: bump the **recorded** source and the same command does advance,
    // so the no-op above is the decision working and not an inert `update`.
    edit_source(&recorded, &plugin_manifest("linear", "0.4.0"));
    git_commit(&recorded, "bump");
    let (out, err, code) = run_with_env(
        dir.path(),
        &["update", "@local/linear"],
        &[("AFKD_PLUGIN_INDEX_URL", moved.url.as_str())],
    );
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("linear: 0.3.1 → 0.4.0"), "{out}");
    assert_eq!(moved.hits(), 0, "the advancing update asked the index too");
}

// ---------------------------------------------------------------------------------------
// Scoped names (ADR-0082 §9, ADR-0079 §2i): `@scope/leaf` through all four verbs.
//
// The name is the **path** the plugin is placed at, so a scope is a directory nobody
// creates until an install does — which is what every leg below is really about. Each
// scope's companion takes a **different** setting, so "its settings file reaches the right
// one" is provable rather than merely unfalsified.

/// A `companion` manifest under a scoped (or flat) `name`, taking exactly one setting, a
/// required int.
fn scoped_companion_manifest(name: &str, version: &str, setting: &str) -> String {
    format!(
        "name = \"{name}\"\n\
         version = \"{version}\"\n\
         proto = 2\n\
         shape = \"companion\"\n\
         source = \"https://example.com/afkd-webui\"\n\
         exec = \"bin/afkd-webui\"\n\
         \n[[config.setting]]\nname = \"{setting}\"\ntype = \"int\"\nrequired = true\n"
    )
}

/// Plant a companion source tree at `dest` — the destination-taking primitive.
///
/// Separate from [`plant_companion`], which hard-codes a `sources/` parent: the
/// path-precedence leg has to plant at the run's **cwd root**, since that is what
/// `install`'s one `exists` probe canonicalises the typed word against.
fn plant_companion_at(dest: &Path, manifest_body: &str) -> PathBuf {
    std::fs::create_dir_all(dest.join("bin")).expect("mk source");
    std::fs::write(dest.join("afkd-plugin.toml"), manifest_body).expect("manifest");
    let exec = dest.join("bin").join("afkd-webui");
    std::fs::write(&exec, "#!/bin/sh\necho the webui companion\n").expect("exec");
    std::fs::set_permissions(&exec, std::fs::Permissions::from_mode(0o755)).expect("+x");
    dest.to_path_buf()
}

/// The ordinary caller: a scoped companion's source tree at `<root>/sources/<leaf>`.
fn plant_scoped_companion(
    root: &Path,
    leaf: &str,
    name: &str,
    version: &str,
    setting: &str,
) -> PathBuf {
    plant_companion_at(
        &root.join("sources").join(leaf),
        &scoped_companion_manifest(name, version, setting),
    )
}

/// The plugins root's scope directory for `scope` — the thing an install creates and an
/// uninstall reaps.
fn scope_dir(home: &Path, scope: &str) -> PathBuf {
    plugins_root(home).join(scope)
}

#[test]
fn uninstalling_a_scoped_plugin_reaps_an_emptied_scope_and_spares_an_occupied_one() {
    // A scope afkd made is a scope afkd takes back — but only when the last plugin leaves
    // it. `remove_dir` refuses a non-empty directory, which is the whole mechanism.
    let dir = dir_with_config(NEUTRAL_CONFIG);
    plant_scoped_companion(dir.path(), "webui", "@testplugs/webui", "1.0.0", "port");
    plant_scoped_companion(dir.path(), "logs", "@testplugs/logs", "2.0.0", "log_lines");

    let (out, err, code) = run(dir.path(), &["install", "sources/webui"]);
    assert_eq!(code, Some(0), "{out}{err}");
    let (out, err, code) = run(dir.path(), &["install", "sources/logs"]);
    assert_eq!(code, Some(0), "{out}{err}");

    // Two in the scope: uninstalling one leaves the scope and its sibling alone.
    let (out, err, code) = run(dir.path(), &["uninstall", "@testplugs/webui"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(
        scope_dir(dir.path(), "@testplugs").is_dir(),
        "an occupied scope was reaped out from under its remaining plugin"
    );
    assert_eq!(
        listed_version(dir.path(), "@testplugs/logs").as_deref(),
        Some("2.0.0"),
        "the sibling is still installed and still listed"
    );
    assert_eq!(listed_version(dir.path(), "@testplugs/webui"), None);

    // The last one out: the scope goes with it, and the plugins root is left clean.
    let (out, err, code) = run(dir.path(), &["uninstall", "@testplugs/logs"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(
        !scope_dir(dir.path(), "@testplugs").exists(),
        "an emptied scope is litter afkd made and must take back"
    );
    assert!(
        read_dir_names(&plugins_root(dir.path())).is_empty(),
        "the plugins root still holds {:?}",
        read_dir_names(&plugins_root(dir.path()))
    );
    assert!(!staging_root(dir.path()).exists());
}

#[test]
fn two_scopes_may_share_a_leaf_and_each_reads_its_own_settings_file() {
    // The scope is provenance: with nothing outside the plugins root keyed by the leaf, two
    // `webui`s are two different plugins. Each takes a different setting, so a settings file
    // that resolved to the wrong one is refused by the *setting* — which is the only way to
    // tell "reached the right plugin" from "reached something".
    let dir = dir_with_config(NEUTRAL_CONFIG);
    plant_scoped_companion(dir.path(), "ours", "@testplugs/webui", "1.0.0", "port");
    plant_scoped_companion(dir.path(), "theirs", "@other/webui", "2.0.0", "listen");

    for source in ["sources/ours", "sources/theirs"] {
        let (out, err, code) = run(dir.path(), &["install", source]);
        assert_eq!(code, Some(0), "{source}: {out}{err}");
    }
    let (list, _, code) = run(dir.path(), &["plugins"]);
    assert_eq!(code, Some(0), "{list}");
    assert_eq!(
        listed_version(dir.path(), "@testplugs/webui").as_deref(),
        Some("1.0.0"),
        "{list}"
    );
    assert_eq!(
        listed_version(dir.path(), "@other/webui").as_deref(),
        Some("2.0.0"),
        "{list}"
    );

    // Each plugin's own `plugins/<name>.afkd` reaches that one's vocabulary: with both files
    // written right, the config validates.
    let settings = |name: &str, key: &str| {
        write_sibling(
            dir.path(),
            &format!("plugins/{name}.afkd"),
            &format!("// plugins/{name}.afkd\n{key} 8080\n"),
        );
    };
    settings("@testplugs/webui", "port");
    settings("@other/webui", "listen");
    let (out, err, code) = run(dir.path(), &["validate"]);
    assert_eq!(code, Some(0), "both files, each its own key: {out}{err}");

    // …and the *other* scope's key is refused in a plugin's file, naming the setting and the
    // plugin: the two leaves did not collapse into one vocabulary.
    for (name, key, wrong) in [
        ("@testplugs/webui", "port", "listen"),
        ("@other/webui", "listen", "port"),
    ] {
        settings(name, wrong);
        let (out, err, code) = run(dir.path(), &["validate"]);
        let card = format!("{out}{err}");
        assert_eq!(code, Some(1), "`{wrong}` in plugins/{name}.afkd: {card}");
        assert!(
            card.contains(&format!("unknown setting \"{wrong}\" for plugin {name}")),
            "the refusal names the setting the other scope's plugin takes: {card}"
        );
        settings(name, key);
    }

    // Uninstalling one leaves the other placed, listed and still validating. The settings
    // files are the operator's, which no verb touches, so they go first — a scope holding
    // one is not empty and would rightly be spared.
    for name in ["@testplugs/webui", "@other/webui"] {
        std::fs::remove_file(plugins_root(dir.path()).join(format!("{name}.afkd")))
            .expect("remove the settings file");
    }
    let (out, err, code) = run(dir.path(), &["uninstall", "@testplugs/webui"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(!scope_dir(dir.path(), "@testplugs").exists());
    assert!(scope_dir(dir.path(), "@other").is_dir());
    assert_eq!(
        listed_version(dir.path(), "@other/webui").as_deref(),
        Some("2.0.0"),
        "the surviving plugin shares a leaf with the one that left"
    );
}

#[test]
fn update_and_uninstall_take_a_scoped_name_and_suggest_the_nearest() {
    // The other two verbs take the scoped spelling too, and `find_installed`'s suggester
    // meets it: a typo in the **scope** and a typo in the **leaf** each earn the whole name
    // back, not a leaf or a scope on its own.
    if !git_available() {
        eprintln!("SKIP: git is not on PATH");
        return;
    }
    let dir = dir_with_config(NEUTRAL_CONFIG);
    let source = plant_scoped_companion(dir.path(), "webui", "@testplugs/webui", "1.0.0", "port");
    git_repo(&source);
    let url = format!("file://{}", source.display());

    let (out, err, code) = run(dir.path(), &["install", &url]);
    assert_eq!(code, Some(0), "{out}{err}");

    // `update` advances it from the source it recorded, under the scoped name.
    edit_source(
        &source,
        &scoped_companion_manifest("@testplugs/webui", "1.1.0", "port"),
    );
    git_commit(&source, "bump");
    let (out, err, code) = run(dir.path(), &["update", "@testplugs/webui"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(
        out.contains("@testplugs/webui: 1.0.0 → 1.1.0"),
        "the advance names the scoped spelling: {out}"
    );
    assert_eq!(
        listed_version(dir.path(), "@testplugs/webui").as_deref(),
        Some("1.1.0")
    );

    // A typo either side of the `/` is an unknown name with the nearest spelling attached.
    for (verb, typo) in [
        ("update", "@testplug/webui"),
        ("uninstall", "@testplugs/webu"),
    ] {
        let (out, err, code) = run(dir.path(), &[verb, typo]);
        assert_eq!(code, Some(1), "{verb} {typo}: {out}{err}");
        assert!(
            err.contains(&format!("`{typo}`")),
            "{verb} {typo}: the fault names the word as typed: {err}"
        );
        assert!(
            err.contains("did you mean `@testplugs/webui`?"),
            "{verb} {typo}: …and suggests the whole scoped name: {err}"
        );
    }
    assert_eq!(
        listed_version(dir.path(), "@testplugs/webui").as_deref(),
        Some("1.1.0"),
        "a refused verb changed nothing"
    );

    let (out, err, code) = run(dir.path(), &["uninstall", "@testplugs/webui"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert_eq!(listed_version(dir.path(), "@testplugs/webui"), None);
}

#[test]
fn a_scoped_name_resolves_through_the_index_and_never_as_a_path() {
    // ADR-0082 §11's resolution order, over a word that used to reach neither leg: the CLI
    // claimed any `@…` token as a daemon target, so `afkd install @testplugs/webui` exited
    // 2 as unrecognized input before `install` ran at all (ADR-0079 §2i).
    if !git_available() {
        eprintln!("SKIP: git is not on PATH");
        return;
    }
    let dir = dir_with_config(NEUTRAL_CONFIG);
    let source = plant_scoped_companion(dir.path(), "webui", "@testplugs/webui", "1.0.0", "port");
    git_repo(&source);
    let url = format!("file://{}", source.display());

    // The negative control first: with no such directory and nothing listed, the word is an
    // **unlisted name**, never a directory afkd could not open.
    let empty = serve_index(r#"{"index": 1, "plugins": {}}"#);
    let (out, err, code) = run_with_env(
        dir.path(),
        &["install", "@testplugs/webui"],
        &[("AFKD_PLUGIN_INDEX_URL", &empty.url)],
    );
    assert_eq!(code, Some(1), "{out}{err}");
    only_this_fault(&err, "no plugin named");
    assert!(
        !err.contains("is not a directory on this host"),
        "a scoped name reached the path fault, which is what this change retires: {err}"
    );
    assert!(
        !err.contains("unrecognized"),
        "…and it is not a misused `@host` selector either: {err}"
    );
    assert_eq!(empty.hits(), 1, "the index is read once");
    nothing_was_placed(dir.path(), "@testplugs/webui");

    // An index that lists it resolves and places it, scope and all.
    let index = serve_index(&index_listing("@testplugs/webui", &url));
    let (out, err, code) = run_with_env(
        dir.path(),
        &["install", "@testplugs/webui"],
        &[("AFKD_PLUGIN_INDEX_URL", &index.url)],
    );
    assert_eq!(code, Some(0), "{out}{err}");
    assert_eq!(index.hits(), 1, "the index decided this install");
    assert!(plugins_root(dir.path())
        .join("@testplugs")
        .join("webui")
        .is_dir());
    assert_eq!(
        listed_source(dir.path(), "@testplugs/webui").as_deref(),
        Some(url.as_str()),
        "what is recorded is the resolved URL, never the name"
    );

    // An index whose **key** is not a plugin name is a malformed index naming the key — not
    // an unlisted name, and not a mystery.
    let broken = dir_with_config(NEUTRAL_CONFIG);
    let malformed = serve_index(&index_listing("@testplugs/", &url));
    let (out, err, code) = run_with_env(
        broken.path(),
        &["install", "@testplugs/webui"],
        &[("AFKD_PLUGIN_INDEX_URL", &malformed.url)],
    );
    assert_eq!(code, Some(1), "{out}{err}");
    only_this_fault(&err, "could not be read");
    assert!(
        err.contains("`@testplugs/`"),
        "the fault names the key that can never be looked up: {err}"
    );
    nothing_was_placed(broken.path(), "@testplugs/webui");

    // Path precedence: the same word, with a real directory of that name in the **cwd**,
    // installs from the directory and never asks the index. Planted at the cwd root rather
    // than under `sources/`, because `install` canonicalises the word the operator typed.
    let local = dir_with_config(NEUTRAL_CONFIG);
    plant_companion_at(
        &local.path().join("@testplugs").join("webui"),
        &scoped_companion_manifest("@testplugs/webui", "9.9.9", "port"),
    );
    let pointed = serve_index(&index_listing("@testplugs/webui", &url));
    let (out, err, code) = run_with_env(
        local.path(),
        &["install", "@testplugs/webui"],
        &[("AFKD_PLUGIN_INDEX_URL", &pointed.url)],
    );
    assert_eq!(code, Some(0), "{out}{err}");
    assert_eq!(
        pointed.hits(),
        0,
        "a word that is really a path must never reach the index"
    );
    assert_eq!(
        listed_version(local.path(), "@testplugs/webui").as_deref(),
        Some("9.9.9"),
        "the *local* tree is what was installed, not the index entry's 1.0.0"
    );
    assert_eq!(
        listed_source(local.path(), "@testplugs/webui").as_deref(),
        Some(
            local
                .path()
                .join("@testplugs")
                .join("webui")
                .canonicalize()
                .expect("abs")
                .to_string_lossy()
                .as_ref()
        ),
        "…and the recorded source is the operator's own spelling, canonicalised"
    );
}

// ---- Progress on a terminal -------------------------------------------------------------
//
// `install` and `update` draw each step on stderr — a header, and under it a live line
// frozen once the step ends — but only when stderr is a terminal. These run the binary with
// stderr on a PTY (`run_with_stderr_on_pty`) and read the final screen; the piped leg is
// the rest of this suite, byte-for-byte unchanged, plus the one test that says so outright.

/// The spinner's ten frames — none may survive on a frozen line.
const SPINNER: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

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

/// The seconds a frozen timer row reads (`  3s`), asserting no spinner glyph is left on it.
fn frozen_seconds(row: &str) -> u64 {
    assert!(
        !row.contains(SPINNER.as_slice()),
        "a spinner glyph survived the freeze: {row:?}"
    );
    row.strip_prefix("  ")
        .and_then(|figure| figure.strip_suffix('s'))
        .and_then(|secs| secs.parse().ok())
        .unwrap_or_else(|| panic!("not a frozen timer row: {row:?}"))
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
fn a_path_install_on_a_terminal_shows_copying_and_a_frozen_build_timer() {
    let dir = dir_with_config(NEUTRAL_CONFIG);
    plant_source(dir.path(), "linear", &with_build(&manifest(), "sleep 2"));

    let run = run_with_stderr_on_pty(dir.path(), &["install", "sources/linear"]);
    assert_eq!(run.code, Some(0), "{}\n{}", run.stdout, run.screen);
    assert!(
        run.stdout.contains("Installed @local/linear 0.3.1"),
        "{}",
        run.stdout
    );

    // A copy is over too soon for a live line, so the build's header follows it directly,
    // and nothing but the frozen timer is under that.
    let rows = rows(&run.screen);
    let drawn: Vec<&str> = rows.iter().copied().filter(|row| !row.is_empty()).collect();
    assert_eq!(drawn.len(), 3, "{}", run.screen);
    assert_eq!(drawn[0], "Copying sources/linear");
    assert_eq!(drawn[1], "Building `sleep 2`");
    assert!(frozen_seconds(drawn[2]) >= 1, "{}", run.screen);

    // The build blocks the thread that emits events, so only the ticker can have turned the
    // spinner: more than one frame on the wire is the proof it ran.
    let frames: std::collections::BTreeSet<char> = String::from_utf8_lossy(&run.raw)
        .chars()
        .filter(|glyph| SPINNER.contains(glyph))
        .collect();
    assert!(frames.len() >= 2, "the spinner never turned: {frames:?}");
}

#[test]
fn update_on_a_terminal_prefixes_each_header_with_the_plugin() {
    let dir = dir_with_config(NEUTRAL_CONFIG);
    let linear = plant_source(dir.path(), "linear", &plugin_manifest("linear", "0.3.1"));
    let notify = plant_source(dir.path(), "notify", &plugin_manifest("notify", "1.2.0"));
    for name in ["linear", "notify"] {
        let (out, err, code) = run(dir.path(), &["install", &format!("sources/{name}")]);
        assert_eq!(code, Some(0), "installing {name}: {out}{err}");
    }
    edit_source(&linear, &plugin_manifest("linear", "0.4.0"));
    // A build on one of them, so a live line sits under a prefixed header too.
    edit_source(
        &notify,
        &with_build(&plugin_manifest("notify", "1.3.0"), "sleep 1"),
    );

    let run = run_with_stderr_on_pty(dir.path(), &["update"]);
    assert_eq!(run.code, Some(0), "{}\n{}", run.stdout, run.screen);
    assert!(
        run.stdout.contains("linear: 0.3.1 → 0.4.0"),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout.contains("notify: 1.2.0 → 1.3.0"),
        "{}",
        run.stdout
    );

    // `update` copies from the source as recorded — the canonical absolute path.
    for (name, source) in [("linear", &linear), ("notify", &notify)] {
        let source = std::fs::canonicalize(source).expect("canonicalize");
        let header = format!("@local/{name}: Copying {}", source.display());
        assert!(
            rows(&run.screen).contains(&header.as_str()),
            "no `{header}` row:\n{}",
            run.screen
        );
    }
    assert!(
        frozen_seconds(row_under(&run.screen, "@local/notify: Building `sleep 1`")) >= 1,
        "{}",
        run.screen
    );
}

#[test]
fn a_piped_install_writes_nothing_to_stderr() {
    // The negative control for every test above: the same kind of install, with a build
    // long enough for the spinner to have turned, draws nothing once stderr is a pipe.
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

#[test]
fn a_failing_build_on_a_terminal_starts_its_fault_on_its_own_line() {
    let dir = dir_with_config(NEUTRAL_CONFIG);
    let line = "echo compiling; echo 'no such target' >&2; sleep 1; exit 7";
    plant_source(dir.path(), "linear", &with_build(&manifest(), line));

    let run = run_with_stderr_on_pty(dir.path(), &["install", "sources/linear"]);
    assert_eq!(run.code, Some(1), "{}\n{}", run.stdout, run.screen);
    assert!(run.stdout.is_empty(), "{}", run.stdout);

    // The live line is frozen and ended before the fault prints, so the fault opens its own
    // row rather than being glued onto the timer.
    let rows = rows(&run.screen);
    let fault = rows
        .iter()
        .position(|row| row.starts_with("afkd install: the declared build"))
        .unwrap_or_else(|| panic!("no fault row at column 0:\n{}", run.screen));
    assert_eq!(
        rows[fault - 2],
        format!("Building `{line}`"),
        "{}",
        run.screen
    );
    assert!(frozen_seconds(rows[fault - 1]) >= 1, "{}", run.screen);
    // And the build's captured output is still shown in full, under the fault.
    let after = rows[fault..].join("\n");
    assert!(after.contains("exit 7"), "{after}");
    assert!(after.contains("compiling"), "{after}");
    assert!(after.contains("no such target"), "{after}");
    nothing_was_placed(dir.path(), "@local/linear");
}

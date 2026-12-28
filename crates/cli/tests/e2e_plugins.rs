//! End-to-end `afk plugins` and plugin-kind resolution against the **real binary**
//! (ADR-0082): a hand-placed `<config dir>/plugins/@scope/<name>/` with a valid proto 2
//! manifest, a `daemon.afk` that imports it (reference §13), and the four surfaces that have
//! to agree about it — `validate`, `doctor`, a run, and the listing verb itself.
//!
//! The discovery cases are straight spawn-and-capture runs under a controlled `$HOME`,
//! like `e2e_validate.rs`, and none of them starts a supervisor — which is the point of
//! discovery: the manifest is read, never run, so `validate` and `doctor` answer without
//! ever spawning a stranger's binary (`validate_and_doctor_never_spawn_the_plugin` is the
//! standing proof).
//!
//! The **worker protocol** leg (ADR-0082 §5) does run a headless supervisor, because that
//! is the only place the whole chain is observable: an `agent(<plugin>.<kind>)` sent a
//! prompt from a service, and its reply read back in the slot.
//!
//! Where a pass could be vacuous, the test carries its own **control**: the identical config
//! with the plugin directory absent still fails, or a probe that must never be spawned is
//! first shown to run.

use std::path::Path;
use std::time::Duration;

use crate::common::*;

/// Hand-places `<config dir>/plugins/<name>/afkd-plugin.toml` holding `body` — exactly
/// what an operator does before the install verbs exist. `name` is the install name: an
/// unscoped plugin sits under `@local/`, where `afk install` puts it (reference §13.1).
fn install(home: &Path, name: &str, body: &str) {
    let dir = plugins_root(home).join(name);
    std::fs::create_dir_all(&dir).expect("mk the plugin dir");
    std::fs::write(dir.join("afkd-plugin.toml"), body).expect("write the manifest");
}

/// A realistic proto 2 web-UI companion, `name`: a required port and a defaulted refresh.
fn companion_manifest(name: &str) -> String {
    format!(
        "name = \"{name}\"\nversion = \"0.1.0\"\nproto = 2\nshape = \"companion\"\n\
         source = \"https://github.com/example/afkd-webui\"\nexec = \"webui\"\n\
         \n[[config.setting]]\nname = \"port\"\ntype = \"int\"\nrequired = true\n\
         \n[[config.setting]]\nname = \"refresh\"\ntype = \"duration\"\ndefault = \"30s\"\n"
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

/// A `daemon.afk` whose `cards` service runs on the imported `@testplugs/linear`'s main
/// trigger kind, with `body` as its settings.
fn scoped_trigger_config(body: &str) -> String {
    format!(
        "import \"afkd\"\n\nimport \"@testplugs/linear\"\n\n\
         cards :: service(linear) {{\n{body}\n\n  \
         on_run proc(run: afkd.Run, issue: linear.Issue) {{\n    $ echo #{{issue.key}}\n  }}\n}}\n"
    )
}

#[test]
fn a_scoped_plugin_is_discovered_listed_and_resolves() {
    // At the surface: a tree hand-placed at `plugins/@testplugs/linear/` is a plugin
    // named exactly the path it lives at — listed under the scoped name with its version
    // and shape, and imported by that name. The negative control comes first: the identical
    // config with nothing installed still fails.
    let dir = dir_with_config(&scoped_trigger_config(
        "  api_key \"lin_api_abc123\"\n  team    \"media\"\n  \
         every   2m\n  label   [ \"bug\", \"ops\" ]",
    ));

    let (out, err, code) = run(dir.path(), &["validate"]);
    assert_eq!(code, Some(1), "without the plugin: {out}{err}");
    assert!(
        format!("{out}{err}").contains("plugin \"@testplugs/linear\" is not installed"),
        "{out}{err}"
    );

    // The scope is **provenance**: the kinds are named under the plugin's leaf, so the
    // service still writes `service(linear)`. Only the header's `name` line is rewritten —
    // the main kind is called `linear` too.
    install(
        dir.path(),
        "@testplugs/linear",
        &manifest().replacen("name = \"linear\"", "name = \"@testplugs/linear\"", 1),
    );

    let (out, err, code) = run(dir.path(), &["validate"]);
    assert_eq!(code, Some(0), "with the scoped plugin: {out}{err}");
    assert!(out.contains("valid"), "{out}{err}");

    let (out, err, code) = run(dir.path(), &["plugins"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(err.is_empty(), "no faults, so nothing on stderr: {err}");
    let row = out
        .lines()
        .find(|line| line.starts_with("@testplugs/linear"))
        .unwrap_or_else(|| panic!("the scoped name is listed: {out}"))
        .to_owned();
    for cell in [
        "0.3.1",
        "provider",
        "service linear, agent linear.bot",
        "https://github.com/example/afkd-linear",
    ] {
        assert!(row.contains(cell), "the row drops {cell:?}: {row:?}");
    }

    let (out, err, _) = run(dir.path(), &["doctor"]);
    let card = format!("{out}{err}");
    assert!(
        !card.contains("Plugin manifest"),
        "a discovered scoped plugin carries no load fault: {card}"
    );
}

/// A `daemon.afk` whose `cards` service sends each unit to a `claude` agent, and whose
/// `on_done` hook runs `hook` — the config the never-spawn test judges. `hook` is the
/// hook's whole body.
fn hook_config(hook: &str) -> String {
    format!(
        "import \"afkd\"; import \"ai:claude\"\n\nimport \"@local/linear\"\n\n\
         coder :: agent(claude)\n\n\
         cards :: service(linear) {{\n  api_key \"lin_api_abc123\"\n  team    \"media\"\n  jail    unconfined\n\n  \
         on_run proc(run: afkd.Run, issue: linear.Issue) {{\n    _ = ask coder(\"triage #{{issue.key}}\")\n  }}\n\n  \
         on_done proc(run: afkd.Run, issue: linear.Issue, outcome: afkd.Outcome) {{\n    {hook}\n  }}\n}}\n"
    )
}

#[test]
fn validate_and_doctor_never_spawn_the_plugin() {
    // Neither `validate` nor `doctor` spawns a plugin, shown against probes **proved able to
    // run**: each manifest's `exec` is a script that writes a sentinel, and the test runs
    // both directly first, so an absent sentinel afterwards cannot mean "the script is inert".
    //
    // Both startable shapes are installed and in use at once: the provider, through the
    // service's `service(linear)` and a hook's action call, and the **companion**, which
    // runs because it is installed and reads its settings from its own file — so judging
    // either costs no spawn (ADR-0082 §8). Then the same config with a call that does not
    // check is refused on both surfaces, still without a spawn.
    let dir = dir_with_config(&hook_config(
        "_ = linear.comment(issue, \"done ✓\", label=[\"triaged\"])",
    ));
    install(dir.path(), "@local/linear", &manifest());
    install(dir.path(), "@local/webui", &companion_manifest("webui"));
    write_sibling(
        dir.path(),
        "plugins/@local/webui.afk",
        "port    8770\nrefresh 30s\n",
    );

    let plant_probe = |plugin: &str, leaf: &str| -> std::path::PathBuf {
        let exec = plugins_root(dir.path()).join(plugin).join(leaf);
        let sentinel = dir.path().join(format!("{leaf}.spawned"));
        write_executable(&exec, format!("#!/bin/sh\ntouch {}\n", sentinel.display()));
        // The positive control: the script works when run.
        let status = std::process::Command::new(&exec)
            .status()
            .expect("run the plugin executable directly");
        assert!(
            status.success(),
            "{plugin}: the probe script itself must run"
        );
        assert!(sentinel.exists(), "{plugin}: the probe writes its sentinel");
        std::fs::remove_file(&sentinel).expect("clear the sentinel");
        sentinel
    };
    let sentinels = [
        plant_probe("@local/linear", "afkd-linear"),
        plant_probe("@local/webui", "webui"),
    ];

    // `validate` answers **clean** — a refusal would make the absent sentinels vacuous,
    // since a config that never resolved would spawn nothing either.
    let (out, err, code) = run(dir.path(), &["validate"]);
    assert_eq!(code, Some(0), "validate: {out}{err}");
    // `doctor` may legitimately exit non-zero here (this host need not have `claude`), so
    // its non-vacuity gate is that it reached the **probe** stage at all rather than
    // refusing the config first.
    let (doctor_out, doctor_err, _) = run(dir.path(), &["doctor"]);
    assert!(
        format!("{doctor_out}{doctor_err}").contains("claude"),
        "doctor never reached the readiness probe: {doctor_out}{doctor_err}"
    );

    // …and a refused config, which `doctor` judges as `validate` does before it probes the
    // host, so neither verb gets as far as a spawn.
    std::fs::write(
        daemon_afk(dir.path()),
        hook_config("_ = linear.comment(issue)"),
    )
    .expect("rewrite the config");
    for verb in ["validate", "doctor"] {
        let (out, err, code) = run(dir.path(), &[verb]);
        assert_ne!(code, Some(0), "{verb} over a refused config: {out}{err}");
    }

    for sentinel in &sentinels {
        assert!(
            !sentinel.exists(),
            "validate or doctor spawned {}: {out}{err}{doctor_out}{doctor_err}",
            sentinel.display()
        );
    }
}

#[test]
fn a_planted_executable_runs_while_a_fork_holds_its_old_file_open() {
    // A `sleep` handed the probe's write descriptor as its stdout stands in for a parallel
    // test's fork that inherited it: while it lives, the file at that inode cannot exec.
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::TempDir::new().expect("tempdir");
    let probe = dir.path().join("probe");
    let mut file = std::fs::File::create(&probe).expect("create the probe");
    std::io::Write::write_all(&mut file, b"#!/bin/sh\nexit 3\n").expect("write the probe");
    file.set_permissions(std::fs::Permissions::from_mode(0o755))
        .expect("mark the probe +x");
    let mut holder = std::process::Command::new("sleep")
        .arg("30")
        .stdout(file)
        .spawn()
        .expect("spawn a child that holds the probe open for writing");

    let before = std::process::Command::new(&probe).status();
    write_executable(&probe, "#!/bin/sh\nexit 7\n");
    let after = std::process::Command::new(&probe).status();

    holder.kill().expect("kill the holder");
    holder.wait().expect("reap the holder");
    assert_eq!(
        before.as_ref().map_err(std::io::Error::kind).err(),
        Some(std::io::ErrorKind::ExecutableFileBusy),
        "the holder keeps the old file busy: {before:?}"
    );
    let after = after.expect("the replanted probe execs while the holder lives");
    assert_eq!(after.code(), Some(7), "the replanted body runs: {after}");
}

#[test]
fn afkd_plugins_reports_a_broken_manifest_and_exits_1() {
    // "Never a silent skip", at the verb: the good plugin still lists on stdout, the
    // broken one is listed as one that does not load and named on stderr with its path and
    // problem, and the exit is 1 — a listing that hid the fault behind exit 0 would be
    // exactly the silent skip.
    let dir = dir_with_config(NEUTRAL);
    install(dir.path(), "@local/linear", &manifest());
    install(dir.path(), "@local/zed", "this is not toml at all {{{");

    let (out, err, code) = run(dir.path(), &["plugins"]);
    assert_eq!(code, Some(1), "{out}{err}");
    assert!(
        out.contains("afkd: 2 plugins installed, 1 does not load"),
        "{out}"
    );
    assert!(out.lines().any(|l| l.starts_with("@local/linear")), "{out}");
    // Its text is no TOML, so no source can be read: every other cell is a dash too.
    assert!(
        out.lines().any(
            |l| l.split_whitespace().collect::<Vec<_>>() == ["@local/zed", "—", "—", "—", "—"]
        ),
        "the refused plugin has its row: {out}"
    );
    assert!(
        err.starts_with("afk plugins: "),
        "the verb names itself: {err}"
    );
    assert!(
        err.contains(
            &manifest_path(dir.path(), "@local/zed")
                .display()
                .to_string()
        ),
        "the fault locates at the manifest: {err}"
    );
    assert!(err.lines().count() == 1, "one line per fault: {err}");
}

#[test]
fn a_manifest_outside_every_scope_is_a_named_fault_until_it_is_installed_again() {
    // A manifest directly at `plugins/notes/` is no plugin: it has no row, no verb acts on it,
    // and every surface names it with the one recovery, which is then carried out.
    let dir = dir_with_config(NEUTRAL);
    install(dir.path(), "@local/linear", &manifest());
    install(dir.path(), "notes", &conf_pack_manifest());
    let flat = plugins_root(dir.path()).join("notes");
    let fault = format!(
        "{}: sits directly in `plugins/notes/`, where no plugin loads: a plugin lives at \
         `@scope/name`, an unscoped one at `@local/name`; note the `source` this manifest \
         records, delete `plugins/notes/` and install the plugin again with `afk install`",
        manifest_path(dir.path(), "notes").display()
    );

    let (out, err, code) = run(dir.path(), &["plugins"]);
    assert_eq!(code, Some(1), "{out}{err}");
    assert_eq!(
        out.lines().next(),
        Some("afkd: 1 plugin installed"),
        "{out}"
    );
    let rows: Vec<&str> = out
        .lines()
        .skip(2)
        .filter_map(|line| line.split_whitespace().next())
        .collect();
    assert_eq!(rows, ["@local/linear"], "{out}");
    assert_eq!(err, format!("afk plugins: {fault}\n"));

    let (out, err, code) = run(dir.path(), &["validate"]);
    assert_eq!(code, Some(1), "{out}{err}");
    assert!(format!("{out}{err}").contains(&fault), "{out}{err}");

    let before = std::fs::read(manifest_path(dir.path(), "notes")).expect("the manifest");
    let (out, err, code) = run(dir.path(), &["update", "notes"]);
    assert_eq!(code, Some(1), "{out}{err}");
    assert!(
        format!("{out}{err}").contains("no plugin named `notes` is installed"),
        "{out}{err}"
    );
    let left: Vec<_> = std::fs::read_dir(&flat)
        .expect("still there")
        .map(|entry| entry.expect("an entry").file_name())
        .collect();
    assert_eq!(left, ["afkd-plugin.toml"]);
    assert_eq!(
        std::fs::read(manifest_path(dir.path(), "notes")).expect("the manifest"),
        before
    );

    std::fs::remove_dir_all(&flat).expect("delete the flat directory");
    let source = dir.path().join("afkd-notes");
    std::fs::create_dir_all(&source).expect("mk the source tree");
    std::fs::write(source.join("afkd-plugin.toml"), conf_pack_manifest())
        .expect("write the source manifest");
    let (out, err, code) = run(dir.path(), &["install", &source.display().to_string()]);
    assert_eq!(code, Some(0), "{out}{err}");

    let (out, err, code) = run(dir.path(), &["plugins"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(err.is_empty(), "no fault is left: {err}");
    assert!(out.lines().any(|l| l.starts_with("@local/notes")), "{out}");
    let (out, err, code) = run(dir.path(), &["validate"]);
    assert_eq!(code, Some(0), "{out}{err}");
}

/// A proto 2 provider, `@test/echoer`, whose main kind is a **worker**: four typed
/// settings — one with a default — and three reply fields beyond the core ones.
const ECHOER: &str = r#"name = "@test/echoer"
version = "0.1.0"
proto = 2
shape = "provider"
source = "https://github.com/example/afkd-echoer"
exec = "afkd-echoer"

[[kind]]
name = "echoer"
role = "worker"
main = true

  [[kind.setting]]
  name = "model"
  type = "str"

  [[kind.setting]]
  name = "max_words"
  type = "int"

  [[kind.setting]]
  name = "strict"
  type = "bool"

  [[kind.setting]]
  name = "budget"
  type = "duration"
  default = "30s"

  [[kind.reply]]
  name = "verdict"
  type = "str"

  [[kind.reply]]
  name = "score"
  type = "int"

  [[kind.reply]]
  name = "tags"
  type = "list[str]"
"#;

#[test]
fn a_plugin_worker_kinds_reply_reads_its_text_and_declared_fields() {
    // At the surface: a proto 2 plugin's worker kind is loaded, sent a prompt from a service,
    // and its reply's `text` and manifest-declared fields are read in the slot — a multi-line,
    // wide-glyph `text`, a declared string and int, a declared list the plugin left out (its zero),
    // and an undeclared member ignored; and a read of a field the manifest does not declare is
    // refused at load.
    let dir = dir_with_config(NEUTRAL);
    let agent = "reviewer :: agent(echoer) {\n  timeout   5m\n  model     \"fast\"\n  \
                 max_words 40\n  strict    true\n}";
    let config = format!(
        r#"import "afkd"; import "std:int"; import "svc:interval"

import "@test/echoer"

{agent}

cards :: service(interval) {{
  work_dir "{root}"
  every    200ms
  jail     unconfined

  on_run proc(run: afkd.Run) {{
    match sh("test ! -f ran.marker") {{
      Ok(_) => {{
        $ touch ran.marker
        r := ok(ask reviewer(``
          review the デプロイ notes
            - touched `src/{{a,b}}.rs`
          ``
        )) ?? fail("no review")
        $ printf '%s|%s|%s|%s' #{{r.value}} #{{r.verdict}} #{{int.to_str(r.score)}} #{{int.to_str(len(r.tags))}} > reply.out
      }}
      Err(_) => {{ }}
    }}
  }}
}}
"#,
        root = dir.path().display(),
    );
    std::fs::write(daemon_afk(dir.path()), &config).expect("write config");

    // The validate leg, with its negative controls first: without the plugin the import
    // fails, a read of a field the manifest does not declare is refused at load, and with
    // the plugin and the declared fields the agent and every read of its reply check.
    let (out, err, code) = run(dir.path(), &["validate"]);
    assert_eq!(code, Some(1), "without the plugin: {out}{err}");
    install(dir.path(), "@test/echoer", ECHOER);
    let typo = config.replacen("#{r.verdict}", "#{r.verdikt}", 1);
    std::fs::write(daemon_afk(dir.path()), typo).expect("write the typo'd config");
    let (out, err, code) = run(dir.path(), &["validate"]);
    let shown = format!("{out}{err}");
    assert_eq!(code, Some(1), "an undeclared reply field: {shown}");
    assert!(
        shown.contains("daemon.afk:26:")
            && shown.contains("echoer.Reply has no field \"verdikt\"")
            && shown.contains("did you mean \"verdict\"?"),
        "the read is refused where it is written, with the declared field as its hint:\n{shown}"
    );
    std::fs::write(daemon_afk(dir.path()), &config).expect("write config");
    let (out, err, code) = run(dir.path(), &["validate"]);
    assert_eq!(code, Some(0), "with the plugin installed: {out}{err}");

    // The plugin keeps its request, then answers once. Written before the daemon starts,
    // so no exec races the write.
    let exec = plugins_root(dir.path())
        .join("@test/echoer")
        .join("afkd-echoer");
    write_executable(
        &exec,
        "#!/bin/sh\nhead -n 1 > request.json\n\
         printf '%s\\n' '{\"outcome\":\"finished\",\"proto\":2,\
         \"text\":\"LGTM — デプロイ ok\\nsecond line\",\
         \"fields\":{\"verdict\":\"approve\",\"score\":4,\"extra\":\"ignored\"}}'\n",
    );

    let reply = dir.path().join("reply.out");
    let child = spawn_headless(dir.path(), &[]);
    let landed = wait_for(&reply, Duration::from_secs(30));
    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    let log: String = run_logs(dir.path(), "cards")
        .iter()
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .collect();
    assert!(landed, "the slot never wrote its reply:\n{log}");
    assert_eq!(
        out.status.code(),
        Some(0),
        "graceful drain exits 0; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    assert_eq!(
        std::fs::read_to_string(&reply).expect("read the reply"),
        "LGTM — デプロイ ok\nsecond line|approve|4|0",
        "text verbatim, both reported fields typed, the unreported list empty"
    );

    let request: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(dir.path().join("request.json")).expect("the request"),
    )
    .expect("the request is one JSON line");
    assert_eq!(request["call"], "run");
    assert_eq!(request["proto"], 2);
    assert_eq!(
        request["settings"],
        serde_json::json!({"model": "fast", "max_words": 40, "strict": true, "budget": 30000}),
        "typed as declared, the default filled in, afkd's `timeout` kept back"
    );
    assert_eq!(
        request["task"]["worker_kind"], "echoer",
        "the kind as the manifest names it, not afkd's routing key"
    );
    assert_eq!(
        request["task"]["prompt"],
        "review the デプロイ notes\n  - touched `src/{a,b}.rs`"
    );
}

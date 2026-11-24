//! End-to-end a plugin's own state directory (docs/plugins.md, *A directory that outlives the
//! call*): the real `afkd` binary runs an interval service under a sandbox that refuses writes
//! anywhere but its `work_dir`, and the service calls a proto 2 plugin's actions, each over a
//! child started for that one call. The plugin, `@test/keeper`, keeps a value in the
//! `state_dir` its request names and reads it back in a later call, and in a call of a second
//! daemon started on the same home.
//!
//! Each child appends a line to `calls.log` in that directory, under a token it reads once
//! from the kernel's uuid file, so the log shows how many processes ran: the sandbox gives
//! every confined child its own pid namespace, where `$$` would be the same small number for
//! each. Before it keeps the value, `keep` tries to write beside its directory, in the
//! directories above it up to afkd's state directory, and in its own install directory, all
//! of which must stay untouched on the host.
//!
//! Gated on a host where a confined run can execute, as every live sandbox test is.

use std::fmt::Write as _;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::common::*;

/// `@test/keeper`'s proto 2 manifest: an action-only provider whose `keep(value)` keeps a
/// value and `recall(value)` answers ok only when the kept value is `value`.
const MANIFEST: &str = r#"name = "@test/keeper"
version = "0.1.0"
proto = 2
shape = "provider"
source = "https://example.com/afkd-keeper"
exec = "afkd-keeper"

[[action]]
name = "keep"
param = [ { name = "value", type = "str", required = true } ]

[[action]]
name = "recall"
param = [ { name = "value", type = "str", required = true } ]
"#;

/// The value kept and read back: a dash, wide glyphs and a check mark, which cross the wire
/// as UTF-8 and land in the file as written.
const VALUE: &str = "v-1 — 値 ✓";

/// The plugin's install directory under `home`.
fn install_dir(home: &Path) -> PathBuf {
    plugins_root(home).join("@test").join("keeper")
}

/// The service's `work_dir`, the one path its sandbox lets it write.
fn work_dir(home: &Path) -> PathBuf {
    home.join("work")
}

/// The plugin's executable. It reads its one request, takes `state_dir`, `action` and
/// `value` out of it, and logs `<token> <action>` to `calls.log` there. `keep` first tries
/// the four writes out of its grant, each allowed to fail, then writes the value whole
/// beside its final name and renames it into place; `recall` is ok only when the kept value
/// is the one it was given.
fn exec(home: &Path) -> String {
    format!(
        r#"#!/bin/sh
token=$(cat /proc/sys/kernel/random/uuid)
IFS= read -r request
field() {{ printf '%s\n' "$request" | sed -n "s/.*\"$1\":\"\([^\"]*\)\".*/\1/p"; }}
state=$(field state_dir)
action=$(field action)
value=$(field value)
printf '%s %s\n' "$token" "$action" >> "$state/calls.log"
case "$action" in
  keep)
    for escape in "$state/../escape" "$state/../../escape" "$state/../../../escape" \
        '{install}/escape'; do
      touch "$escape" 2>/dev/null || true
    done
    printf '%s' "$value" > "$state/.value.tmp"
    mv "$state/.value.tmp" "$state/value"
    printf '%s\n' '{{"ok":true}}' ;;
  recall)
    if [ "$(cat "$state/value")" = "$value" ]; then
      printf '%s\n' '{{"ok":true}}'
    else
      printf '%s\n' '{{"ok":false,"error":"it read back something else"}}'
    fi ;;
esac
"#,
        install = install_dir(home).display(),
    )
}

/// Which daemon the config is for: the first keeps the value and reads it back, the second
/// only reads it back.
#[derive(Debug, Clone, Copy)]
enum Phase {
    Keep,
    Recall,
}

impl Phase {
    /// The actions its one run calls, in order, and the marker it touches once all are ok.
    fn run(self) -> (&'static [&'static str], &'static str) {
        match self {
            Self::Keep => (&["keep", "recall"], "kept.marker"),
            Self::Recall => (&["recall"], "recalled.marker"),
        }
    }
}

/// The config for `phase`: `vault`, an interval service confined by `locked`, which lets it
/// read `/usr`, `/etc` and the plugins and write only its `work_dir`, calls the phase's
/// actions once, behind a sentinel, and touches the phase's marker when each was ok, failing
/// with the action's error otherwise.
fn config(home: &Path, phase: Phase) -> String {
    let (actions, marker) = phase.run();
    let work = work_dir(home);
    let mut calls = String::new();
    for action in actions {
        let _ = write!(
            calls,
            "    match keeper.{action}(\"{VALUE}\") {{\n      \
             .Ok(_) => {{ }}\n      \
             .Err(err) => fail(\"keeper.{action}: #{{err.message}}\")\n    }}\n"
        );
    }
    format!(
        r#"import "afkd"; import "std:fs"; import "svc:interval"

import "@test/keeper"

locked :: sandbox {{
  network    []
  read_only  [ "/usr", "/etc", "{plugins}" ]
  read_write [ "{work}" ]
  env        [ "PATH" ]
}}

vault :: service(interval) {{
  every    100ms
  work_dir "{work}"
  sandbox  locked

  on_run proc(run: afkd.Run) {{
    if fs.is_file("{sentinel}") {{ return }}
    $ touch '{sentinel}'
{calls}    $ touch '{marker}'
  }}
}}
"#,
        plugins = plugins_root(home).display(),
        work = work.display(),
        sentinel = work.join(format!("{marker}.sentinel")).display(),
    )
}

/// Runs a daemon on `home` until the phase's marker appears, up to 20 s, then drains it,
/// returning whether the marker appeared and the daemon's stderr.
fn run_phase(home: &Path, phase: Phase) -> (bool, String) {
    std::fs::write(daemon_afk(home), config(home, phase)).expect("write the config");
    let daemon = spawn_headless(home, &[]);
    let appeared = wait_for(&work_dir(home).join(phase.run().1), Duration::from_secs(20));
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, Duration::from_secs(10));
    (appeared, String::from_utf8_lossy(&out.stderr).into_owned())
}

/// Each line of the plugin's `calls.log`, as `(token, action)`.
fn calls(state: &Path) -> Vec<(String, String)> {
    std::fs::read_to_string(state.join("calls.log"))
        .unwrap_or_default()
        .lines()
        .map(|line| {
            let (token, action) = line.split_once(' ').unwrap_or((line, ""));
            (token.to_owned(), action.to_owned())
        })
        .collect()
}

#[test]
fn a_confined_call_keeps_a_file_the_next_call_reads_back() {
    if !sandbox_confinement_usable() {
        eprintln!(
            "SKIP e2e_plugin_state: `bwrap` and unprivileged user namespaces are not usable \
             here, so no confined call can run. plugin_host's recording-confiner tests carry \
             the grant's proof."
        );
        return;
    }
    let home = tempfile::TempDir::new().expect("tempdir");
    let dir = home.path();
    std::fs::create_dir_all(config_dir(dir)).expect("mk the config dir");
    std::fs::create_dir_all(work_dir(dir)).expect("mk the work dir");
    std::fs::create_dir_all(install_dir(dir)).expect("mk the plugin dir");
    std::fs::write(install_dir(dir).join("afkd-plugin.toml"), MANIFEST).expect("manifest");
    write_executable(&install_dir(dir).join("afkd-keeper"), exec(dir));
    std::fs::write(daemon_afk(dir), config(dir, Phase::Keep)).expect("write the config");
    let out = run_subcommand_args(dir, &["validate"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the config loads:\n{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    // The first daemon: one child keeps the value, the next reads it back.
    let (kept, said) = run_phase(dir, Phase::Keep);
    assert!(
        kept,
        "the value was never kept and read back; stderr=\n{said}"
    );
    let state = plugin_state_dir(dir, "@test/keeper");
    assert_eq!(
        std::fs::read_to_string(state.join("value")).expect("the kept file"),
        VALUE
    );
    assert!(
        !state.join(".value.tmp").exists(),
        "the whole file was renamed into place"
    );
    let mode = std::fs::symlink_metadata(&state)
        .expect("the state directory")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o700, "{mode:o}");
    let first = calls(&state);
    assert_eq!(
        first.iter().map(|(_, a)| a.as_str()).collect::<Vec<_>>(),
        ["keep", "recall"],
        "{first:?}"
    );
    assert!(
        !first[0].0.is_empty() && first[0].0 != first[1].0,
        "two processes ran, each with a token of its own: {first:?}"
    );

    // Nothing of afkd's state but the plugin's own directory was writable, nor the plugin's
    // own install.
    for escape in [
        plugin_state_dir(dir, "@test").join("escape"),
        state_dir(dir).join("plugin-state").join("escape"),
        state_dir(dir).join("escape"),
        install_dir(dir).join("escape"),
    ] {
        assert!(
            escape.symlink_metadata().is_err(),
            "a confined child wrote {}",
            escape.display()
        );
    }

    // A second daemon on the same home, whose config never keeps anything, reads back what a
    // child of the first kept.
    let (recalled, said) = run_phase(dir, Phase::Recall);
    assert!(
        recalled,
        "the kept value did not outlive the daemon; stderr=\n{said}"
    );
    let all = calls(&state);
    assert_eq!(all.len(), 3, "{all:?}");
    assert_eq!(all[2].1, "recall");
    assert!(
        all[..2].iter().all(|(token, _)| *token != all[2].0),
        "the third call was a process of its own: {all:?}"
    );
}

//! End to end through the real daemon: a jailed block runs in a confined `afkd jail-eval`
//! process (ADR-0086), so the kernel confines every std call in it, not only its `$` lines and
//! agents, while the block still gives its value and still acts on the daemon's services.
//!
//! Gated on a host that confines (`bwrap` and usable unprivileged user namespaces): a jail's
//! child is started under the jail's own confinement, which a host without it cannot give.

use std::path::Path;
use std::time::Duration;

use crate::common::*;

/// What the daemon's environment holds that no jail lists, with wide glyphs.
const DAEMON_ONLY: &str = "日本 ✓ daemon";

/// Skips loudly when this host cannot confine.
fn confines() -> bool {
    let usable = sandbox_confinement_usable();
    if !usable {
        eprintln!(
            "SKIP e2e_jail_process: `bwrap` and unprivileged user namespaces are not usable \
             here, so no jail child can start. The always-on proof is afkd_system's \
             process-jail tests and the engine's channel tests."
        );
    }
    usable
}

/// Writes `config` as the entry of `dir`, where the config names the dir as `{home}`.
fn write_config(dir: &tempfile::TempDir, config: &str) {
    std::fs::write(
        daemon_afk(dir.path()),
        config.replace("{home}", &dir.path().display().to_string()),
    )
    .expect("write the config");
}

/// A jailed block gives its value; a write it makes outside what its jail binds fails and leaves
/// nothing behind, where the same write outside any jail lands; a variable the jail does not
/// list reads `nil` inside it and as the daemon holds it outside; the channel's own variable is
/// never seen; and the hostname is the jail's.
#[test]
fn a_jailed_block_runs_confined_in_its_own_process() {
    if !confines() {
        return;
    }
    let dir = dir_with_config("");
    let unbound = tempfile::TempDir::new().expect("a second, unbound dir");
    let config = r##"import "afkd"; import "svc:interval"; import "std:fs"; import "std:env"; import "std:int"; import "std:os"

box :: jail {
  network    []
  read_only  [ "/usr", "/etc" ]
  read_write [ "{home}" ]
}

try_write :: proc(path: str) -> str {
  match fs.write_file(path, "written") {
    Ok() => return "Ok"
    Err(_) => return "Err"
  }
}

worker :: service(interval) {
  every    100ms
  work_dir "{home}"

  on_run proc(run: afkd.Run) {
    match sh("test ! -f done.marker") {
      Ok(_) => {
        sum := jailed box {
          40 + 2
        }
        wrote := jailed box {
          try_write("{unbound}/inside.txt")
        }
        inside := jailed box {
          env.get("AFKD_E2E_DAEMON_ONLY") ?? "nil"
        }
        channel := jailed box {
          env.get("AFKD_JAIL_CHANNEL") ?? "nil"
        }
        host := jailed box {
          os.hostname()
        }
        outside := env.get("AFKD_E2E_DAEMON_ONLY") ?? "nil"
        outside_wrote := try_write("{unbound}/outside.txt")
        lines: list[str] = [
          "sum=#{int.to_str(sum)}",
          "wrote=#{wrote}",
          "inside=#{inside}",
          "channel=#{channel}",
          "host=#{host}",
          "outside=#{outside}",
          "outside_wrote=#{outside_wrote}",
        ]
        mut out := ""
        for line in lines {
          out = "#{out}#{line}\n"
        }
        _ = fs.write_file("results.txt", out)
        $ touch done.marker
      }
      Err(_) => { }
    }
  }
}
"##
    .replace("{unbound}", &unbound.path().display().to_string());
    write_config(&dir, &config);

    let out = run_observing_with_env(dir.path(), &[("AFKD_E2E_DAEMON_ONLY", DAEMON_ONLY)], DONE);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{stderr}");

    let results = std::fs::read_to_string(dir.path().join("results.txt")).expect("read results");
    assert_eq!(
        results.lines().collect::<Vec<_>>(),
        [
            "sum=42".to_owned(),
            "wrote=Err".to_owned(),
            "inside=nil".to_owned(),
            "channel=nil".to_owned(),
            "host=afkd-jail".to_owned(),
            format!("outside={DAEMON_ONLY}"),
            "outside_wrote=Ok".to_owned(),
        ],
        "stderr=\n{stderr}"
    );
    assert!(
        !unbound.path().join("inside.txt").exists(),
        "the jailed write left a file behind"
    );
    assert!(
        unbound.path().join("outside.txt").exists(),
        "the write outside any jail landed"
    );
}

/// A program a narrower jail starts runs: on a merged-/usr host the jail child is given the
/// loader at a path through `/lib64`, and the jail still has `/lib64` as the host's link, so the
/// sandbox nested in it for the inner jail, which passes on fewer variables, recreates it and
/// `/bin/sh` finds its loader.
#[test]
fn a_program_a_jail_starts_finds_its_loader() {
    if !confines() || !nests() {
        return;
    }
    let dir = dir_with_config("");
    let config = r#"import "afkd"; import "svc:interval"; import "std:fs"

box :: jail {
  network    []
  read_only  [ "/usr", "/etc" ]
  read_write [ "{home}" ]
  env        [ "PATH" ]
}

inner :: jail {
  env []
}

worker :: service(interval) {
  every    100ms
  work_dir "{home}"

  on_run proc(run: afkd.Run) {
    match sh("test ! -f done.marker") {
      Ok(_) => {
        ran := jailed box {
          jailed inner {
            match sh("/bin/sh -c 'echo ran'") {
              Ok(r) => r.stdout
              Err(e) => "Err #{e.message}"
            }
          }
        }
        _ = fs.write_file("results.txt", ran)
        $ touch done.marker
      }
      Err(_) => { }
    }
  }
}
"#;
    write_config(&dir, config);

    let out = run_observing_with_env(dir.path(), &[], DONE);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{stderr}");
    let results = std::fs::read_to_string(dir.path().join("results.txt")).unwrap_or_default();
    assert_eq!(results.trim(), "ran", "stderr=\n{stderr}");
}

/// A `bwrap` that starts a sandbox from the test's own user namespace and refuses one inside
/// any other, as Ubuntu's `bwrap-userns-restrict` profile does from the host, which `dir` holds
/// at `bin/bwrap`. The test's namespace stands in for the host's, so the test also runs where
/// it is itself already in a jail, as a build inside afkd is.
fn plant_bwrap_that_cannot_nest(dir: &Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let real = which_bwrap();
    let own = std::fs::read_link("/proc/self/ns/user").expect("read this test's user namespace");
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).expect("make the bin dir");
    let wrapper = bin.join("bwrap");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\n\
             if [ \"$(readlink /proc/self/ns/user)\" != '{}' ]; then\n\
             echo 'bwrap: No permissions to create a new namespace' >&2\n\
             exit 1\n\
             fi\n\
             exec {} \"$@\"\n",
            own.display(),
            real.display()
        ),
    )
    .expect("write the wrapper");
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755))
        .expect("make the wrapper executable");
    bin
}

/// Where this host's `bwrap` is, by its `PATH`.
fn which_bwrap() -> std::path::PathBuf {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .map(|dir| dir.join("bwrap"))
        .find(|candidate| candidate.is_file())
        .expect("bwrap on the PATH, which confines() found")
}

/// A spawn with its jail's own policy starts no `bwrap` of its own (ADR-0086 §2): with a `bwrap`
/// that cannot nest, a jailed block's `git` and `$` line still run.
#[test]
fn a_spawn_with_its_jails_own_policy_runs_where_bwrap_cannot_nest() {
    if !confines() {
        return;
    }
    let dir = dir_with_config("");
    let bin = plant_bwrap_that_cannot_nest(dir.path());
    let config = r#"import "afkd"; import "svc:interval"; import "std:fs"

box :: jail {
  network    []
  read_only  [ "/usr", "/etc" ]
  read_write [ "{home}" ]
}

worker :: service(interval) {
  every    100ms
  work_dir "{home}"

  on_run proc(run: afkd.Run) {
    match sh("test ! -f done.marker") {
      Ok(_) => {
        git := jailed box {
          $ touch "日本 line.marker"
          match sh("git --version") {
            Ok(_) => "git ran"
            Err(e) => "Err #{e.message}"
          }
        }
        _ = fs.write_file("results.txt", git)
        $ touch done.marker
      }
      Err(_) => { }
    }
  }
}
"#;
    write_config(&dir, config);
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    let out = run_observing_with_env(dir.path(), &[("PATH", &path)], DONE);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{stderr}");
    let results = std::fs::read_to_string(dir.path().join("results.txt")).unwrap_or_default();
    assert_eq!(results.trim(), "git ran", "stderr=\n{stderr}");
    assert!(
        dir.path().join("日本 line.marker").exists(),
        "the jailed $ line ran; stderr=\n{stderr}"
    );
}

/// Whether a `bwrap` runs its program in a user namespace other than this test's own, which is
/// what makes the planted wrapper refuse inside the outer jail. Skips loudly when it does not.
fn bwrap_makes_its_own_user_namespace() -> bool {
    let own = std::fs::read_link("/proc/self/ns/user").ok();
    let inside = std::process::Command::new("bwrap")
        .args(["--ro-bind", "/", "/", "readlink", "/proc/self/ns/user"])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned());
    let distinct = match (&own, &inside) {
        (Some(own), Some(inside)) => !inside.is_empty() && own.display().to_string() != *inside,
        _ => false,
    };
    if !distinct {
        eprintln!(
            "SKIP e2e_jail_process nested refusal: `bwrap` gives its program no user namespace of \
             its own here, so the planted `bwrap` would not refuse inside the outer jail."
        );
    }
    distinct
}

/// A narrower jail inside a jail, on a host whose `bwrap` cannot make a namespace inside another,
/// fails its block saying the host refuses it, then `bwrap`'s own line, in the run's trace.
#[test]
fn a_narrower_nested_jail_where_bwrap_cannot_nest_says_the_host_refuses_it() {
    if !confines() || !bwrap_makes_its_own_user_namespace() {
        return;
    }
    let dir = dir_with_config("");
    let bin = plant_bwrap_that_cannot_nest(dir.path());
    let config = r#"import "afkd"; import "svc:interval"

box :: jail {
  network    []
  read_only  [ "/usr", "/etc" ]
  read_write [ "{home}" ]
  env        [ "PATH" ]
}

inner :: jail {
  network   []
  read_only [ "/usr", "/etc" ]
  env       []
}

worker :: service(interval) {
  every    100ms
  work_dir "{home}"

  on_run proc(run: afkd.Run) {
    match sh("test ! -f started.marker") {
      Ok(_) => {
        $ touch started.marker
        _ = jailed box {
          jailed inner {
            match sh("true") {
              Ok(_) => "ran"
              Err(e) => "Err #{e.message}"
            }
          }
        }
      }
      Err(_) => {
        $ touch done.marker
      }
    }
  }
}
"#;
    write_config(&dir, config);
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    let out = run_observing_with_env(dir.path(), &[("PATH", &path)], DONE);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let traces: Vec<String> = run_traces(dir.path(), "worker")
        .iter()
        .filter_map(|trace| std::fs::read_to_string(trace).ok())
        .collect();
    let wanted = "a jail inside a jail cannot start here";
    let line = "bwrap: No permissions to create a new namespace";
    let holding: Vec<&String> = traces
        .iter()
        .filter(|trace| trace.contains(wanted))
        .collect();
    assert_eq!(
        holding.len(),
        1,
        "one trace holds the explanation; traces={traces:#?}\nstderr=\n{stderr}"
    );
    let trace = holding[0];
    let at = trace.find(wanted).expect("the explanation is in the trace");
    assert!(
        trace[at..].contains(line),
        "bwrap's line follows the explanation: {trace}"
    );
    assert!(
        trace.contains("apparmor_restrict_unprivileged_userns")
            && trace.contains("bwrap-userns-restrict"),
        "the explanation names what refuses it: {trace}"
    );
}

/// What the order log holds once a driver has stopped the service `db` and started it again,
/// each waited for, with a line after each; the driver does it inside a jail when `jailed`.
fn lifecycle_order(jailed: bool) -> Vec<String> {
    let dir = dir_with_config("");
    let (open, close) = if jailed {
        ("jailed box {", "}")
    } else {
        ("", "")
    };
    let config = r#"import "afkd"; import "svc:interval"; import "svc:manual"

box :: jail {
  network    []
  read_only  [ "/usr", "/etc" ]
  read_write [ "{home}" ]
}

db :: service(manual) {
  work_dir "{home}"

  on_start proc() {
    $ sleep 0.5; echo db-started >> order.log
  }

  on_run proc(run: afkd.Run) {
    $ true
  }

  on_stop proc() {
    $ sleep 0.3; echo db-stopped >> order.log
  }
}

driver :: service(interval) {
  every    100ms
  work_dir "{home}"

  on_run proc(run: afkd.Run) {
    match sh("test ! -f driven.marker") {
      Ok(_) => {
        $ touch driven.marker
        {open}
          _ = afkd.stop("db", wait=true)
          $ echo after-stop >> order.log
          _ = afkd.start("db", wait=true)
          $ echo after-start >> order.log
        {close}
        $ touch done.marker
      }
      Err(_) => { }
    }
  }
}
"#
    .replace("{open}", open)
    .replace("{close}", close);
    write_config(&dir, &config);

    let out = run_observing_with_env(dir.path(), &[], DONE);
    assert_eq!(
        out.status.code(),
        Some(0),
        "graceful drain exits 0; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    std::fs::read_to_string(dir.path().join("order.log"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

/// `afkd.stop` and `afkd.start` inside a jail act on their service as they do outside one: a
/// waiting stop has `on_stop` done before the next statement, and a waiting start has `on_start`
/// done, so the log reads the same in both.
#[test]
fn a_jailed_driver_orders_the_lifecycle_as_a_driver_outside_a_jail_does() {
    if !confines() {
        return;
    }
    let outside = lifecycle_order(false);
    let inside = lifecycle_order(true);
    // The boot start, the waited stop, the waited start, then the quit's drain of `db`.
    assert_eq!(
        outside,
        [
            "db-started",
            "db-stopped",
            "after-stop",
            "db-started",
            "after-start",
            "db-stopped"
        ],
        "outside a jail each waiting step had its target's hook done first"
    );
    assert_eq!(inside, outside, "the same sequence inside a jail");
}

// ---- a stopped or dead jail process leaves nothing behind -----------------------------

/// The variable the daemon of a case holds, with a value of its own, that its jail lists: every
/// process the jail starts carries it, so `/proc` shows which processes are the case's.
const MARK_VAR: &str = "AFKD_E2E_RUN_MARK";

/// A value for [`MARK_VAR`] no other case, run or process shares, with wide glyphs.
fn unique_mark() -> String {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    format!(
        "夜間 ✓ {}-{}-{nanos}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

/// `@test/probe`'s proto 2 manifest: the action `look`, which says whether the plugin's own
/// process can read a path, and the withable `hold`, which does nothing but keep its process.
const PROBE_MANIFEST: &str = r#"name = "@test/probe"
version = "0.1.0"
proto = 2
shape = "provider"
source = "https://example.com/afkd-probe"
exec = "afkd-probe"

[[action]]
name = "look"

  [[action.param]]
  name = "label"
  type = "str"
  required = true

  [[action.param]]
  name = "path"
  type = "str"
  required = true

[[withable]]
name = "hold"

  [[withable.param]]
  name = "name"
  type = "str"
  required = true
"#;

/// The executable of `@test/probe`: `hello` is greeted in proto 2 and everything else is ok. A
/// `look` appends `<label>=readable` or `<label>=denied` to `plugin-saw.log` in `home`, by whether
/// the plugin's own process can read the path it is given.
fn probe_exec(home: &Path) -> String {
    format!(
        r#"#!/bin/sh
saw='{saw}'
reply() {{ printf '%s\n' "$1"; }}
field() {{ printf '%s\n' "$request" | sed -n "s/.*\"$1\":\"\([^\"]*\)\".*/\1/p"; }}
while IFS= read -r request; do
  call=$(printf '%s\n' "$request" | sed -n 's/^{{"call":"\([a-z_]*\)".*/\1/p')
  case "$call" in
    hello) reply '{{"ok":true,"proto":2}}' ;;
    call)
      label=$(field label)
      path=$(field path)
      if [ -r "$path" ]; then echo "$label=readable" >> "$saw"; else echo "$label=denied" >> "$saw"; fi
      reply '{{"ok":true}}' ;;
    *) reply '{{"ok":true}}' ;;
  esac
done
"#,
        saw = home.join("plugin-saw.log").display()
    )
}

/// Plants `@test/probe` under the plugins of `home`.
fn plant_probe(home: &Path) {
    let plugin = plugins_root(home).join("@test").join("probe");
    std::fs::create_dir_all(&plugin).expect("mk the plugin dir");
    std::fs::write(plugin.join("afkd-plugin.toml"), PROBE_MANIFEST).expect("write the manifest");
    write_executable(&plugin.join("afkd-probe"), probe_exec(home));
}

/// Every process id in `/proc`.
fn all_pids() -> Vec<i32> {
    std::fs::read_dir("/proc")
        .expect("read /proc")
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
        .collect()
}

/// The processes whose environment holds `MARK_VAR=<mark>`, but for `daemon_pid`: the ones a
/// jail the daemon started has made.
fn marked_pids(mark: &str, daemon_pid: i32) -> Vec<i32> {
    let wanted = format!("{MARK_VAR}={mark}").into_bytes();
    all_pids()
        .into_iter()
        .filter(|&pid| pid != daemon_pid)
        .filter(|&pid| {
            std::fs::read(format!("/proc/{pid}/environ"))
                .is_ok_and(|environ| environ.split(|&byte| byte == 0).any(|var| var == wanted))
        })
        .collect()
}

/// The state, parent and process group of `pid`, read from `/proc/<pid>/stat`.
fn stat_of(pid: i32) -> Option<(char, i32, i32)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // `comm` may hold spaces and parentheses, so the fields start after the last `)`.
    let (_, rest) = stat.rsplit_once(')')?;
    let mut fields = rest.split_whitespace();
    let state = fields.next()?.chars().next()?;
    let parent = fields.next()?.parse().ok()?;
    let pgrp = fields.next()?.parse().ok()?;
    Some((state, parent, pgrp))
}

/// The process group of `pid`, if it is there.
fn pgrp(pid: i32) -> Option<i32> {
    stat_of(pid).map(|(_, _, pgrp)| pgrp)
}

/// The command line of `pid`, its arguments joined by spaces; empty if it is gone.
fn cmdline(pid: i32) -> String {
    std::fs::read(format!("/proc/{pid}/cmdline")).map_or_else(
        |_| String::new(),
        |bytes| String::from_utf8_lossy(&bytes).replace('\0', " "),
    )
}

/// The command lines of `pids`, for a failure to show.
fn cmdlines(pids: &[i32]) -> Vec<String> {
    pids.iter().map(|&pid| cmdline(pid)).collect()
}

/// The live processes in any of `groups`.
fn in_groups(groups: &[i32]) -> Vec<i32> {
    all_pids()
        .into_iter()
        .filter(|&pid| {
            stat_of(pid).is_some_and(|(state, _, group)| state != 'Z' && groups.contains(&group))
        })
        .collect()
}

/// Polls `ready` until it holds, up to `budget`; whether it did.
fn until(budget: Duration, mut ready: impl FnMut() -> bool) -> bool {
    let deadline = std::time::Instant::now() + budget;
    loop {
        if ready() {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Whether a `bwrap` can start another `bwrap`, as a jail inside a jail needs. Skips loudly when
/// it cannot.
fn nests() -> bool {
    let confine = ["--die-with-parent", "--unshare-pid", "--unshare-uts"];
    let nested = std::process::Command::new("bwrap")
        .args(confine)
        .args(["--ro-bind", "/", "/", "--"])
        .arg("bwrap")
        .args(confine)
        .args(["--ro-bind", "/", "/", "--", "true"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if !nested {
        eprintln!(
            "SKIP e2e_jail_process nested: `bwrap` cannot start `bwrap` here, so no jail can \
             start inside a jail. The always-on proof is the engine's channel tests."
        );
    }
    nested
}

/// `(exit code, stdout, stderr)` of the subcommand `args`, run under `dir` and told to settle a
/// stop within a second and a half.
fn control(dir: &Path, args: &[&str]) -> (Option<i32>, String, String) {
    let out = run_subcommand_args_with_env(dir, args, &[("AFKD_CONTROL_SETTLE_MS", "1500")]);
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).trim_end().to_owned(),
        String::from_utf8_lossy(&out.stderr).trim_end().to_owned(),
    )
}

/// The process id of `daemon`.
fn pid_of(daemon: &Daemon) -> i32 {
    i32::try_from(daemon.id()).expect("a process id fits an i32")
}

/// A home with the config `config` and `@test/probe` planted, which `afk validate` takes: that
/// holds on a host that cannot confine too.
fn home_with_probe(config: &str) -> tempfile::TempDir {
    let dir = dir_with_config("");
    write_config(&dir, config);
    plant_probe(dir.path());
    let out = run_subcommand_args(dir.path(), &["validate"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the config loads:\n{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    dir
}

/// Drains `daemon` with an interrupt and asserts it exits 0.
fn drain_cleanly(daemon: Daemon) {
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, Duration::from_secs(10));
    assert_eq!(
        out.status.code(),
        Some(0),
        "the drain exits 0; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A run stopped in the middle of a `$ sleep`, inside a jail and a plugin scope, leaves nothing
/// behind: a wind-down lets it go on, and an abandon takes the jail's child, the `sleep` and the
/// plugin's process, so no process carrying the case's marker is left in `/proc`, and none is in
/// a process group any of them was in.
#[test]
fn stopping_a_run_mid_sleep_with_a_plugin_scope_open_leaves_nothing_behind() {
    let config = r#"import "afkd"; import "svc:interval"; import "@test/probe"

box :: jail {
  network    []
  read_only  [ "/usr", "/etc" ]
  read_write [ "{home}" ]
  env        [ "AFKD_E2E_RUN_MARK" ]
}

worker :: service(interval) {
  every    100ms
  work_dir "{home}"

  on_run proc(run: afkd.Run) {
    match sh("test ! -f started.marker") {
      Ok(_) => {
        $ touch started.marker
        jailed box {
          with probe.hold("夜間 ✓") {
            $ sleep 900
          }
        }
      }
      Err(_) => { }
    }
  }
}
"#;
    let dir = home_with_probe(config);
    if !confines() {
        return;
    }
    let mark = unique_mark();
    let daemon = spawn_headless_with_env(dir.path(), &[], &[(MARK_VAR, &mark)]);
    let daemon_pid = pid_of(&daemon);
    let running = |program: &str| {
        marked_pids(&mark, daemon_pid)
            .into_iter()
            .any(|pid| cmdline(pid).contains(program))
    };
    assert!(
        until(Duration::from_secs(30), || running("sleep 900")
            && running("afkd-probe")),
        "the run never held its sleep and its plugin; marked: {:?}",
        cmdlines(&marked_pids(&mark, daemon_pid))
    );
    // The daemon's own group is no jail's: it outlives the stop.
    let daemons = pgrp(daemon_pid);
    let groups: Vec<i32> = marked_pids(&mark, daemon_pid)
        .into_iter()
        .filter_map(pgrp)
        .filter(|&group| Some(group) != daemons)
        .collect();
    assert!(!groups.is_empty(), "the marked processes have groups");

    let (code, out, err) = control(dir.path(), &["stop", "worker"]);
    assert_eq!(code, Some(0), "stderr=\n{err}");
    assert_eq!(out, "worker: draining a run in flight");
    assert!(running("sleep 900"), "a wind-down leaves the run going");

    let (code, out, err) = control(dir.path(), &["stop", "--abandon", "worker"]);
    assert_eq!(code, Some(0), "stderr=\n{err}");
    assert_eq!(out, "worker: abandoned");
    assert!(
        until(Duration::from_secs(10), || {
            marked_pids(&mark, daemon_pid).is_empty() && in_groups(&groups).is_empty()
        }),
        "left behind: marked {:?}, in the groups {:?}",
        cmdlines(&marked_pids(&mark, daemon_pid)),
        cmdlines(&in_groups(&groups))
    );

    let status = run_subcommand_args(dir.path(), &["status"]);
    assert_eq!(
        status.status.code(),
        Some(0),
        "the daemon still answers; stderr=\n{}",
        String::from_utf8_lossy(&status.stderr)
    );
    drain_cleanly(daemon);
}

/// A jail's child killed with SIGKILL fails its scope with how it ended, and the daemon goes on
/// serving: the next run of the service runs, and nothing of the case is left.
#[test]
fn a_jail_child_killed_with_sigkill_fails_its_scope_and_the_daemon_serves_on() {
    let config = r#"import "afkd"; import "svc:interval"

box :: jail {
  network    []
  read_only  [ "/usr", "/etc" ]
  read_write [ "{home}" ]
  env        [ "AFKD_E2E_RUN_MARK" ]
}

worker :: service(interval) {
  every    100ms
  work_dir "{home}"

  on_run proc(run: afkd.Run) {
    match sh("test ! -f started.marker") {
      Ok(_) => {
        $ touch started.marker
        jailed box {
          $ sleep 900
        }
      }
      Err(_) => {
        $ touch served-after.marker
      }
    }
  }
}
"#;
    let dir = home_with_probe(config);
    if !confines() {
        return;
    }
    let mark = unique_mark();
    let daemon = spawn_headless_with_env(dir.path(), &[], &[(MARK_VAR, &mark)]);
    let daemon_pid = pid_of(&daemon);
    assert!(
        until(Duration::from_secs(30), || marked_pids(&mark, daemon_pid)
            .into_iter()
            .any(|pid| cmdline(pid).contains("sleep 900"))),
        "the run never held its sleep"
    );
    // The jail's child is the daemon's own child, and leads its group.
    let child = all_pids()
        .into_iter()
        .find(|&pid| {
            stat_of(pid).is_some_and(|(_, parent, _)| parent == daemon_pid)
                && cmdline(pid).contains("jail-eval")
        })
        .expect("the daemon has a jail child");
    // SAFETY: `kill` with a negative pid names a process group, and SIGKILL is a valid signal.
    assert_eq!(unsafe { libc::kill(-child, libc::SIGKILL) }, 0);

    assert!(
        wait_for(
            &dir.path().join("served-after.marker"),
            Duration::from_secs(30)
        ),
        "the daemon never ran again"
    );
    let reason = "the jail's process ended: signal: 9 (SIGKILL)";
    let traces: Vec<String> = run_traces(dir.path(), "worker")
        .iter()
        .filter_map(|trace| std::fs::read_to_string(trace).ok())
        .collect();
    assert!(
        traces.iter().any(|trace| trace.contains(reason)),
        "no trace holds {reason:?}: {traces:#?}"
    );
    assert!(
        until(Duration::from_secs(10), || marked_pids(&mark, daemon_pid)
            .is_empty()),
        "left behind: {:?}",
        cmdlines(&marked_pids(&mark, daemon_pid))
    );
    drain_cleanly(daemon);
}

/// A file read in an inner jail is the meet of the two jails' binds: a path the outer binds and
/// the inner does not reads in the outer and fails in the inner. A plugin's process called there
/// gets the inner meet too, and cannot read it.
#[test]
fn an_inner_jail_narrows_a_file_read_and_a_plugin_call_to_its_meet() {
    let outer_only = tempfile::TempDir::new().expect("a dir only the outer jail binds");
    std::fs::write(outer_only.path().join("probe.txt"), "ünï 日本").expect("write the probe");
    let config = r#"import "afkd"; import "svc:interval"; import "std:fs"; import "@test/probe"

outer :: jail {
  network    []
  read_only  [ "/usr", "/etc", "{outer_only}" ]
  read_write [ "{home}" ]
}

inner :: jail {
  network    []
  read_only  [ "/usr", "/etc" ]
  read_write [ "{home}" ]
}

read_probe :: proc(p: str) -> str {
  match fs.read_file(p) {
    Ok(_) => return "Ok"
    Err(_) => return "Err"
  }
}

worker :: service(interval) {
  every    100ms
  work_dir "{home}"

  on_run proc(run: afkd.Run) {
    match sh("test ! -f done.marker") {
      Ok(_) => {
        jailed outer {
          o := read_probe("{outer_only}/probe.txt")
          _ = probe.look("outer", "{outer_only}/probe.txt")
          i := jailed inner {
            _ = probe.look("inner", "{outer_only}/probe.txt")
            read_probe("{outer_only}/probe.txt")
          }
          _ = fs.write_file("results.txt", "outer=#{o}\ninner=#{i}\n")
        }
        $ touch done.marker
      }
      Err(_) => { }
    }
  }
}
"#
    .replace("{outer_only}", &outer_only.path().display().to_string());
    let dir = home_with_probe(&config);
    if !confines() || !nests() {
        return;
    }

    let out = run_observing_with_env(dir.path(), &[], DONE);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{stderr}");
    let read = |name: &str| std::fs::read_to_string(dir.path().join(name)).unwrap_or_default();
    assert_eq!(
        read("results.txt").lines().collect::<Vec<_>>(),
        ["outer=Ok", "inner=Err"],
        "stderr=\n{stderr}"
    );
    assert_eq!(
        read("plugin-saw.log").lines().collect::<Vec<_>>(),
        ["outer=readable", "inner=denied"],
        "stderr=\n{stderr}"
    );
}

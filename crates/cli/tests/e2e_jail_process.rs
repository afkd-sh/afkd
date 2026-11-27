//! End to end through the real daemon: a jailed block runs in a confined `afkd jail-eval`
//! process (ADR-0086), so the kernel confines every std call in it, not only its `$` lines and
//! agents, while the block still gives its value and still acts on the daemon's services.
//!
//! Gated on a host that confines (`bwrap` and usable unprivileged user namespaces): a jail's
//! child is started under the jail's own confinement, which a host without it cannot give.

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
    let config = r##"import "afkd"; import "svc:interval"; import "std:fs"; import "std:env"; import "std:os"

box :: jail {
  network    []
  read_only  [ "/usr", "/etc" ]
  read_write [ "{home}" ]
}

try_write :: proc(path: str) -> str {
  match fs.write_file(path, "written") {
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
          "sum=#{sum}",
          "wrote=#{wrote}",
          "inside=#{inside}",
          "channel=#{channel}",
          "host=#{host}",
          "outside=#{outside}",
          "outside_wrote=#{outside_wrote}"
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
    $ echo db-started >> order.log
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
          afkd.stop("db", wait=true)
          $ echo after-stop >> order.log
          afkd.start("db", wait=true)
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
    let at = |lines: &[String], line: &str| lines.iter().position(|seen| seen == line);
    assert!(
        at(&outside, "db-stopped") < at(&outside, "after-stop"),
        "outside a jail the waiting stop ordered the target's on_stop first: {outside:?}"
    );
    assert_eq!(inside, outside, "the same sequence inside a jail");
}

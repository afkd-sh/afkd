//! `daemon.*` is the one std namespace for acting on the running daemon (lang-v2 §14.3,
//! §14.4); the old `svc.`, `queue.` and `afkd.` spellings are unknown names naming it.
//! Each load error is a golden of the full §18.1 text.

mod support;

use afkd_lang::ir::{Callee, Expr, SettingValue, StmtKind};
use support::{assert_typecheck, build_ir, config_dir};

/// A daemon block, a lane, and a service `web` on it that the calls below act on.
const DECLS: &str = r#"

daemon {
  runs_dir "/srv/afkd/runs"
}

heavy :: queue {
  capacity 2
}

web :: service(manual) {
  queue heavy
  on_run(run: core.Run) {
    $ echo 起動
  }
}
"#;

#[test]
fn every_daemon_call_checks_and_lowers() {
    let src = format!(
        r##"import "core"; import "core:daemon"; import "core:schedule"{DECLS}
upkeep :: service(manual) {{
  on_run(run: core.Run) {{
    r := daemon.start(web)
    _ = daemon.stop(self)
    _ = daemon.restart(web, wait=true, timeout=5m)
    _ = daemon.run(web, wait=false)
    _ = daemon.set_capacity(heavy, 1)
    _ = daemon.reset_capacity(heavy)
    q := daemon.reload()
    _ = daemon.quit()
    $ echo "#{{r == nil}} — 再起動: #{{q == nil}}"
    if q != nil {{
      $ echo "#{{q.message}} #{{q.service}}"
    }}
  }}
}}
"##
    );
    let dir = config_dir(&[("daemon.afkd", &src)]);
    assert_typecheck(dir.path(), &[], &[], "");
    let program = build_ir(dir.path(), &[], &[])
        .unwrap_or_else(|errors| panic!("every daemon call lowers:\n{errors}"));
    assert!(program.daemon.is_some());
    let upkeep = program
        .services
        .iter()
        .find(|s| s.origin.identity == "upkeep")
        .expect("upkeep is a service");
    let Some(SettingValue::Code(code)) = upkeep.settings.get("on_run") else {
        panic!("on_run is a code slot");
    };
    let called: Vec<(Option<&str>, &str)> = code
        .body
        .stmts
        .iter()
        .filter_map(|stmt| match &stmt.kind {
            StmtKind::Let {
                value: Expr::Call { callee, .. },
                ..
            }
            | StmtKind::Discard(Expr::Call { callee, .. }) => Some(callee),
            _ => None,
        })
        .map(|callee| match callee {
            Callee::Std { ns, name } => (*ns, *name),
            other => panic!("expected a std call, found {other:?}"),
        })
        .collect();
    let daemon = Some("daemon");
    assert_eq!(
        called,
        [
            (daemon, "start"),
            (daemon, "stop"),
            (daemon, "restart"),
            (daemon, "run"),
            (daemon, "set_capacity"),
            (daemon, "reset_capacity"),
            (daemon, "reload"),
            (daemon, "quit"),
        ]
    );
}

#[test]
fn a_written_nil_wait_is_an_omitted_one() {
    // `~wait: bool? = nil, ~timeout: duration = 10m` (§14.3): the load errors key on what
    // is written, and a written `nil` is no `wait` at all.
    let src = format!(
        r##"import "core"; import "core:daemon"; import "core:schedule"{DECLS}
upkeep :: service(manual) {{
  on_run(run: core.Run) {{
    _ = daemon.stop(web, wait=nil)
    _ = daemon.stop(self, wait=nil)
    _ = daemon.stop(self, wait=nil, timeout=5m)
    _ = daemon.stop(self, timeout=5m)
    _ = daemon.stop(web, wait="yes")
    _ = daemon.restart(web, wait=false)
    _ = daemon.run(self)
    _ = daemon.stop(web, timeout=2h)     // 長い: a drain that outlasts 10m
  }}
}}
"##
    );
    let dir = config_dir(&[("daemon.afkd", &src)]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r##"daemon.afkd:22:37: error: timeout bounds a wait, and this call does not wait
    _ = daemon.stop(self, wait=nil, timeout=5m)
                                    ^^^^^^^^^^
  hint: a call on the running service never waits: drop the timeout
daemon.afkd:23:27: error: timeout bounds a wait, and this call does not wait
    _ = daemon.stop(self, timeout=5m)
                          ^^^^^^^^^^
  hint: a call on the running service never waits: drop the timeout
daemon.afkd:24:31: error: expected bool?, found string
    _ = daemon.stop(web, wait="yes")
                              ^^^^^
  note: parameter wait of daemon.stop takes a bool?
"##,
    );
}

#[test]
fn old_spellings_are_unknown_and_name_daemon() {
    // `heavy` and `web`'s `queue heavy` load clean: `queue` is still a kind and a setting.
    let src = format!(
        r##"import "core"; import "core:schedule"{DECLS}
upkeep :: service(manual) {{
  on_run(run: core.Run) {{
    svc.start(web)
    svc.stop(web)
    svc.restart(web)
    svc.run(web)
    queue.set_capacity(heavy, 1)
    queue.reset_capacity(heavy)
    afkd.reload()
    afkd.quit()
  }}
}}
"##
    );
    let dir = config_dir(&[("daemon.afkd", &src)]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r##"daemon.afkd:20:5: error: unknown name "svc"
    svc.start(web)
    ^^^
  hint: did you mean "daemon.start()"?
daemon.afkd:21:5: error: unknown name "svc"
    svc.stop(web)
    ^^^
  hint: did you mean "daemon.stop()"?
daemon.afkd:22:5: error: unknown name "svc"
    svc.restart(web)
    ^^^
  hint: did you mean "daemon.restart()"?
daemon.afkd:23:5: error: unknown name "svc"
    svc.run(web)
    ^^^
  hint: did you mean "daemon.run()"?
daemon.afkd:24:5: error: unknown name "queue"
    queue.set_capacity(heavy, 1)
    ^^^^^
  hint: did you mean "daemon.set_capacity()"?
daemon.afkd:25:5: error: unknown name "queue"
    queue.reset_capacity(heavy)
    ^^^^^
  hint: did you mean "daemon.reset_capacity()"?
daemon.afkd:26:5: error: unknown name "afkd"
    afkd.reload()
    ^^^^
  hint: did you mean "daemon.reload()"?
daemon.afkd:27:5: error: unknown name "afkd"
    afkd.quit()
    ^^^^
  hint: did you mean "daemon.quit()"?
"##,
    );
}

#[test]
fn svc_is_an_ordinary_name() {
    let dir = config_dir(&[(
        "daemon.afkd",
        r#"import "core"; import "core:schedule"

upkeep :: service(manual) {
  on_run(run: core.Run) {
    svc := "web — ウェブ"
    $ echo #{svc}
  }
}
"#,
    )]);
    assert_typecheck(dir.path(), &[], &[], "");
}

/// A config's shape in the old spelling: a lane sized with `slots` and a slot that
/// resizes it with `daemon.set_slots`, then a file that binds the package under an alias.
const LANE_SLOTS: &str = r##"import "core"; import "core:daemon"; import "core:schedule"

// 共有: the lane every card's run takes — two at once
heavy :: queue { slots 2 }

nightly :: service(manual) {
  queue heavy
  on_run(run: core.Run) {
    _ = daemon.set_slots(heavy, 1)        // 夜間: one at a time while the build runs
    $ ./build.sh --target "x86_64 ✓"
    widen()
  }
}
"##;

/// The other file of the package, calling `set_slots` through its own binding.
const WIDEN_SLOTS: &str = r##"import "core:daemon" as d

widen :: proc() {
  _ = d.set_slots(heavy, 2)
}
"##;

#[test]
fn slots_and_set_slots_are_errors_naming_capacity_and_set_capacity() {
    // The old spellings are load errors (lang-v2 §11.1, §11.3), each once, with a hint
    // that is the new name, written as the file binds it.
    let dir = config_dir(&[("daemon.afkd", LANE_SLOTS), ("widen.afkd", WIDEN_SLOTS)]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r##"daemon.afkd:4:18: error: slots is now capacity
heavy :: queue { slots 2 }
                 ^^^^^
  hint: write capacity
daemon.afkd:9:9: error: daemon.set_slots is now daemon.set_capacity
    _ = daemon.set_slots(heavy, 1)        // 夜間: one at a time while the build runs
        ^^^^^^^^^^^^^^^^
  hint: write daemon.set_capacity
widen.afkd:4:7: error: daemon.set_slots is now daemon.set_capacity
  _ = d.set_slots(heavy, 2)
      ^^^^^^^^^^^
  hint: write d.set_capacity
"##,
    );
    // Writing what the hints say makes the same files load, the lane at its capacity.
    for (file, src) in [("daemon.afkd", LANE_SLOTS), ("widen.afkd", WIDEN_SLOTS)] {
        let renamed = src
            .replace("{ slots 2 }", "{ capacity 2 }")
            .replace(".set_slots(", ".set_capacity(");
        std::fs::write(dir.path().join(file), renamed).expect("rewrite");
    }
    assert_typecheck(dir.path(), &[], &[], "");
    let program =
        build_ir(dir.path(), &[], &[]).unwrap_or_else(|errors| panic!("lowers:\n{errors}"));
    assert_eq!(
        program.queues[0].settings.get("capacity"),
        Some(&SettingValue::Value(afkd_lang::Value::Int(2)))
    );
}

#[test]
fn reset_slots_is_an_error_naming_reset_capacity() {
    // Renamed with `set_slots` (lang-v2 §11.3): the old name is a load error naming the new.
    let src = format!(
        r##"import "core"; import "core:daemon"; import "core:schedule"{DECLS}
upkeep :: service(manual) {{
  on_run(run: core.Run) {{
    daemon.reset_slots(heavy)
  }}
}}
"##
    );
    let dir = config_dir(&[("daemon.afkd", &src)]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r##"daemon.afkd:20:5: error: daemon.reset_slots is now daemon.reset_capacity
    daemon.reset_slots(heavy)
    ^^^^^^^^^^^^^^^^^^
  hint: write daemon.reset_capacity
"##,
    );
}

#[test]
fn only_a_queues_slots_is_renamed_and_a_paused_one_still_says_so() {
    // A paused lane in the old spelling gets the rename error and still the pause warning,
    // since the value reads as the key's new name; nothing else, so no unknown-setting
    // error piles on. Each key of a multi-line body is reported where it is written.
    let paused = config_dir(&[("daemon.afkd", "hold :: queue { slots 0 } // 一時停止\n")]);
    assert_typecheck(
        paused.path(),
        &[],
        &[],
        r##"daemon.afkd:1:17: error: slots is now capacity
hold :: queue { slots 0 } // 一時停止
                ^^^^^
  hint: write capacity
daemon.afkd:1:23: warning: queue "hold" is paused at capacity 0
hold :: queue { slots 0 } // 一時停止
                      ^
  note: every run on it waits until the lane gets capacity
  hint: give it capacity, or open it at run time with daemon.set_capacity
"##,
    );
    let lanes = config_dir(&[(
        "daemon.afkd",
        "// 共有レーン\nheavy :: queue {\n  slots 3            // 三つ\n}\n\
         light :: queue {\n  capacity 1\n}\n",
    )]);
    assert_typecheck(
        lanes.path(),
        &[],
        &[],
        r##"daemon.afkd:3:3: error: slots is now capacity
  slots 3            // 三つ
  ^^^^^
  hint: write capacity
"##,
    );
    // Another kind's `slots` is no queue's, so it stays an unknown setting.
    let jail = config_dir(&[(
        "daemon.afkd",
        "jail :: sandbox {\n  network none\n  slots 2\n}\n",
    )]);
    assert_typecheck(
        jail.path(),
        &[],
        &[],
        r##"daemon.afkd:3:3: error: unknown setting "slots" for sandbox
  slots 2
  ^^^^^
  hint: its settings are network, read_only or read_write
"##,
    );
}

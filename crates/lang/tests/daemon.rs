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
  slots 2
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
    daemon.stop(self)
    daemon.restart(web, wait=true, timeout=5m)
    daemon.run(web, wait=false)
    daemon.set_slots(heavy, 1)
    daemon.reset_slots(heavy)
    q := daemon.reload()
    daemon.quit()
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
            | StmtKind::Expr(Expr::Call { callee, .. }) => Some(callee),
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
            (daemon, "set_slots"),
            (daemon, "reset_slots"),
            (daemon, "reload"),
            (daemon, "quit"),
        ]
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
    queue.set_slots(heavy, 1)
    queue.reset_slots(heavy)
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
    queue.set_slots(heavy, 1)
    ^^^^^
  hint: did you mean "daemon.set_slots()"?
daemon.afkd:25:5: error: unknown name "queue"
    queue.reset_slots(heavy)
    ^^^^^
  hint: did you mean "daemon.reset_slots()"?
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

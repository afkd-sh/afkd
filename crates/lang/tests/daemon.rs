//! `daemon.*` is the one std namespace for acting on the running daemon (lang-v2 §14.3,
//! §14.4). Its load errors, and the old `svc.`, `queue.`, `afkd.` and `slots` spellings
//! they name it in, are the conformance cases in `tests/conformance/daemon/`; this is what
//! the calls and a lane's capacity lower to.

use afkd_lang::ir::{Callee, Expr, SettingValue, StmtKind};
use support::{build_ir, config_dir};

mod support;

/// The case calling every `daemon.*` function from one slot.
const EVERY_CALL: &str =
    include_str!("conformance/daemon/every_daemon_call_checks_and_lowers.afkd");

/// The case whose lane is sized with `capacity` and resized from a second file.
const LANE: [(&str, &str); 2] = [
    (
        "daemon.afkd",
        include_str!("conformance/daemon/capacity_and_set_capacity_load/daemon.afkd"),
    ),
    (
        "widen.afkd",
        include_str!("conformance/daemon/capacity_and_set_capacity_load/widen.afkd"),
    ),
];

#[test]
fn every_daemon_call_checks_and_lowers() {
    let dir = config_dir(&[("daemon.afkd", EVERY_CALL)]);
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
            | StmtKind::LetMany {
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
            (daemon, "get_capacity"),
            (daemon, "set_capacity"),
            (daemon, "reset_capacity"),
            (daemon, "reload"),
            (daemon, "quit"),
        ]
    );
}

#[test]
fn the_renamed_lane_lowers_at_its_capacity() {
    let dir = config_dir(&LANE);
    let program =
        build_ir(dir.path(), &[], &[]).unwrap_or_else(|errors| panic!("lowers:\n{errors}"));
    assert_eq!(
        program.queues[0].settings.get("capacity"),
        Some(&SettingValue::Value(afkd_lang::Value::Int(2)))
    );
}

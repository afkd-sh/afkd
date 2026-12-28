//! `afkd.*` is the one std namespace for acting on the running daemon (reference §14.6,
//! §14.7). Its load errors, among them those for `svc.stop`, `queue.set_capacity`,
//! `afkd.set_slots` and a queue's `slots`, spellings the checker recognises but the language
//! does not have, are the conformance cases in `tests/conformance/daemon/`; this is what the
//! calls and a lane's capacity lower to.

use afkd_lang::ir::{Callee, Expr, SettingValue, StmtKind};

use crate::support::{build_ir, config_dir, SettingsGet as _};

/// The case calling every `afkd.*` function from one slot.
const EVERY_CALL: &str = include_str!("conformance/daemon/every_daemon_call_checks_and_lowers.afk");

/// The case whose lane is sized with `capacity` and resized from a second file.
const LANE: [(&str, &str); 2] = [
    (
        "daemon.afk",
        include_str!("conformance/daemon/capacity_and_set_capacity_load/daemon.afk"),
    ),
    (
        "widen.afk",
        include_str!("conformance/daemon/capacity_and_set_capacity_load/widen.afk"),
    ),
];

#[test]
fn every_daemon_call_checks_and_lowers() {
    let dir = config_dir(&[("daemon.afk", EVERY_CALL)]);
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
    let afkd = Some("afkd");
    assert_eq!(
        called,
        [
            (afkd, "start"),
            (afkd, "stop"),
            (afkd, "restart"),
            (afkd, "run"),
            (afkd, "get_capacity"),
            (afkd, "set_capacity"),
            (afkd, "reset_capacity"),
            (afkd, "reload"),
            (afkd, "quit"),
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

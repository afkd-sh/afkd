//! Slots take parameters (lang-v2 §12.6, §14.7, amendment §11). What a slot's head may be
//! written as, and the rest of its load errors, are the conformance cases in
//! `tests/conformance/slots/`; this is what a sandbox's listed scratch dir lowers to.

use afkd_lang::ir::SettingValue;
use afkd_lang::Value;
use support::{build_ir, config_dir};

mod support;

/// The case whose sandbox lists the run's scratch dir in both of its binds.
const SCRATCH_DIR: &str = include_str!(
    "conformance/slots/a_listed_scratch_dir_warns_that_it_is_bound_automatically.afkd"
);

#[test]
fn a_listed_scratch_dir_is_dropped_from_the_ir() {
    // Every sandbox binds the run's scratch dir (§10.1): listing it only warns, and the IR
    // drops it from both binds.
    let dir = config_dir(&[("daemon.afkd", SCRATCH_DIR)]);
    let program = build_ir(dir.path(), &[], &[])
        .unwrap_or_else(|errors| panic!("a warning builds:\n{errors}"));
    let jail = &program.sandboxes[0].settings;
    assert_eq!(
        jail.get("read_write"),
        Some(&SettingValue::Value(Value::List(vec![Value::Str(
            "/srv/リポ".into()
        )])))
    );
    assert_eq!(
        jail.get("read_only"),
        Some(&SettingValue::Value(Value::List(vec![Value::Str(
            "/usr/".into()
        )])))
    );
}

//! User enums (reference §2.4): how a program over them formats, and the names its enum values fold
//! and lower to. Whether a program's enums check (a bare member where the type is known, `==`
//! and `!=` only, no conversion to or from `str`) is the conformance cases in
//! `tests/conformance/types/`.

use afkd_lang::ir::{Arg, Callee, Expr, StmtKind};
use afkd_lang::{format, resolve, Value};

use crate::support::{
    self, build_ir, config_dir, env_of, load_dir, provider, values, with_env, SettingsGet as _,
};

/// The case `enums_card`: a valid program, with every site a member takes its type from,
/// in package `apps`, and package `shared`, whose enum it names as `shared.Stage`.
const CASE: [(&str, &str); 3] = [
    (
        "daemon.afk",
        include_str!("conformance/types/enums_card/daemon.afk"),
    ),
    ("apps/ship.afk", CARD),
    ("shared/stage.afk", SHARED),
];

/// The program, the case's package `apps`.
const CARD: &str = include_str!("conformance/types/enums_card/apps/ship.afk");
/// The case's package `shared`.
const SHARED: &str = include_str!("conformance/types/enums_card/shared/stage.afk");

#[test]
fn the_enum_program_formats_to_a_fixed_point_and_folds_to_names() {
    let dir = config_dir(&CASE);
    let installed = [provider(dir.path(), "@test/kanban")];
    // The program is a case, which stays as written: `fmt` writes its calls on a type's own
    // value as `|>` steps, and writes that text as it is.
    let card = format(CARD, support::agents()).expect("the program formats");
    assert_eq!(
        format(&card, support::agents()).as_deref(),
        Ok(card.as_str())
    );
    assert!(card.contains("if counts |> map.has_key(t) {"), "{card}");
    assert_eq!(
        format(SHARED.trim_start(), support::agents()).as_deref(),
        Ok(SHARED.trim_start())
    );

    // A value known at load is its member's name.
    let program = load_dir(dir.path(), &installed);
    let env = env_of(&[]);
    let resolved = resolve(&program, &with_env(&installed, &env));
    let consts: Vec<String> = values(&resolved, "apps")
        .lines()
        .filter(|line| line.starts_with(['F', 'P']))
        .map(String::from)
        .collect();
    assert_eq!(
        consts,
        [
            r#"FIRST [apps.FIRST] = apps.Release{ locale: "Ja_Jp", target: "Staging" }"#,
            r"PORTS [apps.PORTS] = { Production: 443, Staging: 8080 }",
            r#"PROD [apps.PROD] = "Production""#,
        ]
    );
}

#[test]
fn an_enum_value_lowers_to_its_members_name() {
    let dir = config_dir(&CASE);
    let installed = [provider(dir.path(), "@test/kanban")];
    let program = build_ir(dir.path(), &installed, &[]).unwrap_or_else(|errors| panic!("{errors}"));
    let develop = program
        .services
        .iter()
        .find(|s| s.origin.identity == "apps.develop")
        .expect("the develop service");
    let Some(afkd_lang::ir::SettingValue::Code(code)) = develop.settings.get("on_claim") else {
        panic!("on_claim is a code slot");
    };
    let text = |s: &str| Expr::Value(Value::Str(s.into()));
    let StmtKind::Expr(Expr::Call { args, .. }) = &code.body.stmts[0].kind else {
        panic!("ship(Staging) is a call");
    };
    assert_eq!(
        args,
        &[Arg {
            name: None,
            mutable: false,
            value: text("Staging")
        }]
    );
    let StmtKind::Let { value, .. } = &code.body.stmts[1].kind else {
        panic!("t := Target.Production");
    };
    assert_eq!(value, &text("Production"));
    let StmtKind::Discard(Expr::Call { callee, args }) = &code.body.stmts[3].kind else {
        panic!("kanban.move_to is a call");
    };
    assert!(matches!(callee, Callee::Plugin { action, .. } if action == "move_to"));
    assert_eq!(
        args.last(),
        Some(&Arg {
            name: Some("at".into()),
            mutable: false,
            value: text("Bottom"),
        })
    );
}

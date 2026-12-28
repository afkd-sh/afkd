//! `unused-declaration` and `unused-import` (§16.4) through `afkd_lang::lint::lint_tree`, over
//! trees held in memory with wide-glyph text, and over a conf pack installed on disk.

use afkd_lang::fence::{build_tree, Found, Plugins};
use afkd_lang::lint::lint_tree;
use afkd_lang::{
    needless_return_findings, resolve, unused_findings, InstalledPlugin, LabelKind, Lint,
    PackageOrigin, PluginShape, Severity,
};

use crate::conformance_cases::shared;
use crate::support;

/// One finding as `(rule, file, 1-based line, message, hint)`.
type Row = (&'static str, String, usize, String, String);

/// The hint of an `unused-declaration` finding.
const DECLARED_HINT: &str = "remove it, or name it where it is meant to be used";

/// The `unused-declaration` finding of `name`, declared at `line` of `file`.
fn declared(file: &str, line: usize, name: &str) -> Row {
    (
        "unused-declaration",
        file.to_owned(),
        line,
        format!("{name} is declared but never used"),
        DECLARED_HINT.to_owned(),
    )
}

/// The `unused-import` finding of the import `import`, as written at `line` of `file`, which
/// the file would use by `bound`.
fn imported(file: &str, line: usize, bound: &str, import: &str) -> Row {
    (
        "unused-import",
        file.to_owned(),
        line,
        format!("{bound} is imported but never used"),
        format!("remove the line {import}"),
    )
}

/// The tree `files` as `(path, text)` pairs.
fn tree(files: &[(&str, &str)]) -> Vec<(String, String)> {
    files
        .iter()
        .map(|(path, text)| ((*path).to_owned(), (*text).to_owned()))
        .collect()
}

/// Every finding `lint_tree` gives `files`, with no plugin installed and no variable set.
fn lint(files: &[(&str, &str)]) -> Vec<Found> {
    let plugins = Plugins::new(&[], support::agents()).expect("no stand-in to read");
    lint_tree(&tree(files), &plugins, &|_| None)
}

/// The two rules' findings in `found`, as rows.
fn rows(found: &[Found]) -> Vec<Row> {
    found
        .iter()
        .filter_map(|f| {
            let rule = match f.diagnostic.lint? {
                Lint::UnusedDeclaration => "unused-declaration",
                Lint::UnusedImport => "unused-import",
                _ => return None,
            };
            let hint = f
                .diagnostic
                .labels
                .iter()
                .find(|label| label.kind == LabelKind::Hint)
                .map(|label| label.message.clone());
            Some((
                rule,
                f.file.path().to_owned(),
                f.file.position(f.diagnostic.span.start).line,
                f.diagnostic.message.clone(),
                hint.unwrap_or_default(),
            ))
        })
        .collect()
}

/// The two rules' findings in the tree `files`.
fn unused(files: &[(&str, &str)]) -> Vec<Row> {
    rows(&lint(files))
}

/// A tree to lint: each file's path and text.
type Files = Vec<(&'static str, String)>;

/// Asserts that no finding of the two rules is in any of the `cases`' trees.
#[track_caller]
fn assert_none(cases: Vec<(&str, Files)>) {
    for (what, files) in cases {
        let files: Vec<(&str, &str)> = files
            .iter()
            .map(|(path, text)| (*path, text.as_str()))
            .collect();
        // A tree that does not load has no findings to give, so it must load.
        let plugins = Plugins::new(&[], support::agents()).expect("no stand-in to read");
        let (checked, _) = build_tree(&tree(&files), &plugins, &|_| None, None);
        let errors: Vec<String> = checked
            .iter()
            .filter(|f| f.diagnostic.severity == Severity::Error)
            .map(|f| f.diagnostic.clone().named().render(&f.file))
            .collect();
        assert!(errors.is_empty(), "{what} does not load: {errors:?}");
        let found = unused(&files);
        assert!(found.is_empty(), "{what}: {found:?}");
    }
}

/// The 1-based line of `text` that holds `needle`.
#[track_caller]
fn line_of(text: &str, needle: &str) -> usize {
    let at = text
        .find(needle)
        .unwrap_or_else(|| panic!("`{needle}` is in the text:\n{text}"));
    text[..at].matches('\n').count() + 1
}

/// A service whose `on_run` runs `body`, with `settings` before it.
fn nightly(settings: &str, body: &str) -> String {
    format!("nightly :: service(manual) {{\n{settings}  on_run proc(_run) {{\n{body}  }}\n}}\n")
}

#[test]
fn an_unused_constant_proc_struct_and_jail_are_each_a_finding() {
    let daemon = format!(
        "// 夜間ビルド — 媒体 ✓\nimport \"svc:manual\"\n\n\
         // 保持日数\nRETENTION :: 14\n\n\
         list_phase_names :: proc() -> list[str] {{\n  return [\"準備\", \"実行\"]\n}}\n\n\
         Phase :: struct {{\n  name: str,\n}}\n\n\
         sealed :: jail {{\n  network [ ]\n  read_only \"/usr\"\n}}\n\n{}",
        nightly("", "    $ echo 夜間 ✓\n")
    );
    let found = unused(&[("daemon.afk", &daemon)]);
    let at = |needle: &str| line_of(&daemon, needle);
    assert_eq!(
        found,
        [
            declared("daemon.afk", at("RETENTION ::"), "RETENTION"),
            declared("daemon.afk", at("list_phase_names ::"), "list_phase_names"),
            declared("daemon.afk", at("Phase ::"), "Phase"),
            declared("daemon.afk", at("sealed ::"), "sealed"),
        ]
    );
}

#[test]
fn an_unused_enum_alias_queue_and_struct_constant_are_findings_too() {
    let daemon = format!(
        "import \"svc:manual\"\n\n\
         Mode :: enum {{\n  Fast,\n  Slow,\n}}\n\n\
         Paths :: list[str]\n\n\
         Team :: struct {{\n  lead: str,\n}}\n\n\
         OWNERS :: Team {{ lead \"高橋\" }}\n\n\
         heavy :: queue {{ capacity 2 }}\n\n{}",
        nightly("", "    $ echo 夜間 ✓\n")
    );
    let found = unused(&[("daemon.afk", &daemon)]);
    let at = |needle: &str| line_of(&daemon, needle);
    // `Team` is named by the constant's header, so only the constant is a finding.
    assert_eq!(
        found,
        [
            declared("daemon.afk", at("Mode ::"), "Mode"),
            declared("daemon.afk", at("Paths ::"), "Paths"),
            declared("daemon.afk", at("OWNERS ::"), "OWNERS"),
            declared("daemon.afk", at("heavy ::"), "heavy"),
        ]
    );
}

#[test]
fn a_proc_that_only_calls_itself_is_a_finding() {
    let daemon = format!(
        "import \"svc:manual\"\n\n\
         // 再帰 — counts down\ncountdown :: proc(n: int) {{\n  if n > 0 {{\n    \
         countdown(n - 1)\n  }}\n}}\n\n{}",
        nightly("", "    $ echo 夜間 ✓\n")
    );
    assert_eq!(
        unused(&[("daemon.afk", &daemon)]),
        [declared(
            "daemon.afk",
            line_of(&daemon, "countdown ::"),
            "countdown"
        )]
    );
}

#[test]
fn a_finding_sits_at_the_name_under_a_caret() {
    let daemon = "import \"svc:manual\"\n\nRETENTION :: 14 // 日数\n\n\
                  nightly :: service(manual) {\n  on_run proc(_run) {\n    $ echo 夜間 ✓\n  }\n}\n";
    let found = lint(&[("daemon.afk", daemon)]);
    let finding = found
        .iter()
        .find(|f| f.diagnostic.lint == Some(Lint::UnusedDeclaration))
        .expect("a finding");
    assert_eq!(
        finding.diagnostic.clone().named().render(&finding.file),
        "daemon.afk:3:1: warning: unused-declaration: RETENTION is declared but never used\n\
         RETENTION :: 14 // 日数\n^^^^^^^^^\n  hint: remove it, or name it where it is meant to be used\n"
    );
}

#[test]
fn a_declaration_something_names_is_not_a_finding() {
    let shared = "// 共有 — values every package reads\nREPO :: \"/srv/リポ\"\n";
    assert_none(vec![
        (
            "a constant of another package, read as shared.REPO",
            vec![
                (
                    "daemon.afk",
                    format!(
                        "import \"svc:manual\"\nimport \"shared\"\n\n{}",
                        nightly("  work_dir shared.REPO\n", "    $ echo 夜間 ✓\n")
                    ),
                ),
                ("shared/shared.afk", shared.to_owned()),
            ],
        ),
        (
            "a type used only as a struct field's type",
            vec![(
                "daemon.afk",
                format!(
                    "import \"svc:manual\"\n\nTarget :: struct {{\n  dir: str,\n}}\n\n\
                     Job :: struct {{\n  target: Target?,\n  label: str = \"夜間\",\n}}\n\n{}",
                    nightly("", "    job := Job{}\n    $ echo #{job.label} ✓\n")
                ),
            )],
        ),
        (
            "a jail used only in a service's jail setting",
            vec![(
                "daemon.afk",
                format!(
                    "import \"svc:manual\"\n\nsealed :: jail {{\n  network [ ]\n}}\n\n{}",
                    nightly("  jail sealed\n", "    $ echo 夜間 ✓\n")
                ),
            )],
        ),
        (
            "a queue used only in a service's queue setting",
            vec![(
                "daemon.afk",
                format!(
                    "import \"svc:manual\"\n\nheavy :: queue {{ capacity 2 }}\n\n{}",
                    nightly("  queue heavy(priority=High)\n", "    $ echo 夜間 ✓\n")
                ),
            )],
        ),
        (
            "a queue of another package used in a service's queue setting",
            vec![
                (
                    "daemon.afk",
                    format!(
                        "import \"svc:manual\"\nimport \"shared\"\n\n{}",
                        nightly("  queue shared.heavy\n", "    $ echo 夜間 ✓\n")
                    ),
                ),
                (
                    "shared/shared.afk",
                    "heavy :: queue { capacity 2 }\n".to_owned(),
                ),
            ],
        ),
        (
            "a constant used only in a struct field's default",
            vec![(
                "daemon.afk",
                format!(
                    "import \"std:int\"; import \"svc:manual\"\n\nDEFAULT_RETRIES :: 3\n\n\
                     Job :: struct {{\n  retries: int = DEFAULT_RETRIES,\n}}\n\n{}",
                    nightly("", "    job := Job{}\n    $ echo #{int.to_str(job.retries)} 夜間 ✓\n")
                ),
            )],
        ),
        (
            "a constant used only in a proc parameter's default",
            vec![(
                "daemon.afk",
                format!(
                    "import \"svc:manual\"\n\nDEFAULT_WHO :: \"高橋\"\n\n\
                     greet :: proc(who: str = DEFAULT_WHO) {{\n  $ echo 夜間 #{{who}}\n}}\n\n{}",
                    nightly("", "    greet()\n")
                ),
            )],
        ),
        (
            "a constant used only by another constant",
            vec![(
                "daemon.afk",
                format!(
                    "import \"svc:manual\"\n\nBASE :: \"/srv\"\nLOG_DIR :: \"#{{BASE}}/日誌\"\n\n{}",
                    nightly("", "    $ echo #{LOG_DIR} 夜間 ✓\n")
                ),
            )],
        ),
        (
            "a service, and main",
            vec![(
                "daemon.afk",
                "// 手動 — run by hand\nmain :: proc() {\n  $ echo 日本\n}\n".to_owned(),
            )],
        ),
    ]);
}

#[test]
fn an_import_nothing_names_is_a_finding_at_its_path() {
    let daemon = "import \"svc:manual\"\nimport \"std:fs\" // 読み込み\n\n\
                  nightly :: service(manual) {\n  on_run proc(_run) {\n    $ echo 夜間 ✓\n  }\n}\n";
    let found = lint(&[("daemon.afk", daemon)]);
    assert_eq!(
        rows(&found),
        [imported("daemon.afk", 2, "fs", "import \"std:fs\"")],
        "{found:#?}"
    );
    let finding = &found[0];
    assert_eq!(
        finding.diagnostic.clone().named().render(&finding.file),
        "daemon.afk:2:8: warning: unused-import: fs is imported but never used\n\
         import \"std:fs\" // 読み込み\n       ^^^^^^^^\n  hint: remove the line import \"std:fs\"\n"
    );
}

#[test]
fn an_import_something_names_is_not_a_finding() {
    assert_none(vec![
        (
            "afkd named only in an afkd.Run type",
            vec![(
                "daemon.afk",
                "import \"afkd\"\nimport \"svc:manual\"\n\nnightly :: service(manual) {\n  \
                 on_run proc(_run: afkd.Run) {\n    $ echo 夜間 ✓\n  }\n}\n"
                    .to_owned(),
            )],
        ),
        (
            "svc:manual named only by service(manual)",
            vec![(
                "daemon.afk",
                format!(
                    "import \"svc:manual\"\n\n{}",
                    nightly("", "    $ echo 夜間 ✓\n")
                ),
            )],
        ),
        (
            "a package named only in a queue setting",
            vec![
                (
                    "daemon.afk",
                    format!(
                        "import \"svc:manual\"\nimport \"shared\"\n\n{}",
                        nightly("  queue shared.heavy\n", "    $ echo 夜間 ✓\n")
                    ),
                ),
                (
                    "shared/shared.afk",
                    "heavy :: queue { capacity 2 }\n".to_owned(),
                ),
            ],
        ),
        (
            "a std package named through its as name",
            vec![(
                "daemon.afk",
                format!(
                    "import \"svc:manual\"\nimport \"std:fs\" as files\n\n{}",
                    nightly(
                        "",
                        "    _ = files.write_file(\"/tmp/ノート.md\", \"夜間 ✓\")\n"
                    )
                ),
            )],
        ),
        (
            "a package nothing names that declares a service",
            vec![
                (
                    "daemon.afk",
                    "import \"shared\"\n\n// 監視 — the shared package runs the service\n"
                        .to_owned(),
                ),
                (
                    "shared/shared.afk",
                    format!(
                        "import \"svc:manual\"\n\n{}",
                        nightly("", "    $ echo 共有 ✓\n")
                    ),
                ),
            ],
        ),
        (
            "a package nothing names whose own import reaches a service",
            vec![
                ("daemon.afk", "import \"outer\"\n\n// 監視\n".to_owned()),
                (
                    "outer/outer.afk",
                    "import \"inner\"\n\n// 外側\n".to_owned(),
                ),
                (
                    "inner/inner.afk",
                    format!(
                        "import \"svc:manual\"\n\n{}",
                        nightly("", "    $ echo 内側 ✓\n")
                    ),
                ),
            ],
        ),
    ]);
}

#[test]
fn a_package_import_with_no_service_and_no_name_used_is_a_finding() {
    let daemon = "import \"svc:manual\"\nimport \"shared\"\n\nnightly :: service(manual) {\n  \
                  on_run proc(_run) {\n    $ echo 夜間 ✓\n  }\n}\n";
    let shared = "// 共有\nREPO :: \"/srv/リポ\"\n";
    // Nothing reads `REPO` either, which the package's own finding says.
    assert_eq!(
        unused(&[("daemon.afk", daemon), ("shared/shared.afk", shared)]),
        [
            imported("daemon.afk", 2, "shared", "import \"shared\""),
            declared("shared/shared.afk", 2, "REPO"),
        ]
    );
}

/// A conf pack `@local/notes` of the files `pack`, beside `daemon`, installed under a config
/// directory on disk.
fn with_pack(daemon: &str, pack: &str) -> (tempfile::TempDir, [InstalledPlugin; 1]) {
    let dir = support::config_dir(&[
        ("daemon.afk", daemon),
        ("plugins/@local/notes/jobs.afk", pack),
        (
            "plugins/@local/notes/afkd-plugin.toml",
            "shape = \"conf-pack\"\n",
        ),
    ]);
    let installed = [InstalledPlugin {
        name: "@local/notes".into(),
        dir: dir.path().join("plugins/@local/notes"),
        shape: PluginShape::ConfPack,
    }];
    (dir, installed)
}

/// The two rules' findings of the config in `dir` with `installed` installed, as
/// `rule: message`, after checking the load is clean and the pack loaded as a package.
fn pack_findings(dir: &tempfile::TempDir, installed: &[InstalledPlugin]) -> Vec<String> {
    let program = support::load_dir(dir.path(), installed);
    assert!(
        !program.has_errors(),
        "{}",
        support::rendered(&program, &program.diagnostics)
    );
    assert!(
        program
            .packages
            .values()
            .any(|p| matches!(&p.origin, PackageOrigin::ConfPack { .. })),
        "the pack is a loaded package"
    );
    let env = support::env_of(&[]);
    let resolved = resolve(&program, &support::with_env(installed, &env));
    assert!(
        resolved
            .diagnostics
            .iter()
            .all(|d| d.diagnostic.lint.is_some()),
        "{}",
        support::rendered(&program, &resolved.diagnostics)
    );
    unused_findings(&program, &resolved)
        .into_iter()
        .map(|d| d.diagnostic.named().message)
        .collect()
}

#[test]
fn a_conf_packs_declarations_and_service_import_are_not_findings() {
    // A pack's unused proc is its API, which the user cannot edit.
    let (dir, installed) = with_pack(
        "import \"svc:manual\"\nimport \"@local/notes\"\n\nnightly :: service(manual) {\n  \
         on_run proc(_run) {\n    notes.keep()\n  }\n}\n",
        "// 共有ジョブ\nkeep :: proc() {\n  $ echo 保持 ✓\n}\n\nstale :: proc() {\n  $ echo 古い\n}\n",
    );
    assert_eq!(
        pack_findings(&dir, &installed),
        Vec::<String>::new(),
        "stale is the pack's"
    );

    // A pack that declares a service is loaded by its import, named or not.
    let (dir, installed) = with_pack(
        "import \"@local/notes\"\n\n// 監視\n",
        "import \"svc:manual\"\n\nnotes :: service(manual) {\n  on_run proc(_run) {\n    \
         $ echo 保持 ✓\n  }\n}\n",
    );
    assert_eq!(
        pack_findings(&dir, &installed),
        Vec::<String>::new(),
        "a pack with a service"
    );

    // A pack with no service that nothing names is an import that does nothing.
    let (dir, installed) = with_pack(
        "import \"@local/notes\"\n\n// 監視\n",
        "stale :: proc() {}\n",
    );
    assert_eq!(
        pack_findings(&dir, &installed),
        ["unused-import: notes is imported but never used"],
        "a pack nothing names"
    );
}

#[test]
fn a_conf_packs_needless_return_is_not_a_finding() {
    // The pack's procs end on a `return`, a value's and a bare one, which its user cannot
    // edit; the config's own proc does too, and that one is a finding.
    let (dir, installed) = with_pack(
        "import \"svc:manual\"\nimport \"@local/notes\"\n\nlabel :: proc(n: int) -> str {\n  \
         return \"#{n} 件\"\n}\n\nnightly :: service(manual) {\n  on_run proc(_run) {\n    \
         notes.keep()\n    $ echo #{notes.name(1)} #{label(2)}\n  }\n}\n",
        "// 共有ジョブ\nname :: proc(n: int) -> str {\n  return \"夜間 #{n} ✓\"\n}\n\n\
         keep :: proc() {\n  $ echo 保持 ✓\n  return // 済み\n}\n",
    );
    let program = support::load_dir(dir.path(), &installed);
    assert!(
        !program.has_errors(),
        "{}",
        support::rendered(&program, &program.diagnostics)
    );
    let found = needless_return_findings(&program);
    let files: Vec<(&str, usize)> = found
        .iter()
        .map(|d| {
            let source = program.source(d.file);
            (source.path(), source.position(d.diagnostic.span.start).line)
        })
        .collect();
    assert_eq!(files, [("daemon.afk", 5)], "{found:#?}");
    assert!(program
        .packages
        .values()
        .any(|p| matches!(&p.origin, PackageOrigin::ConfPack { .. })));
}

/// The `unused-import` findings alone in the tree `files`, with `plugins` installed, after
/// checking that the tree loads.
#[track_caller]
fn import_rows_with(plugins: &Plugins, files: &[(&str, &str)]) -> Vec<Row> {
    let (checked, _) = build_tree(&tree(files), plugins, &|_| None, None);
    let errors: Vec<String> = checked
        .iter()
        .filter(|f| f.diagnostic.severity == Severity::Error)
        .map(|f| f.diagnostic.clone().named().render(&f.file))
        .collect();
    assert!(errors.is_empty(), "the tree does not load: {errors:?}");
    let mut found = rows(&lint_tree(&tree(files), plugins, &|_| None));
    found.retain(|row| row.0 == "unused-import");
    found
}

/// The `unused-import` findings alone in `daemon`, a one-file tree, with no plugin installed.
#[track_caller]
fn import_rows(daemon: &str) -> Vec<Row> {
    let plugins = Plugins::new(&[], support::agents()).expect("no stand-in to read");
    import_rows_with(&plugins, &[("daemon.afk", daemon)])
}

#[test]
fn a_std_package_is_used_by_a_call_or_by_a_type_and_unused_by_neither() {
    let called = format!(
        "import \"svc:manual\"\nimport \"std:io\"\n\n{}",
        nightly("", "    io.println(\"夜間 ✓\")\n")
    );
    assert_eq!(import_rows(&called), []);

    let typed = format!(
        "import \"svc:manual\"\nimport \"std:time\"\n\n\
         show :: proc(at: time.Time) {{\n  $ echo 夜間 ✓\n}}\n\n{}",
        nightly("", "    $ echo 夜間 ✓\n")
    );
    assert_eq!(import_rows(&typed), []);

    let unused = format!(
        "import \"svc:manual\"\nimport \"std:time\"\n\n{}",
        nightly("", "    $ echo 夜間 ✓\n")
    );
    assert_eq!(
        import_rows(&unused),
        [imported("daemon.afk", 2, "time", "import \"std:time\"")]
    );
}

#[test]
fn a_service_kind_is_used_by_its_service_and_unused_beside_another() {
    let used = format!("import \"svc:manual\"\n\n{}", nightly("", "    $ echo ✓\n"));
    assert_eq!(import_rows(&used), []);

    let unused = format!(
        "import \"svc:manual\"\nimport \"svc:daily\"\n\n{}",
        nightly("", "    $ echo 夜間 ✓\n")
    );
    assert_eq!(
        import_rows(&unused),
        [imported("daemon.afk", 2, "daily", "import \"svc:daily\"")]
    );
}

#[test]
fn an_agent_kind_is_used_by_an_agent_of_it_and_unused_without_one() {
    let used = format!(
        "import \"svc:manual\"\nimport \"ai:claude\"\n\n\
         critic :: agent(claude) {{ model \"opus\" }}\n\n{}",
        nightly("", "    $ echo 夜間 ✓\n")
    );
    assert_eq!(import_rows(&used), []);

    let unused = format!(
        "import \"svc:manual\"\nimport \"ai:claude\"\n\n{}",
        nightly("", "    $ echo 夜間 ✓\n")
    );
    assert_eq!(
        import_rows(&unused),
        [imported("daemon.afk", 2, "claude", "import \"ai:claude\"")]
    );
}

#[test]
fn a_code_plugin_is_used_by_its_name_and_unused_without_it() {
    let plugins = Plugins::new(&shared(), support::agents()).expect("the stand-ins read");
    let run = |daemon: &str| import_rows_with(&plugins, &[("daemon.afk", daemon)]);

    let by_agent = format!(
        "import \"svc:manual\"\nimport \"@test/scribe\"\n\n\
         writer :: agent(scribe) {{ model \"scribe-2\" }}\n\n{}",
        nightly("", "    $ echo 夜間 ✓\n")
    );
    assert_eq!(run(&by_agent), []);

    let by_type = format!(
        "import \"svc:manual\"\nimport \"@test/scribe\"\n\n\
         draft :: proc(a: scribe.Agent) {{\n  $ echo 夜間 ✓\n}}\n\n{}",
        nightly("", "    $ echo 夜間 ✓\n")
    );
    assert_eq!(run(&by_type), []);

    let unused = format!(
        "import \"svc:manual\"\nimport \"@test/scribe\"\n\n{}",
        nightly("", "    $ echo 夜間 ✓\n")
    );
    assert_eq!(
        run(&unused),
        [imported(
            "daemon.afk",
            2,
            "scribe",
            "import \"@test/scribe\""
        )]
    );
}

#[test]
fn afkd_is_used_by_its_types_and_unused_beside_an_untyped_run() {
    let used = "import \"afkd\"\nimport \"svc:manual\"\n\nnightly :: service(manual) {\n  \
                on_run proc(run: afkd.Run) {\n    $ echo 夜間 #{run.id} ✓\n  }\n}\n";
    assert_eq!(import_rows(used), []);

    let unused = "import \"afkd\"\nimport \"svc:manual\"\n\nnightly :: service(manual) {\n  \
                  on_run proc(_run) {\n    $ echo 夜間 ✓\n  }\n}\n";
    assert_eq!(
        import_rows(unused),
        [imported("daemon.afk", 1, "afkd", "import \"afkd\"")]
    );
}

#[test]
fn a_renamed_import_is_used_by_its_as_name_and_named_by_it_when_unused() {
    let used = format!(
        "import \"svc:manual\"\nimport \"std:fs\" as files\n\n{}",
        nightly(
            "",
            "    _ = files.write_file(\"/tmp/ノート.md\", \"夜間 ✓\")\n"
        )
    );
    assert_eq!(import_rows(&used), []);

    let unused = format!(
        "import \"svc:manual\"\nimport \"std:fs\" as files\n\n{}",
        nightly("", "    $ echo 夜間 ✓\n")
    );
    assert_eq!(
        import_rows(&unused),
        [imported(
            "daemon.afk",
            2,
            "files",
            "import \"std:fs\" as files"
        )]
    );
}

#[test]
fn an_import_only_another_file_of_the_package_uses_is_a_finding_in_the_file_that_does_not() {
    let daemon = format!(
        "import \"svc:manual\"\nimport \"shared\"\n\n{}",
        nightly("  work_dir shared.REPO\n", "    shared.save()\n")
    );
    let idle = "import \"std:fs\"\n\n// 共有\nREPO :: \"/srv/リポ\"\n";
    let writes = "import \"std:fs\"\n\n\
                  save :: proc() {\n  _ = fs.write_file(\"/tmp/ノート.md\", \"夜間 ✓\")\n}\n";
    let plugins = Plugins::new(&[], support::agents()).expect("no stand-in to read");
    assert_eq!(
        import_rows_with(
            &plugins,
            &[
                ("daemon.afk", &daemon),
                ("shared/idle.afk", idle),
                ("shared/writes.afk", writes),
            ]
        ),
        [imported("shared/idle.afk", 1, "fs", "import \"std:fs\"")]
    );
}

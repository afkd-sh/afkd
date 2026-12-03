//! Checking one doc block (`afkd_lang::fence`): each shape checked in memory against the
//! stand-in plugins, every diagnostic mapped back into the block's own text, and the JSON
//! protocol the site's checker module speaks.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::time::{Duration, Instant};

use afkd_lang::fence::{
    self, answer_check, answer_tokenize, build_tree, check, doc_example, format_block,
    frame_definitions, frame_imports, stand_ins, Found, Frame, Input, Plugins, Shape, StandIn,
    COMPANION, DOC_HOME, DOC_SECRETS, ENTRY_FILE,
};
use afkd_lang::{
    needs_std_import, Diagnostic, FormatError, LabelKind, Lint, PluginShape, Schemas, Severity,
    Span,
};
use serde_json::Value;

use crate::support;

const PLUGINS_MD: &str = include_str!("../../../docs/plugins.md");
const WEB_UI_MANIFEST: &str =
    include_str!("../../../examples/plugins/@examples/web_ui/afkd-plugin.toml");

fn the_stand_ins() -> Vec<StandIn> {
    stand_ins(PLUGINS_MD, WEB_UI_MANIFEST).unwrap_or_else(|err| panic!("{err}"))
}

fn plugins() -> Plugins {
    Plugins::new(&the_stand_ins(), support::agents()).unwrap_or_else(|err| panic!("{err}"))
}

fn block(shape: Shape, source: &str) -> Vec<Found> {
    check(
        &Input::Block {
            shape,
            source: source.to_owned(),
        },
        &plugins(),
    )
}

fn errors_of(found: &[Found]) -> Vec<&Found> {
    found
        .iter()
        .filter(|f| f.diagnostic.severity == Severity::Error)
        .collect()
}

/// `found` rendered in the §18.1 text form, back to back.
fn rendered(found: &[Found]) -> String {
    found.iter().map(|f| f.diagnostic.render(&f.file)).collect()
}

/// The std imports a partial block's frame opens with when the block clashes with none.
const FRAME_IMPORTS: &str = "import \"afkd\"\nimport \"std:fs\"\nimport \"std:git\"\n\
                             import \"std:env\"\n\
                             import \"std:time\"\nimport \"std:int\"\nimport \"std:float\"\n\
                             import \"std:bool\"\n\
                             import \"std:duration\"\n\
                             import \"std:json\"\nimport \"std:io\"\nimport \"std:os\"\n\
                             import \"std:re\"\nimport \"std:math\"\nimport \"std:csv\"\n\
                             import \"std:net\"\nimport \"std:path\"\nimport \"std:str\"\n\
                             import \"std:rnd\"\nimport \"std:fn\"\nimport \"std:list\"\n\
                             import \"std:map\"\nimport \"std:result\"\n\
                             import \"std:test\"\n\
                             import \"svc:interval\"\nimport \"svc:daily\"\n\
                             import \"svc:hourly\"\nimport \"svc:monthly\"\n\
                             import \"svc:manual\"\nimport \"svc:fswatch\"\n\
                             import \"svc:webhook\"\nimport \"ai:claude\"\n\
                             import \"ai:codex\"\n";

/// A `steps` block a reader would write: a backtick prompt with wide glyphs, a `$` line, a
/// comment, and the use of a name the frame brings.
const STEPS: &str = "// 再確認 — review, then report ✓\n\
                     reply := ask reviewer(`\n  差分を確認して: #{run.id}\n  `\n)\n\
                     $ echo \"résumé\" #{ok(reply) ?? \"\"}\n\
                     match reply {\n  Ok(_) => { }\n  Err(_) => fail(\"échec : #{repyl.message}\")\n}\n";

#[test]
fn a_steps_error_reads_against_the_block_not_the_frame() {
    let found = block(Shape::Steps, STEPS);
    let errors = errors_of(&found);
    assert_eq!(errors.len(), 1, "{}", rendered(&found));
    let error = errors[0];
    assert_eq!(error.file.path(), "daemon.afk");
    assert_eq!(error.file.text(), STEPS, "the block's own text, no frame");
    let span = error.diagnostic.span;
    assert_eq!(&STEPS[span.start..span.end], "repyl");
    let at = error.file.position(span.start);
    // Line 9 of the block; `é` before the name makes the column a character count.
    assert_eq!((at.line, at.col), (9, 29));
    assert_eq!(
        error.diagnostic.render(&error.file),
        "daemon.afk:9:29: error: unknown name \"repyl\"\n  \
         Err(_) => fail(\"échec : #{repyl.message}\")\n                            ^^^^^\n  \
         hint: did you mean \"reply\" (daemon.afk:2)?\n"
    );
}

/// A `decl` block of three services, each with one setting `afk validate` refuses when it
/// builds the trigger.
const TRIGGERS: &str = "// 夜間ビルド — nightly ✓\n\
                        nightly :: service(daily) {\n  at \"25:00\"\n\n  \
                        on_run proc(run: afkd.Run) {\n    $ echo \"夜間 ✓\"\n  }\n}\n\n\
                        overnight :: service(hourly) {\n  at      \":15\"\n  \
                        between \"18:00\", \"08:00\"\n\n  \
                        on_run proc(run: afkd.Run) {\n    $ echo \"夜通し ✓\"\n  }\n}\n\n\
                        deploy :: service(webhook) {\n  \
                        secret \"0123456789abcdef0123456789abcdef\"\n  listen \"localhost\"\n\n  \
                        on_run proc(run: afkd.Run, request: webhook.Request) {\n    \
                        $ echo \"配備 — #{request.path}\"\n  }\n}\n";

#[test]
fn a_trigger_s_format_errors_read_as_afkd_validate_s() {
    // The site's checker reports each format error with the message `afk validate` gives,
    // at the setting's line of the block.
    let found = block(Shape::Decl, TRIGGERS);
    let errors = errors_of(&found);
    let want = [
        (
            "at \"25:00\"",
            "\"25:00\"",
            "Invalid daily setting `at`: `25:00` is not a `HH:MM` time",
        ),
        (
            "between \"18:00\", \"08:00\"",
            "\"18:00\", \"08:00\"",
            "Invalid hourly setting `between`: `between` start must be before end",
        ),
        (
            "listen \"localhost\"",
            "\"localhost\"",
            "Invalid webhook setting `listen`: `localhost` is not a valid `host:port` address",
        ),
    ];
    assert_eq!(errors.len(), want.len(), "{}", rendered(&found));
    for (error, (setting, value, message)) in errors.iter().zip(want) {
        assert_eq!(error.file.path(), "daemon.afk");
        assert_eq!(
            error.file.text(),
            TRIGGERS,
            "the block's own text, no frame"
        );
        assert_eq!(error.diagnostic.message, message);
        let span = error.diagnostic.span;
        assert_eq!(&TRIGGERS[span.start..span.end], value);
        let line = TRIGGERS
            .lines()
            .position(|l| l.trim() == setting)
            .map(|index| index + 1);
        assert_eq!(
            Some(error.file.position(span.start).line),
            line,
            "{setting}"
        );
    }
}

#[test]
fn a_hint_naming_a_frame_line_loses_it() {
    // `cleanup` is a service the frame defines; the reader never sees its line, so the
    // did-you-mean names the candidate without one.
    let source = "afkd.run(\"cleanup\")\n// the same service — by a typo ✗\nagain := cleanpu\n";
    let found = block(Shape::Steps, source);
    let text = rendered(&found);
    assert!(text.contains("did you mean \"cleanup\"?"), "{text}");
    assert!(
        !text.contains("(daemon.afk:"),
        "a frame line leaked:\n{text}"
    );
}

#[test]
fn an_error_in_the_frame_tail_clamps_to_the_block_s_end() {
    // The frame closes the slot and the service after the block, so a `{` the block leaves
    // open makes the frame's last brace unmatched — an error past the block's text.
    let source = "if run.ok {\n  sh(\"echo — ✓\")\n";
    let frame = Frame::new(Shape::Steps, source, support::agents());
    assert!(frame.text.len() > source.len());
    let found = block(Shape::Steps, source);
    let errors = errors_of(&found);
    assert!(!errors.is_empty(), "an unclosed brace checks clean");
    let end = source.trim_end().len();
    for error in errors {
        let span = error.diagnostic.span;
        assert!(
            span.start <= end && span.end <= end,
            "{span:?} runs past the block"
        );
    }
}

#[test]
fn a_label_outside_the_block_loses_its_location_and_one_inside_moves() {
    let source = "ask reviewer(\"go — 行け\")\n";
    let frame = Frame::new(Shape::Steps, source, support::agents());
    let offset = frame
        .text
        .find(source.trim_end())
        .expect("the block is in its frame");
    let defined = frame
        .text
        .find("reviewer ::")
        .expect("the frame defines the agent");
    let diagnostic = Diagnostic::error(Span::new(offset, offset + 8), "probe")
        .note_at("declared here", Span::new(defined, defined + 8))
        .hint_at("used here", Span::new(offset + 9, offset + 17));
    let mapped = frame.diagnostic(&diagnostic);
    assert_eq!(mapped.span, Span::new(0, 8));
    assert_eq!(mapped.labels[0].at, None);
    assert_eq!(mapped.labels[1].at, Some(Span::new(9, 17)));
    assert_eq!(frame.to_block(Span::new(0, 1)), Span::new(0, 0));
    let end = source.trim_end().len();
    assert_eq!(
        frame.to_block(Span::new(frame.text.len(), frame.text.len())),
        Span::new(end, end)
    );
}

#[test]
fn a_complete_or_whole_file_block_is_its_own_frame() {
    for shape in [Shape::Complete, Shape::File, Shape::Companion] {
        assert_eq!(
            Frame::new(shape, "port 8080\n", support::agents()).text,
            "port 8080\n"
        );
        assert_eq!(
            Frame::new(shape, "port 8080", support::agents()).text,
            "port 8080\n"
        );
    }
    let decl = Frame::new(
        Shape::Decl,
        "nightly :: service(manual) {\n  queue heavy\n}\n",
        support::agents(),
    );
    assert_eq!(
        decl.text,
        format!(
            "{FRAME_IMPORTS}\nheavy :: queue\n\nnightly :: service(manual) {{\n  queue heavy\n}}\n"
        )
    );
}

#[test]
fn an_enum_member_that_carries_values_is_no_agent_call_in_a_frame() {
    // `Failed(str, int)` is written as a call, but an agent is `lower_snake` and a member is
    // `Ada_Case`, so the frame defines nothing for it.
    let decl = "Build :: enum {\n  Queued,\n  Running(int),\n  Failed(str, int),\n}\n";
    assert_eq!(frame_definitions(decl, support::agents()), "");
    let found = block(Shape::Decl, decl);
    assert!(found.is_empty(), "{}", rendered(&found));
}

#[test]
fn a_partial_block_s_frame_brings_the_std_imports_it_does_not_clash_with() {
    // A fragment reads std names as the file around it would, without a warning, and a
    // name it declares, binds or imports keeps its own meaning.
    let steps = "notes := ok(fs.read_file(\"#{run.scratch_dir}/メモ — notes.md\")) ?? \"\"\n\
                 if !fs.exists(\"/srv/日本\") {\n  $ echo #{notes} #{env.get(\"HOME\") ?? \"~\"}\n}\n";
    let found = block(Shape::Steps, steps);
    assert!(found.is_empty(), "{}", rendered(&found));

    let decl = "git :: proc(repo: str) {\n  $ git -C #{repo} fetch\n}\n\n\
                env := 1\ncodex := 2\nhourly := 3\nimport \"@acme/fs\"\nimport \"svc:webhook\" as hook\n\
                import \"shared\" as time\n";
    let imports = frame_imports(decl, support::agents());
    for kept in ["\"afkd\"", "\"svc:daily\"", "\"ai:claude\""] {
        assert!(imports.contains(kept), "{kept} in {imports}");
    }
    for dropped in [
        "std:git",
        "std:env",
        "std:fs\"",
        "svc:webhook",
        "std:time",
        "svc:hourly",
        "ai:codex",
    ] {
        assert!(!imports.contains(dropped), "{dropped} in {imports}");
    }
    let found = block(
        Shape::Decl,
        "git :: proc(repo: str) {\n  $ git -C #{repo} fetch\n}\n",
    );
    assert!(found.is_empty(), "{}", rendered(&found));

    // A complete block is a file a reader copies: it brings its own imports, and one
    // that lacks them is an error.
    let complete = "nightly :: service(daily) {\n  at [ \"02:00\" ]\n\n  on_run proc(_run: afkd.Run) {\n    $ echo 夜\n  }\n}\n";
    let found = block(Shape::Complete, complete);
    let missing: Vec<&Found> = found
        .iter()
        .filter(|f| needs_std_import(&f.diagnostic))
        .collect();
    assert_eq!(missing.len(), 2, "{}", rendered(&found));
    let imported = format!("import \"afkd\"\nimport \"svc:daily\"\n\n{complete}");
    let found = block(Shape::Complete, &imported);
    assert!(found.is_empty(), "{}", rendered(&found));
}

#[test]
fn a_tree_diagnostic_keeps_its_own_file() {
    let input = Input::Tree(vec![
        ("daemon.afk".into(), "import \"tools\"\n".into()),
        (
            "tools/tools.afk".into(),
            "// ツール\nimport \"afkd\"\nimport \"svc:manual\"\n\nnightly :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    frobnicate()\n  }\n}\n"
                .into(),
        ),
    ]);
    let found = check(&input, &plugins());
    let errors = errors_of(&found);
    assert_eq!(errors.len(), 1, "{}", rendered(&found));
    assert_eq!(errors[0].file.path(), "tools/tools.afk");
    assert_eq!(
        errors[0]
            .file
            .position(errors[0].diagnostic.span.start)
            .line,
        7
    );
}

/// The `unused-import` findings among `found`.
fn unused_imports_of(found: &[Found]) -> Vec<&Found> {
    found
        .iter()
        .filter(|f| f.diagnostic.lint == Some(Lint::UnusedImport))
        .collect()
}

/// A `complete` block with an import it uses and one it does not.
const TWO_IMPORTS: &str = "// 環境変数 — read one ✓\nimport \"std:env\"\nimport \"std:io\"\n\n\
                           HOME_DIR :: env.get(\"HOME\") ?? fail(\"HOME は未設定 ✓\")\n";

#[test]
fn a_complete_block_s_unused_import_is_warned_at_its_path() {
    let found = block(Shape::Complete, TWO_IMPORTS);
    let unused = unused_imports_of(&found);
    assert_eq!(unused.len(), 1, "{}", rendered(&found));
    let d = &unused[0].diagnostic;
    assert_eq!(d.severity, Severity::Warning);
    assert_eq!(d.message, "io is imported but never used");
    let hints: Vec<&str> = d
        .labels
        .iter()
        .filter(|label| label.kind == LabelKind::Hint)
        .map(|label| label.message.as_str())
        .collect();
    assert_eq!(hints, ["remove the line import \"std:io\""]);
    assert_eq!(&TWO_IMPORTS[d.span.start..d.span.end], "\"std:io\"");
    let at = unused[0].file.position(d.span.start);
    assert_eq!((at.line, at.col), (3, 8));
    assert!(errors_of(&found).is_empty(), "{}", rendered(&found));
}

#[test]
fn the_imports_a_frame_adds_are_not_the_readers_to_warn_of() {
    // A `steps` and a `decl` block use none of the frame's imports, which are not the
    // reader's: none of them is a finding.
    let found = block(Shape::Steps, "// 夜間 ✓\n$ echo \"夜間 ✓\"\n");
    assert!(unused_imports_of(&found).is_empty(), "{}", rendered(&found));
    let found = block(Shape::Decl, "// 夜間 ✓\nRETENTION :: 14\n");
    assert!(unused_imports_of(&found).is_empty(), "{}", rendered(&found));
}

#[test]
fn a_file_check_answers_an_unused_import_in_its_json() {
    let request = serde_json::json!({
        "shape": "file",
        "files": [{ "path": "daemon.afk", "source": TWO_IMPORTS }],
    })
    .to_string();
    let answer = check_answer(&request);
    let diagnostics = answer["diagnostics"]
        .as_array()
        .expect("a diagnostics list");
    assert_eq!(diagnostics.len(), 1, "{answer}");
    let d = &diagnostics[0];
    assert_eq!(d["severity"], "warning");
    assert_eq!(d["message"], "io is imported but never used");
    assert_eq!(d["file"], "daemon.afk");
    assert_eq!((d["line"].as_u64(), d["col"].as_u64()), (Some(3), Some(8)));
    assert_eq!(
        d["hints"],
        serde_json::json!(["remove the line import \"std:io\""])
    );
}

#[test]
fn a_tree_warns_of_an_import_only_the_other_file_of_its_package_uses() {
    let env = |name: &str| (name == "HOME").then(|| DOC_HOME.to_owned());
    let tree = [
        (
            ENTRY_FILE.to_owned(),
            "import \"std:fs\"\nimport \"tools\"\n\nBASE :: tools.REPO\n".to_owned(),
        ),
        (
            "tools/idle.afk".to_owned(),
            "// 共有 ✓\nimport \"std:fs\"\n\nREPO :: \"/srv/リポ\"\n".to_owned(),
        ),
        (
            "tools/writes.afk".to_owned(),
            "import \"std:fs\"\n\nsave :: proc() {\n  _ = fs.write_file(\"/tmp/ノート.md\", \"✓\")\n}\n"
                .to_owned(),
        ),
    ];
    let (found, _) = build_tree(&tree, &plugins(), &env, None);
    let unused: Vec<(&str, &str)> = unused_imports_of(&found)
        .iter()
        .map(|f| (f.file.path(), f.diagnostic.message.as_str()))
        .collect();
    assert_eq!(
        unused,
        [
            (ENTRY_FILE, "fs is imported but never used"),
            ("tools/idle.afk", "fs is imported but never used"),
        ],
        "{}",
        rendered(&found)
    );
}

#[test]
fn a_companion_block_reads_as_the_companion_s_config_file() {
    let found = block(Shape::Companion, "port 8080\nfrobnicate 3\n");
    let errors = errors_of(&found);
    assert_eq!(errors.len(), 1, "{}", rendered(&found));
    assert_eq!(errors[0].file.path(), fence::companion_path());
    assert_eq!(fence::companion_path(), format!("plugins/{COMPANION}.afk"));
    assert_eq!(
        errors[0]
            .file
            .position(errors[0].diagnostic.span.start)
            .line,
        2
    );
    assert!(errors_of(&block(Shape::Companion, "port 8080\n")).is_empty());
}

#[test]
fn a_hundred_thousand_errors_in_one_file_build_in_linear_time() {
    let plugins = plugins();
    let text: String = (0..100_000).fold(String::new(), |mut out, i| {
        let _ = writeln!(out, "X{i} :: 1_");
        out
    });
    let env = |name: &str| (name == "HOME").then(|| DOC_HOME.to_owned());
    let started = Instant::now();
    let (found, built) = build_tree(&[(ENTRY_FILE.into(), text)], &plugins, &env, None);
    let elapsed = started.elapsed();
    assert!(built.is_none());
    assert_eq!(found.len(), 100_000);
    assert!(found
        .iter()
        .all(|f| f.diagnostic.severity == Severity::Error && f.file.path() == ENTRY_FILE));
    // Copying the file per finding made this quadratic: over 60 s, or out of memory.
    assert!(
        elapsed < Duration::from_secs(5),
        "took {elapsed:?} for 100,000 findings"
    );
}

#[test]
fn every_finding_of_one_file_shares_its_one_source() {
    let shares_one_source = |found: &[&Found]| {
        found
            .windows(2)
            .all(|w| w[0].file.text().as_ptr() == w[1].file.text().as_ptr())
    };
    let env = |name: &str| (name == "HOME").then(|| DOC_HOME.to_owned());
    let tree = [
        (
            ENTRY_FILE.to_owned(),
            "import \"tools\"\nA :: 1_\nB :: 1_\n".to_owned(),
        ),
        (
            "tools/tools.afk".to_owned(),
            "// ツール ✓\nC :: 1_\nD :: 1_\n".to_owned(),
        ),
    ];
    let (found, _) = build_tree(&tree, &plugins(), &env, None);
    let mut by_file: BTreeMap<&str, Vec<&Found>> = BTreeMap::new();
    for f in &found {
        by_file.entry(f.file.path()).or_default().push(f);
    }
    assert_eq!(
        by_file.keys().copied().collect::<Vec<_>>(),
        [ENTRY_FILE, "tools/tools.afk"],
        "{}",
        rendered(&found)
    );
    for (path, of_file) in &by_file {
        assert!(of_file.len() >= 2, "{path}: {}", rendered(&found));
        assert!(shares_one_source(of_file), "{path}");
    }
    assert_ne!(
        by_file[ENTRY_FILE][0].file.text().as_ptr(),
        by_file["tools/tools.afk"][0].file.text().as_ptr()
    );

    for (shape, source) in [
        (Shape::Complete, "A :: 1_\nB :: 1_\n"),
        (Shape::Companion, "frobnicate 3\nwibble 4\n"),
    ] {
        let found = block(shape, source);
        assert!(found.len() >= 2, "{}", rendered(&found));
        assert!(
            shares_one_source(&found.iter().collect::<Vec<_>>()),
            "{shape:?}"
        );
    }
}

#[test]
fn env_reads_the_doc_home_and_the_doc_secrets_and_leaves_any_other_name_unset() {
    // Unset, `HOME` falls back to a relative path, which `work_dir` refuses.
    let home = "import \"afkd\"\nimport \"std:env\"\nimport \"svc:manual\"\n\n\
                HOME :: env.get(\"HOME\") ?? \".\"\n\n\
                work :: service(manual) {\n  work_dir \"#{HOME}/src\"\n  on_run proc(_run: afkd.Run) { }\n}\n";
    let found = block(Shape::Complete, home);
    assert!(found.is_empty(), "{}", rendered(&found));
    let other = home.replace("env.get(\"HOME\")", "env.get(\"AFKD_DOC_UNSET\")");
    assert!(!errors_of(&block(Shape::Complete, &other)).is_empty());
}

#[test]
fn a_doc_secret_is_set_and_an_unset_one_fails_the_load_naming_it() {
    // The docs read a secret with `env.get(…) ?? fail(…)`, which fails the load when it is
    // unset, and the daemon's password bare, which its key refuses as nil. A check sets
    // every secret the docs read, to a value long enough that a webhook takes it without a
    // warning.
    let hook = |name: &str| {
        format!(
            "import \"afkd\"\nimport \"std:env\"\nimport \"svc:webhook\"\n\n\
             hook :: service(webhook) {{\n  secret env.get(\"{name}\") ?? fail(\"{name} is unset\")\n\n  \
             on_run proc(_run: afkd.Run, _request: webhook.Request) {{ }}\n}}\n"
        )
    };
    let daemon = |name: &str| {
        format!(
            "import \"std:env\"\n\n\
             daemon {{\n  listen   \"127.0.0.1:8788\"\n  password env.get(\"{name}\")\n}}\n"
        )
    };
    assert!(DOC_SECRETS.contains(&"AFKD_PASSWORD"), "{DOC_SECRETS:?}");
    for name in DOC_SECRETS.iter().filter(|name| **name != "AFKD_PASSWORD") {
        let found = block(Shape::Complete, &hook(name));
        assert!(found.is_empty(), "{name}: {}", rendered(&found));
    }
    let found = block(Shape::Complete, &daemon("AFKD_PASSWORD"));
    assert!(found.is_empty(), "{}", rendered(&found));

    let unset = block(Shape::Complete, &hook("AFKD_DOC_UNSET_SECRET"));
    let errors = errors_of(&unset);
    assert_eq!(errors.len(), 1, "{}", rendered(&unset));
    assert_eq!(
        errors[0].diagnostic.message,
        "failed at load: AFKD_DOC_UNSET_SECRET is unset",
        "{}",
        rendered(&unset)
    );
    let unset = block(Shape::Complete, &daemon("AFKD_DOC_UNSET_PASSWORD"));
    let errors = errors_of(&unset);
    assert_eq!(errors.len(), 1, "{}", rendered(&unset));
    assert_eq!(
        errors[0].diagnostic.message,
        "password is nil: AFKD_DOC_UNSET_PASSWORD is unset",
        "{}",
        rendered(&unset)
    );
}

#[test]
fn the_stand_ins_read_with_the_shape_their_header_declares() {
    let stand_ins = the_stand_ins();
    let shapes: Vec<(&str, PluginShape)> = stand_ins
        .iter()
        .map(|s| (s.install.as_str(), s.shape))
        .collect();
    let tracker = format!("@afkd/{}{}", "tre", "llo");
    assert_eq!(
        shapes,
        [
            (tracker.as_str(), PluginShape::Provider),
            ("@acme/kanban", PluginShape::Provider),
            ("@afkd/telegram", PluginShape::Provider),
            (COMPANION, PluginShape::Companion),
            ("@local/inbox", PluginShape::Provider),
            ("@local/echoer", PluginShape::Provider),
            ("@local/telegram", PluginShape::Provider),
            ("@local/tracker", PluginShape::Provider),
            ("@local/desk", PluginShape::Provider),
            ("@local/helpdesk", PluginShape::Provider),
            ("@local/audit", PluginShape::Provider),
        ]
    );
    let plugins = plugins();
    for stand_in in &stand_ins {
        assert!(
            plugins.plugin(&stand_in.install).is_some(),
            "{}",
            stand_in.install
        );
    }
    assert!(plugins.has_skill("@local/inbox/triage"));
    assert!(plugins.has_skill("@afkd/telegram/telegram"));
    assert!(!plugins.has_skill("telegram"));
    assert!(!plugins.has_skill("triage"));
    let installed: Vec<String> = plugins
        .installed()
        .iter()
        .map(|p| p.dir.display().to_string())
        .collect();
    assert!(
        installed.contains(&"plugins/@acme/kanban".to_owned()),
        "{installed:?}"
    );
}

#[test]
fn a_missing_doc_example_is_an_error() {
    let err = stand_ins("no manifests here\n", WEB_UI_MANIFEST).unwrap_err();
    assert!(err.contains("<!-- example: trigger-manifest -->"), "{err}");
    let page = "<!-- example: x -->\nprose\n";
    assert!(doc_example(page, "x")
        .unwrap_err()
        .contains("not immediately above a fence"));
    let page = "<!-- example: x -->\n```toml\n```\n";
    assert!(doc_example(page, "x").unwrap_err().contains("empty fence"));
    let page = "<!-- example: x -->\n```toml\nshape = \"provider\"\n```\n";
    assert_eq!(doc_example(page, "x").unwrap(), "shape = \"provider\"\n");
}

fn check_answer(request: &str) -> Value {
    serde_json::from_str(&answer_check(request, &plugins())).expect("the answer is JSON")
}

#[test]
fn a_check_answer_is_the_18_1_shape_with_byte_offsets() {
    let request = serde_json::json!({ "shape": "steps", "source": STEPS }).to_string();
    let answer = check_answer(&request);
    let diagnostics = answer["diagnostics"]
        .as_array()
        .expect("a diagnostics list");
    assert_eq!(diagnostics.len(), 1, "{answer}");
    let d = &diagnostics[0];
    for field in [
        "file", "line", "col", "end_line", "end_col", "severity", "message", "source", "hints",
        "notes", "start", "end",
    ] {
        assert!(!d[field].is_null(), "no {field} in {d}");
    }
    let (start, end) = (
        d["start"].as_u64().unwrap() as usize,
        d["end"].as_u64().unwrap() as usize,
    );
    assert_eq!(&STEPS[start..end], "repyl");
    assert_eq!(
        d["source"],
        "  Err(_) => fail(\"échec : #{repyl.message}\")"
    );

    let tree = serde_json::json!({
        "shape": "file",
        "files": [
            { "path": "daemon.afk", "source": "import \"tools\"\n\nBASE :: tools.LIMIT\n" },
            { "path": "tools/tools.afk", "source": "LIMIT :: 3\n" },
        ],
    });
    assert_eq!(
        check_answer(&tree.to_string()),
        serde_json::json!({ "diagnostics": [] })
    );
}

#[test]
fn an_empty_webhook_secret_is_the_checks_one_error() {
    // Reference §11.7: the check afkd.sh runs on a code block refuses an empty secret as
    // `afk validate` does, at the secret's line and in its words, with no short-secret
    // warning beside it.
    let source = "import \"afkd\"\nimport \"svc:webhook\"\n\n\
                  deploy :: service(webhook) {\n  secret \"\"\n\n  \
                  on_run proc(_run: afkd.Run, _request: webhook.Request) { }\n}\n";
    let request = serde_json::json!({ "shape": "complete", "source": source }).to_string();
    let answer = check_answer(&request);
    let diagnostics = answer["diagnostics"]
        .as_array()
        .expect("a diagnostics list");
    assert_eq!(diagnostics.len(), 1, "{answer}");
    let d = &diagnostics[0];
    assert_eq!(d["severity"], "error", "{d}");
    assert_eq!((&d["line"], &d["col"]), (&5.into(), &10.into()), "{d}");
    assert_eq!(
        d["message"],
        "Invalid webhook setting `secret`: setting `secret` must not be empty (an empty secret \
         is an open door any request runs)",
        "{d}"
    );
    assert_eq!(
        d["hints"],
        serde_json::json!(["set a random secret of at least 32 characters"]),
        "{d}"
    );
}

#[test]
fn a_malformed_check_request_is_answered_with_its_error() {
    let files = |paths: &[&str]| {
        let files: Vec<Value> = paths
            .iter()
            .map(|path| serde_json::json!({ "path": path, "source": "" }))
            .collect();
        serde_json::json!({ "shape": "file", "files": files }).to_string()
    };
    for (request, expected) in [
        ("not json".to_owned(), "the request is not JSON"),
        ("{}".to_owned(), "the request names no `shape`"),
        (
            r#"{"shape":"steps"}"#.to_owned(),
            "a `steps` block needs its `source`",
        ),
        (
            r#"{"shape":"frame","source":""}"#.to_owned(),
            "unknown shape `frame`; known: complete, decl, steps, file, companion",
        ),
        (
            r#"{"shape":"decl","files":[],"source":""}"#.to_owned(),
            "only a `file` tree has `files`",
        ),
        (
            r#"{"shape":"file","source":""}"#.to_owned(),
            "a `file` tree needs `files`",
        ),
        (
            files(&[]),
            "a tree's first file is its entry file, `daemon.afk`",
        ),
        (
            files(&["tools/tools.afk", "daemon.afk"]),
            "a tree's first file is its entry file",
        ),
        (files(&["daemon.afk", "/etc/x.afk"]), "it is absolute"),
        (
            files(&["daemon.afk", "../x.afk"]),
            "it climbs out with `..`",
        ),
        (
            files(&["daemon.afk", "notes.md"]),
            "it does not end in `.afk`",
        ),
        (
            files(&["daemon.afk", "daemon.afk"]),
            "`daemon.afk` is in the tree twice",
        ),
        (
            r#"{"shape":"file","files":[{"path":"daemon.afk"}]}"#.to_owned(),
            "each of `files` is `{path, source}`",
        ),
    ] {
        let answer = check_answer(&request);
        let error = answer["error"]
            .as_str()
            .unwrap_or_else(|| panic!("{request}: {answer}"));
        assert!(error.contains(expected), "{request}: {error}");
    }
}

#[test]
fn a_tokenize_answer_tiles_the_source() {
    let source = "x :: \"日本 #{a}\" // ✓\n";
    let answer: Value = serde_json::from_str(&answer_tokenize(
        &serde_json::json!({ "source": source }).to_string(),
    ))
    .unwrap();
    let tokens = answer["tokens"].as_array().expect("a token list");
    let mut end = 0;
    for token in tokens {
        assert_eq!(token["start"].as_u64().unwrap() as usize, end);
        end = token["end"].as_u64().unwrap() as usize;
    }
    assert_eq!(end, source.len());
    let roles: Vec<&str> = tokens.iter().map(|t| t["role"].as_str().unwrap()).collect();
    assert_eq!(
        roles,
        [
            "identity",
            "plain",
            "structure",
            "plain",
            "string",
            "deferred",
            "string",
            "plain",
            "aside",
            "plain"
        ]
    );
    let error: Value = serde_json::from_str(&answer_tokenize("{}")).unwrap();
    assert_eq!(error["error"], "the request needs its `source`, a string");
}

#[test]
fn the_shape_words_round_trip() {
    for shape in Shape::ALL {
        let word = shape.name();
        match shape {
            Shape::Complete => assert_eq!(Shape::parse(word), None, "no directive names it"),
            _ => assert_eq!(Shape::parse(word), Some(*shape)),
        }
    }
    assert_eq!(Shape::NAMED.len() + 1, Shape::ALL.len());
}

/// A canonical `steps` block a reader would write: an own-line comment, a backtick prompt
/// with wide glyphs and an emoji, a `$` line continued onto an indented line, a nested
/// block, and a trailing comment.
const CANONICAL_STEPS: &str = "// 再確認 — review, then report ✓\n\
                               reply := ask reviewer(`\n  差分を確認して: #{run.id} 🚀\n  `\n)\n\
                               $ cargo test --workspace \\\n    --no-fail-fast\n\
                               if reply.error != nil {\n  fail(\"échec : #{reply.error.message}\") // 失敗 ✗\n}\n";

#[test]
fn a_canonical_steps_block_formats_to_itself_without_its_frame() {
    let formatted = format_block(Shape::Steps, CANONICAL_STEPS, support::agents()).unwrap();
    assert_eq!(formatted, CANONICAL_STEPS);
    assert!(!formatted.contains("doc :: service"), "{formatted}");
}

#[test]
fn a_steps_block_out_of_style_comes_back_canonical_without_its_frame() {
    let misindented = CANONICAL_STEPS
        .replace("if reply.error != nil {", "  if reply.error != nil{")
        .replace("  fail(", "      fail(");
    assert_ne!(misindented, CANONICAL_STEPS);
    assert_eq!(
        format_block(Shape::Steps, &misindented, support::agents()).unwrap(),
        CANONICAL_STEPS
    );

    let unaligned = "tries := 3 // the first\nlast_attempt := tries * 2 // and the last ✓\n";
    let formatted = format_block(Shape::Steps, unaligned, support::agents()).unwrap();
    assert_eq!(
        formatted,
        "tries := 3                // the first\nlast_attempt := tries * 2 // and the last ✓\n"
    );
    assert!(!formatted.contains("on_run"), "{formatted}");
}

#[test]
fn a_decl_block_formats_alone_without_the_frame_s_definitions() {
    // `coder` is a name the check's frame brings; the formatted block holds none of it,
    // and its imports are sorted above its own service only.
    let block = "import \"tools\"\nimport \"lib\"\nnightly :: service(interval) {\n  every   1h\n  on_run proc(run: afkd.Run) {\n    ask coder(\"Tidy the inbox — ünïcode and all\")\n  }\n}\n";
    assert!(Frame::new(Shape::Decl, block, support::agents())
        .text
        .contains("coder :: agent(claude)"));
    assert_eq!(
        format_block(Shape::Decl, block, support::agents()).unwrap(),
        "import \"lib\"\nimport \"tools\"\n\nnightly :: service(interval) {\n  every 1h\n\n  on_run proc(run: afkd.Run) {\n    ask coder(\"Tidy the inbox — ünïcode and all\")\n  }\n}\n"
    );
}

#[test]
fn a_settings_block_goes_through_the_settings_printer() {
    let companion = "port   8080 // the dashboard\nbind \"127.0.0.1\" // loopback ✓\n";
    assert_eq!(
        format_block(Shape::Companion, companion, support::agents()).unwrap(),
        "port 8080        // the dashboard\nbind \"127.0.0.1\" // loopback ✓\n"
    );
    let package_only = "coder :: agent(claude) { timeout 1h }\n";
    assert!(matches!(
        format_block(Shape::Companion, package_only, support::agents()),
        Err(FormatError::Syntax(_))
    ));
}

#[test]
fn a_steps_block_that_does_not_parse_is_a_syntax_error_and_a_blank_one_is_empty() {
    assert!(matches!(
        format_block(
            Shape::Steps,
            "reply := ask reviewer(\nif {\n",
            support::agents()
        ),
        Err(FormatError::Syntax(_))
    ));
    assert_eq!(
        format_block(Shape::Steps, "", support::agents()).unwrap(),
        ""
    );
    assert_eq!(
        format_block(Shape::Steps, "\n  \n", support::agents()).unwrap(),
        ""
    );
}

#[test]
fn a_steps_block_is_not_blamed_for_the_frames_unread_run() {
    // The frame's `on_run proc(run: afkd.Run)` is no parameter of the reader's.
    let found = block(Shape::Steps, "$ echo ✓\n");
    assert!(found.is_empty(), "{}", rendered(&found));
}

#[test]
fn a_steps_block_with_an_unread_local_is_warned_in_the_block() {
    let source = "title := \"日本\"\n$ echo ✓\n";
    let found = block(Shape::Steps, source);
    assert_eq!(found.len(), 1, "{}", rendered(&found));
    let diagnostic = &found[0].diagnostic;
    assert_eq!(diagnostic.message, "local `title` is never read");
    assert_eq!(diagnostic.span, Span::new(0, "title".len()));
}

#[test]
fn a_steps_frame_is_the_service_slot_the_formatter_cuts_out() {
    // The check's frame and the formatter's share one text: a block with no names to
    // bring sits right inside the `on_run` slot of a service in the built-in jail.
    assert_eq!(
        Frame::new(Shape::Steps, "x := 1\n", support::agents()).text,
        format!(
            "{FRAME_IMPORTS}\ndoc :: service(manual) {{\n  jail unconfined\n\n  on_run proc(run: afkd.Run) {{\nx := 1\n  }}\n}}\n"
        )
    );
}

#[test]
fn a_steps_block_runs_its_agent_call_in_the_frames_unconfined_jail() {
    // The frame's service sits in `unconfined`, so a call outside any jail block checks
    // clean, and a nested `jailed unconfined` block of the reader's survives the formatter.
    let source = "// 再確認 — 本番の前に ✓\n\
                  reply := ask reviewer(`\n  差分を確認して: #{run.id} 🚀\n  `\n)\n\
                  jailed unconfined {\n  $ echo \"résumé\" #{ok(reply) ?? \"\"}\n  \
                  _ = ask reviewer(\"もう一度\")\n}\n";
    let found = block(Shape::Steps, source);
    assert!(found.is_empty(), "{}", rendered(&found));
    assert_eq!(
        format_block(Shape::Steps, source, support::agents()).unwrap(),
        source
    );
}

#[test]
fn the_built_in_jail_frames_no_definition() {
    // `unconfined` is the built-in jail, so a block that enters or sets it brings no
    // `unconfined :: jail`, which the checker would refuse; another name still does.
    let steps = "jailed unconfined {\n  $ echo 日本 ✓\n}\njailed offline {\n  $ true\n}\n";
    assert_eq!(
        frame_definitions(steps, support::agents()),
        "offline :: jail { network [] }\n"
    );
    assert_eq!(
        frame_definitions("jail unconfined\n", support::agents()),
        ""
    );
}

#[test]
fn a_queue_block_frames_its_lane_once() {
    // A steps fence's `with queue(lane)` brings the lane it takes, once however often the
    // fragment names it; a lane of another package is defined there, and the prose of a
    // `$` line frames nothing.
    let steps = "with queue(gpu) {\n  $ ./render.sh --scene \"夜景 ✓\" queue(nothing)\n}\n\
                 with queue(ops.heavy) {\n  $ ./build.sh\n}\n";
    assert_eq!(
        frame_definitions(steps, support::agents()),
        "gpu :: queue\n"
    );
    let resized = format!("{steps}_ = afkd.set_capacity(\"gpu\", 2)\nwith queue(gpu) {{\n}}\n");
    assert_eq!(
        frame_definitions(&resized, support::agents()),
        "gpu :: queue\n"
    );
    assert_eq!(
        frame_definitions(
            "n := ok(afkd.get_capacity(\"gpu\")) ?? 0\n",
            support::agents()
        ),
        "gpu :: queue\n"
    );
}

#[test]
fn a_daemon_calls_literal_name_frames_its_service_or_lane() {
    // A partial fence's frame is a daemon config, which checks a literal service or lane
    // name against its own, so the frame defines the one a literal names, a copy's base
    // included, once. A computed name, a qualified one and a `$` line's text frame nothing,
    // and the fence checks clean.
    let steps = "_ = afkd.stop(\"develop\", wait=true, timeout=2h)\n\
                 _ = afkd.start(\"develop.1\")\n\
                 for i in 0..<2 {\n  _ = afkd.run(\"develop.#{int.to_str(i)}\")\n}\n\
                 _ = afkd.set_capacity(\"heavy\", 1)\n_ = afkd.reset_capacity(\"heavy\")\n\
                 who := \"夜間\"\n_ = afkd.restart(who)\n\
                 $ echo afkd.run(\"ghost\") → 本番\n";
    assert_eq!(
        frame_definitions(steps, support::agents()),
        "develop :: service(manual) {\n  on_run proc(_run) { }\n}\nheavy :: queue\n"
    );
    let found = block(Shape::Steps, steps);
    assert!(errors_of(&found).is_empty(), "{}", rendered(&found));
    assert_eq!(
        frame_definitions("_ = afkd.run(\"shared.nightly\")\n", support::agents()),
        "",
        "a qualified name is defined where its package is"
    );
}

#[test]
fn a_dollar_value_is_the_shells_but_its_interpolation_is_code() {
    // The raw rest of the line after `:=`, `=` or `return`, and the line a `\` continues,
    // name nothing, as on a `$` line; a `#{…}` inside the command is still read as code.
    let raw = "out := $ echo jailed box && ask reviewer(x) \\\n  queue lane // 日本\n\
               _ = $ echo afkd.run(ghost)\nreturn $ echo heavy\n";
    assert_eq!(frame_definitions(raw, support::agents()), "");
    assert_eq!(
        frame_definitions(
            "out := $ echo #{ask reviewer(\"p\")} → 本番\n",
            support::agents()
        ),
        "reviewer :: agent(claude)\n"
    );
    // A `$` anywhere takes the rest of its line raw, as the lexer reads it, so nothing
    // after it is framed.
    assert_eq!(
        frame_definitions("ok := x == $ || ask reviewer(\"p\")\n", support::agents()),
        ""
    );
}

#[test]
fn a_name_asked_and_nothing_declares_is_framed_as_an_agent() {
    // A fence that asks a name, `ask planner(…)`, has an agent in mind, so a plain name with
    // `ask` before it and `(` after it is an agent: once, however often it is asked. A
    // member, a jail or a lane entered, a proc called without `ask`, a declared proc, and a
    // parameter, a local and a loop variable asked frame nothing.
    let steps = "plan := ask planner(\"Plan it — 計画 ✓\")\n\
                 jailed box {\n  _ = sh(\"cargo test\")\n}\n\
                 with queue(gpu) {\n  _ = ask planner(\"again\")\n}\n\
                 tidy()\nif plan.error != nil { fail(\"no plan\") }\n\
                 x := len([1]) + str.len(\"a\") + (ask agents.critic(\"p\")).cost\n\
                 tidy :: proc() {\n  $ echo done\n}\n";
    assert_eq!(
        frame_definitions(steps, support::agents()),
        "planner :: agent(claude)\nbox :: jail { network [] }\ngpu :: queue\n"
    );
    let bound = "consult :: proc(a: claude.Agent) {\n  r := ask a(\"p\")\n  for b in [a] {\n    \
                 _ = ask b(ok(r) ?? \"\")\n  }\n  c := a\n  _ = ask c(\"again\")\n}\n";
    assert_eq!(frame_definitions(bound, support::agents()), "");
}

#[test]
fn only_an_asked_name_is_framed_as_an_agent() {
    // The call of a proc the fence does not show is no agent: framing one for it would make
    // the doc sweep put `ask` in front of a proc call.
    assert_eq!(
        frame_definitions("_ = ask critic(p)\n", support::agents()),
        "critic :: agent(claude)\n"
    );
    assert_eq!(
        frame_definitions("x := format_plan(p)\n", support::agents()),
        ""
    );
    assert_eq!(
        frame_definitions(
            "x := format_plan(p)\n_ = ask critic(x)\n",
            support::agents()
        ),
        "critic :: agent(claude)\n"
    );
}

#[test]
fn an_instances_form_is_framed_as_nothing() {
    // An `n`, `each` or `on` called on an `instances` line is its form, so `on({"*": n(1)})`,
    // `each(["a"])` and `n(3)` frame no agent, while an agent called beside them still does.
    let decl = "pacer :: service(interval) {\n  every 1m\n  instances on({\"*\": n(1)})\n  \
                on_run proc(run: afkd.Run) {\n    _ = ask critic(\"歩調 — check it\")\n  }\n}\n\
                build :: service(manual) {\n  instances n(3)\n  \
                on_run proc(run: afkd.Run) { }\n}\n";
    assert_eq!(
        frame_definitions(decl, support::agents()),
        "critic :: agent(claude)\n"
    );
    let settings = "instances on({\"*\": n(1)})\ninstances n(3)\ninstances each([\"a\"])\n";
    assert_eq!(frame_definitions(settings, support::agents()), "");
}

#[test]
fn a_proc_declared_with_type_parameters_is_framed_as_nothing() {
    // `first[T] ::` declares `first` as `first ::` does, so its calls, with brackets or
    // without, frame nothing; brackets that do not close before `::` declare nothing.
    let steps = "first[T] :: proc(xs: list[T]) -> T? {\n  nil\n}\n\
                 pair[A, B] :: proc(a: A, b: B) -> B, A {\n  return b, a\n}\n\
                 name := first([ \"夜間\", \"Zoë\" ]) ?? \"-\"\n\
                 n, s := pair[int, str](1, name)\n";
    assert_eq!(frame_definitions(steps, support::agents()), "");
    assert_eq!(
        frame_definitions("broken[T :: 3\n_ = ask broken(1)\n", support::agents()),
        "broken :: agent(claude)\n"
    );
}

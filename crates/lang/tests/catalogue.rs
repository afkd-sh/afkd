//! The catalogue: every diagnostic the lexer, parser, package loader, std collections,
//! resolver, naming check, constant evaluator and type checker raise (reference §16.2,
//! §16.3, §16.4), each raised once by the smallest tree that shows it, rendered into one golden,
//! `catalogue.txt`, so a reviewer reads every message in one place and a changed message
//! shows up as a diff. `AFKD_BLESS=1 cargo test -p afkd-lang --test lang_tests catalogue::`
//! rewrites the golden.
//!
//! Alongside the golden, every error must say what to do: a `hint:` line, unless its case
//! is marked bare because the message alone is the fix. A drift guard counts the
//! diagnostic sites in the twenty-nine sources, so a new one cannot land without its case.
//! The reference's error lists quote the hints of a call at load that fails and of a computed
//! password that is nil as these cases render them.

use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use afkd_lang::package::{MAX_FILE_BYTES, MAX_IMPORT_DEPTH};
use afkd_lang::{
    check, ir, load_from, needless_return_findings, resolve, unused_findings, CheckOptions,
    Diagnostic, Evaluation, InstalledPlugin, LabelKind, LoadOptions, PluginShape, Severity, Tree,
};

use crate::support::{self, config_dir, env_of, rendered, with_env, TestSchemas};

/// The entry file every case's tree has.
const D: &str = "daemon.afk";

/// One diagnostic kind, raised once.
#[expect(
    clippy::struct_excessive_bools,
    reason = "one flag for each way a case's tree is loaded or its findings are read"
)]
struct Case {
    /// The `== name ==` header in the golden.
    name: &'static str,
    /// A piece of the headline the case exists for, which the first diagnostic it raises
    /// must carry, so a cascade or a fixture typo cannot stand in for it.
    expect: &'static str,
    /// The config tree, each file a `/`-separated path and its text.
    files: Vec<(String, String)>,
    /// Files written after `files`, as bytes a `&str` cannot hold.
    raw: Vec<(&'static str, &'static [u8])>,
    /// The installed plugins, by install name and shape.
    installed: Vec<(&'static str, PluginShape)>,
    /// Why its error carries no hint, when the message alone is the fix.
    bare: Option<&'static str>,
    /// The entry file is run by hand, `afkd daemon.afk` (§3.7).
    by_hand: bool,
    /// The tree is built to IR once it checks clean, which raises the builder's own faults.
    built: bool,
    /// The load reads test files and checks test blocks (§3.8).
    tests: bool,
    /// The findings of `unused-declaration` and `unused-import` follow the checker's
    /// diagnostics; the harness adds them for a case that asks, since it runs the stages itself.
    linted: bool,
}

/// The case `name`, whose tree is `files`.
fn case(name: &'static str, expect: &'static str, files: &[(&str, &str)]) -> Case {
    Case {
        name,
        expect,
        files: files
            .iter()
            .map(|(p, t)| (p.to_string(), t.to_string()))
            .collect(),
        raw: Vec::new(),
        installed: Vec::new(),
        bare: None,
        by_hand: false,
        built: false,
        tests: false,
        linted: false,
    }
}

/// The case `name`, whose tree is the entry file `text` alone.
fn main_case(name: &'static str, expect: &'static str, text: &str) -> Case {
    case(name, expect, &[(D, text)])
}

/// The case `name`, the companion `@examples/web_ui` installed and its config file holding
/// `text`.
fn config_case(name: &'static str, expect: &'static str, text: &str) -> Case {
    case(
        name,
        expect,
        &[
            (D, "LABEL :: \"日本\"\n"),
            ("plugins/@examples/web_ui.afk", text),
        ],
    )
    .installed(&[("@examples/web_ui", PluginShape::Companion)])
}

impl Case {
    fn installed(mut self, plugins: &[(&'static str, PluginShape)]) -> Self {
        self.installed = plugins.to_vec();
        self
    }

    fn raw(mut self, path: &'static str, bytes: &'static [u8]) -> Self {
        self.raw.push((path, bytes));
        self
    }

    fn bare(mut self, why: &'static str) -> Self {
        self.bare = Some(why);
        self
    }

    fn by_hand(mut self) -> Self {
        self.by_hand = true;
        self
    }

    fn built(mut self) -> Self {
        self.built = true;
        self
    }

    fn tests(mut self) -> Self {
        self.tests = true;
        self
    }

    fn linted(mut self) -> Self {
        self.linted = true;
        self
    }

    /// Writes the tree, then loads, resolves and checks it: the plugins as installed,
    /// with [`TestSchemas`], and every diagnostic, the loader's, the resolver's then the
    /// checker's, each rendered.
    fn run(&self) -> Run {
        let env = env_of(&[]);
        let files: Vec<(&str, &str)> = self
            .files
            .iter()
            .map(|(p, t)| (p.as_str(), t.as_str()))
            .collect();
        let dir = config_dir(&files);
        for (path, bytes) in &self.raw {
            let path = dir.path().join(path);
            fs::create_dir_all(path.parent().expect("file has a parent")).expect("create dir");
            fs::write(path, bytes).expect("write file");
        }
        let installed: Vec<InstalledPlugin> = self
            .installed
            .iter()
            .map(|(name, shape)| InstalledPlugin {
                name: name.to_string(),
                dir: dir.path().join("plugins").join(name),
                shape: *shape,
            })
            .collect();
        let tests = if self.tests {
            afkd_lang::Tests::Check
        } else {
            afkd_lang::Tests::Skip
        };
        let program = load_from(
            Tree::Disk,
            &dir.path().join(D),
            &LoadOptions {
                installed: &installed,
                by_hand: self.by_hand,
                agents: support::agents(),
                tests,
            },
        );
        let mut resolve_opts = with_env(&installed, &env);
        resolve_opts.tests = tests;
        let resolved = resolve(&program, &resolve_opts);
        let schemas = TestSchemas::new();
        let opts = CheckOptions {
            installed: &installed,
            schemas: &schemas,
            env: &env,
            evaluation: Evaluation::Load,
        };
        let checked = check(&program, &resolved, &opts);
        // The IR builder's own faults, for a case that checks clean and is built.
        let built = if self.built
            && program
                .diagnostics
                .iter()
                .chain(&resolved.diagnostics)
                .chain(&checked.diagnostics)
                .all(|d| d.diagnostic.severity != Severity::Error)
        {
            ir::build(&program, &resolved, &checked, &opts).err()
        } else {
            None
        }
        .unwrap_or_default();
        // What nothing names, and each `return` fmt takes out, which only `afk lint` reads.
        let unused = if self.linted {
            let mut found = unused_findings(&program, &resolved);
            found.extend(needless_return_findings(&program));
            found
        } else {
            Vec::new()
        };
        let diagnostics = program
            .diagnostics
            .iter()
            .chain(&resolved.diagnostics)
            .chain(&checked.diagnostics)
            .chain(&unused)
            .chain(&built)
            .map(|d| d.diagnostic.clone())
            .collect();
        Run {
            text: rendered(&program, &program.diagnostics)
                + &rendered(&program, &resolved.diagnostics)
                + &rendered(&program, &checked.diagnostics)
                + &rendered(&program, &unused)
                + &rendered(&program, &built),
            diagnostics,
        }
    }
}

/// A tree whose packages import one another in a line `depth` long: `main` imports
/// `p1`, which imports `p2`, down to `p<depth>`.
fn import_chain(depth: usize) -> Vec<(String, String)> {
    let import = |i: usize| format!("import \"p{i}\"\n");
    std::iter::once((D.to_owned(), import(1)))
        .chain((1..=depth).map(|i| {
            let text = if i < depth {
                import(i + 1)
            } else {
                "X :: 1\n".to_owned()
            };
            (format!("p{i}/p{i}.afk"), text)
        }))
        .collect()
}

/// What one case raised.
struct Run {
    /// Every diagnostic in the §18.1 text form, back to back.
    text: String,
    diagnostics: Vec<Diagnostic>,
}

/// Every in-scope diagnostic kind, in the order of the sources: lexer, parser, package
/// loader, resolver, naming, then the constant evaluator, the checker and its settings
/// checks.
fn cases() -> Vec<Case> {
    use PluginShape::{Companion, ConfPack, Provider};
    let deep = format!("X :: {}1\n", "-".repeat(257));
    let deep_value = format!(
        "DEEP :: {}1{}\nX :: [ DEEP ]\n",
        "[".repeat(255),
        "]".repeat(255)
    );
    // Each constant ten of the one before: `X` is 111,111 values.
    let large_value: String = ["A", "B", "C", "D", "X"]
        .windows(2)
        .map(|w| format!("{} :: [ {} ]\n", w[1], [w[0]; 10].join(", ")))
        .fold(
            "A :: [ 0, 1, 2, 3, 4, 5, 6, 7, 8, 9 ]\n".to_owned(),
            |text, line| text + &line,
        );
    // `X` nine of `D`, 100,000 values, read three times: the load's reads pass 400,000
    // at `R3`.
    let large_reads = format!(
        "{}X :: [ {} ]\nR1 :: X\nR2 :: X\nR3 :: X\n",
        &large_value[..large_value.find("X ::").expect("`X` in the value")],
        ["D"; 9].join(", ")
    );
    // Each string eight of the one before: `T5` is 2.75 MiB, so `T6` crosses 4 MiB.
    let text_upto = |last: usize| -> String {
        (1..=last)
            .map(|i| format!("T{i} :: \"{}\"\n", format!("#{{T{}}}", i - 1).repeat(8)))
            .fold(
                format!("T0 :: \"{}\"\n", "日本 ✓ ".repeat(8)),
                |text, line| text + &line,
            )
    };
    let large_text = text_upto(6);
    // `T5` read five times: the load's reads pass 16 MiB of text at `R5`.
    let large_text_reads = (1..=5).fold(text_upto(5), |text, i| text + &format!("R{i} :: T5\n"));
    // Each proc calls the next, 100 deep: a call at load nests past 256 on the way down.
    let proc_chain = (0..100).fold("X :: p0()\n".to_owned(), |mut text, i| {
        let _ = write!(text, "\np{i} :: proc() -> int {{\n  p{}() + 1\n}}\n", i + 1);
        text
    }) + "\np100 :: proc() -> int {\n  0\n}\n";
    let big = "\n".repeat(MAX_FILE_BYTES as usize + 1);
    vec![
        // --- Lexer ----------------------------------------------------------------------
        main_case(
            "lexer/continuation",
            "continues a line only",
            "X :: (1 + \\\n  2)\n",
        ),
        main_case(
            "lexer/shebang_off_line_one",
            "`#!` is only allowed",
            "X :: 1\n#!/bin/sh\n",
        ),
        main_case(
            "lexer/hash_comment",
            "does not start a comment",
            "# an old comment\nX :: 1\n",
        ),
        main_case(
            "lexer/unterminated_block_comment",
            "unterminated block comment",
            "X :: 1\n/* never closed\n",
        ),
        main_case(
            "lexer/dollar_mid_line",
            "must start its line",
            "go :: proc() {\n  if $ test -f x {\n    $ make\n  }\n",
        ),
        main_case(
            "lexer/dollar_without_command",
            "needs a command",
            "go :: proc() {\n  $\n}\n",
        ),
        main_case(
            "lexer/unterminated_interpolation",
            "unterminated interpolation",
            "X :: \"媒体 #{Y\"\n",
        ),
        main_case(
            "lexer/unknown_escape",
            "unknown escape",
            "X :: \"tab\\q\"\n",
        ),
        main_case(
            "lexer/unterminated_string",
            "unterminated string",
            "X :: \"媒体 never closed\n",
        ),
        main_case(
            "lexer/backtick_in_interpolation",
            "cannot appear inside",
            "X :: \"a #{`b`}\"\n",
        ),
        main_case(
            "lexer/one_line_backtick",
            "cannot open and close on one line",
            "X :: `日本`\n",
        ),
        main_case(
            "lexer/opener_not_ending_its_line",
            "must end its line",
            "X :: `review\n  the diff\n  `\n",
        ),
        main_case(
            "lexer/unterminated_backtick",
            "unterminated backtick string",
            "X :: `\n  never closed\n",
        ),
        main_case(
            "lexer/under_indented_line",
            "indented less than",
            "X :: `\n    one\n  two\n    `\n",
        ),
        main_case("lexer/invalid_int", "invalid number", "X :: 1__000\n"),
        main_case(
            "lexer/int_too_large",
            "invalid number",
            "X :: 9223372036854775808\n",
        ),
        main_case("lexer/hex", "invalid number", "X :: 0x1f\n"),
        main_case(
            "lexer/float_without_fraction",
            "invalid number",
            "X :: 1.\n",
        ),
        main_case("lexer/float_exponent", "invalid number", "X :: 1.0e5\n"),
        main_case("lexer/invalid_duration", "invalid duration", "X :: 30m1h\n"),
        main_case("lexer/spaced_duration", "invalid duration", "X :: 1h 30m\n"),
        main_case(
            "lexer/duration_too_large",
            "invalid duration",
            "LONG :: 2562047788016h\n",
        ),
        main_case(
            "lexer/invalid_identifier",
            "invalid identifier",
            "café :: 1\n",
        ),
        main_case("lexer/dot_dot", "`..` is not an operator", "X :: 2m..3m\n"),
        main_case(
            "lexer/ampersand",
            "unexpected `&`",
            "A :: true\nB :: true\nX :: A & B\n",
        ),
        main_case(
            "lexer/single_quote",
            "unexpected character `'`",
            "NAME :: 'kanban'\n",
        ),
        main_case(
            "lexer/other_character",
            "unexpected character `@`",
            "X :: 1 @ 2\n",
        ),
        // --- Parser ---------------------------------------------------------------------
        case(
            "parser/settings_file_holds_no_code",
            "holds no code",
            &[
                (D, "\n"),
                ("plugins/@test/notes.afk", "notify proc() {\n  $ echo hi\n}\n"),
            ],
        )
        .installed(&[("@test/notes", Companion)]),
        case(
            "parser/settings_file_has_no_imports",
            "has no imports",
            &[
                (D, "\n"),
                ("plugins/@test/notes.afk", "import \"shared\"\n"),
            ],
        )
        .installed(&[("@test/notes", Companion)]),
        case(
            "parser/settings_file_declares_nothing",
            "declares nothing",
            &[(D, "\n"), ("plugins/@test/notes.afk", "X :: 1\n")],
        )
        .installed(&[("@test/notes", Companion)]),
        main_case(
            "parser/range_out_of_place",
            "unexpected `..<`",
            "X :: 0..<3\n",
        ),
        main_case(
            "parser/jitter_out_of_place",
            "unexpected `~`",
            "X :: 1m~2m\n",
        ),
        main_case(
            "parser/dollar_interpolation_in_a_substitution",
            "cannot tell how to quote",
            "go :: proc() {\n  x := \"日本 'q'\"\n  $ echo \"$(basename #{x})\"\n}\n",
        ),
        main_case(
            "parser/dollar_interpolation_in_a_parameter_expansion",
            "cannot tell how to quote",
            "go :: proc() {\n  x := \"日本 'q'\"\n  $ echo \"${HOME:-#{x}}\"\n}\n",
        ),
        main_case(
            "parser/dollar_interpolation_in_an_arithmetic_bracket",
            "cannot tell how to quote",
            "import \"std:int\"; go :: proc() {\n  n := 1\n  $ echo $[#{int.to_str(n)} + 1]\n}\n",
        ),
        main_case(
            "parser/dollar_interpolation_in_backticks",
            "cannot tell how to quote",
            "go :: proc() {\n  x := \"日本 'q'\"\n  $ echo `basename #{x}`\n}\n",
        ),
        main_case(
            "parser/dollar_interpolation_in_a_dollar_quote",
            "cannot tell how to quote",
            "go :: proc() {\n  x := \"日本 'q'\"\n  $ printf $'%s\\n#{x}'\n}\n",
        ),
        main_case(
            "parser/dollar_interpolation_after_a_backslash",
            "cannot tell how to quote",
            "go :: proc() {\n  x := \"日本 'q'\"\n  $ echo \\#{x}\n}\n",
        ),
        main_case(
            "parser/dollar_interpolation_after_a_dollar",
            "cannot tell how to quote",
            "go :: proc() {\n  x := \"日本 'q'\"\n  $ echo \"cost: $#{x}\"\n}\n",
        ),
        main_case(
            "parser/dollar_interpolation_after_a_variable_name",
            "cannot tell how to quote",
            "go :: proc() {\n  suffix := \"_backup 日本\"\n  $ cp notes.txt \"$HOME#{suffix}\"\n}\n",
        ),
        main_case(
            "parser/dollar_interpolation_after_a_shell_comment",
            "cannot tell how to quote",
            "go :: proc() {\n  x := \"日本 'q'\"\n  $ make # for #{x}\n}\n",
        ),
        main_case(
            "parser/dollar_interpolation_in_a_here_document",
            "cannot tell how to quote",
            "go :: proc() {\n  x := \"日本 'q'\"\n  $ cat <<E \\\\\n    #{x}\n}\n",
        ),
        main_case(
            "parser/named_argument_takes_no_tilde",
            "a named argument takes no ~",
            "import \"std:duration\"; deploy :: proc(~pause := 5s) {\n  $ echo #{duration.to_str(pause)}\n}\n\ngo :: proc() {\n  deploy(~pause=1m)\n}\n",
        ),
        main_case(
            "parser/field_alone_takes_a_name",
            "a field alone takes a plain name",
            "Check :: struct { name: str, ok: bool }\nRun_Result :: struct { name: str }\n\nrun_check :: proc(r: Run_Result) -> Check {\n  Check{ r.name, ok: true }\n}\n",
        ),
        main_case(
            "parser/jitter_written_with_to",
            "written lo~hi",
            "import \"afkd\"; import \"svc:interval\"\nbrownout :: service(interval) {\n  every 4m to 7m\n  on_run proc(run: afkd.Run) {\n    $ make\n    _ = run\n  }\n}\n",
        ),
        main_case(
            "parser/slot_without_proc",
            "needs proc before its parameters",
            "import \"afkd\"; import \"svc:manual\"\nsite :: service(manual) {\n  on_run(run: afkd.Run) {\n    $ make\n    _ = run\n  }\n}\n",
        ),
        main_case(
            "parser/slot_proc_without_parentheses",
            "needs parentheses after proc",
            "import \"afkd\"; import \"svc:manual\"\nsite :: service(manual) {\n  on_start proc {\n    $ make\n  }\n  on_run proc(run: afkd.Run) {\n    _ = run\n  }\n}\n",
        ),
        main_case(
            "parser/single_pipe",
            "unexpected `|`",
            "go :: proc(a: bool, b: bool) {\n  ready := a | b\n  _ = ready\n  _ = b\n}\n",
        ),
        main_case(
            "parser/send_arrow",
            "unexpected `<-`",
            "import \"ai:claude\"\nreviewer :: agent(claude)\n\ngo :: proc() {\n  reply := reviewer <- \"review the diff — 差分\"\n  _ = reply\n}\n",
        ),
        main_case(
            "parser/pipe_into_no_call",
            "right side of |> is not a call",
            "X :: 1 |> 2\n",
        ),
        main_case("parser/expected", "expected an expression", "X :: 1 +\n")
            .bare("expected X, found Y names both; nothing more specific applies"),
        main_case(
            "parser/eq_at_top_level",
            "expected `::` after `REPO`",
            "REPO = \"/srv/媒体\"\n",
        ),
        main_case(
            "parser/reserved_word_as_parameter",
            "found `if`",
            "go :: proc(if: int) {\n}\n",
        ),
        main_case(
            "parser/reserved_word_at_top_level",
            "found `with`",
            "with :: 1\n",
        ),
        main_case("parser/unmatched", "unmatched `}`", "}\nX :: 1\n"),
        main_case(
            "parser/missing_semicolon",
            "missing `;`",
            "work_jail :: jail { network [] read_only [ \"/srv/リポジトリ\" ] }\n",
        ),
        main_case("parser/unclosed", "unclosed `[`", "X :: [1, 2\n"),
        main_case("parser/nesting_too_deep", "nesting deeper than", &deep),
        case(
            "parser/import_after_a_declaration",
            "imports come before",
            &[(D, "X :: 1\nimport \"shared\"\n"), ("shared/q.afk", "\n")],
        ),
        main_case(
            "parser/package_line",
            "a file's package is its directory",
            "package main\nX :: 1\n",
        ),
        main_case(
            "parser/empty_import_path",
            "import path is empty",
            "import \"\"\n",
        ),
        main_case(
            "parser/interpolated_import_path",
            "import path is a plain string",
            "import \"#{X}\"\n",
        ),
        main_case(
            "parser/interpolated_test_name",
            "a test's name is a plain string",
            "test \"rejects #{1}\" {\n}\n",
        )
        .tests(),
        main_case(
            "parser/parameter_without_type",
            "needs a type or a default",
            "go :: proc(path) {\n  $ echo #{path}\n}\n",
        ),
        main_case(
            "parser/struct_without_fields",
            "at least one field",
            "Repo :: struct {}\n",
        ),
        main_case(
            "parser/proc_type_parameter_without_type",
            "parameter `dir` of a proc type needs a type",
            "ship :: proc(on_done: proc(dir) -> bool) {\n  _ = on_done\n}\n",
        ),
        main_case(
            "parser/proc_type_default_value",
            "a proc type marks a default with _, not a value",
            "ship :: proc(step: proc(cmd: str, tries: int = 3) -> bool) {\n  _ = step\n}\n",
        ),
        main_case(
            "parser/inline_proc_returns_a_list",
            "an inline proc here returns at most one type",
            "go :: proc() {\n  _ = [ proc(n: str) -> int, str {\n    return len(n), n\n  } ]\n}\n",
        ),
        main_case(
            "parser/agent_reply_brackets_hold_no_type",
            "the brackets after claude.agent hold its reply type",
            "import \"ai:claude\"\n\ngo :: proc() {\n  finder := claude.agent[1 + 2](model=\"sonnet\")\n  _ = ask finder(\"find — 探す\")\n}\n",
        ),
        main_case(
            "parser/reply_type_after_an_arrow",
            "a reply type is named at the call",
            "import \"ai:claude\"\n\nBad_File :: struct { path: str, reason: str }\n\ncount :: proc(a: claude.Agent -> list[Bad_File]) -> int {\n  return len(ok(ask a[list[Bad_File]](\"find every invalid file — 日本 ✓\"))?? [])\n}\n",
        ),
        main_case(
            "parser/bang_written_as_a_type",
            "`!` is written only after the `->` of a proc or a proc type",
            "go :: proc() {\n  x: ! = fail(\"日本 ✓\")\n  _ = x\n}\n",
        ),
        main_case(
            "parser/nil_written_as_a_type",
            "`nil` is a type only as a result's value type",
            "Kept :: struct {\n  last: nil,\n  name: str,\n}\n\nX :: [ Kept{ last: nil, name: \"日本 ✓\" } ]\n",
        ),
        main_case(
            "parser/discard_written_as_a_type",
            "`_` stands only for a result's value in a parameter's type",
            "Kept :: struct {\n  last: _,\n  name: str,\n}\n\nX :: [ Kept{ last: 1, name: \"日本 ✓\" } ]\n",
        ),
        main_case(
            "parser/bang_made_optional",
            "`!` is never optional",
            "die :: proc(msg: str) -> !? {\n  fail(\"died: #{msg} — 日本 ✓\")\n}\n",
        ),
        main_case(
            "parser/set_of_strings_as_a_type",
            "a type is not a set of strings",
            "ship :: proc(target: \"staging\" | \"Production — 本番\") {\n  _ = target\n}\n",
        ),
        main_case(
            "parser/empty_enum",
            "an enum declares at least one member",
            "Target :: enum { }\n",
        ),
        main_case(
            "parser/a_member_names_its_values",
            "the values a member carries have no names",
            "Build :: enum { Queued, Failed(why: str, code: int) }\n",
        ),
        main_case(
            "parser/a_member_named_Ok_carries_values",
            "a member named Ok cannot carry values",
            "Verdict :: enum { Ok(str), Refused }\n",
        ),
        main_case(
            "parser/a_member_with_empty_parentheses",
            "a member's ( ) hold at least one type",
            "Build :: enum { Queued, Failed() }\n",
        ),
        main_case(
            "parser/lowercase_builtin_type",
            "unknown type \"agent\"",
            "go :: proc(a: agent) {\n  _ = a\n}\n",
        ),
        main_case(
            "parser/string_is_an_unknown_type",
            "unknown type \"string\"",
            "greet :: proc(name: string) -> str {\n  \"こんにちは, #{name} ✓\"\n}\n",
        ),
        main_case(
            "parser/a_capitalised_container_word",
            "unknown type \"List\"",
            "count :: proc(names: List[str]) -> int {\n  len(names) // 日本 ✓\n}\n",
        ),
        main_case(
            "parser/a_map_type_without_its_key",
            "a map's type names its key and its value",
            "go :: proc(seen: map[int]) -> int {\n  seen[\"日本 — ✓\"] ?? 0\n}\n",
        ),
        main_case(
            "parser/top_level_for",
            "runs only inside a proc or a slot",
            "REPOS :: { blog: \"/srv/blog\", \"日本\": \"/srv/日本\" }\n\nfor repo, dir in REPOS {\n  hooks[repo] :: queue\n}\n",
        ),
        main_case(
            "parser/daemon_in_a_proc",
            "the daemon block is declared at the top level",
            "go :: proc() {\n  daemon {\n    listen \"127.0.0.1:7070\"\n  }\n}\n",
        ),
        main_case(
            "parser/for_binds_three",
            "binds one or two names",
            "go :: proc() {\n  for a, b, c in [1] {\n    _ = a\n    _ = b\n    _ = c\n  }\n}\n",
        ),
        main_case(
            "parser/setting_without_value",
            "has no value",
            "work_jail :: jail {\n  network\n  read_only [ \"/srv/リポジトリ\" ]\n}\n",
        ),
        main_case(
            "parser/dangling_list_comma",
            "the list after `paths` ends in `,`, but no item follows",
            "import \"afkd\"; import \"svc:fswatch\"\ndocs :: service(fswatch) {\n  paths    \"docs/設計\",\n  debounce 500ms\n  on_run proc(run: afkd.Run, changes: list[str]) {\n    $ make docs\n    _ = run\n    _ = changes\n  }\n}\n",
        ),
        main_case(
            "parser/typed_local_without_value",
            "expected `=` and the local's value",
            "import \"ai:claude\"\n\ngo :: proc() {\n  chat: claude.Session\n}\n",
        ),
        main_case(
            "parser/fail_written_as_a_keyword",
            "`fail` is a call",
            "import \"std:int\"; go :: proc(n: int) {\n  fail \"失敗 ✗ #{int.to_str(n)} tests\"\n}\n",
        ),
        main_case(
            "parser/queue_slots_is_an_unknown_setting",
            "unknown setting \"slots\" for queue",
            "// ビルド: the build host's lane — two at once ✓\nheavy :: queue { slots 2 }\n",
        ),
        main_case(
            "parser/else_without_if",
            "`else` without `if`",
            "go :: proc() {\n  else {\n  }\n}\n",
        ),
        main_case(
            "parser/colon_eq_into_a_field",
            "declares a plain name",
            "go :: proc() {\n  m := {a: 1}\n  m.a := 2\n  _ = m\n}\n",
        ),
        main_case(
            "parser/assign_to_a_call",
            "cannot assign to this expression",
            "go :: proc() {\n  len(\"a\") = 2\n}\n",
        ),
        main_case(
            "parser/destructure_only_discards",
            "a destructuring of only _ keeps nothing",
            "split :: proc(s: str) -> str, str {\n  return s, \"日本\"\n}\n\ngo :: proc() {\n  _, _ := split(\"a b\")\n}\n",
        ),
        main_case(
            "parser/optional_twice",
            "a type is optional once",
            "go :: proc(name: str??) {\n  $ echo #{name ?? \"名無し\"}\n}\n",
        ),
        main_case(
            "parser/stray_question",
            "unexpected `?`",
            "go :: proc(flag: bool) {\n  n := flag ? 1 : 2\n  _ = n\n}\n",
        ),
        main_case(
            "parser/else_on_the_next_line",
            "must follow `}` on the same line",
            "go :: proc(a: bool) {\n  if a {\n  }\n  else {\n  }\n}\n",
        ),
        main_case(
            "parser/else_if_on_the_next_line",
            "must follow `}` on the same line",
            "go :: proc(a: bool) {\n  if a {\n  }\n  else if !a {\n  }\n}\n",
        ),
        main_case(
            "parser/let_in_a_body",
            "`let` is not a keyword",
            "go :: proc() {\n  let label = \"日本 ✓\"\n  $ echo #{label}\n}\n",
        ),
        main_case(
            "parser/const_at_top_level",
            "`const` is not a keyword",
            "const limit = 3\n",
        ),
        main_case(
            "parser/fn_at_top_level",
            "`fn` is not a keyword",
            "fn go() {\n}\n",
        ),
        main_case(
            "parser/elif",
            "`elif` is not a keyword",
            "go :: proc(a: bool) {\n  if a {\n  }\n  elif !a {\n  }\n}\n",
        ),
        main_case(
            "parser/while",
            "`while` is not a keyword",
            "go :: proc(n: int) {\n  while n > 0 {\n  }\n  _ = n\n}\n",
        ),
        main_case(
            "parser/bar_before_a_match_arm",
            "unexpected `|` before a match arm",
            "half :: proc(n: int) -> result[int, str] {\n  return Ok(n / 2)\n}\n\ngo :: proc(n: int) -> int {\n  match half(n) {\n    | Ok(v) => return v\n    Err(e) => fail(\"半分 — #{e}\")\n  }\n}\n",
        ),
        main_case(
            "parser/an_if_that_tests_every_case",
            "_ takes every case, so this if always runs",
            "go :: proc(r: result[int, str]) {\n  if _ := r {\n    return\n  }\n}\n",
        ),
        main_case(
            "parser/an_if_that_binds_every_case",
            "mut e takes every case, so this if always runs",
            "keep :: proc(_r: result[int, str]) {\n}\n\ngo :: proc(r: result[int, str]) {\n  if mut e := r {\n    e = r\n    keep(e)\n  }\n}\n",
        ),
        main_case(
            "parser/arm_arrow_before_a_blank_line",
            "found a blank line",
            "half :: proc(n: int) -> result[int, str] {\n  return Ok(n / 2)\n}\n\ngo :: proc(n: int) -> int {\n  match half(n) {\n    Ok(v) =>\n\n    Err(e) => fail(\"半分 — #{e}\")\n  }\n}\n",
        ),
        main_case(
            "parser/arm_arrow_before_the_close",
            "expected the arm's statement after `=>`, found `}`",
            "half :: proc(n: int) -> result[int, str] {\n  return Ok(n / 2)\n}\n\ngo :: proc(n: int) -> int {\n  match half(n) {\n    Ok(v) => return v\n    Err(e) =>\n  }\n}\n",
        ),
        main_case(
            "parser/arm_arrow_before_a_comment_line",
            "found a comment line",
            "half :: proc(n: int) -> result[int, str] {\n  return Ok(n / 2)\n}\n\ngo :: proc(n: int) -> int {\n  match half(n) {\n    Ok(v) =>\n      // 半分\n      return v\n    Err(e) => fail(\"半分 — #{e}\")\n  }\n}\n",
        ),
        main_case(
            "parser/arm_arrow_before_a_blank_line_after_a_block_comment",
            "found a blank line",
            "half :: proc(n: int) -> result[int, str] {\n  return Ok(n / 2)\n}\n\ngo :: proc(n: int) -> int {\n  match half(n) {\n    Ok(v) => /* 半分\n      ü */\n\n    Err(e) => fail(\"半分 — #{e}\")\n  }\n}\n",
        ),
        main_case(
            "parser/parallel_argument",
            "takes only `max=N`",
            "go :: proc() {\n  parallel(limit=2) {\n  }\n}\n",
        ),
        main_case(
            "parser/chained_comparison",
            "comparisons do not chain",
            "X :: 1 < 2 < 3\n",
        ),
        main_case("parser/bare_fraction", "invalid number `.5`", "X :: .5\n"),
        main_case("parser/missing_comma", "missing `,`", "X :: [1 2]\n"),
        main_case(
            "parser/missing_trailing_comma",
            "missing trailing `,`",
            "X :: [\n  1,\n  2\n]\n",
        ),
        main_case(
            "parser/trailing_comma_on_one_line",
            "trailing `,` in a one-line",
            "X :: [1, 2,]\n",
        ),
        main_case(
            "parser/interpolated_map_key",
            "map key cannot interpolate",
            "K :: \"a\"\nX :: {\"#{K}\": 1}\n",
        ),
        main_case(
            "parser/empty_interpolation",
            "empty interpolation",
            "X :: \"#{}\"\n",
        ),
        main_case(
            "parser/two_expressions_in_an_interpolation",
            "in interpolation",
            "import \"std:int\"; A :: 1\nB :: 2\nX :: \"#{int.to_str(A) B}\"\n",
        ),
        main_case(
            "parser/type_params_only_on_a_proc",
            "type parameters are written only on a proc",
            "LIMIT[T] :: 3\n",
        ),
        main_case(
            "parser/type_params_name_none",
            "the brackets after first name no type parameter",
            "first[] :: proc() {\n}\n",
        ),
        main_case(
            "parser/generic_proc_in_a_block",
            "a proc with type parameters is declared at the top level",
            "go :: proc() -> str {\n  same[T] :: proc(x: T) -> T {\n    x\n  }\n  same(\"日本\")\n}\n",
        ),
        main_case(
            "parse/a_settings_body_in_code",
            "a settings body is written at the top level only",
            "Team :: struct { key: str, tier: int = 1 }\n\npick :: proc() -> Team {\n  Team{ key \"基盤\"; tier 3 }\n}\n",
        ),
        main_case(
            "resolve/a_struct_body_in_a_proc",
            "a settings body is written at the top level only",
            "Team :: struct { key: str, tier: int = 1 }\n\ngo :: proc() {\n  DEV_TEAM :: Team {\n    key \"基盤\"\n    tier 3\n  }\n}\n",
        ),
        main_case(
            "parse/mut_on_a_constant",
            "`mut` marks only a local",
            "mut LIMIT :: 3\n",
        ),
        main_case(
            "parse/mut_on_a_loop_variable",
            "`mut` marks only a local",
            "import \"std:int\"; go :: proc(xs: list[int]) {\n  for mut x in xs {\n    $ echo #{int.to_str(x)}\n  }\n}\n",
        ),
        main_case(
            "parse/mut_on_a_struct_field",
            "`mut` marks only a local",
            "Repo :: struct { mut url: str }\n",
        ),
        main_case(
            "parse/a_mut_parameter_is_positional",
            "a mut parameter is positional",
            "push :: proc(mut ~xs: list[str]) {\n  xs = [ \"日本\" ]\n}\n",
        ),
        main_case(
            "parse/a_mut_parameter_takes_no_default",
            "a mut parameter takes no default",
            "push :: proc(mut xs: list[str] = [ ]) {\n  xs = [ \"日本\" ]\n}\n",
        ),
        main_case(
            "parse/a_mut_parameter_takes_no_untyped_default",
            "a mut parameter takes no default",
            "push :: proc(mut xs := [ \"日本\" ]) {\n  xs = [ \"x\" ]\n}\n",
        ),
        main_case(
            "parse/a_mut_proc_type_parameter_is_positional",
            "a mut parameter is positional",
            "go :: proc(f: proc(mut ~xs: list[str])) {\n  _ = f\n}\n",
        ),
        main_case(
            "parse/a_slot_parameter_takes_no_mut",
            "a slot's parameter takes no mut",
            "import \"afkd\"\nimport \"svc:manual\"\n\nsite :: service(manual) {\n  on_run proc(mut run: afkd.Run) { _ = run }\n}\n",
        ),
        main_case(
            "parse/jailed_takes_a_name",
            "expected a jail's name after `jailed`, found `(`",
            "go :: proc() {\n  jailed (box)\n}\n",
        ),
        // --- Packages -------------------------------------------------------------------
        main_case(
            "package/unknown_collection",
            "unknown collection",
            "import \"acme:claude\"\n",
        ),
        main_case(
            "package/unknown_std_package",
            "unknown std package",
            "import \"std:filesystem\"\n",
        ),
        main_case(
            "package/unknown_collection_core",
            "unknown collection \"core\"",
            "import \"core:daemn\"\n",
        ),
        main_case(
            "package/core_is_an_unknown_collection_hinting_afkd",
            "unknown collection \"core\"",
            "import \"core\" as rt\n\nnote :: proc(run: rt.Run) -> str {\n  return \"実行 #{run.id}\"\n}\n",
        ),
        case(
            "package/afkd_directory_under_the_root",
            "afkd/ is not read",
            &[
                (D, "X :: 1\n"),
                ("afkd/jobs.afk", "nightly :: proc() { }\n"),
            ],
        ),
        main_case(
            "package/unknown_agent_package",
            "unknown agent package",
            "import \"ai:gemini\"\n",
        ),
        main_case(
            "package/unknown_service_package",
            "unknown service package",
            "import \"svc:dialy\"\n",
        ),
        main_case(
            "package/std_service_kind_from_core",
            "unknown collection \"core\"",
            "import \"afkd\"\nimport \"core:daily\" as clock\n\nnightly :: service(clock) {\n  at \"03:00\"\n\n  on_run proc(run: afkd.Run) {\n    $ echo ok\n    _ = run\n  }\n}\n",
        ),
        main_case(
            "package/agent_kind_from_vendor",
            "unknown collection \"vendor\"",
            "import \"vendor:claude\" as cl\n\nfinder :: agent(cl)\n",
        ),
        main_case(
            "package/library_package_from_core",
            "unknown collection \"core\"",
            "import \"core:fs\" as files\n\ngo :: proc() -> bool {\n  return files.is_file(\"/srv/キャッシュ ✓\")\n}\n",
        ),
        main_case("package/not_utf8", "not UTF-8", "import \"apps\"\n")
            .raw("apps/bad.afk", b"X :: 1\n// caf\xe9\n"),
        case(
            "package/file_larger_than_4mib",
            "file larger than 4 MiB",
            &[(D, "import \"apps\"\n"), ("apps/big.afk", &big)],
        ),
        Case {
            files: import_chain(MAX_IMPORT_DEPTH + 1),
            ..case(
                "package/import_chain_deeper_than_64",
                "import chain deeper than 64",
                &[],
            )
        },
        case(
            "package/missing_directory_near",
            "no package directory",
            &[(D, "import \"sharde\"\n"), ("shared/q.afk", "\n")],
        ),
        case(
            "package/missing_directory",
            "no package directory",
            &[(D, "import \"nothing\"\n"), ("shared/q.afk", "\n")],
        ),
        case(
            "package/no_afk_file",
            "holds no .afk file",
            &[
                (D, "import \"empty\"\n"),
                ("empty/README.md", "# 空\n"),
                ("shared/q.afk", "\n"),
            ],
        ),
        case(
            "package/directory_segment_not_lower_snake",
            "\"Clients\" is not a lower_snake name",
            &[
                (D, "import \"Clients/acme\"\n"),
                ("Clients/acme/x.afk", "\n"),
            ],
        ),
        case(
            "package/service_and_package_share_runs_dir",
            "share runs/harbor/",
            &[
                (
                    D,
                    "import \"afkd\"\nimport \"svc:manual\"\nimport \"harbor/webapp\"\n\nharbor :: service(manual) {\n  on_run proc(_run: afkd.Run) {\n    $ echo hello\n  }\n}\n",
                ),
                ("harbor/webapp/x.afk", "\n"),
            ],
        ),
        case(
            "package/conf_pack_and_directory_one_name",
            "two packages named",
            &[
                (D, "import \"tools\"\nimport \"@local/tools\"\n"),
                ("tools/x.afk", "\n"),
                ("plugins/@local/tools/x.afk", "\n"),
            ],
        )
        .installed(&[("@local/tools", ConfPack)]),
        case(
            "package/two_conf_packs_one_leaf",
            "two packages named",
            &[
                (D, "import \"@local/tools\"\nimport \"@acme/tools\"\n"),
                ("plugins/@local/tools/x.afk", "\n"),
                ("plugins/@acme/tools/x.afk", "\n"),
            ],
        )
        .installed(&[("@local/tools", ConfPack), ("@acme/tools", ConfPack)]),
        case(
            "package/conf_pack_named_main",
            "two packages named",
            &[
                (D, "import \"@local/main\"\n"),
                ("plugins/@local/main/x.afk", "\n"),
            ],
        )
        .installed(&[("@local/main", ConfPack)]),
        main_case(
            "package/plugin_not_installed_near",
            "is not installed",
            "import \"@test/kanbn\"\n",
        )
        .installed(&[("@test/kanban", Provider)]),
        main_case(
            "package/plugin_not_installed",
            "is not installed",
            "import \"@test/kanban\"\n",
        ),
        case(
            "package/companion_import",
            "cannot be imported",
            &[
                (D, "import \"@examples/web_ui\"\n"),
                ("plugins/@examples/web_ui.afk", "token \"t\"\n"),
            ],
        )
        .installed(&[("@examples/web_ui", Companion)]),
        case(
            "package/self_import",
            "import cycle: apps -> apps",
            &[
                (D, "import \"apps\"\n"),
                ("apps/x.afk", "import \"apps\"\n"),
            ],
        ),
        case(
            "package/import_cycle",
            "import cycle: apps -> shared -> apps",
            &[
                (D, "import \"apps\"\n"),
                ("apps/x.afk", "import \"shared\"\n"),
                ("shared/x.afk", "import \"apps\"\n"),
            ],
        ),
        case(
            "package/daemon_outside_main",
            "belongs in package main",
            &[(D, "import \"apps\"\n"), ("apps/x.afk", "daemon {\n}\n")],
        ),
        main_case(
            "package/two_daemon_blocks",
            "only one `daemon` block",
            "daemon {\n}\ndaemon {\n}\n",
        ),
        case(
            "package/test_file_declares_other_than_tests_procs_and_constants",
            "a test file declares only tests, procs and constants",
            &[
                (D, "\n"),
                (
                    "daemon_test.afk",
                    "Row :: struct { name: str }\n\nmain :: proc() {\n}\n",
                ),
            ],
        )
        .tests(),
        case(
            "package/a_script_imports_no_local_package",
            "a script is a single file: it cannot import the package \"shared\"",
            &[
                (D, "import \"shared\"\n\nmain :: proc(args: list[str]) {\n  _ = args\n}\n"),
                ("shared/x.afk", "\n"),
            ],
        ),
        case(
            "package/a_script_imports_no_conf_pack",
            "a script is a single file: it cannot import the conf pack \"@local/tools\"",
            &[
                (D, "import \"@local/tools\"\n\nmain :: proc(args: list[str]) {\n  _ = args\n}\n"),
                ("plugins/@local/tools/x.afk", "\n"),
            ],
        )
        .installed(&[("@local/tools", ConfPack)]),
        case(
            "package/ignored_plugin_config",
            "is a conf pack",
            &[(D, "\n"), ("plugins/@test/notes.afk", "board \"b\"\n")],
        )
        .installed(&[("@test/notes", ConfPack)]),
        main_case(
            "package/path_goes_up",
            "cannot go up",
            "import \"../shared\"\n",
        ),
        main_case(
            "package/absolute_path",
            "relative to the config root",
            "import \"/srv/shared\"\n",
        ),
        main_case(
            "package/trailing_slash",
            "no trailing",
            "import \"shared/\"\n",
        ),
        main_case(
            "package/dot_segment",
            "no empty or \".\" segments",
            "import \"./shared\"\n",
        ),
        main_case(
            "package/empty_segment",
            "no empty or \".\" segments",
            "import \"a//shared\"\n",
        ),
        main_case(
            "package/into_plugins",
            "plugins/ holds installed plugins",
            "import \"plugins/@test/kanban\"\n",
        ),
        main_case(
            "package/import_main",
            "`main` cannot be imported",
            "import \"main\"\n",
        ),
        case(
            "package/directory_not_lower_snake",
            "cannot be a package",
            &[(D, "import \"My-Tools\"\n"), ("My-Tools/x.afk", "\n")],
        ),
        case(
            "package/directory_reserved",
            "cannot be a package",
            &[(D, "import \"queue\"\n"), ("queue/x.afk", "\n")],
        ),
        // --- Resolver -------------------------------------------------------------------
        main_case(
            "resolve/reserved_name",
            "is a reserved word and cannot be a name",
            "go :: proc() {\n  service := 1\n}\n",
        ),
        main_case(
            "resolve/a_global_type_declared",
            "is a global type",
            "result :: struct { passed: bool, note: str }\n",
        ),
        main_case(
            "resolve/field_name_not_declared",
            "\"name\" is not declared",
            "Check :: struct { name: str, ok: bool }\n\nrun_check :: proc() -> Check {\n  Check{ name, ok: true }\n}\n",
        ),
        main_case(
            "resolve/discard_declared",
            "declares nothing",
            "_ :: 1\n",
        ),
        main_case(
            "resolve/discard_read",
            "cannot be read",
            "go :: proc() {\n  for _ in [1] {\n    $ echo #{_}\n  }\n}\n",
        ),
        case(
            "resolve/package_imported_twice",
            "is imported twice",
            &[
                (D, "import \"shared\"\nimport \"shared\"\n"),
                ("shared/q.afk", "\n"),
            ],
        ),
        main_case(
            "resolve/plugin_imported_twice",
            "is imported twice",
            "import \"@test/kanban\"\nimport \"@test/kanban\"\n",
        )
        .installed(&[("@test/kanban", Provider)]),
        case(
            "resolve/two_packages_bound_alike",
            "are both named",
            &[
                (D, "import \"shared\" as util\nimport \"tools\" as util\n"),
                ("shared/q.afk", "\n"),
                ("tools/t.afk", "\n"),
            ],
        ),
        main_case(
            "resolve/std_named_like_a_plugin",
            "is also a plugin imported",
            "import \"@test/git\"\nimport \"std:git\"\n",
        )
        .installed(&[("@test/git", Provider)]),
        main_case(
            "resolve/std_imported_twice",
            "is imported twice",
            "import \"std:fs\"\nimport \"std:fs\"\n",
        ),
        main_case(
            "resolve/std_schedule_import",
            "unknown collection \"core\"",
            "import \"afkd\"\nimport \"core:schedule\"\n\nnightly :: service(daily) {\n  at \"02:00\"\n  on_run proc(run: afkd.Run) {\n    $ echo 夜\n    _ = run\n  }\n}\n\nsite :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    $ make\n    _ = run\n  }\n}\n",
        ),
        main_case(
            "resolve/std_strconv_is_an_unknown_package",
            "unknown std package \"std:strconv\"",
            "import \"std:strconv\"\n\nlimit :: proc(text: str) -> int {\n  return len(text) // 日本\n}\n",
        ),
        main_case(
            "resolve/std_strconv_call",
            "unknown name \"strconv\"",
            "import \"std:int\"; go :: proc(text: str) {\n  n := strconv.parse_int(text) ?? 0\n  $ echo \"件数 — #{int.to_str(n)}\"\n}\n",
        ),
        main_case(
            "resolve/std_not_imported",
            "is not imported in this file",
            "go :: proc() {\n  _ = fs.exists(\"/srv/日本\")\n}\n",
        ),
        main_case(
            "resolve/std_type_written_with_core",
            "unknown type \"core.Run\"",
            "go :: proc(run: core.Run) { _ = run }\n",
        ),
        main_case(
            "resolve/agent_kind_not_imported",
            "agent kind claude is not imported",
            "reviewer :: claude.agent(\n  model=\"opus\",\n)\n",
        ),
        main_case(
            "resolve/agent_kind_imported_as",
            "unknown agent kind \"claude.agent\"",
            "import \"ai:claude\" as claude_agent\n\nreviewer :: claude.agent()\n",
        ),
        main_case(
            "resolve/kind_neutral_agent_type",
            "unknown type \"afkd.Agent\"",
            "import \"afkd\"\n\nconsult :: proc(a: afkd.Agent) { _ = a }\n",
        ),
        case(
            "resolve/plugin_named_like_a_package",
            "is also a package imported",
            &[
                (D, "import \"tools\"\nimport \"@test/tools\"\n"),
                ("tools/x.afk", "\n"),
            ],
        )
        .installed(&[("@test/tools", Provider)]),
        main_case(
            "resolve/two_plugins_one_name",
            "are both named",
            "import \"@test/kanban\"\nimport \"@acme/kanban\"\n",
        )
        .installed(&[("@test/kanban", Provider), ("@acme/kanban", Provider)]),
        case(
            "resolve/top_level_named_like_a_package",
            "is already the package shared",
            &[
                (D, "import \"shared\"\n\nshared :: queue\n"),
                ("shared/q.afk", "\n"),
            ],
        ),
        case(
            "resolve/an_import_takes_a_top_level_name_of_another_file",
            "is already a top-level name of package apps",
            &[
                (D, "import \"apps\"\n"),
                ("apps/a.afk", "shared :: proc() {\n}\n"),
                ("apps/b.afk", "import \"shared\"\n"),
                ("shared/q.afk", "\n"),
            ],
        ),
        main_case(
            "resolve/top_level_named_like_a_plugin",
            "is already the plugin @test/kanban",
            "import \"@test/kanban\" as board\nimport \"@acme/kanban\"\n\nboard :: queue\n",
        )
        .installed(&[("@test/kanban", Provider), ("@acme/kanban", Provider)]),
        main_case(
            "resolve/enum_member_twice",
            "member \"Staging\" is declared twice",
            "Target :: enum {\n  Staging,\n  Production,\n  Staging,\n}\n",
        ),
        case(
            "resolve/declared_twice",
            "is declared twice in package",
            &[
                (D, "import \"apps\"\n"),
                ("apps/a.afk", "REPO :: \"/srv/a\"\n"),
                ("apps/b.afk", "\nREPO :: \"/srv/b\"\n"),
            ],
        ),
        main_case(
            "resolve/two_tests_of_one_name",
            "two tests of package main are named",
            "test \"same\" {\n}\n\ntest \"same\" {\n}\n",
        )
        .tests(),
        case(
            "resolve/main_of_another_file",
            "cannot name \"main\"",
            &[
                (D, "go :: proc() {\n  main([\"再実行\"])\n}\n"),
                (
                    "a.afk",
                    "main :: proc(args: list[str]) {\n  $ echo \"起動\"\n  _ = args\n}\n",
                ),
            ],
        ),
        main_case(
            "resolve/unknown_name_near",
            "unknown name \"BUILDR\"",
            "BUILDER :: 1\nX :: BUILDR\n",
        ),
        main_case(
            "resolve/unknown_name",
            "unknown name \"nope\"",
            "X :: nope\n",
        )
        .bare("nothing visible is near it, and a guess would mislead"),
        main_case(
            "resolve/an_unimported_namespace_read_bare_names_its_package",
            "unknown name \"map\"",
            "import \"std:list\"\n\ngo :: proc(xs: list[str], keep: proc(x: str) -> bool) -> list[str] {\n  return map(xs, keep)\n}\n",
        ),
        main_case(
            "resolve/null_word",
            "unknown name \"null\"",
            "X :: null\n",
        ),
        main_case(
            "resolve/boolean_word",
            "unknown name \"True\"",
            "X :: True\n",
        ),
        main_case(
            "resolve/assign_undeclared",
            "\"label\" is not declared",
            "go :: proc() {\n  label = \"日本\"\n  $ echo #{label}\n}\n",
        ),
        main_case(
            "resolve/unknown_name_near_an_unimported_plugin",
            "unknown name \"kanbn\"",
            "go :: proc() {\n  kanbn.comment(\"媒体\")\n}\n",
        )
        .installed(&[("@test/kanban", Provider)]),
        main_case(
            "resolve/unknown_name_of_an_unimported_plugin",
            "unknown name \"kanban\"",
            "go :: proc() {\n  kanban.comment(\"媒体\")\n}\n",
        )
        .installed(&[("@test/kanban", Provider)]),
        case(
            "resolve/unknown_name_of_an_unimported_package",
            "unknown name \"shared\"",
            &[
                (D, "import \"apps\"\n\nX :: shared.Y\n"),
                ("apps/a.afk", "import \"shared\"\n"),
                ("shared/q.afk", "Y :: 1\n"),
            ],
        ),
        case(
            "resolve/own_package_qualified",
            "unknown name \"apps\"",
            &[
                (D, "import \"apps\"\n"),
                ("apps/a.afk", "Y :: 1\nX :: apps.Y\n"),
            ],
        ),
        main_case(
            "resolve/unknown_name_of_a_std_function",
            "unknown name \"svc\"",
            "go :: proc() {\n  svc.stop()\n}\n",
        ),
        main_case(
            "resolve/bare_sleep",
            "unknown name \"sleep\"",
            "go :: proc() {\n  sleep(30s)\n}\n",
        ),
        case(
            "resolve/unknown_package_member",
            "has no name",
            &[
                (D, "import \"shared\"\n\nX :: shared.REPOO\n"),
                ("shared/q.afk", "REPO :: 1\n"),
            ],
        ),
        case(
            "resolve/package_as_a_value",
            "is not a value",
            &[
                (D, "import \"shared\"\n\nX :: shared\n"),
                ("shared/q.afk", "\n"),
            ],
        ),
        main_case(
            "resolve/field_declared_twice",
            "field \"url\" is declared twice",
            "Repo :: struct { url: str, url: str }\n",
        ),
        main_case(
            "resolve/instance_of_a_struct",
            "struct \"Repo\" takes type parameters, which a settings body cannot give",
            "Repo[T] :: struct { url: T }\nMAIN_REPO :: Repo {\n  url \"/srv/リポ\"\n}\n",
        ),
        main_case(
            "resolve/primitive_literal",
            "int is not a struct",
            "X :: int{ a: 1 }\n",
        ),
        main_case(
            "resolve/scope_type_as_a_parameter",
            "cannot be a parameter or return type",
            "import \"afkd\"\ngo :: proc(s: afkd.Scope) {\n  _ = s\n}\n",
        ),
        main_case(
            "resolve/unknown_type",
            "unknown type \"Rpo\"",
            "go :: proc(r: Rpo) {\n  _ = r\n}\nRepo :: struct { url: str }\n",
        ),
        main_case(
            "resolve/scratch_dir_listed",
            "scratch dir is bound automatically",
            "work_jail :: jail {\n  read_write \"/srv/リポ\", run.scratch_dir\n}\n",
        ),
        main_case(
            "resolve/assign_to_a_constant",
            "cannot assign to constant",
            "X :: 1\ngo :: proc() {\n  X = 2\n}\n",
        ),
        main_case(
            "resolve/assign_to_a_std_namespace",
            "cannot assign to a name of std namespace",
            "go :: proc() {\n  fs = 2\n}\n",
        ),
        main_case(
            "resolve/parameter_declared_twice",
            "parameter \"path\" is declared twice",
            "go :: proc(path: str, path: str) {\n  _ = path\n}\n",
        ),
        main_case(
            "resolve/local_declared_twice",
            "is already declared in this block",
            "go :: proc() {\n  a := 1\n  a := 2\n  _ = a\n}\n",
        ),
        main_case(
            "resolve/loop_variable_twice",
            "\"key\" is already declared",
            "go :: proc() {\n  for key, key in {a: 1} {\n    _ = key\n  }\n}\n",
        ),
        main_case(
            "resolve/a_pattern_binds_a_name_twice",
            "\"why\" is already declared",
            "import \"std:int\"; Build :: enum { Queued, Running(int), Failed(str, int) }\n\ngo :: proc(b: Build) {\n  match b {\n    Failed(why, why) => $ echo 失敗 #{int.to_str(why)}\n    _ => $ echo other\n  }\n}\n",
        ),
        main_case(
            "resolve/shadowing",
            "`path` is already a parameter",
            "go :: proc(path: str) {\n  if true {\n    path := \"x\"\n    _ = path\n  }\n  _ = path\n}\n",
        ),
        main_case(
            "resolve/local_not_mut",
            "`tries` is not mut",
            "import \"std:int\"; go :: proc() {\n  tries := 0\n  tries = tries + 1\n  $ echo #{int.to_str(tries)}\n}\n",
        ),
        main_case(
            "resolve/parameter_not_mut",
            "`tries` is not mut",
            "import \"std:int\"; go :: proc(~tries: int = 3) {\n  tries = tries - 1\n  $ echo #{int.to_str(tries)}\n}\n",
        ),
        main_case(
            "resolve/unused_mut",
            "`tries` is mut but never changed",
            "import \"std:int\"; go :: proc() {\n  mut tries := 0\n  $ echo #{int.to_str(tries)}\n}\n",
        ),
        main_case(
            "resolve/a_mut_argument_is_no_variable",
            "`len([ 1 ])` is not mut",
            "bump :: proc(mut n: int) {\n  n = n + 1\n}\n\ngo :: proc() {\n  bump(mut len([ 1 ]))\n}\n",
        ),
        main_case(
            "resolve/unknown_kind",
            "unknown service kind",
            "site :: service(manul) {\n}\n",
        ),
        main_case(
            "resolve/struct_as_a_value",
            "is a type, not a value",
            "Repo :: struct { url: str }\nX :: Repo\n",
        ),
        main_case(
            "resolve/run_in_code",
            "unknown name \"run\"",
            "go :: proc() {\n  $ echo #{run.id}\n}\n",
        ),
        main_case(
            "resolve/run_at_load",
            "unknown name \"run\"",
            "X :: run.id\n",
        ),
        main_case(
            "resolve/self_outside_a_slot",
            "self is valid only",
            "X :: self\n",
        ),
        main_case(
            "resolve/local_service",
            "a service is declared at the top level",
            "import \"svc:interval\"\n\ngo :: proc() {\n  nightly :: service(interval) {\n    every 1h\n  }\n}\n",
        ),
        main_case(
            "resolve/local_queue",
            "a queue is declared at the top level",
            "go :: proc() {\n  lane :: queue\n}\n",
        ),
        main_case(
            "resolve/local_declared_twice_in_a_block",
            "is declared twice in this block",
            "go :: proc() {\n  TRIES :: 3\n  TRIES :: 4\n}\n",
        ),
        main_case(
            "resolve/local_definition_shadows",
            "`path` is already a parameter",
            "go :: proc(path: str) {\n  path :: proc() {\n  }\n  _ = path\n}\n",
        ),
        main_case(
            "resolve/a_local_takes_a_prelude_function",
            "`len` is already the prelude function len",
            "go :: proc() {\n  len := 3\n  _ = len\n}\n",
        ),
        main_case(
            "resolve/a_local_definition_takes_a_type_parameter",
            "`T` is already a type parameter of first",
            "first[T] :: proc(x: T) -> T {\n  T :: struct { n: int }\n  return x\n}\n",
        ),
        main_case(
            "resolve/local_definition_reads_a_local",
            "cannot be read in a local definition",
            "go :: proc(name: str) {\n  GREETING :: \"hello, #{name}\"\n  _ = name\n}\n",
        ),
        main_case(
            "resolve/local_proc_reads_a_local",
            "is bound at load with ::, so it cannot read",
            "go :: proc(diff: str) {\n  helper :: proc() {\n    $ echo #{diff}\n  }\n  helper()\n  _ = diff\n}\n",
        ),
        main_case(
            "resolve/inline_proc_copy_assigned",
            "prefix is a copy the proc took when it was made, and cannot be assigned",
            "go :: proc(prefix: str) {\n  f := proc(n: str) -> str {\n    prefix = n\n    prefix\n  }\n  _ = f(\"リポ\")\n}\n",
        ),
        main_case(
            "resolve/jailed_copy_assigned",
            "dir is a copy the jail took when the block started, and cannot be assigned",
            "box :: jail { network [] }\n\ngo :: proc(dir: str) {\n  jailed box {\n    dir = \"/srv/repo\"\n    $ echo #{dir}\n  }\n}\n",
        ),
        main_case(
            "resolve/jailed_unknown_jail",
            "unknown name \"nojail\"",
            "go :: proc() {\n  jailed nojail {\n    $ make\n  }\n}\n",
        ),
        main_case(
            "resolve/inline_proc_default",
            "a proc written inline takes no default",
            "go :: proc() {\n  f := proc(n: int = 1) -> int { n }\n  _ = f(2)\n}\n",
        ),
        main_case(
            "resolve/proc_reads_no_locals",
            "double reads nothing of the code around it, so name it with ::",
            "go :: proc() {\n  double := proc(x: int) -> int { x * 2 }\n  _ = double(21)\n}\n",
        ),
        main_case(
            "resolve/case_only_top_level",
            "differ only in case",
            "REPO :: 1\nRepo :: struct { url: str }\n",
        ),
        main_case(
            "resolve/alias_cycle",
            "alias cycle",
            "Steps :: list[Each]\nEach :: map[str, Steps]\n",
        ),
        main_case(
            "resolve/type_param_twice",
            "type parameter \"T\" of pair is declared twice",
            "pair[T, T] :: proc(a: T) -> list[T] {\n  [ a ]\n}\n",
        ),
        main_case(
            "resolve/type_param_in_a_local_definition",
            "type parameter \"T\" of keep cannot be read in a local definition",
            "keep[T] :: proc(x: T) -> list[T] {\n  same :: proc(y: T) -> int {\n    _ = y\n    1\n  }\n  [ x ]\n}\n",
        ),
        main_case(
            "resolve/type_param_is_no_struct",
            "T is a type parameter, not a struct",
            "make[T] :: proc() -> T {\n  T{ name: \"日本\" }\n}\n",
        ),
        main_case(
            "resolve/generic_brackets_not_a_type",
            "the brackets after first hold its types",
            "first[T] :: proc(xs: list[T]) -> T? {\n  for x in xs {\n    return x\n  }\n  return nil\n}\n\ngo :: proc() -> int {\n  first[1]([ 2 ]) ?? 0\n}\n",
        ),
        // --- Naming ---------------------------------------------------------------------
        main_case(
            "naming/constant",
            "is not UPPER_SNAKE",
            "repo_path :: \"/srv\"\n",
        ),
        main_case(
            "naming/ada_case_constant",
            "is not UPPER_SNAKE",
            "Repo_Path :: \"/srv\"\n",
        ),
        main_case(
            "naming/blockless_proc",
            "has no block",
            "step :: proc(cmd: str) -> bool\n",
        ),
        main_case(
            "naming/type",
            "is not cased as a type",
            "repo :: struct { url: str }\n",
        ),
        main_case(
            "naming/all_caps_type",
            "is not cased as a type",
            "HTTP_REQUEST :: struct { url: str }\n",
        ),
        main_case(
            "naming/lower_snake",
            "is not lower_snake",
            "Go :: proc() {\n}\n",
        ),
        main_case(
            "naming/type_param",
            "type parameter \"item\" is not cased as a type",
            "same[item] :: proc(x: item) -> item {\n  x\n}\n",
        ),
        main_case(
            "naming/enum_member",
            "enum member \"on_fail\" is not cased as a type",
            "Step :: enum { Fetch, on_fail }\n",
        ),
        // --- Constants ---------------------------------------------------------------
        main_case(
            "consts/cycle",
            "constant cycle",
            "ROOT :: \"#{HOME}/リポ\"\nHOME :: ROOT\n",
        ),
        main_case(
            "consts/not_known_at_load",
            "a constant must be known at load",
            "shout :: proc() -> str {\n  \"日本 ✓\"\n}\n\nLOUD :: shout\nSTAMP :: LOUD()\n",
        ),
        main_case(
            "consts/fail_outside_a_fallback",
            "a constant must be known at load",
            "STAMP :: fail(\"no stamp — 日本\")\n",
        ),
        main_case(
            "consts/fallback_fails_at_load",
            "failed at load",
            "import \"std:env\"\n\nTOKEN :: env.get(\"AFKD_UNSET_TOKEN\") ?? fail(\"AFKD_UNSET_TOKEN is unset — 日本 ✓\")\n",
        ),
        main_case(
            "consts/std_not_at_load",
            "cannot run at load",
            "import \"std:time\"\n\nT :: time.now()\n",
        ),
        main_case(
            "consts/random_not_at_load",
            "only known at run time",
            "import \"std:rnd\"\n\nN :: rnd.int(0, 10)\n",
        ),
        main_case(
            "consts/local_not_known_at_load",
            "a constant must be known at load",
            "go :: proc() {\n  cols :: proc() -> int {\n    len(\"日本 ✓\")\n  }\n  WIDTH :: cols()\n  $ echo #{WIDTH}\n}\n",
        ),
        main_case(
            "consts/index_out_of_range",
            "out of range",
            "PORTS :: [ 8787, 8788, 8789 ]\nAT :: PORTS[5]\n",
        ),
        main_case(
            "consts/map_has_no_key",
            "has no key",
            "ROOTS :: { blog: \"/srv/ブログ\" }\nAPI :: ROOTS[\"blgo\"]\n",
        ),
        main_case(
            "consts/integer_overflow",
            "integer overflow",
            "BIG :: 9223372036854775807 + 1\n",
        )
        .bare("the message names the fault; the fix is a smaller value"),
        main_case(
            "consts/duration_overflow",
            "duration overflow",
            "LONG :: 2562047788015h + 2562047788015h\n",
        )
        .bare("the message names the fault; the fix is a shorter duration"),
        main_case(
            "consts/float_overflow",
            "float overflow",
            "E50 :: 100_000_000_000_000_000_000_000_000_000_000_000_000_000_000_000_000.0\nHUGE :: E50 * E50 * E50 * E50 * E50 * E50 * E50\n",
        )
        .bare("the message names the fault; the fix is a smaller value"),
        main_case(
            "consts/division_by_zero",
            "division by zero",
            "SHARE :: 100 / 0\n",
        )
        .bare("the message names the fault"),
        main_case("consts/value_nesting_too_deep", "nesting deeper than", &deep_value),
        main_case(
            "consts/value_too_large",
            "value larger than 100000 values",
            &large_value,
        ),
        main_case(
            "consts/value_text_too_large",
            "value larger than 4 MiB of text",
            &large_text,
        ),
        main_case(
            "consts/reads_too_large",
            "constants read more than 400000 values in all",
            &large_reads,
        ),
        main_case(
            "consts/reads_text_too_large",
            "constants read more than 16 MiB of text in all",
            &large_text_reads,
        ),
        main_case(
            "consts/proc_reaches_at_load",
            "cannot run at load",
            "probe :: proc() -> str {\n  r := ok(sh(\"uname -n\")) ?? fail(\"no host\")\n  r.stdout\n}\n\nHOST :: probe()\n",
        ),
        main_case(
            "consts/proc_fails_at_load",
            "failed at load",
            "import \"std:env\"\n\nrepo_dir :: proc() -> str {\n  env.get(\"REPO_DIR\") ?? fail(\"REPO_DIR is unset: 日本 ✓\")\n}\n\nDIR :: repo_dir()\n",
        ),
        main_case(
            "consts/empty_sum_item_type_at_load",
            "cannot run at load: math.sum of an empty list",
            "import \"std:math\"\n\nopening :: proc(groups: list[list[int]]) -> int {\n  for g in groups {\n    return math.sum(g)\n  }\n  0\n}\n\nN :: opening([ [ ] ])\n",
        ),
        main_case(
            "consts/decode_type_parameter_at_load",
            "cannot run at load: json.decode in rows_of reads its type parameter T",
            "import \"std:json\"\n\nRow :: struct { name: str }\n\nrows_of[T] :: proc(text: str) -> list[T] {\n  ok(json.decode[list[T]](text)) ?? [ ]\n}\n\nROWS :: rows_of[Row](\"[ ]\")\n",
        ),
        main_case(
            "consts/load_steps",
            "ran past the load's 1000000 steps",
            "spin :: proc() -> int {\n  mut n := 0\n  for _ in 0..<2000000 {\n    n = n + 1\n  }\n  n\n}\n\nN :: spin()\n",
        ),
        main_case("consts/load_nesting", "nests deeper than 256 at load", &proc_chain),
        main_case(
            "consts/definition_cycle",
            "jail cycle",
            "repo_dirs :: proc() -> list[str] {\n  work_jail := repo_jail; _ = work_jail\n  [ \"/srv/リポ\" ]\n}\n\nrepo_jail :: jail {\n  read_write repo_dirs()\n}\n",
        ),
        main_case(
            "consts/default_calls_a_local_proc",
            "a proc called at load is a top-level one",
            "go :: proc() {\n  near :: proc() -> str {\n    \"/srv/日本 ✓\"\n  }\n  tag :: proc(t := near()) -> str {\n    t\n  }\n  $ echo #{tag()}\n}\n",
        ),
        main_case(
            "consts/setting_calls_a_local_proc",
            "a proc called at load is a top-level one",
            "go :: proc() {\n  near :: proc() -> str {\n    \"/srv/日本 ✓\"\n  }\n  box :: jail {\n    read_write near()\n  }\n  jailed box {\n    $ make\n  }\n}\n",
        ),
        main_case(
            "consts/jailed_is_not_known_at_load",
            "a constant must be known at load: a jailed block is not",
            "box :: jail { network [] }\n\nSEALED :: jailed box { 1 }\n",
        ),
        // --- Types --------------------------------------------------------------------
        main_case(
            "check/mismatch_interpolate",
            "expected str, found int",
            "greet :: proc(name: str) {\n  $ echo #{name}\n}\n\ncount :: proc(n: int) {\n  greet(n)\n}\n",
        ),
        main_case(
            "check/an_empty_literal_where_a_struct_goes",
            "expected Repo, found map",
            "Repo :: struct { path: str }\n\nbuild :: proc(repo: Repo) { _ = repo\n}\n\ngo :: proc() {\n  build({ })\n}\n",
        ),
        main_case(
            "check/mismatch_quoted_literal",
            "expected int, found str",
            "go :: proc() {\n  mut tries := 1\n  tries = \"3\"\n  _ = tries\n}\n",
        ),
        main_case(
            "check/mismatch_int_for_float",
            "expected float, found int",
            "scale :: proc(f: float) { _ = f\n}\n\ngo :: proc() {\n  scale(2)\n}\n",
        ),
        main_case(
            "check/mismatch_float_for_int",
            "expected int, found float",
            "pick :: proc(n: int) { _ = n\n}\n\ngo :: proc() {\n  pick(1.5)\n}\n",
        ),
        main_case(
            "check/mismatch_duration_unit",
            "expected duration, found int",
            "import \"std:time\"\n\ngo :: proc() {\n  time.sleep(30)\n}\n",
        ),
        main_case(
            "check/mismatch_one_item_list",
            "expected list[str], found str",
            "run_all :: proc(cmds: list[str]) { _ = cmds\n}\n\ngo :: proc() {\n  run_all(\"cargo test — 日本\")\n}\n",
        ),
        main_case(
            "check/mismatch_enum",
            "expected Target, found str",
            "Target :: enum { Staging, Production }\n\nship :: proc(target: Target) { _ = target\n}\n\ngo :: proc() {\n  ship(\"Staging\")\n}\n",
        ),
        main_case(
            "check/mismatch_struct_from_map",
            "expected Repo, found map[str, str]",
            "Repo :: struct { url: str, branch: str }\n\nbuild :: proc(r: Repo) { _ = r\n}\n\ngo :: proc() {\n  build({ url: \"/srv/リポ\", branch: \"main\" })\n}\n",
        ),
        main_case(
            "check/mismatch_return",
            "expected bool, found result[nil, fs.Error]",
            "import \"std:fs\"\nmade :: proc() -> bool {\n  return fs.make_dir(\"/srv/キャッシュ\")\n}\n",
        )
        .bare("the message names both types; no one change turns one into the other"),
        main_case(
            "check/error_has_no_ok",
            "fs.Error? has no field \"ok\"",
            "import \"std:fs\"\ngo :: proc(made: fs.Error?) {\n  if made.ok {\n    $ echo \"made /srv/キャッシュ ✓\"\n  }\n}\n",
        ),
        main_case(
            "check/ok_on_a_result",
            "afkd.Process_Result has no field \"ok\"",
            "import \"afkd\"\ngo :: proc() -> bool {\n  built := ok(sh(\"cargo build — 日本\")) ?? fail(\"no build\")\n  return built.ok\n}\n",
        ),
        main_case(
            "check/default_not_known_at_load",
            "a default is a load-time value",
            "stamp :: proc(~at := fail(\"no stamp — 日本\")) {\n}\n",
        ),
        main_case(
            "check/default_names_a_definition",
            "a default is a load-time value",
            "import \"ai:claude\"\nbuilder :: agent(claude) { model \"opus\" }\n\nconsult :: proc(a: claude.Agent = builder) {\n  _ = ask a(\"日本 — レビュー\")\n}\n",
        ),
        main_case(
            "check/inline_proc_param_untyped",
            "cannot tell the type of n",
            "go :: proc() {\n  keep := proc(n) -> bool { len(n) > 3 }\n  _ = keep\n}\n",
        ),
        main_case(
            "check/inline_proc_return_untyped",
            "cannot tell the type this proc returns",
            "import \"std:list\"\n\ngo :: proc(names: list[str]) -> list[int] {\n  list.map(names, proc(n) {\n    return len(n)\n  })\n}\n",
        ),
        main_case(
            "check/inline_proc_in_a_setting",
            "a proc written inline is made when code runs, so a setting or a default cannot hold one",
            "work_jail :: jail {\n  read_only [ proc(n: str) -> str { n } ]\n}\n",
        ),
        main_case(
            "check/every_slot_in_one_scope",
            "runs inside the same",
            "import \"afkd\"; import \"svc:manual\"\nwork_jail :: jail { network [] }\n\nsite :: service(manual) {\n  on_run proc(_run: afkd.Run) {\n    jailed work_jail {\n      $ make\n    }\n  }\n}\n",
        ),
        main_case(
            "check/whole_run_in_one_queue",
            "every run of service \"nightly\" runs inside queue(heavy)",
            "import \"afkd\"; import \"svc:daily\"\nheavy :: queue { capacity 2 }\n\nnightly :: service(daily) {\n  at \"03:00\"\n  on_run proc(_run: afkd.Run) {\n    with queue(heavy) {\n      $ ./build.sh --tag \"重い ✓\"\n    }\n  }\n}\n",
        ),
        main_case(
            "check/scope_proc_as_a_value",
            "an afkd.Scope is valid only directly after with",
            "import \"afkd\"\n\nmongo :: proc(port: int) -> afkd.Scope {\n  _ = port\n  afkd.Scope {\n    cleanup: proc() {\n      $ docker stop mongo-東京\n    },\n  }\n}\n\ngo :: proc() {\n  _f := mongo\n}\n",
        ),
        main_case(
            "check/scope_literal_outside_its_proc",
            "an afkd.Scope is valid only directly after with",
            "import \"afkd\"\n\ngo :: proc() {\n  _s := afkd.Scope {\n    cleanup: proc() {\n      $ docker stop mongo-東京\n    },\n  }\n}\n",
        ),
        main_case(
            "check/proc_without_a_default_its_type_marks",
            "found proc(cmd: str, tries: int) -> bool",
            "strict :: proc(cmd: str, tries: int) -> bool { _ = cmd; tries > 0 }\n\nonce :: proc(step: proc(cmd: str, tries: int = _) -> bool) -> bool {\n  step(\"cargo build — ビルド\")\n}\n\ngo :: proc() {\n  _ = once(strict)\n}\n",
        ),
        main_case(
            "check/optional_proc_called",
            "which may be nil",
            "run_all :: proc(on_fail: proc(name: str)? = nil) {\n  on_fail(\"lint\")\n}\n",
        ),
        main_case(
            "check/prelude_not_a_value",
            "prelude function \"sh\" is not a value",
            "go :: proc() {\n  run_it := sh\n  _ = run_it\n}\n",
        ),
        main_case(
            "check/prelude_read_as_a_namespace",
            "prelude function \"queue\" is not a value",
            "import \"afkd\"\nheavy :: queue\n\ngo :: proc() {\n  queue.set_capacity(heavy, 2)\n}\n",
        ),
        main_case(
            "check/range_binds_one_name",
            "a range binds one name",
            "import \"std:int\"; go :: proc() {\n  for i, j in 0..<3 {\n    $ echo #{int.to_str(i)} #{j}\n  }\n}\n",
        ),
        main_case(
            "check/cannot_iterate",
            "cannot iterate an int",
            "go :: proc(n: int) {\n  for x in n {\n    $ echo #{x}\n  }\n}\n",
        ),
        main_case(
            "check/positional_after_named_only",
            "follows a named-only one",
            "ship :: proc(~dry: bool = false, target: str) {\n  _ = target\n}\n",
        ),
        main_case(
            "check/required_after_defaulted",
            "follows a defaulted one",
            "poll :: proc(tries := 3, cmd: str) {\n  _ = tries\n  _ = cmd\n}\n",
        ),
        main_case(
            "check/proc_can_reach_its_end",
            "can reach its end without returning str",
            "label :: proc(flag: bool) -> str {\n  if flag {\n    return \"✓ 完了\"\n  }\n}\n",
        ),
        main_case(
            "check/bang_proc_can_reach_its_end",
            "proc \"die\" returns !, but can reach its end",
            "die :: proc(flag: bool) -> ! {\n  if flag {\n    fail(\"✓ 完了\")\n  }\n}\n",
        ),
        main_case(
            "check/bang_proc_returns",
            "proc \"die\" returns !, so it never returns",
            "die :: proc(flag: bool) -> ! {\n  if flag {\n    return\n  }\n  fail(\"日本 ✓\")\n}\n",
        ),
        main_case(
            "check/proc_last_line_gives_nothing",
            "proc \"report\" returns int, but its last line gives nothing",
            "import \"std:int\"; import \"std:io\"\n\nreport :: proc(n: int) -> int {\n  io.println(\"✓ 完了 #{int.to_str(n)}\")\n}\n",
        ),
        main_case(
            "check/a_proc_field_can_reach_its_end",
            "slot \"pick\" of \"STAGING\" can reach its end without returning str",
            "Target :: struct { pick: proc(xs: list[str]) -> str }\n\nSTAGING :: Target {\n  pick proc(xs: list[str]) {\n    if len(xs) > 0 {\n      return xs[0] ?? \"\"\n    }\n  }\n}\n",
        ),
        main_case(
            "check/with_takes_a_scope",
            "with takes an afkd.Scope",
            "go :: proc() {\n  with sh(\"make\") {\n    $ make test\n  }\n}\n",
        ),
        main_case(
            "check/jailed_takes_a_declared_jail",
            "jailed takes a declared jail, not the parameter j",
            "import \"afkd\"\n\ngo :: proc(j: afkd.Jail) {\n  jailed j {\n    $ make\n  }\n}\n",
        ),
        main_case(
            "check/jailed_value_gives_nothing",
            "the jailed block is used as a value, but its last line gives nothing",
            "import \"std:io\"\n\nbox :: jail { network [] }\n\ngo :: proc() {\n  report := jailed box {\n    io.println(\"x\")\n  }\n  $ echo #{report}\n}\n",
        ),
        main_case(
            "check/return_leaves_a_jailed_block",
            "return cannot leave a jailed block",
            "box :: jail { network [] }\n\ngo :: proc() -> str {\n  jailed box {\n    return \"x\"\n  }\n}\n",
        ),
        main_case(
            "check/break_leaves_a_jailed_block",
            "break cannot leave a jailed block",
            "box :: jail { network [] }\n\ngo :: proc(xs: list[str]) {\n  for x in xs {\n    jailed box {\n      $ echo #{x}\n      break\n    }\n  }\n}\n",
        ),
        main_case(
            "check/break_leaves_a_branch",
            "break cannot leave a parallel branch",
            "go :: proc() {\n  for x in [ 1, 2 ] {\n    parallel {\n      break\n    }\n    _ = x\n  }\n}\n",
        ),
        main_case(
            "check/break_outside_a_for",
            "break outside a for",
            "go :: proc() {\n  break\n}\n",
        ),
        main_case(
            "check/continue_leaves_a_branch",
            "continue cannot leave a parallel branch",
            "go :: proc(xs: list[str]) {\n  parallel for _x in xs {\n    continue\n  }\n}\n",
        ),
        main_case(
            "check/continue_outside_a_for",
            "continue outside a for",
            "go :: proc() {\n  continue\n}\n",
        ),
        main_case(
            "check/expression_statement",
            "must be a call",
            "go :: proc(n: int) {\n  n + 1\n}\n",
        ),
        main_case(
            "check/if_value_needs_an_else",
            "an if used as a value needs an else",
            "go :: proc(urgent: bool) -> str {\n  tag := if urgent { \"至急\" }\n  return \"#{tag}\"\n}\n",
        ),
        main_case(
            "check/value_branch_of_another_type",
            "expected int, found str",
            "go :: proc(n: int) -> int {\n  x := if n > 0 {\n    n\n  } else {\n    if n < -5 { \"負\" } else { \"零\" }\n  }\n  return x\n}\n",
        ),
        main_case(
            "check/value_branch_gives_nothing",
            "but this branch's last line gives nothing",
            "import \"std:io\"\n\ngo :: proc(urgent: bool) -> str {\n  word := if urgent { io.println(\"日本\") } else { \"calm\" }\n  return word\n}\n",
        ),
        main_case(
            "check/parallel_branch_gives_nothing",
            "branch 2 of this parallel gives no value",
            "go :: proc() {\n  web, api := parallel {\n    \"日本\"\n    $ make\n  }\n  $ echo #{web} #{api}\n}\n",
        ),
        main_case(
            "check/parallel_for_body_gives_nothing",
            "the body of this parallel for gives no value",
            "go :: proc(sites: list[str]) {\n  _ = parallel for site in sites {\n    $ ping #{site}\n  }\n}\n",
        ),
        main_case(
            "check/parallel_values_and_names_differ",
            "parallel gives 3 values, where 2 names take them",
            "go :: proc() {\n  a, b := parallel {\n    \"日本\"\n    \"ü\"\n    \"x\"\n  }\n  $ echo #{a} #{b}\n}\n",
        ),
        main_case(
            "check/parallel_values_where_one_is_expected",
            "parallel gives 2 values, where one value is expected",
            "go :: proc() {\n  x := parallel {\n    \"日本\"\n    \"ü\"\n  }\n  $ echo #{x}\n}\n",
        ),
        main_case(
            "check/branch_assigns_outer",
            "a parallel branch cannot assign",
            "go :: proc() {\n  mut total := 0\n  parallel {\n    total = 1\n    $ make\n  }\n  _ = total\n}\n",
        ),
        main_case(
            "check/there_is_no_compound_assignment",
            "there is no +=",
            "import \"std:int\"; go :: proc() {\n  mut n := 0\n  n += 1\n  $ echo #{int.to_str(n)}\n}\n",
        ),
        main_case(
            "check/plus_takes_no_lists",
            "+ takes no lists",
            "import \"std:int\"; go :: proc() {\n  xs := [ \"日本\" ] + [ \"✓\" ]\n  $ echo #{int.to_str(len(xs))}\n}\n",
        ),
        main_case(
            "check/read_only_fields",
            "are read-only",
            "import \"afkd\"\ngo :: proc(mut r: afkd.Run) {\n  r.id = \"x\"\n}\n",
        ),
        main_case(
            "check/a_mut_parameter_takes_its_argument_with_mut",
            "xs of push is mut, so the call changes it",
            "push :: proc(mut xs: list[str], x: str) {\n  xs = [ x ]\n}\n\ngo :: proc() {\n  mut problems := [ \"日本\" ]\n  problems = [ \"y\" ]\n  push(problems, \"x\")\n}\n",
        ),
        main_case(
            "check/a_mut_argument_needs_a_mut_parameter",
            "xs of count is not mut",
            "count :: proc(xs: list[str]) -> int {\n  len(xs)\n}\n\ngo :: proc() {\n  mut problems := [ \"日本\" ]\n  _ = count(mut problems)\n}\n",
        ),
        main_case(
            "check/a_mut_argument_has_its_parameters_type",
            "mut s of clear is a str?, and name is a str",
            "clear :: proc(mut s: str?) {\n  s = nil\n}\n\ngo :: proc() {\n  mut name := \"日本\"\n  clear(mut name)\n}\n",
        ),
        main_case(
            "check/a_variable_is_passed_mut_once",
            "a is passed mut twice",
            "pair :: proc(mut x: list[str], mut y: list[str]) {\n  x = y\n  y = [ ]\n}\n\ngo :: proc() {\n  mut a := [ \"日本\" ]\n  pair(mut a, mut a)\n}\n",
        ),
        main_case(
            "check/mut_to_a_callee_with_no_mut_parameter",
            "`mut` passes a variable only to a mut parameter",
            "import \"std:fn\"\n\nshout :: proc(text: str) -> str { text }\n\ngo :: proc() {\n  mut word := \"日本\"\n  f := fn.partial(shout, text=mut word)\n  _ = f\n}\n",
        ),
        main_case(
            "check/fn_partial_cannot_set_a_mut_parameter",
            "fn.partial cannot set mut xs",
            "import \"std:fn\"\n\npush :: proc(mut xs: list[str], x: str) {\n  xs = [ x ]\n}\n\ngo :: proc() {\n  names := [ \"日本\" ]\n  f := fn.partial(push, xs=names)\n  _ = f\n}\n",
        ),
        main_case(
            "check/a_tool_takes_no_mut_parameter",
            "a tool's proc takes no mut parameter, and push has xs",
            "import \"ai:claude\"\n\n/// Adds a name.\n///\n/// Parameters:\n///   xs : The names — 名前.\n///   x  : The name.\npush :: proc(mut xs: list[str], x: str) {\n  xs = [ x ]\n}\n\nfixer :: agent(claude) { tools push }\n",
        ),
        main_case(
            "check/parallel_max",
            "max must be at least 1",
            "go :: proc() {\n  parallel(max=0) {\n    $ make a\n    $ make b\n  }\n}\n",
        ),
        main_case(
            "check/return_leaves_a_branch",
            "return cannot leave a parallel branch",
            "go :: proc() {\n  parallel {\n    return\n    $ make\n  }\n}\n",
        ),
        main_case(
            "check/return_needs_a_value",
            "return needs a value of type int",
            "count :: proc() -> int {\n  return\n}\n",
        ),
        main_case(
            "check/no_return_type",
            "declares no return type",
            "go :: proc() {\n  return 1\n}\n",
        ),
        main_case(
            "check/return_count",
            "return gives 1 value, but proc \"split\" returns 2",
            "split :: proc(_s: str) -> str, str {\n  return \"日本 x\"\n}\n",
        ),
        main_case(
            "check/destructure_count",
            "3 names, but split(\"a b\") gives 2 values",
            "split :: proc(s: str) -> str, str {\n  return s, \"日本\"\n}\n\ngo :: proc() {\n  a, b, c := split(\"a b\")\n  $ echo #{a} #{b} #{c}\n}\n",
        ),
        main_case(
            "check/multi_value_in_single_position",
            "split returns 2 values, where one value is expected",
            "split :: proc(s: str) -> str, str {\n  return s, \"日本\"\n}\n\ngo :: proc() {\n  $ echo #{split(\"a b\")}\n}\n",
        ),
        main_case(
            "check/a_result_as_a_condition",
            "a condition is a bool, found result[bool, git.Error]",
            "import \"std:git\"\ngo :: proc() {\n  if !git.is_merged(\"feat/ünï — 日本\", into=\"origin/master\") {\n    fail(\"not merged\")\n  }\n}\n",
        ),
        main_case(
            "check/slot_returns_no_value",
            "a slot returns no value",
            "import \"afkd\"; import \"svc:manual\"\nsite :: service(manual) {\n  on_run proc(_run: afkd.Run) {\n    return 1\n  }\n}\n",
        ),
        main_case(
            "check/test_returns_no_value",
            "a test returns no value",
            "test \"t\" {\n  return 1\n}\n",
        )
        .tests(),
        main_case(
            "check/inspect_outside_a_test",
            "inspect is only for tests",
            "go :: proc(names: list[str]) {\n  inspect(names)\n}\n",
        ),
        main_case(
            "check/test_call_outside_a_test",
            "test.fake_sh is only for tests",
            "import \"std:test\"\n\ngo :: proc() {\n  test.fake_sh(\"git *\", Ok(\"日本\"))\n}\n",
        ),
        main_case(
            "check/a_fakes_err_has_no_such_field",
            "afkd.Process_Error has no field \"cod\"",
            "import \"std:test\"\n\ntest \"t\" {\n  test.fake_sh(\"git *\", Err({ cod: 2 }))\n}\n",
        )
        .tests(),
        main_case(
            "check/a_fake_https_ok_misses_a_field",
            "net.Http_Response is missing field \"status\"",
            "import \"std:test\"\n\ntest \"t\" {\n  test.fake_http(\"https://api.example.com/*\", Ok({ body: \"v2\" }))\n}\n",
        )
        .tests(),
        main_case(
            "check/condition_not_a_bool",
            "a condition is a bool, found str",
            "go :: proc(name: str) {\n  if name {\n    $ echo #{name}\n  }\n}\n",
        ),
        main_case(
            "check/cannot_negate",
            "cannot apply - to str",
            "go :: proc(name: str) {\n  n := -name\n  _ = n\n}\n",
        ),
        main_case(
            "check/returns_nothing",
            "returns nothing",
            "notify :: proc(msg: str) {\n  $ echo #{msg}\n}\n\ngo :: proc() {\n  x := notify(\"日本 ✓\")\n  _ = x\n}\n",
        ),
        main_case(
            "check/fail_has_no_value_to_bind",
            "fail never returns, so it has no value to bind",
            "go :: proc() {\n  x := fail(\"no branch — 日本 ✓\")\n  _ = x\n}\n",
        ),
        main_case(
            "check/never_given_has_none_to_bind",
            "this never gives a value, so there is none to bind",
            "go :: proc() {\n  n := -fail(\"negated — 日本 ✓\")\n  _ = n\n}\n",
        ),
        main_case(
            "check/handle_from_a_literal",
            "a kanban.Card cannot be built from a literal",
            "import \"@test/kanban\"\n\ngo :: proc() {\n  _ = kanban.comment(\"card-1\", \"landed ✓\")\n}\n",
        )
        .installed(&[("@test/kanban", Provider)]),
        main_case(
            "check/afkd_value_from_a_literal",
            "cannot be built from a literal",
            "import \"afkd\"\ngo :: proc() {\n  r := afkd.Run{ id: \"1\" }\n  _ = r\n}\n",
        ),
        main_case(
            "check/field_set_twice",
            "is set twice",
            "Repo :: struct { url: str, branch: str }\n\nMAIN_REPOS :: [ Repo{ url: \"/srv/a\", url: \"/srv/リポ\", branch: \"main\" } ]\n",
        ),
        main_case(
            "check/missing_field",
            "is missing field \"branch\"",
            "Repo :: struct { url: str, branch: str }\n\nMAIN_REPOS :: [ Repo{\n  url: \"/srv/リポ\",\n} ]\n",
        ),
        main_case(
            "check/plugin_struct_field_set_twice",
            "field \"api_key\" is set twice",
            "import \"@test/tracker\"\n\nWS :: tracker.Workspace{ api_key: \"lin_api_a\", api_key: \"lin_api_秘密\" }\n",
        )
        .installed(&[("@test/tracker", Provider)]),
        main_case(
            "check/plugin_struct_missing_field",
            "tracker.Workspace is missing field \"api_key\"",
            "import \"@test/tracker\"\n\nWS :: tracker.Workspace{\n  base_url: \"https://tracker.example.com/ワーク\",\n}\n",
        )
        .installed(&[("@test/tracker", Provider)]),
        main_case(
            "check/no_field",
            "has no field \"zzz\"",
            "Repo :: struct { url: str, branch: str }\n\nMAIN_REPOS :: [ Repo{ url: \"/srv/リポ\", branch: \"main\", zzz: 1 } ]\n",
        ),
        main_case(
            "check/no_builtin_field",
            "afkd.Run has no field \"cost\"",
            "import \"afkd\"\ngo :: proc(run: afkd.Run) {\n  $ echo #{run.cost}\n}\n",
        ),
        main_case(
            "check/agent_field_its_kind_lacks",
            "codex.Agent has no field \"cost\"",
            "import \"ai:codex\"\nreviewer :: agent(codex)\n\ngo :: proc() {\n  _ = ask reviewer(\"review the diff — 差分\")\n  $ echo #{reviewer.cost}\n}\n",
        ),
        main_case(
            "check/agent_called_without_ask",
            "reviewer is an agent, call it with ask",
            "import \"ai:codex\"\nreviewer :: agent(codex)\n\ngo :: proc() {\n  _ = reviewer(\"review the diff — 差分\", timeout=1h)\n}\n",
        ),
        main_case(
            "check/session_called_without_ask",
            "chat is a session, call it with ask",
            "import \"ai:claude\"\ncritic :: agent(claude)\n\ngo :: proc() {\n  chat := claude.session(critic)\n  _ = chat(\"and now? — 次は\")\n}\n",
        ),
        main_case(
            "check/ask_before_no_agent_call",
            "ask takes a call to an agent or a session",
            "format_plan :: proc(p: str) -> str {\n  p\n}\n\ngo :: proc() {\n  plan := ask format_plan(\"plan\")\n  _ = plan\n}\n",
        ),
        main_case(
            "check/unknown_bare_word",
            "unknown name \"yes\"",
            "import \"std:fs\"\ngo :: proc() {\n  _ = fs.make_dir(\"/srv/キャッシュ\", parents=yes)\n}\n",
        ),
        main_case(
            "check/unknown_bare_word_near_a_local",
            "unknown name \"txt\"",
            "import \"@test/kanban\"\n\ngo :: proc(card: kanban.Card) {\n  text := \"landed — 着地 ✓\"\n  _ = kanban.comment(card, txt)\n  _ = text\n}\n",
        )
        .installed(&[("@test/kanban", Provider)]),
        main_case(
            "check/no_enum_member",
            "unknown name \"Stagng\"",
            "Target :: enum { Staging, Production }\n\nship :: proc(_target: Target) {\n}\n\ngo :: proc() {\n  ship(Stagng)\n}\n",
        ),
        main_case(
            "check/enum_value_without_its_type",
            "unknown name \"Staging\"",
            "Target :: enum { Staging, Production }\n\ngo :: proc() {\n  t := Staging\n  _ = t\n}\n",
        ),
        main_case(
            "check/a_member_build_without_its_enum",
            "unknown name \"Running\"",
            "Build :: enum { Queued, Running(int), Failed(str, int) }\n\ngo :: proc() {\n  $ echo #{Running(2)} 走行\n}\n",
        ),
        main_case(
            "check/a_member_build_as_an_untyped_default",
            "unknown name \"Running\"",
            "Build :: enum { Queued, Running(int), Failed(str, int) }\n\ngo :: proc(b := Running(1)) {\n  _ = b\n}\n",
        ),
        main_case(
            "check/a_member_build_of_a_plain_member",
            "Build.Queued takes no values",
            "Build :: enum { Queued, Running(int), Failed(str, int) }\n\nship :: proc(_b: Build) {\n}\n\ngo :: proc() {\n  ship(Queued(1))\n}\n",
        ),
        main_case(
            "check/a_member_build_names_its_values",
            "the values a member carries have no names",
            "Build :: enum { Queued, Running(int), Failed(str, int) }\n\nship :: proc(_b: Build) {\n}\n\ngo :: proc() {\n  ship(Failed(why=\"clippy は赤\", code=101))\n}\n",
        ),
        main_case(
            "check/a_member_build_with_too_few_values",
            "Build.Failed takes 2 values, found 1",
            "Build :: enum { Queued, Running(int), Failed(str, int) }\n\nship :: proc(_b: Build) {\n}\n\ngo :: proc() {\n  ship(Build.Failed(\"clippy は赤\"))\n}\n",
        ),
        main_case(
            "check/a_member_without_its_values",
            "Build.Failed takes 2 values",
            "Build :: enum { Queued, Running(int), Failed(str, int) }\n\nship :: proc(_b: Build) {\n}\n\ngo :: proc() {\n  ship(Failed)\n}\n",
        ),
        main_case(
            "check/an_enum_carrying_values_keys_no_map",
            "Build cannot key a map",
            "Build :: enum { Queued, Running(int), Failed(str, int) }\n\ngo :: proc(b: Build, counts: map[Build, int]) -> int {\n  return counts[b] ?? 0\n}\n",
        ),
        main_case(
            "check/a_map_keyed_by_an_int",
            "int cannot key a map",
            "go :: proc(m: map[int, str]) {\n  $ echo #{m[0] ?? \"日本 — ✓\"}\n}\n",
        ),
        main_case(
            "check/bare_enum_word",
            "unknown name \"Tpo\"",
            "import \"@test/kanban\"\n\ngo :: proc(card: kanban.Card) {\n  _ = kanban.move_to(card, \"Review — 査読\", at=Tpo)\n}\n",
        )
        .installed(&[("@test/kanban", Provider)]),
        main_case(
            "check/cannot_interpolate",
            "cannot interpolate a list[str]",
            "go :: proc(xs: list[str]) {\n  $ echo #{xs}\n}\n",
        ),
        main_case(
            "check/empty_literal",
            "cannot infer the item type of an empty list",
            "go :: proc() {\n  xs := [ ]\n  _ = xs\n}\n",
        ),
        main_case(
            "check/empty_map_literal",
            "cannot infer the value type of an empty map",
            "go :: proc() {\n  ports := { }\n  _ = ports\n}\n",
        ),
        main_case(
            "check/list_items_share_one_type",
            "list items share one type",
            "ALLOW :: [ \"Bash(git push *)\", 3 ]\n",
        ),
        main_case(
            "check/plus_takes_no_strings",
            "+ takes no strings",
            "go :: proc(count: int) {\n  label := \"日本-\" + count\n  _ = label\n}\n",
        ),
        main_case(
            "check/cannot_apply",
            "cannot apply + to int and duration",
            "go :: proc(n: int, d: duration) {\n  t := n + d\n  _ = t\n}\n",
        ),
        main_case(
            "check/cannot_compare",
            "cannot compare int with str",
            "go :: proc(n: int, name: str) {\n  same := n == name\n  _ = same\n}\n",
        ),
        main_case(
            "check/values_cannot_be_compared",
            "values cannot be compared",
            "go :: proc() {\n  same := sh(\"true\") == sh(\"false\")\n  _ = same\n}\n",
        ),
        main_case(
            "check/cannot_order",
            "cannot order list[str]",
            "go :: proc(xs: list[str]) {\n  less := xs < xs\n  _ = less\n}\n",
        ),
        main_case(
            "check/contains_item_type",
            "cannot compare int with str",
            "import \"std:list\"\ngo :: proc() {\n  found := list.contains([ \"a\", \"日本\" ], 3)\n  _ = found\n}\n",
        ),
        main_case(
            "check/in_is_not_an_operator",
            "in is not an operator",
            "OWNERS :: { blog: \"ada\", \"web-ui\": \"グレース\" }\ngo :: proc(name: str) {\n  found := name in OWNERS\n  _ = found\n}\n",
        ),
        main_case(
            "check/the_value_of_a_result_of_discard_is_read",
            "the value of result[_, fs.Error] is never read",
            "import \"std:fs\"\n\ncheck :: proc(res: result[_, fs.Error]) -> str {\n  match res {\n    Ok(text) => \"値 #{text}\"\n    Err(_) => \"失敗 ✓\"\n  }\n}\n",
        ),
        main_case(
            "check/coalesce_on_a_result",
            "?? takes a T?, found result[list[str], fs.Error]",
            "import \"std:fs\"; import \"std:int\"\n\ngo :: proc() {\n  names := fs.glob(\"記録/*.md\") ?? [ ]\n  $ echo #{int.to_str(len(names))}\n}\n",
        ),
        main_case(
            "check/never_nil_coalesce",
            "is never nil",
            "go :: proc(n: int) {\n  m := n ?? 3\n  _ = m\n}\n",
        ),
        main_case(
            "check/destructured_result_call",
            "gives one result[float, float.Error], not 2 values",
            "import \"std:float\"\ngo :: proc(reply: str) {\n  ratio, err := float.from_str(reply)\n  $ echo \"比率 — #{ratio} ✓\"\n  _ = err\n}\n",
        ),
        main_case(
            "check/env_index",
            "std namespace env is not a value",
            "import \"std:env\"\nhook :: proc(repo: str) {\n  h := env[\"HOOK_#{repo}\"] ?? \"\"\n  $ echo #{h}\n}\n",
        ),
        main_case(
            "check/env_field",
            "std namespace env has no member \"HOME\"",
            "import \"std:env\"\nX :: env.HOME ?? \"/root\"\n",
        ),
        main_case(
            "check/nil_has_no_type",
            "nil has no type here",
            "X :: nil\n",
        ),
        main_case(
            "check/untyped_field_default",
            "nil has no type of its own",
            "Target :: struct { host: str, notify := nil }\n",
        ),
        main_case(
            "check/untyped_parameter_default",
            "cannot infer the item type of an empty list",
            "deploy :: proc(host: str, tries := [ ]) {\n  $ echo #{host}\n  _ = tries\n}\n",
        ),
        main_case(
            "check/nil_local",
            "nil has no type of its own",
            "go :: proc() {\n  last := nil\n  $ echo #{last}\n}\n",
        ),
        main_case(
            "check/nil_for_a_plain_type",
            "found nil",
            "greet :: proc(name: str) {\n  $ echo \"こんにちは #{name}\"\n}\n\ngo :: proc() {\n  greet(nil)\n}\n",
        ),
        main_case(
            "check/never_nil_compared",
            "which is never nil",
            "go :: proc(name: str) {\n  if name != nil {\n    $ echo #{name}\n  }\n}\n",
        ),
        main_case(
            "check/nil_compared_with_nil",
            "nil compared with nil",
            "go :: proc() {\n  if nil == nil {\n    $ echo same\n  }\n}\n",
        ),
        main_case(
            "check/field_of_an_optional",
            "which may be nil",
            "Problem :: struct { reason: str }\n\ngo :: proc(problem: Problem?) {\n  $ echo #{problem.reason}\n}\n",
        ),
        main_case(
            "check/index_an_optional",
            "cannot index a list[str]?",
            "go :: proc(names: list[str]?) {\n  $ echo #{names[0]}\n}\n",
        ),
        main_case(
            "check/iterate_an_optional",
            "cannot iterate a list[str]?",
            "go :: proc(names: list[str]?) {\n  for name in names {\n    $ echo #{name}\n  }\n}\n",
        ),
        main_case(
            "check/copy_selector",
            "selects a service's instance copy",
            "go :: proc(m: map[str, str]) {\n  x := m.1\n  _ = x\n}\n",
        ),
        main_case(
            "check/std_namespace_not_a_value",
            "std namespace fs is not a value",
            "import \"std:fs\"\ngo :: proc() {\n  s := fs[\"read_file\"]\n  _ = s\n}\n",
        ),
        main_case(
            "check/std_namespace_has_no_member",
            "std namespace fs has no member",
            "import \"std:fs\"\ngo :: proc() {\n  dir := fs.scrtch_dir\n  _ = dir\n}\n",
        ),
        main_case(
            "check/fs_read_is_no_member",
            "std namespace fs has no member \"read\"",
            "import \"std:fs\"\ngo :: proc() {\n  notes, err := fs.read(\"/srv/メモ — notes ✓.md\")\n  _ = notes\n  _ = err\n}\n",
        ),
        main_case(
            "check/set_slots_is_no_member",
            "\"set_slots\"",
            "import \"afkd\"\nheavy :: queue { capacity 3 }\n\n// 夜間: let one run through\nopen_up :: proc() {\n  afkd.set_slots(heavy, 1)\n}\n",
        ),
        main_case(
            "check/std_function_not_a_value",
            "fs.read_file is a function",
            "import \"std:fs\"\ngo :: proc() {\n  read := fs.read_file\n  _ = read\n}\n",
        ),
        main_case(
            "check/std_package_not_a_value",
            "std package hook is not a value",
            "import \"svc:webhook\" as hook\ngo :: proc() {\n  c := hook[\"Request\"]\n  _ = c\n}\n",
        ),
        main_case(
            "check/std_type_not_a_value",
            "afkd.Run is a type, not a value",
            "import \"afkd\"\ngo :: proc() {\n  run := afkd.Run\n  _ = run\n}\n",
        ),
        main_case(
            "check/std_package_has_no_value",
            "std package webhook has no value",
            "import \"svc:webhook\"\ngo :: proc() {\n  secret := webhook.secret\n  _ = secret\n}\n",
        ),
        main_case(
            "check/cannot_index",
            "cannot index an int",
            "go :: proc(n: int) {\n  x := n[0]\n  _ = x\n}\n",
        ),
        main_case(
            "check/map_key_with_a_dot",
            "a map key is read with brackets",
            "go :: proc(m: map[str, str]) {\n  blog := m.blog\n  _ = blog\n}\n",
        ),
        // --- Calls and scopes ---------------------------------------------------------
        main_case(
            "check/scope_outside_with",
            "valid only directly after with",
            "import \"std:git\"\ngo :: proc() {\n  git.worktree(\"origin/master\")\n}\n",
        ),
        main_case(
            "check/run_outside_a_run",
            "takes an afkd.Run, and on_start has no run",
            "import \"afkd\"; import \"svc:manual\"\nLABEL :: \"日本\"\n\nkeep :: proc(_run: afkd.Run, _label: str) {\n}\n\nsite :: service(manual) {\n  on_start proc() {\n    keep(LABEL, LABEL)\n  }\n  on_run proc(run: afkd.Run) {\n    $ make\n    _ = run\n  }\n}\n",
        ),
        main_case(
            "check/not_callable",
            "constant \"LIMIT\" is not callable",
            "LIMIT :: 3\n\ngo :: proc() {\n  n := LIMIT()\n  _ = n\n}\n",
        ),
        main_case(
            "check/positional_after_named",
            "a positional argument cannot follow a named one",
            "go :: proc() {\n  _ = sh(cwd=\"/tmp/日本\", \"ls\")\n}\n",
        ),
        main_case(
            "check/named_only",
            "timeout is named-only",
            "go :: proc(timeout: duration) {\n  _ = sh(\"cargo test — 日本\", timeout)\n}\n",
        ),
        main_case(
            "check/too_many_positional",
            "takes 1 positional argument",
            "import \"std:fs\"\ngo :: proc() {\n  text := ok(fs.read_file(\"a.md\", \"b.md\")) ?? \"\"\n  _ = text\n}\n",
        ),
        main_case(
            "check/no_parameter",
            "has no parameter \"versoin\"",
            "deploy :: proc(_target: str, ~version: str = \"latest\") {\n}\n\ngo :: proc() {\n  deploy(\"prod\", versoin=\"2.0 — 日本\")\n}\n",
        ),
        main_case(
            "check/passed_twice",
            "cmd is passed twice",
            "retry :: proc(cmd: str) { _ = cmd\n}\n\ngo :: proc() {\n  retry(\"cargo test\", cmd=\"cargo build\")\n}\n",
        ),
        main_case(
            "check/positional_by_name",
            "cmd is positional",
            "retry :: proc(cmd: str) { _ = cmd\n}\n\ngo :: proc() {\n  retry(cmd=\"cargo test — 日本\")\n}\n",
        ),
        main_case(
            "check/expected_a_sized_value",
            "expected a list, map or str, found int",
            "go :: proc() {\n  n := len(3)\n  _ = n\n}\n",
        )
        .bare("the message names what is wanted and what was found"),
        main_case(
            "check/expected_an_enum_value",
            "str.from_enum takes an enum value, not an int",
            "import \"std:str\"\n\ngo :: proc() {\n  name := str.from_enum(3)\n  _ = name\n}\n",
        ),
        main_case(
            "check/missing_argument",
            "missing argument target of deploy",
            "deploy :: proc(target: str) { _ = target\n}\n\ngo :: proc() {\n  deploy()\n}\n",
        )
        .bare("the message names the argument to pass"),
        main_case(
            "check/doc_item_names_no_parameter",
            "\"nmae\" in the Parameters block names no parameter of run_check",
            "/// Runs one make target — 日本.\n///\n/// Parameters:\n///   nmae : The target.\n///   name : The target.\nrun_check :: proc(name: str) { _ = name }\n",
        ),
        main_case(
            "check/doc_item_written_twice",
            "\"name\" has two items in the Parameters block of run_check",
            "/// Runs one make target.\n///\n/// Parameters:\n///   name : The target.\n///   name : Again.\nrun_check :: proc(name: str) { _ = name }\n",
        ),
        main_case(
            "check/doc_item_without_text",
            "the item for x in the Parameters block of textless has no text",
            "/// Ticks.\n///\n/// Parameters:\n///   x :\ntextless :: proc(x: int) { _ = x }\n",
        ),
        main_case(
            "check/doc_line_is_no_item",
            "an item of the Parameters block of run_check is a name, a colon and its text",
            "/// Runs one make target — 日本.\n///\n/// Parameters:\n///   name : The target.\n///   a line with no colon\nrun_check :: proc(name: str) { _ = name }\n",
        ),
        main_case(
            "check/proc_description_has_each_part",
            "the description of run_check has no item for dir",
            "/// Runs one make target — 日本.\n///\n/// Parameters:\n///   name : The target.\n///\n/// Returns whether they match.\nrun_check :: proc(name: str, dir: str) -> bool { name == dir }\n",
        ),
        main_case(
            "check/fn_partial_takes_a_proc",
            "fn.partial's first argument is a proc, and 3 is an int",
            "import \"std:fn\"\n\ngo :: proc() {\n  f := fn.partial(3)\n  _ = f\n}\n",
        ),
        main_case(
            "check/fn_partial_takes_a_named_proc",
            "fn.partial's first argument is a proc, and check is a proc(text: str) -> str value",
            "import \"std:fn\"\n\nshout :: proc(text: str) -> str { text }\n\ngo :: proc() {\n  check := shout\n  f := fn.partial(check, text=\"日本\")\n  _ = f\n}\n",
        ),
        main_case(
            "check/fn_partial_without_a_proc",
            "missing argument p of fn.partial",
            "import \"std:fn\"\n\ngo :: proc() {\n  f := fn.partial()\n  _ = f\n}\n",
        ),
        main_case(
            "check/fn_partial_proc_by_name",
            "p is positional",
            "import \"std:fn\"\n\nshout :: proc(text: str) -> str { text }\n\ngo :: proc() {\n  f := fn.partial(p=shout)\n  _ = f\n}\n",
        ),
        main_case(
            "check/fn_partial_sets_by_name",
            "fn.partial sets each parameter by name",
            "import \"std:fn\"\n\ncomment :: proc(card: str, text: str) -> str { _ = card; text }\n\ngo :: proc() {\n  card := \"c-1\"\n  f := fn.partial(comment, card)\n  _ = f\n}\n",
        ),
        main_case(
            "check/list_proc_leaves_its_letter_open",
            "expected proc(x: str) -> K, found proc(s: str) -> bool",
            "import \"std:list\"\n\nloud :: proc(s: str) -> bool { s == \"日本\" }\n\ngo :: proc() {\n  _ = list.sort_by([ \"a\" ], loud)\n}\n",
        ),
        main_case(
            "check/fn_partial_sets_twice",
            "fn.partial sets card twice",
            "import \"std:fn\"\n\ncomment :: proc(card: str, text: str) -> str { _ = card; text }\n\ngo :: proc() {\n  f := fn.partial(comment, card=\"a\", card=\"ü\")\n  _ = f\n}\n",
        ),
        main_case(
            "check/tools_strings_go_in_allow",
            "an agent's own tools go in allow",
            "import \"ai:claude\"\n\nREADS :: [ \"Read\", \"Grep\" ]\n\nfixer :: agent(claude) { tools READS }\n",
        ),
        main_case(
            "check/tools_is_a_list_of_procs",
            "tools is a list of procs, and 5 is an int",
            "import \"ai:claude\"\n\ngo :: proc() -> str {\n  fixer := claude.agent(tools=5)\n  return ok(ask fixer(\"fix it — 直す\")) ?? \"\"\n}\n",
        ),
        main_case(
            "check/tools_listed_strings_go_in_allow",
            "an agent's own tools go in allow",
            "import \"ai:claude\"\n\nfixer :: agent(claude) { tools \"Read\", \"Grep — 日本\" }\n",
        ),
        main_case(
            "check/tools_string_among_procs",
            "an agent's own tools go in allow",
            "import \"ai:claude\"\n\n/// Runs one make target.\n///\n/// Parameters:\n///   name : The make target — lint or test.\n///\n/// Returns whether it passed.\nrun_check :: proc(name: str) -> bool { name == \"lint\" }\n\nfixer :: agent(claude) { tools run_check, \"Read\" }\n",
        ),
        main_case(
            "check/tools_take_procs",
            "tools takes procs, and 7 is an int",
            "import \"ai:claude\"\n\nfixer :: agent(claude) { tools 7 }\n",
        ),
        main_case(
            "check/tools_take_no_std_function",
            "tools takes procs, and int.to_str is a std function",
            "import \"std:int\"\nimport \"ai:claude\"\n\nfixer :: agent(claude) { tools int.to_str }\n",
        ),
        main_case(
            "check/tools_take_procs_by_name",
            "tools takes procs by name, and check is a proc(x: int) -> int value",
            "import \"ai:claude\"\nimport \"std:fn\"; import \"std:int\"\n\ntitle :: proc(n: int) -> str { \"#{int.to_str(n)}\" }\n\nsize :: proc(text: str) -> int { len(text) }\n\ngo :: proc() {\n  check := fn.compose(title, size)\n  fixer := claude.agent(tools=[ check ])\n  _ = ask fixer(\"fix it — 直して\")\n}\n",
        ),
        main_case(
            "check/tool_of_a_type_takes_json_data",
            "a tool of steps takes pause, a duration, which has no JSON form",
            "import \"ai:claude\"\n\ngo :: proc(steps: list[proc(pause: duration)]) {\n  fixer := claude.agent(tools=steps)\n  _ = ask fixer(\"fix it — 直して\")\n}\n",
        ),
        main_case(
            "check/tool_of_a_type_returns_json_data",
            "a tool of step returns Row, and Row.when is a duration, which has no JSON form",
            "import \"ai:claude\"\n\nRow :: struct { name: str, when: duration }\n\ngo :: proc(step: proc(n: int) -> Row) {\n  fixer := claude.agent(tools=[ step ])\n  _ = ask fixer(\"fix it — 直して\")\n}\n",
        ),
        main_case(
            "build/a_declared_agents_tool_is_described",
            "tool undescribed has no /// description",
            "import \"ai:claude\"\n\nundescribed :: proc() { }\n\nKIT :: [ undescribed ]\n\nfixer :: agent(claude) { tools KIT }\n",
        )
        .built()
        .bare("the IR builder gives the words the run's fault has"),
        main_case(
            "check/tools_share_no_name",
            "tools holds two tools named run_check",
            "import \"ai:claude\"\n\n/// Runs one make target.\n///\n/// Parameters:\n///   name : The make target — lint or test.\n///\n/// Returns whether it passed.\nrun_check :: proc(name: str) -> bool { name == \"lint\" }\n\nfixer :: agent(claude) { tools run_check, run_check }\n",
        ),
        main_case(
            "check/tool_has_a_description",
            "tool run_check has no /// description",
            "import \"ai:claude\"\n\n///\n/// Parameters:\n///   name : The make target.\n///\n/// Returns whether it passed.\nrun_check :: proc(name: str) -> bool { name == \"lint\" }\n\nfixer :: agent(claude) { tools run_check }\n",
        ),
        main_case(
            "check/tool_has_each_param",
            "tool run_check has no Parameters item for name",
            "import \"ai:claude\"\n\nfixer :: agent(claude) { tools run_check }\n\n/// Runs one make target — 日本.\n///\n/// Returns whether it passed.\nrun_check :: proc(name: str) -> bool { name == \"lint\" }\n",
        ),
        main_case(
            "check/tool_has_its_return",
            "tool run_check returns bool and has no Returns paragraph",
            "import \"ai:claude\"\n\nfixer :: agent(claude) { tools run_check }\n\n/// Runs one make target.\n///\n/// Parameters:\n///   name : The make target.\nrun_check :: proc(name: str) -> bool { name == \"lint\" }\n",
        ),
        main_case(
            "check/tool_takes_json_data",
            "tool file_row takes row, and Row.when is a duration, which has no JSON form",
            "import \"ai:claude\"\n\nRow :: struct { name: str, when: duration }\n\n/// Files a row.\n///\n/// Parameters:\n///   row : The row — 行.\nfile_row :: proc(row: Row) { _ = row }\n\nfixer :: agent(claude) { tools file_row }\n",
        ),
        main_case(
            "check/tool_returns_json_data",
            "tool split returns (str, str), which has no JSON form",
            "import \"ai:claude\"\n\n/// Splits a line.\n///\n/// Parameters:\n///   line : The line — 行.\n///\n/// Returns its halves.\nsplit :: proc(line: str) -> str, str {\n  return line, line\n}\n\nfixer :: agent(claude) { tools split }\n",
        ),
        main_case(
            "check/plugin_kind_takes_no_tools",
            "scribe.agent takes no tools",
            "import \"@test/scribe\"\n\n/// Runs one make target.\n///\n/// Parameters:\n///   name : The make target — lint or test.\n///\n/// Returns whether it passed.\nrun_check :: proc(name: str) -> bool { name == \"lint\" }\n\ngo :: proc() {\n  writer := scribe.agent(model=\"scribe-2\", tools=[ run_check ])\n  _ = ask writer(\"draft — 下書き\")\n}\n",
        )
        .installed(&[("@test/scribe", Provider)]),
        main_case(
            "check/sh_takes_a_string",
            "sh takes a string",
            "go :: proc() {\n  _ = sh([ \"make\", \"test\" ])\n}\n",
        ),
        main_case(
            "check/exec_takes_a_list",
            "exec takes a list[str]",
            "go :: proc() {\n  _ = exec(\"make test — 日本\")\n}\n",
        ),
        main_case(
            "check/exec_empty_command_list",
            "the command list is empty",
            "go :: proc() {\n  _ = exec([], timeout=1m)\n}\n",
        ),
        main_case(
            "check/detached_with_a_timeout",
            "detached=true cannot take a timeout",
            "go :: proc() {\n  _ = sh(\"./server --port 8788\", detached=true, timeout=1m)\n}\n",
        ),
        main_case(
            "check/service_starts_itself",
            "a service cannot start itself",
            "import \"afkd\"; import \"svc:manual\"\nsite :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    _ = afkd.start(self)\n    _ = run\n  }\n}\n",
        ),
        main_case(
            "check/service_waits_on_itself",
            "a service cannot wait on itself",
            "import \"afkd\"; import \"svc:manual\"\nsite :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    _ = afkd.stop(self, wait=true)\n    _ = run\n  }\n}\n",
        ),
        main_case(
            "check/timeout_without_a_wait",
            "timeout bounds a wait",
            "import \"afkd\"; import \"svc:manual\"\nother :: service(manual) {\n  on_run proc(_run: afkd.Run) {\n    $ make\n  }\n}\n\nsite :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    _ = afkd.stop(\"other\", wait=false, timeout=1m)\n    _ = run\n  }\n}\n",
        ),
        main_case(
            "check/a_daemon_call_takes_a_name_as_a_string",
            "afkd.stop takes the service's name as a string",
            "import \"afkd\"; import \"svc:manual\"\nother :: service(manual) {\n  on_run proc(_run: afkd.Run) {\n    $ make\n  }\n}\n\nsite :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    _ = afkd.stop(other, wait=true, timeout=1m)\n    _ = run\n  }\n}\n",
        ),
        main_case(
            "check/a_daemon_call_names_a_declared_service",
            "no service is named \"othr\"",
            "import \"afkd\"; import \"svc:manual\"\nother :: service(manual) {\n  on_run proc(_run: afkd.Run) {\n    $ make 日本\n  }\n}\n\nsite :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    _ = afkd.stop(\"othr\")\n    _ = run\n  }\n}\n",
        ),
        main_case(
            "check/self_takes_no_daemon",
            "self is a service of this daemon, so it takes no daemon",
            "import \"afkd\"; import \"svc:manual\"\nsite :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    _ = afkd.restart(self, daemon=afkd.connect(\"orion\"))\n    _ = run\n  }\n}\n",
        ),
        main_case(
            "check/a_literal_endpoint_is_a_host_and_port",
            "\"orion:http\" is not a host[:port]",
            "import \"afkd\"\n\nmain :: proc() {\n  _ = afkd.reload(daemon=afkd.connect(\"orion:http\"))\n}\n",
        ),
        main_case(
            "check/set_capacity_range",
            "capacity must be 0 to 32",
            "import \"afkd\"\nheavy :: queue { capacity 1 }\n\ngo :: proc() {\n  _ = afkd.set_capacity(\"heavy\", 33)\n}\n",
        )
        .bare("the message names the range"),
        main_case(
            "check/invalid_pattern",
            "invalid pattern \"日本(語\" at character 3: unclosed group",
            "import \"std:re\"\n\ngo :: proc(text: str) -> bool {\n  return ok(re.match(text, pattern=\"日本(語\")) ?? false\n}\n",
        ),
        main_case(
            "check/unsupported_pattern",
            "backreferences are not supported",
            "import \"std:re\"\n\ngo :: proc(text: str) -> list[str] {\n  return ok(re.find_all(text, pattern=\"(\\\\w+) \\\\1\")) ?? [ ]\n}\n",
        ),
        main_case(
            "check/pattern_class_not_found",
            "Unicode property not found",
            "import \"std:re\"\n\ngo :: proc(text: str) -> bool {\n  return ok(re.match(text, pattern=\"\\\\p{Klingon}\")) ?? false\n}\n",
        )
        .bare("the message names the class and where it stands"),
        main_case(
            "check/pattern_flag_repeated",
            "duplicate flag",
            "import \"std:re\"\n\ngo :: proc(text: str) -> bool {\n  return ok(re.match(text, pattern=\"(?ii)x\")) ?? false\n}\n",
        )
        .bare("the message names the repeated flag"),
        main_case(
            "check/pattern_too_big",
            "the pattern compiles past the 10 MiB size limit",
            "import \"std:re\"\n\ngo :: proc(text: str) -> str {\n  return ok(re.replace(text, pattern=\"\\\\w{1000}{1000}\", replacement=\"—\")) ?? text\n}\n",
        ),
        main_case(
            "check/invalid_separator",
            "invalid separator \";;\": the separator is one character other than a quote or a line break",
            "import \"std:csv\"\n\ngo :: proc(text: str) -> int {\n  return len(ok(csv.decode_rows(text, sep=\";;\")) ?? [ ])\n}\n",
        ),
        main_case(
            "check/decode_brackets_not_a_type",
            "the brackets after json.decode hold the type it reads",
            "import \"std:json\"\n\ngo :: proc(text: str) {\n  rows := json.decode[1](text)\n  _ = rows\n}\n",
        ),
        main_case(
            "check/decode_has_no_type",
            "json.decode has no type to read the text as",
            "import \"std:json\"\n\ngo :: proc(text: str) {\n  rows := ok(json.decode(text)) ?? [ ]\n  _ = rows\n}\n",
        ),
        main_case(
            "check/type_is_not_a_value",
            "a type is not a value",
            "Row :: struct { name: str }\n\ngo :: proc() -> int {\n  return len(list[Row]?) + len(list[Row?])\n}\n",
        ),
        main_case(
            "check/decode_not_json_data",
            "json.decode reads JSON data, and Row.when is a duration",
            "import \"std:json\"\n\nRow :: struct { name: str, when: duration }\n\ngo :: proc(text: str) {\n  rows := json.decode[list[Row]](text)\n  d := json.decode[duration](text)\n  _ = rows\n  _ = d\n}\n",
        ),
        main_case(
            "check/encode_not_json_data",
            "json.encode writes JSON data, and Row.when is a duration",
            "import \"std:json\"\n\nRow :: struct { name: str, when: duration }\n\ngo :: proc(rows: list[Row], wait: duration) -> str {\n  return \"#{json.encode(rows)}#{json.encode(wait, indent=true)}\"\n}\n",
        ),
        main_case(
            "check/reply_type_not_json_data",
            "a reply is JSON data, and Bad_File.when is a duration",
            "import \"ai:claude\"\n\nBad_File :: struct { path: str, when: duration }\n\nfinder :: agent(claude) { model \"sonnet\" }\n\ngo :: proc() {\n  _ = ask finder[list[Bad_File]](\"find — 探す\")\n}\n",
        ),
        main_case(
            "check/agent_block_takes_no_reply_type",
            "an agent takes no reply type",
            "import \"ai:claude\"\n\nBad_File :: struct { path: str, reason: str }\n\nfinder :: agent(claude) -> list[Bad_File] { model \"sonnet\" }\n",
        ),
        main_case(
            "check/agent_call_takes_no_reply_type",
            "an agent takes no reply type",
            "import \"ai:claude\"\n\ngo :: proc() -> str {\n  finder := claude.agent[int](model=\"sonnet\")\n  return ok(ask finder(\"count — 数える\")) ?? \"\"\n}\n",
        ),
        main_case(
            "check/reply_type_on_a_type_without_replies",
            "afkd.Run takes no type in brackets",
            "import \"afkd\"\n\ncount :: proc(run: afkd.Run[int]) -> int {\n  _ = run\n  return 0\n}\n",
        ),
        main_case(
            "check/generic_type_unread",
            "cannot tell which type T of none is",
            "none[T] :: proc() -> T? {\n  return nil\n}\n\ngo :: proc() -> int {\n  rows := none() ?? [ ]\n  len(rows)\n}\n",
        ),
        main_case(
            "check/generic_value_unread",
            "cannot tell which type T of first is",
            "first[T] :: proc(xs: list[T]) -> T? {\n  for x in xs {\n    return x\n  }\n  return nil\n}\n\ngo :: proc() {\n  f := first\n  _ = f\n}\n",
        ),
        main_case(
            "check/generic_bracket_count",
            "first takes 1 type in its brackets, found 2",
            "first[T] :: proc(xs: list[T]) -> T? {\n  for x in xs {\n    return x\n  }\n  return nil\n}\n\ngo :: proc() -> int {\n  first[int, str]([ 1 ]) ?? 0\n}\n",
        ),
        main_case(
            "check/brackets_after_a_plain_proc",
            "helper takes no type in brackets",
            "helper :: proc(x: int) -> int {\n  x\n}\n\ngo :: proc() -> int {\n  helper[int](1)\n}\n",
        ),
        main_case(
            "check/type_param_operand",
            "cannot apply + to T and int",
            "bump[T] :: proc(x: T) -> T {\n  y := x + 1\n  _ = y\n  x\n}\n",
        ),
        main_case(
            "check/generic_value_unread_at_load",
            "cannot tell which type T of first is",
            "first[T] :: proc(xs: list[T]) -> T? {\n  for x in xs {\n    return x\n  }\n  return nil\n}\n\nPICK :: first\n",
        ),
        main_case(
            "check/generic_struct_bare",
            "Box takes 1 type: write Box[…]",
            "Box[T] :: struct { value: T }\n\nopen :: proc(b: Box) -> int {\n  _ = b\n  0\n}\n",
        )
        .bare("the message writes the brackets to add"),
        main_case(
            "check/generic_struct_literal_unread",
            "cannot tell which type T of Box is",
            "Box[T] :: struct { value: T, seen: list[T] }\n\nmake :: proc() -> int {\n  b := Box{ value: nil, seen: [ ] }\n  _ = b\n  0\n}\n",
        ),
        main_case(
            "check/struct_literal_takes_no_types",
            "Row takes no type in brackets",
            "Row :: struct { name: str }\n\nmake :: proc() -> str {\n  r := Row[int]{ name: \"日本\" }\n  r.name\n}\n",
        ),
        main_case(
            "check/generic_struct_literal_count",
            "Box takes 1 type in its brackets, found 2",
            "Box[T] :: struct { value: T }\n\nmake :: proc() -> int {\n  b := Box[int, str]{ value: 1 }\n  _ = b\n  0\n}\n",
        ),
        main_case(
            "check/generic_struct_holds_itself",
            "Weird holds itself as Weird[list[T]]",
            "Weird[T] :: struct { value: T, next: Weird[list[T]]? }\n",
        ),
        main_case(
            "check/generic_struct_grows_past_the_bound",
            "Grows reaches Grows5 with a type made of more than 256 types",
            "Three[A, B, C] :: struct { a: A, b: B, c: C }\n\nGrows[T] :: struct { next: Grows1[Three[T, T, T]]? }\n\nGrows1[T] :: struct { next: Grows2[Three[T, T, T]]? }\n\nGrows2[T] :: struct { next: Grows3[Three[T, T, T]]? }\n\nGrows3[T] :: struct { next: Grows4[Three[T, T, T]]? }\n\nGrows4[T] :: struct { next: Grows5[Three[T, T, T]]? }\n\nGrows5[T] :: struct { last: T }\n",
        ),
        main_case(
            "check/generic_struct_reaches_too_many",
            "Fan0 reaches more than 1024 structs, each with its types",
            "Fan0[T] :: struct { a: Fan1[list[T]]?, b: Fan1[map[str, T]]? }\n\nFan1[T] :: struct { a: Fan2[list[T]]?, b: Fan2[map[str, T]]? }\n\nFan2[T] :: struct { a: Fan3[list[T]]?, b: Fan3[map[str, T]]? }\n\nFan3[T] :: struct { a: Fan4[list[T]]?, b: Fan4[map[str, T]]? }\n\nFan4[T] :: struct { a: Fan5[list[T]]?, b: Fan5[map[str, T]]? }\n\nFan5[T] :: struct { a: Fan6[list[T]]?, b: Fan6[map[str, T]]? }\n\nFan6[T] :: struct { a: Fan7[list[T]]?, b: Fan7[map[str, T]]? }\n\nFan7[T] :: struct { a: Fan8[list[T]]?, b: Fan8[map[str, T]]? }\n\nFan8[T] :: struct { a: Fan9[list[T]]?, b: Fan9[map[str, T]]? }\n\nFan9[T] :: struct { a: Fan10[list[T]]?, b: Fan10[map[str, T]]? }\n\nFan10[T] :: struct { v: T }\n",
        ),
        main_case(
            "check/alias_takes_no_types",
            "Ints takes no types: it is Box[int]",
            "Box[T] :: struct { value: T }\n\nInts :: Box[int]\n\nopen :: proc(i: Ints[str]) -> int {\n  _ = i\n  0\n}\n",
        ),
        main_case(
            "check/generic_alias_grows",
            "Grow2[Three[T, T, T]] is a type made of more than 256 types",
            "Box[T] :: struct { value: T }\n\nThree[A, B, C] :: struct { a: A, b: B, c: C }\n\nGrow1[T] :: Grow2[Three[T, T, T]]\n\nGrow2[T] :: Grow3[Three[T, T, T]]\n\nGrow3[T] :: Grow4[Three[T, T, T]]\n\nGrow4[T] :: Grow5[Three[T, T, T]]\n\nGrow5[T] :: Box[Three[T, T, T]]\n",
        ),
        main_case(
            "check/generic_alias_bare",
            "Slot takes 1 type: write Slot[…]",
            "Box[T] :: struct { value: T }\n\nSlot[T] :: Box[T]\n\nopen :: proc(s: Slot) -> int {\n  _ = s\n  0\n}\n",
        )
        .bare("the message writes the brackets to add"),
        main_case(
            "check/agent_type_takes_no_reply_type",
            "claude.Agent takes no reply type",
            "import \"ai:claude\"\n\nconsult :: proc(a: claude.Agent[int, str]) -> int {\n  _ = a\n  0\n}\n",
        ),
        main_case(
            "check/generic_decode_not_data",
            "json.decode in parse reads JSON data, not a duration",
            "import \"std:json\"\n\nparse[T] :: proc(text: str) -> result[T, json.Error] {\n  json.decode[T](text)\n}\n\nwait :: proc() -> duration {\n  ok(parse[duration](\"1\")) ?? 0s\n}\n",
        ),
        main_case(
            "check/generic_type_too_deep",
            "deep is given a type that nests deeper than 32 levels",
            "deep[T] :: proc(x: T) {\n  deep([ x ])\n}\n\nstart :: proc() {\n  deep(\"日本\")\n}\n",
        ),
        main_case(
            "check/generic_type_too_big",
            "grow is given a type that is made of more than 256 types",
            "id[U] :: proc(y: U) -> U {\n  y\n}\n\ngrow[T] :: proc(x: T, n: int) {\n  if n == 0 {\n    return\n  }\n  g: proc(y: T) -> T = id\n  grow(g, n - 1)\n  _ = x\n}\n\nstart :: proc() {\n  grow(\"日本\", 3)\n}\n",
        ),
        main_case(
            "check/generic_instances_past_limit",
            "more than 1024 procs from type parameters",
            "spread[T] :: proc(x: T) {\n  spread([ x ])\n  spread({ k: x })\n}\n\nstart :: proc() {\n  spread(1)\n}\n",
        ),
        main_case(
            "check/generic_slot_unread",
            "cannot tell which type T of handle is",
            "import \"afkd\"\nimport \"svc:manual\"\n\nhandle[T] :: proc(_run: afkd.Run) {\n  $ echo \"日本\"\n}\n\nsite :: service(manual) {\n  on_run handle\n}\n",
        ),
        main_case(
            "check/generic_proc_in_fn_partial",
            "fn.partial takes a proc without type parameters, and first has T",
            "import \"std:fn\"\n\nfirst[T] :: proc(xs: list[T]) -> T? {\n  for x in xs {\n    return x\n  }\n  return nil\n}\n\ngo :: proc() {\n  p := fn.partial(first, xs=[ \"日本\" ])\n  _ = p\n}\n",
        ),
        main_case(
            "check/generic_proc_as_a_tool",
            "a tool's proc takes no type parameters, and first has T",
            "import \"ai:claude\"\n\nfirst[T] :: proc(xs: list[T]) -> T? {\n  for x in xs {\n    return x\n  }\n  return nil\n}\n\nbot :: agent(claude) { tools first }\n",
        ),
        main_case(
            "check/a_scripts_main_takes_no_type_parameters",
            "main takes no type parameters",
            "import \"std:io\"\n\nmain[T] :: proc() {\n  io.println(\"日本\")\n}\n",
        ),
        // --- Daemon and plugins -------------------------------------------------------
        main_case(
            "check/plugin_has_no_action",
            "plugin kanban has no action \"archive\"",
            "import \"@test/kanban\"\n\ngo :: proc(card: kanban.Card) {\n  kanban.archive(card)\n}\n",
        )
        .installed(&[("@test/kanban", Provider)]),
        main_case(
            "check/plugin_has_no_sessions",
            "plugin scribe has no sessions",
            "import \"@test/scribe\"\n\nwriter :: agent(scribe) { model \"scribe-2\" }\n\ngo :: proc() -> str {\n  chat := scribe.session(writer, key=\"notes — メモ\")\n  return ok(ask chat(\"draft\")) ?? \"\"\n}\n",
        )
        .installed(&[("@test/scribe", Provider)]),
        main_case(
            "check/session_open_is_no_value_of_an_agent_package",
            "std package claude has no value \"session_open\"",
            "import \"ai:claude\"\n\ncoder :: agent(claude) { model \"opus\" }\n\ngo :: proc(card: str) -> str {\n  notes := claude.session_open(coder, \"#{card}/notes — メモ\")\n  return ok(ask notes(\"draft\")) ?? \"\"\n}\n",
        ),
        main_case(
            "check/plugin_block_tools_go_in_allow",
            "an agent's own tools go in allow",
            "import \"@test/scribe\"\n\ndeep :: agent(scribe.deep) {\n  tier  Large\n  tools \"Read\", \"Grep — 日本\"\n}\n",
        )
        .installed(&[("@test/scribe", Provider)]),
        main_case(
            "check/top_level_agent_call",
            "an agent declared with :: is a block: agent(claude) { … }",
            "import \"ai:claude\"\n\nVerdict :: struct { pass: bool, notes: str }\n\ncritic :: claude.agent(model=\"opus\", effort=High, allow=[ \"Read\", \"Grep — 日本\" ])\n",
        ),
        main_case(
            "check/local_agent_block",
            "a local agent is made by a call: claude.agent(…)",
            "import \"ai:claude\"\n\nBad_File :: struct { path: str, reason: str }\n\ngo :: proc() -> int {\n  finder := agent(claude) {\n    model \"sonnet\"\n    effort High\n    tools \"Read\", \"Grep\"\n    skills \"review — 日本\"\n  }\n  files: list[Bad_File] = ok(ask finder[list[Bad_File]](\"find every invalid file\")) ?? [ ]\n  return len(files)\n}\n",
        ),
        main_case(
            "check/agent_call_outside_a_local",
            "claude.agent(…) makes an agent only as the value of a := local",
            "import \"ai:claude\"\n\ncount :: proc(a: claude.Agent) -> int {\n  return len(ok(ask a(\"count — 数える\"))?? \"\")\n}\n\ngo :: proc(model: str) -> int {\n  return count(claude.agent(model=model))\n}\n",
        ),
        main_case(
            "check/local_agent_keeps_no_conversation",
            "a local agent cannot keep a conversation",
            "import \"ai:claude\"\n\ngo :: proc(model: str, card: str) -> str {\n  writer := claude.agent(model=model)\n  notes := claude.session(writer, key=\"#{card}/notes — メモ\")\n  return ok(ask notes(\"draft\")) ?? \"\"\n}\n",
        ),
        main_case(
            "check/local_enum_member_names_its_enum",
            "unknown name \"High\"",
            "import \"ai:claude\"\n\ngo :: proc() -> claude.Effort {\n  effort := High\n  return effort\n}\n",
        ),
        main_case(
            "check/plugin_agent_declares_a_reply_type",
            "an agent takes no reply type",
            "import \"@test/scribe\"\n\nwriter :: agent(scribe) -> list[str] { model \"scribe-2\" }\n",
        )
        .installed(&[("@test/scribe", Provider)]),
        main_case(
            "check/plugin_agent_call_names_a_reply_type",
            "only a claude or codex agent declares its reply type",
            "import \"@test/scribe\"\n\nwriter :: agent(scribe) { model \"scribe-2\" }\n\ngo :: proc() {\n  _ = ask writer[int](\"draft the notes\")\n}\n",
        )
        .installed(&[("@test/scribe", Provider)]),
        main_case(
            "check/plugin_member_of_another_role",
            "kanban.comment is an action of plugin kanban, not a value",
            "import \"@test/kanban\"\n\ngo :: proc() {\n  post := kanban.comment\n  _ = post\n}\n",
        )
        .installed(&[("@test/kanban", Provider)]),
        main_case(
            "check/plugin_exposes_no_values",
            "plugin kanban has no value \"me\": plugins expose no values",
            "import \"@test/kanban\"\n\ngo :: proc() {\n  $ echo #{kanban.me}\n}\n",
        )
        .installed(&[("@test/kanban", Provider)]),
        main_case(
            "check/plugin_value_fills_a_defaulted_parameter",
            "plugin kanban has no value \"me\"",
            "import \"@test/kanban\"\n\ngo :: proc(card: kanban.Card) {\n  _ = kanban.add_member(card, kanban.me)\n}\n",
        )
        .installed(&[("@test/kanban", Provider)]),
        main_case(
            "check/plugin_has_no_handle_type",
            "plugin kanban has no handle type \"Crad\"",
            "import \"@test/kanban\"\n\ngo :: proc(card: kanban.Crad) {\n  _ = card\n}\n",
        )
        .installed(&[("@test/kanban", Provider)]),
        main_case(
            "check/plugin_has_no_type",
            "plugin tracker has no type \"Priorty\"",
            "import \"@test/tracker\"\n\ngo :: proc(p: tracker.Priorty) {\n  _ = p\n}\n",
        )
        .installed(&[("@test/tracker", Provider)]),
        main_case(
            "check/plugin_type_read_as_a_value",
            "tracker.Priority is an enum of plugin tracker, not a value",
            "import \"@test/tracker\"\n\nALL :: tracker.Priority\n",
        )
        .installed(&[("@test/tracker", Provider)]),
        main_case(
            "check/plugin_struct_read_as_a_value",
            "tracker.Workspace is a struct of plugin tracker, not a value",
            "import \"@test/tracker\"\n\ngo :: proc() {\n  ws := tracker.Workspace\n  _ = ws\n}\n",
        )
        .installed(&[("@test/tracker", Provider)]),
        main_case(
            "check/a_script_declares_no_queue",
            "a script cannot declare a queue",
            "heavy :: queue { capacity 1 }\n\nmain :: proc(args: list[str]) {\n  _ = args\n}\n",
        ),
        main_case(
            "check/a_script_declares_no_daemon_block",
            "a script cannot declare a daemon block",
            "daemon {\n}\n\nmain :: proc(args: list[str]) {\n  _ = args\n}\n",
        ),
        main_case(
            "check/a_scripts_main_has_one_of_two_signatures",
            "a script's main takes () or (args: list[str])",
            "main :: proc(args: list[int]) {\n  _ = args\n}\n",
        ),
        main_case(
            "check/a_scripts_main_takes_no_run",
            "a script's main takes no run",
            "import \"afkd\"\n\nmain :: proc(run: afkd.Run, args: list[str]) {\n  _ = run\n  _ = args\n}\n",
        ),
        main_case(
            "check/a_script_names_no_skipped_service",
            "a script cannot name the service tick, which it skips",
            "import \"afkd\"; import \"svc:manual\"\n\nmain :: proc(_args: list[str]) {\n  _ = afkd.run(tick)\n}\n\ntick :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    $ echo 日本\n    _ = run\n  }\n}\n",
        )
        .by_hand(),
        main_case(
            "check/a_match_arm_after_any",
            "this arm never runs",
            "Level :: enum { Low, High }\n\ngo :: proc(level: Level) {\n  match level {\n    _ => $ echo 日本\n    Low => $ echo low\n  }\n}\n",
        ),
        main_case(
            "resolve/a_mut_name_that_is_a_member",
            "\"Low\" is a member, so it cannot be bound",
            "Level :: enum { Low, High }\n\ngo :: proc(level: Level) {\n  match level {\n    High => $ echo 日本\n    mut Low => $ echo low\n  }\n}\n",
        ),
        main_case(
            "resolve/a_misspelled_member_in_the_last_arm",
            "local \"Hgh\" is not lower_snake",
            "import \"std:str\"; Level :: enum { Low, High }\n\ngo :: proc(level: Level) {\n  match level {\n    Low => $ echo 日本\n    Hgh => $ echo #{str.from_enum(Hgh)}\n  }\n}\n",
        ),
        main_case(
            "check/a_match_case_with_two_arms",
            "Ok has two arms",
            "import \"std:int\"\n\nhalf :: proc(n: int) -> result[int, str] {\n  return Ok(n / 2)\n}\n\ngo :: proc(n: int) {\n  match half(n) {\n    Ok(v) => $ echo #{int.to_str(v)}\n    Ok(w) => $ echo #{int.to_str(w)}\n    Err(e) => fail(\"半分 — #{e}\")\n  }\n}\n",
        ),
        main_case(
            "parse/a_match_place_that_is_a_list_with_items",
            "a list place is the empty list [ ]",
            "import \"std:int\"; half :: proc(n: int) -> result[list[int], str] {\n  return Ok([ n ])\n}\n\ngo :: proc(n: int) {\n  match half(n) {\n    Ok([ 1 ]) => $ echo one\n    Ok(w) => $ echo #{int.to_str(len(w))}\n    Err(e) => fail(e)\n  }\n}\n",
        ),
        main_case(
            "check/a_match_literal_of_another_type_than_its_place",
            "cannot compare int with str",
            "import \"std:int\"; half :: proc(n: int) -> result[int, str] {\n  return Ok(n / 2)\n}\n\ngo :: proc(n: int) {\n  match half(n) {\n    Ok(\"half\") => $ echo half\n    Ok(v) => $ echo #{int.to_str(v)}\n    Err(e) => fail(e)\n  }\n}\n",
        ),
        main_case(
            "check/a_match_nil_at_a_place_that_is_never_nil",
            "Ok's value is an int, which is never nil",
            "import \"std:int\"; half :: proc(n: int) -> result[int, str] {\n  return Ok(n / 2)\n}\n\ngo :: proc(n: int) {\n  match half(n) {\n    Ok(nil) => $ echo nothing\n    Ok(v) => $ echo #{int.to_str(v)}\n    Err(e) => fail(e)\n  }\n}\n",
        ),
        main_case(
            "check/a_result_of_nil_matched_with_a_value",
            "Ok carries no values",
            "import \"std:fs\"\ngo :: proc() {\n  match fs.make_dir(\"/srv/キャッシュ ✓\") {\n    Ok(_) => $ echo made\n    Err(e) => fail(e.message)\n  }\n}\n",
        ),
        main_case(
            "check/a_result_of_nil_built_with_a_value",
            "result[nil, fs.Error].Ok takes no values",
            "import \"std:fs\"\ngo :: proc() -> result[nil, fs.Error] {\n  return Ok(nil)\n}\n",
        ),
        main_case(
            "check/nil_of_a_result_compared",
            "done is always nil",
            "import \"std:fs\"\ngo :: proc() {\n  done := ok(fs.make_dir(\"/srv/キャッシュ ✓\")) ?? fail(\"キャッシュ ✗\")\n  if done == nil {\n    $ echo 作成済み\n  }\n}\n",
        ),
        main_case(
            "check/a_match_missing_a_case",
            "match does not cover Medium and High",
            "Level :: enum { Low, Medium, High }\n\ngo :: proc(level: Level) {\n  match level {\n    Low => $ echo 日本\n  }\n}\n",
        ),
        main_case(
            "check/a_member_pattern_with_too_few_places",
            "Failed carries 2 values, found 1",
            "Build :: enum { Queued, Running(int), Failed(str, int) }\n\ngo :: proc(b: Build) {\n  match b {\n    Failed(why) => $ echo 失敗 #{why}\n    _ => $ echo other\n  }\n}\n",
        ),
        main_case(
            "check/a_match_on_an_optional",
            "cannot match a Level?, which may be nil",
            "Level :: enum { Low, High }\n\ngo :: proc(level: Level?) {\n  match level {\n    Low => $ echo 日本\n    _ => $ echo other\n  }\n}\n",
        ),
        main_case(
            "check/a_match_on_a_string",
            "cannot match a str",
            "go :: proc(word: str) {\n  match word {\n    _ => $ echo #{word}\n  }\n}\n",
        ),
        main_case(
            "check/a_member_pattern_on_a_result",
            "Low is not a pattern of a result[int, str]",
            "half :: proc(n: int) -> result[int, str] {\n  return Ok(n / 2)\n}\n\ngo :: proc(n: int) {\n  match half(n) {\n    Low => $ echo 日本\n    _ => $ echo other\n  }\n}\n",
        ),
        main_case(
            "check/a_result_member_takes_one_value",
            "Ok takes 1 value, found 2",
            "go :: proc(n: int) -> result[int, str] {\n  return Ok(n, \"半分\")\n}\n",
        ),
        main_case(
            "check/a_result_member_names_its_value",
            "the values a member carries have no names",
            "go :: proc(_n: int) -> result[int, str] {\n  return Err(error=\"半分 — 日本\")\n}\n",
        ),
        main_case(
            "check/a_result_member_without_its_value",
            "result[int, str].Ok takes 1 value",
            "go :: proc() -> result[int, str] {\n  return Ok\n}\n",
        ),
        main_case(
            "check/ok_where_no_result_is_expected",
            "unknown name \"Ok\"",
            "go :: proc(n: int) -> int {\n  return Ok(n)\n}\n",
        ),
        main_case(
            "check/ok_with_no_error_type",
            "unknown name \"Ok\"",
            "go :: proc() {\n  count := Ok(3)\n  _ = count\n}\n",
        ),
        main_case(
            "check/err_with_no_value_type",
            "unknown name \"Err\"",
            "go :: proc() {\n  _ = Err(\"半分 — 日本\")\n}\n",
        ),
        main_case(
            "check/a_result_has_no_value_field",
            "has no field \"value\"",
            "half :: proc(n: int) -> result[int, str] {\n  return Ok(n / 2)\n}\n\ngo :: proc(n: int) {\n  r := half(n)\n  $ echo #{r.value}\n}\n",
        ),
        main_case(
            "check/a_result_never_compares",
            "values cannot be compared",
            "half :: proc(n: int) -> result[int, str] {\n  return Ok(n / 2)\n}\n\ngo :: proc(n: int) {\n  if half(n) == half(2) {\n    $ echo 日本\n  }\n}\n",
        ),
        main_case(
            "check/a_result_does_not_interpolate",
            "cannot interpolate a result[int, str]",
            "half :: proc(n: int) -> result[int, str] {\n  return Ok(n / 2)\n}\n\ngo :: proc(n: int) {\n  $ echo \"半分 — #{half(n)}\"\n}\n",
        ),
        // --- Settings -----------------------------------------------------------------
        main_case(
            "settings/set_twice",
            "setting \"capacity\" is set twice",
            "heavy :: queue {\n  capacity 1\n  capacity 2\n}\n",
        ),
        main_case(
            "settings/missing_required",
            "missing required setting \"at\" for service(daily)",
            "import \"afkd\"; import \"svc:daily\"\nnightly :: service(daily) {\n  on_run proc(run: afkd.Run) {\n    $ make\n    _ = run\n  }\n}\n",
        ),
        main_case(
            "settings/interval_needs_every",
            "missing required setting \"every\" for service(interval)",
            "import \"afkd\"; import \"svc:interval\"\nheartbeat :: service(interval) {\n  on_run proc(run: afkd.Run) {\n    $ echo still alive\n    _ = run\n  }\n}\n",
        ),
        main_case(
            "settings/unknown_setting",
            "unknown setting \"lanes\" for queue",
            "heavy :: queue {\n  lanes 2\n}\n",
        ),
        main_case(
            "settings/setting_of_the_other_kind",
            "codex.agent has no parameter \"allow\"",
            "import \"ai:codex\"\n\ngo :: proc() -> str {\n  reviewer := codex.agent(model=\"gpt-5.1-codex\", allow=[ \"Bash\" ])\n  return ok(ask reviewer(\"review — 見直す\")) ?? \"\"\n}\n",
        ),
        main_case(
            "settings/tools_go_in_allow",
            "an agent's own tools go in allow",
            "import \"ai:claude\"\n\nreviewer :: agent(claude) { model \"opus\"; tools \"Read\", \"Bash(cargo test *)\" }\n",
        ),
        main_case(
            "settings/disallowed_tools_go_in_deny",
            "claude.agent has no parameter \"disallowed_tools\"",
            "import \"ai:claude\"\n\ngo :: proc() -> str {\n  reviewer := claude.agent(\n    disallowed_tools=[ \"Bash(git push *)\", \"WebFetch\" ],\n  )\n  return ok(ask reviewer(\"review — 見直す\")) ?? \"\"\n}\n",
        ),
        main_case(
            "settings/allow_rule_under_bypass",
            "refuses nothing",
            "import \"ai:claude\"\n\nbuilder :: agent(claude) {\n  permission_mode Bypass_Permissions\n  allow           \"Read\", \"Bash(make — 日本 *)\"\n}\n",
        ),
        main_case(
            "settings/mcp_tool_under_bypass",
            "gives every tool of its server",
            "import \"ai:claude\"\n\nbuilder :: agent(claude) {\n  permission_mode Bypass_Permissions\n  allow           \"Read\", \"mcp__jïra_日本__create_issue\"\n}\n",
        ),
        main_case(
            "settings/deny_takes_away_an_allowed_tool",
            "deny takes away Bash",
            "import \"ai:claude\"\n\nbuilder :: agent(claude) {\n  allow \"Bash(make *)\", \"Read\", \"Bash(git diff *)\"\n  deny  \"Bash\"\n}\n",
        ),
        main_case(
            "settings/rule_on_a_kind_without_rules",
            "takes no rules in allow",
            "import \"@test/scribe\"\n\nwriter :: agent(scribe.deep) { allow \"Read\", \"Bash(make *)\" }\n",
        )
        .installed(&[("@test/scribe", Provider)]),
        main_case(
            "settings/slot_needs_proc",
            "needs proc and its parameters",
            "import \"svc:manual\"\nsite :: service(manual) {\n  on_run {\n    $ make\n  }\n}\n",
        ),
        main_case(
            "settings/struct_proc_field_needs_proc",
            "needs proc and its parameters",
            "Team :: struct { key: str, on_done: proc() }\nDEV_TEAM :: Team {\n  key \"DEV\"\n  on_done {\n    $ make\n  }\n}\n",
        ),
        main_case(
            "settings/value_for_a_slot",
            "on_run is a code slot",
            "import \"svc:manual\"\nsite :: service(manual) {\n  on_run \"make\"\n}\n",
        ),
        main_case(
            "settings/named_proc_of_another_type",
            "is proc(run: afkd.Run), found",
            "import \"afkd\"; import \"std:bool\"; import \"svc:manual\"\n\nbuild :: proc(run: afkd.Run, dry: bool) { _ = run\n  $ make #{bool.to_str(dry)}\n}\n\nsite :: service(manual) {\n  on_run build\n}\n",
        ),
        main_case(
            "settings/parameters_on_a_value",
            "is not a code slot",
            "import \"afkd\"; import \"svc:manual\"\nsite :: service(manual) {\n  env proc(run) {\n    _ = run\n  }\n  on_run proc(run: afkd.Run) {\n    $ make\n    _ = run\n  }\n}\n",
        ),
        main_case(
            "settings/block_for_a_value",
            "takes a value, not a { … } block",
            "import \"afkd\"; import \"svc:manual\"\nsite :: service(manual) {\n  autostart {\n  }\n  on_run proc(run: afkd.Run) {\n    $ make\n    _ = run\n  }\n}\n",
        ),
        main_case(
            "settings/no_jitter_range",
            "takes no jitter range",
            "import \"afkd\"; import \"svc:fswatch\"\ndocs :: service(fswatch) {\n  paths    \"docs/日本\"\n  debounce 1s~2s\n  on_run proc(run: afkd.Run, changes: list[str]) {\n    $ make docs\n    _ = run\n    _ = changes\n  }\n}\n",
        ),
        main_case(
            "settings/jitter_end_not_a_duration",
            "expected duration, found int",
            "import \"afkd\"; import \"svc:interval\"\npoll :: service(interval) {\n  every 1m~5\n  on_run proc(run: afkd.Run) {\n    $ make\n    _ = run\n  }\n}\n",
        ),
        main_case(
            "settings/jitter_of_one_duration",
            "needs two different durations",
            "import \"afkd\"; import \"svc:interval\"\npoll :: service(interval) {\n  every 2m~2m\n  on_run proc(run: afkd.Run) {\n    $ make\n    _ = run\n  }\n}\n",
        ),
        main_case(
            "settings/jitter_runs_backwards",
            "runs from low to high",
            "import \"afkd\"; import \"svc:interval\"\npoll :: service(interval) {\n  every 5m~1m\n  on_run proc(run: afkd.Run) {\n    $ make\n    _ = run\n  }\n}\n",
        ),
        main_case(
            "settings/enum_has_no_value",
            "keep_runs has no value \"urgent\"",
            "import \"afkd\"; import \"svc:manual\"\nsite :: service(manual) {\n  keep_runs urgent\n  on_run proc(run: afkd.Run) {\n    $ make\n    _ = run\n  }\n}\n",
        ),
        main_case(
            "settings/quoted_enum_word",
            "Always is a bare word here",
            "import \"afkd\"; import \"svc:manual\"\nsite :: service(manual) {\n  keep_runs \"Always\"\n  on_run proc(run: afkd.Run) {\n    $ make\n    _ = run\n  }\n}\n",
        ),
        main_case(
            "settings/quoted_word_of_a_value",
            "Last is a bare word here",
            "import \"afkd\"; import \"svc:monthly\"\nreport :: service(monthly) {\n  day \"Last\"\n  at  \"09:00\"\n  on_run proc(run: afkd.Run) {\n    $ make report\n    _ = run\n  }\n}\n",
        ),
        main_case(
            "settings/instances_count_out_of_range",
            "n takes 1 to 10 copies, not 0",
            "import \"afkd\"; import \"svc:manual\"\nsite :: service(manual) {\n  instances n(0)\n  on_run proc(run: afkd.Run) {\n    $ make\n    _ = run\n  }\n}\n",
        )
        .bare("the message names the range"),
        main_case(
            "settings/instances_count_arguments",
            "n takes one int, the count of copies",
            "import \"afkd\"; import \"svc:manual\"\nsite :: service(manual) {\n  instances n(3, 4)\n  on_run proc(run: afkd.Run) {\n    $ make\n    _ = run\n  }\n}\n",
        )
        .bare("the message names the argument to pass"),
        main_case(
            "settings/instances_on_not_a_map",
            "on takes a map from a machine pattern to n(N) or each(LIST)",
            "import \"afkd\"; import \"svc:manual\"\nsite :: service(manual) {\n  instances on(2)\n  on_run proc(run: afkd.Run) {\n    $ make\n    _ = run\n  }\n}\n",
        )
        .bare("the message writes the shape to pass"),
        main_case(
            "settings/instances_on_entry_is_not_a_pool",
            "on takes a map from a machine pattern to n(N) or each(LIST)",
            "import \"afkd\"; import \"svc:manual\"\nsite :: service(manual) {\n  instances on({\"alpha-*\": 2})\n  on_run proc(run: afkd.Run) {\n    $ make\n    _ = run\n  }\n}\n",
        )
        .bare("the message writes the shape to pass"),
        main_case(
            "settings/instances_on_without_a_pattern",
            "on names at least one machine pattern",
            "import \"afkd\"; import \"svc:manual\"\nsite :: service(manual) {\n  instances on({})\n  on_run proc(run: afkd.Run) {\n    $ make\n    _ = run\n  }\n}\n",
        )
        .bare("the message says what to name"),
        main_case(
            "settings/instances_on_empty_pattern",
            "a machine pattern is not empty",
            "import \"afkd\"; import \"svc:manual\"\nsite :: service(manual) {\n  instances on({\"\": n(1)})\n  on_run proc(run: afkd.Run) {\n    $ make\n    _ = run\n  }\n}\n",
        )
        .bare("the message says what a pattern is not"),
        main_case(
            "settings/instances_unknown_form",
            "instances takes n(N), each(LIST) or on({\"<pattern>\": n(N), ...})",
            "import \"afkd\"; import \"svc:manual\"\nsite :: service(manual) {\n  instances per_host(2)\n  on_run proc(run: afkd.Run) {\n    $ make\n    _ = run\n  }\n}\n",
        )
        .bare("the message writes the three forms to choose from"),
        main_case(
            "settings/instances_lone_count",
            "instances takes n(N), each(LIST) or on({\"<pattern>\": n(N), ...})",
            "import \"afkd\"; import \"svc:manual\"\nsite :: service(manual) {\n  instances 3\n  on_run proc(run: afkd.Run) {\n    $ make\n    _ = run\n  }\n}\n",
        ),
        main_case(
            "settings/instances_each_a_map",
            "expected list[str], found map[str, int]",
            "import \"afkd\"; import \"svc:manual\"\nsite :: service(manual) {\n  instances each({\"a\": 1})\n  on_run proc(run: afkd.Run) {\n    $ make\n    _ = run\n  }\n}\n",
        )
        .bare("the note names the type the setting takes"),
        main_case(
            "settings/instances_each_ints",
            "expected list[str], found list[int]",
            "import \"afkd\"; import \"svc:manual\"\nsite :: service(manual) {\n  instances each([1, 2])\n  on_run proc(run: afkd.Run) {\n    $ make\n    _ = run\n  }\n}\n",
        )
        .bare("the note names the type the setting takes"),
        main_case(
            "settings/instances_each_empty",
            "each takes 1 to 10 copies, not 0",
            "import \"afkd\"; import \"svc:manual\"\nsite :: service(manual) {\n  instances each([])\n  on_run proc(run: afkd.Run) {\n    $ make\n    _ = run\n  }\n}\n",
        )
        .bare("the message names the range"),
        main_case(
            "settings/instances_each_past_the_range",
            "each takes 1 to 10 copies, not 11",
            "import \"afkd\"; import \"svc:manual\"\nsite :: service(manual) {\n  instances each([\"a\", \"b\", \"c\", \"d\", \"e\", \"f\", \"g\", \"h\", \"i\", \"j\", \"k\"])\n  on_run proc(run: afkd.Run) {\n    $ make\n    _ = run\n  }\n}\n",
        )
        .bare("the message names the range"),
        main_case(
            "settings/instances_each_arguments",
            "each takes one list[str], a string per copy",
            "import \"afkd\"; import \"svc:manual\"\nsite :: service(manual) {\n  instances each([\"a\"], [\"b\"])\n  on_run proc(run: afkd.Run) {\n    $ make\n    _ = run\n  }\n}\n",
        )
        .bare("the message names the argument to pass"),
        main_case(
            "settings/env_name",
            "is not an environment variable name",
            "import \"afkd\"; import \"svc:manual\"\nsite :: service(manual) {\n  env {\n    \"GH-TOKEN\": \"ghp_日本\",\n  }\n  on_run proc(run: afkd.Run) {\n    $ make\n    _ = run\n  }\n}\n",
        ),
        main_case(
            "settings/env_list_name",
            "\"GH-TOKEN\" is not an environment variable name",
            "work_jail :: jail {\n  network [ \"api.github.com:443\" ]\n  env     [ \"HOME\", \"GH-TOKEN\" ]\n}\n",
        ),
        main_case(
            "settings/mismatch",
            "expected int, found str",
            "heavy :: queue {\n  capacity \"4\"\n}\n",
        ),
        main_case(
            "settings/list_mismatch",
            "expected list[str], found int",
            "import \"afkd\"; import \"svc:daily\"\nPORT :: 8787\n\nnightly :: service(daily) {\n  at PORT\n  on_run proc(run: afkd.Run) {\n    $ make\n    _ = run\n  }\n}\n",
        )
        .bare("the message names both types; no one change turns one into the other"),
        main_case(
            "settings/int_out_of_range",
            "capacity must be 0 to 32, not 33",
            "heavy :: queue {\n  capacity 33\n}\n",
        )
        .bare("the message names the range"),
        main_case(
            "settings/relative_path",
            "takes an absolute path",
            "import \"afkd\"; import \"svc:manual\"\nsite :: service(manual) {\n  work_dir \"srv/リポ\"\n  on_run proc(run: afkd.Run) {\n    $ make\n    _ = run\n  }\n}\n",
        ),
        main_case(
            "settings/size_not_a_size",
            "memory takes a size such as \"8G\", not \"8 GB\"",
            "work_jail :: jail {\n  network []\n  memory  \"8 GB\"\n}\n",
        ),
        main_case(
            "settings/size_zero_memory",
            "memory must be more than 0",
            "work_jail :: jail {\n  network []\n  memory  \"0\"\n}\n",
        ),
        main_case(
            "settings/network_old_word",
            "network has no value \"host\"",
            "work_jail :: jail {\n  network host\n}\n",
        ),
        main_case(
            "settings/network_unknown_word",
            "unknown name \"loopbak\"",
            "work_jail :: jail {\n  network loopbak\n}\n",
        ),
        main_case(
            "settings/network_entry_without_a_port",
            "\"github.com\" is not a network entry: the entry has no port",
            "work_jail :: jail {\n  network \"api.anthropic.com:443\", \"github.com\"\n}\n",
        ),
        main_case(
            "settings/home_path",
            "cannot start with ~",
            "import \"afkd\"; import \"svc:fswatch\"\ndocs :: service(fswatch) {\n  paths \"~/src/日本\"\n  on_run proc(run: afkd.Run, changes: list[str]) {\n    $ make docs\n    _ = run\n    _ = changes\n  }\n}\n",
        ),
        main_case(
            "settings/takes_a_bare_word",
            "keep_runs takes a bare word",
            "import \"afkd\"; import \"svc:manual\"\nsite :: service(manual) {\n  keep_runs 3\n  on_run proc(run: afkd.Run) {\n    $ make\n    _ = run\n  }\n}\n",
        ),
        main_case(
            "settings/unknown_bare_word",
            "unknown name \"hevy\"",
            "import \"afkd\"; import \"svc:manual\"\nheavy :: queue { capacity 1 }\n\nsite :: service(manual) {\n  queue hevy\n  on_run proc(run: afkd.Run) {\n    $ make\n    _ = run\n  }\n}\n",
        ),
        main_case(
            "settings/unknown_word_near_a_constant",
            "unknown name \"LIMTI\"",
            "LIMIT :: 4\n\nheavy :: queue {\n  capacity LIMTI\n}\n",
        ),
        main_case(
            "settings/unknown_word_differing_in_case",
            "unknown name \"limit\"",
            "LIMIT :: 4\n\nheavy :: queue {\n  capacity limit\n}\n",
        ),
        // --- Services, agents and the daemon block ------------------------------------
        main_case(
            "settings/jail_sets_nothing",
            "sets none of network, read_only and read_write",
            "work_jail :: jail\n",
        ),
        main_case(
            "settings/agent_timeout",
            "timeout must be longer than 0s",
            "import \"ai:claude\"\nreviewer :: agent(claude) {\n  timeout 0s\n}\n",
        ),
        main_case(
            "settings/interval_every",
            "every must be longer than 0s",
            "import \"afkd\"; import \"svc:interval\"\nbusy :: service(interval) {\n  every 0s\n  on_run proc(run: afkd.Run) {\n    $ echo tick\n    _ = run\n  }\n}\n",
        ),
        main_case(
            "settings/interval_every_jitter",
            "every must be longer than 0s",
            "import \"afkd\"; import \"svc:interval\"\nbusy :: service(interval) {\n  every 0s~1s\n  on_run proc(run: afkd.Run) {\n    $ echo tick\n    _ = run\n  }\n}\n",
        ),
        main_case(
            "settings/unknown_timezone",
            "unknown timezone \"Europe/Olso\"",
            "import \"afkd\"; import \"svc:daily\"\nnightly :: service(daily) {\n  at       \"02:30\"\n  timezone \"Europe/Olso\"\n  on_run proc(run: afkd.Run) {\n    $ echo 夜\n    _ = run\n  }\n}\n",
        ),
        main_case(
            "settings/unknown_timezone_far",
            "unknown timezone \"Mars/Olympus\"",
            "import \"afkd\"; import \"svc:daily\"\nnightly :: service(daily) {\n  at       \"02:30\"\n  timezone \"Mars/Olympus\"\n  on_run proc(run: afkd.Run) {\n    $ echo 夜\n    _ = run\n  }\n}\n",
        ),
        main_case(
            "settings/trigger_format",
            "Invalid daily setting `at`: `25:00` is not a `HH:MM` time",
            "import \"afkd\"; import \"svc:daily\"\nnightly :: service(daily) {\n  at \"25:00\"\n  on_run proc(run: afkd.Run) {\n    $ echo 夜\n    _ = run\n  }\n}\n",
        )
        .bare("the message names the format the value must take"),
        main_case(
            "settings/priority_is_an_argument_of_the_queue",
            "priority is an argument of the queue, not a service setting",
            "import \"afkd\"; import \"svc:manual\"\nheavy :: queue { capacity 1 }\n\nsite :: service(manual) {\n  queue    heavy(weight=2)\n  priority High\n  on_run proc(run: afkd.Run) {\n    $ make\n    _ = run\n  }\n}\n",
        ),
        main_case(
            "settings/queue_weight_out_of_range",
            "weight must be 1 to 1000, not 0",
            "import \"afkd\"; import \"svc:manual\"\nheavy :: queue { capacity 1 }\n\nsite :: service(manual) {\n  queue heavy(priority=High, weight=0)\n  on_run proc(run: afkd.Run) {\n    $ make\n    _ = run\n  }\n}\n",
        )
        .bare("the message names the range the weight must be in"),
        main_case(
            "settings/description_empty",
            "description is empty",
            "import \"afkd\"; import \"svc:manual\"\nsite :: service(manual) {\n  description \"\"\n  on_run proc(run: afkd.Run) {\n    $ make\n    _ = run\n  }\n}\n",
        ),
        main_case(
            "settings/webhook_secret_empty",
            "setting `secret` must not be empty",
            "import \"afkd\"; import \"svc:webhook\"\nhook :: service(webhook) {\n  secret \"\"\n  on_run proc(run: afkd.Run, request: webhook.Request) {\n    $ make\n    _ = run\n    _ = request\n  }\n}\n",
        ),
        case(
            "settings/description_too_long",
            "characters long, over the 200 allowed",
            &[(D, &format!(
                "import \"afkd\"; import \"svc:manual\"\nsite :: service(manual) {{\n  description \"{}\"\n  on_run proc(run: afkd.Run) {{\n    $ make\n    _ = run\n  }}\n}}\n",
                "日本".repeat(101)
            ))],
        )
        .bare("the message names the limit"),
        main_case(
            "settings/description_control_character",
            "description holds the control character",
            "import \"afkd\"; import \"svc:manual\"\nsite :: service(manual) {\n  description \"builds\\tand ships ✓\"\n  on_run proc(run: afkd.Run) {\n    $ make\n    _ = run\n  }\n}\n",
        ),
        main_case(
            "settings/listen_needs_a_password",
            "listen needs a password",
            "daemon {\n  listen \"0.0.0.0:8788\"\n}\n",
        ),
        main_case(
            "settings/password_none",
            "password takes a str or nil, not none",
            "daemon {\n  listen   \"0.0.0.0:8788\"\n  password none\n}\n",
        ),
        main_case(
            "settings/password_nil_fallback",
            "a computed password cannot be nil",
            "import \"std:env\"\n\ndaemon {\n  listen   \"0.0.0.0:8788\"\n  password env.get(\"AFKD_PASSWORD\") ?? nil\n}\n",
        ),
        main_case(
            "settings/password_nil_at_load",
            "password is nil: AFKD_PASSWORD is unset",
            "import \"std:env\"\n\ndaemon {\n  listen   \"0.0.0.0:8788\"\n  password env.get(\"AFKD_PASSWORD\")\n}\n",
        ),
        main_case(
            "settings/password_empty",
            "password is empty",
            "daemon {\n  listen   \"0.0.0.0:8788\"\n  password \"\"\n}\n",
        ),
        main_case(
            "settings/no_main_kind",
            "marks no main agent kind",
            "import \"@test/kanban\"\n\nfixer :: kanban.agent()\n",
        )
        .installed(&[("@test/kanban", Provider)]),
        main_case(
            "settings/main_kind_spelled_out",
            "is the main kind of plugin kanban",
            "import \"@test/kanban\"; import \"afkd\"\n\nsite :: service(kanban.card) {\n  on_run proc(run: afkd.Run, card: kanban.Card) {\n    $ make\n    _ = run\n    _ = card\n  }\n}\n",
        )
        .installed(&[("@test/kanban", Provider)]),
        main_case(
            "settings/kind_of_the_other_role",
            "is an agent kind, not a service kind",
            "import \"@test/kanban\"; import \"afkd\"\n\nsite :: service(kanban.fast) {\n  on_run proc(run: afkd.Run) {\n    $ make\n    _ = run\n  }\n}\n",
        )
        .installed(&[("@test/kanban", Provider)]),
        main_case(
            "settings/unknown_plugin_kind",
            "unknown service kind \"kanban.prs\"",
            "import \"@test/kanban\"; import \"afkd\"\n\nsite :: service(kanban.prs) {\n  on_run proc(run: afkd.Run) {\n    $ make\n    _ = run\n  }\n}\n",
        )
        .installed(&[("@test/kanban", Provider)]),
        main_case(
            "settings/slot_gives_no_parameters",
            "too many parameters: on_start gives none",
            "import \"afkd\"; import \"svc:manual\"\nsite :: service(manual) {\n  on_start proc(run: afkd.Run) {\n    $ make\n    _ = run\n  }\n  on_run proc(run: afkd.Run) {\n    $ make\n    _ = run\n  }\n}\n",
        ),
        main_case(
            "settings/slot_too_many_parameters",
            "too many parameters: on_run under service(manual)",
            "import \"afkd\"; import \"svc:manual\"\nsite :: service(manual) {\n  on_run proc(run: afkd.Run, item: str) {\n    $ make\n    _ = run\n    _ = item\n  }\n}\n",
        ),
        main_case(
            "settings/slot_parameter_type",
            "is afkd.Run under service(manual), not str",
            "import \"svc:manual\"\nsite :: service(manual) {\n  on_run proc(run: str) {\n    $ make\n    _ = run\n  }\n}\n",
        ),
        main_case(
            "settings/slot_missing_parameters",
            "is missing parameter \"card\"",
            "import \"@test/kanban\"; import \"afkd\"\n\nsite :: service(kanban) {\n  board     \"https://kanban.example/b/1\"\n  api_key   \"k\"\n  token     \"t\"\n  pick_from \"Up for Grabs — 募集中\"\n  on_run proc(run: afkd.Run) {\n    $ make\n    _ = run\n  }\n}\n",
        )
        .installed(&[("@test/kanban", Provider)]),
        main_case(
            "settings/slot_run_before_the_run",
            "on_claim under service(kanban) takes no run",
            "import \"@test/kanban\"; import \"afkd\"\n\nsite :: service(kanban) {\n  board     \"https://kanban.example/b/1\"\n  api_key   \"k\"\n  token     \"t\"\n  pick_from \"Up for Grabs — 募集中\"\n  on_claim proc(run: afkd.Run, card: kanban.Card) {\n    _ = kanban.move_to(card, \"In Progress — 進行中\", at=Top)\n    _ = run\n  }\n  on_run proc(run: afkd.Run, card: kanban.Card) {\n    $ make\n    _ = run\n    _ = card\n  }\n}\n",
        )
        .installed(&[("@test/kanban", Provider)]),
        main_case(
            "settings/session_per_item",
            "session=Per_Item needs a trigger that claims work",
            "import \"afkd\"; import \"svc:daily\"; import \"ai:claude\"\ngroomer :: agent(claude) {\n  session Per_Item\n}\n\nnightly :: service(daily) {\n  at \"03:00\"\n  jail unconfined\n  on_run proc(run: afkd.Run) {\n    _ = ask groomer(\"groom the backlog — 整理\")\n    _ = run\n  }\n}\n",
        ),
        main_case(
            "settings/session_per_item_in_a_script",
            "session=Per_Item needs a trigger that claims work",
            "import \"ai:claude\"\ncoder :: agent(claude) {\n  session Per_Item\n}\n\nmain :: proc(args: list[str]) {\n  jailed unconfined {\n    _ = ask coder(\"remember the word «kiwi» — 覚えて\")\n  }\n  _ = args\n}\n",
        ),
        main_case(
            "settings/an_agent_with_no_jail",
            "an agent runs unconfined only when the config says so",
            "import \"afkd\"; import \"svc:manual\"; import \"ai:claude\"\ncoder :: agent(claude) {\n  session Shared\n}\n\nsite :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    _ = ask coder(\"review the diff — 差分\")\n    _ = run\n  }\n}\n",
        ),
        main_case(
            "settings/an_agent_with_no_jail_in_a_script",
            "an agent runs unconfined only when the config says so",
            "import \"ai:claude\"\ncoder :: agent(claude) {\n  session Shared\n}\n\nmain :: proc(args: list[str]) {\n  _ = ask coder(\"remember the word «kiwi» — 覚えて\")\n  _ = args\n}\n",
        ),
        main_case(
            "settings/plugin_setting_without_a_file",
            "missing required setting \"token\" for plugin @examples/web_ui",
            "LABEL :: \"日本\"\n",
        )
        .installed(&[("@examples/web_ui", Companion)]),
        // --- Settings files -----------------------------------------------------------
        case(
            "settings/plugin_config_file",
            "expected int, found str",
            &[
                (D, "LABEL :: \"日本\"\n"),
                (
                    "plugins/@examples/web_ui.afk",
                    "// the web UI — ウェブ\ntoken \"t\"\nport  \"8080\"\n",
                ),
            ],
        )
        .installed(&[("@examples/web_ui", Companion)]),
        config_case(
            "settings/cannot_interpolate",
            "cannot interpolate a list[int]",
            "token \"#{[ 1 ]}-ウェブ\"\n",
        ),
        config_case(
            "settings/env_default",
            "expected str, found int",
            "token env.get(\"WEB_UI_TOKEN\") ?? 3\n",
        ),
        config_case(
            "settings/coalesce_never_nil",
            "the left side of ?? is never nil",
            "token 5 ?? \"x\"\n",
        ),
        config_case(
            "settings/env_field",
            "std namespace env has no member \"WEB_UI_TOKEN\"",
            "token env.WEB_UI_TOKEN ?? \"x\"\n",
        ),
        config_case(
            "settings/not_a_literal",
            "a settings file value is a literal or env.get(…)",
            "token sh(\"pass show web-ui\")\n",
        ),
        config_case(
            "settings/nil_for_a_key_not_optional",
            "expected str, found nil",
            "token nil\n",
        ),
        config_case(
            "settings/nil_with_no_type",
            "nil has no type here",
            "token \"#{nil}-ウェブ\"\n",
        ),
        // --- Warnings -----------------------------------------------------------------
        main_case(
            "warn/queue_paused",
            "is paused at capacity 0",
            "heavy :: queue {\n  capacity 0\n}\n",
        ),
        main_case(
            "warn/unresolved_skill",
            "is not provided by an installed plugin",
            "import \"ai:claude\"\nreviewer :: agent(claude) {\n  skills \"review-日本\"\n}\n",
        ),
        main_case(
            "warn/weak_webhook_secret",
            "webhook secret is shorter than 32 characters",
            "import \"afkd\"; import \"svc:webhook\"\nhook :: service(webhook) {\n  secret \"短い\"\n  on_run proc(run: afkd.Run, request: webhook.Request) {\n    $ make\n    _ = run\n    _ = request\n  }\n}\n",
        ),
        main_case(
            "warn/pool_instances_without_claims",
            "adds runs, not capacity",
            "import \"afkd\"; import \"svc:manual\"\nsite :: service(manual) {\n  instances n(3)\n  on_run proc(run: afkd.Run) {\n    $ make\n    _ = run\n  }\n}\n",
        ),
        main_case(
            "warn/pool_instances_on_a_lane_of_capacity_one",
            "on a lane of capacity 1 never grows",
            "import \"@test/kanban\"; import \"afkd\"\n\nlane :: queue { capacity 1 }\n\nsite :: service(kanban) {\n  board     \"https://kanban.example/b/1\"\n  api_key   \"k\"\n  token     \"t\"\n  pick_from \"Up for Grabs — 募集中\"\n  queue     lane\n  instances n(3)\n  on_run proc(run: afkd.Run, card: kanban.Card) {\n    $ make\n    _ = run\n    _ = card\n  }\n}\n",
        )
        .installed(&[("@test/kanban", Provider)]),
        main_case(
            "warn/monthly_day",
            "never runs in a month shorter than 31 days",
            "import \"afkd\"; import \"svc:monthly\"\nreport :: service(monthly) {\n  day 31\n  at  \"09:00\"\n  on_run proc(run: afkd.Run) {\n    $ make report\n    _ = run\n  }\n}\n",
        ),
        main_case(
            "warn/work_dir_not_bound",
            "is not under a path the jail binds",
            "import \"afkd\"; import \"svc:manual\"\nwork_jail :: jail {\n  read_write \"/srv/ブログ\"\n}\n\nsite :: service(manual) {\n  work_dir \"/srv/api\"\n  jail     work_jail\n  on_run proc(run: afkd.Run) {\n    $ make\n    _ = run\n  }\n}\n",
        ),
        main_case(
            "warn/password_nil",
            "password nil binds the TCP endpoint unauthenticated",
            "daemon {\n  listen   \"0.0.0.0:8788\"\n  password nil\n}\n",
        ),
        main_case(
            "warn/struct_constant_body",
            "write DEV_TEAM as a settings body",
            "Team :: struct {\n  key: str,\n  labels: list[str],\n}\n\nDEV_TEAM :: Team{ key: \"DEV\", labels: [ \"基盤\" ] }\n",
        ),
        main_case(
            "check/an_unread_result",
            "is never used",
            "import \"std:git\"\ngo :: proc() {\n  git.fetch(\"origin\", \"日本/master\")\n}\n",
        ),
        main_case(
            "warn/unused_value",
            "is never used",
            "go :: proc(words: list[str]) {\n  len(words)\n}\n",
        ),
        main_case(
            "check/an_unread_local",
            "local `label` is never read",
            "go :: proc() {\n  label := \"日本 — 確認\"\n  $ echo done\n}\n",
        ),
        main_case(
            "warn/unused_parameter",
            "parameter `target` is never read",
            "ship :: proc(target: str, site: str) {\n  $ echo \"#{site} — 日本\"\n}\n",
        ),
        main_case(
            "warn/sh_duplicates_std",
            "this sh command duplicates fs.make_dir",
            "go :: proc() {\n  _ = sh(\"mkdir -p /srv/キャッシュ\")\n}\n",
        ),
        main_case(
            "warn/split_duplicates_lines",
            "str.split(…, \"\\n\") duplicates str.lines",
            "import \"std:str\"\n\ncount :: proc(message_text: str) -> int {\n  lines := str.split(message_text, \"\\n\")\n  len(lines)\n}\n",
        ),
        main_case(
            "warn/push_loop_map",
            "build names with list.map",
            "import \"std:list\"\n\ncount :: proc(labels: list[str]) -> int {\n  mut names: list[str] = [ ]\n  for label in labels {\n    list.push(mut names, \"#{label} ✓\")\n  }\n  len(names)\n}\n",
        ),
        main_case(
            "warn/push_loop_filter",
            "build kept with list.filter",
            "import \"std:list\"\n\ncount :: proc(labels: list[str]) -> int {\n  mut kept: list[str] = [ ]\n  for label in labels {\n    if len(label) > 3 {\n      list.push(mut kept, label)\n    }\n  }\n  len(kept)\n}\n",
        ),
        main_case(
            "warn/rebuilt_arm",
            "this arm gives back the value it took; write e => e",
            "release_tag :: proc(body: str) -> result[str, str] {\n  if body == \"\" {\n    Err(\"夜間 ✓\")\n  } else {\n    Ok(body)\n  }\n}\n\nversion :: proc(body: str) -> result[str, str] {\n  match release_tag(body) {\n    Err(e) => Err(e)\n    Ok(tag) => Ok(\"#{tag} — 日本\")\n  }\n}\n",
        ),
        main_case(
            "warn/sh_interpolation",
            "sh pastes #{branch} into the command unquoted",
            "go :: proc(branch: str) {\n  _ = sh(\"git checkout '日本 #{branch}' — 確認\", timeout=1h)\n}\n",
        ),
        main_case(
            "warn/sh_interpolation_in_a_backtick_string",
            "sh pastes #{dir} into the command unquoted",
            "go :: proc(dir: str) {\n  _ = sh(`\n    cd #{dir} && make — 日本\n    `\n  )\n}\n",
        ),
        main_case(
            "warn/sh_interpolation_in_a_local",
            "sh pastes #{dir} into the command unquoted",
            "go :: proc(dir: str) {\n  base := \"git -C #{dir}\"\n  line := \"#{base} status — 日本\"\n  _ = sh(line)\n}\n",
        ),
        main_case(
            "warn/code_after_match",
            "code after match never runs",
            "half :: proc(n: int) -> result[int, str] {\n  return Ok(n / 2)\n}\n\ngo :: proc(n: int) -> int {\n  match half(n) {\n    Ok(v) => return v\n    Err(e) => fail(\"半分 — #{e}\")\n  }\n  return 0\n}\n",
        ),
        main_case(
            "warn/code_after_fail",
            "code after fail(…) never runs",
            "go :: proc(card: str) {\n  fail(\"blocked — 日本 ✓\")\n  $ echo #{card}\n}\n",
        ),
        main_case(
            "warn/code_after_a_bang_call",
            "code after die(…) never runs",
            "die :: proc(msg: str) -> ! {\n  fail(msg)\n}\n\ngo :: proc(card: str) {\n  die(\"blocked — 日本 ✓\")\n  $ echo #{card}\n}\n",
        ),
        case(
            "warn/as_names_the_default",
            "renames nothing",
            &[
                (
                    D,
                    "import \"shared\" as shared\nimport \"std:int\"\nNOTE :: \"上限 #{int.to_str(shared.QUOTA)}\"\n",
                ),
                ("shared/q.afk", "QUOTA :: 3\n"),
            ],
        ),
        main_case(
            "warn/a_scripts_service_is_skipped",
            "tick is a service and is skipped when the file runs as a script",
            "import \"afkd\"; import \"svc:manual\"\n\nmain :: proc(_args: list[str]) {\n}\n\ntick :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    $ echo 日本\n    _ = run\n  }\n}\n",
        )
        .by_hand(),
        case(
            "warn/config_file_without_a_schema",
            "has no config schema",
            &[(D, "LABEL :: \"日本\"\n"), ("plugins/@local/quiet.afk", "volume 3\n")],
        )
        .installed(&[("@local/quiet", Companion)]),
        main_case(
            "warn/too_many_positionals",
            "takes 4 positional parameters",
            "import \"std:int\"; ship :: proc(target: str, site: str, names: list[str], counts: map[str, int]) {\n  $ echo \"#{target} → #{site} 日本\" #{int.to_str(len(names))} #{int.to_str(len(counts))}\n}\n",
        ),
        main_case(
            "warn/too_many_returns",
            "returns 3 values",
            "import \"std:bool\"; import \"std:int\"; measure :: proc(line: str) -> int, str, bool {\n  return len(line), \"日本 — #{line}\", line != \"\"\n}\n\nmain :: proc() {\n  size, text, filled := measure(\"naïve\")\n  $ echo #{int.to_str(size)} #{text} #{bool.to_str(filled)}\n}\n",
        ),
        main_case(
            "warn/too_many_lines",
            "is 101 lines long",
            &format!(
                "deploy :: proc(tag: str) {{\n{}}}\n",
                (0..101).fold(String::new(), |mut text, i| {
                    let _ = writeln!(text, "  $ echo \"steg {i}: #{{tag}} → 日本\"");
                    text
                })
            ),
        ),
        main_case(
            "warn/a_declaration_nothing_names",
            "list_phase_names is declared but never used",
            "// 夜間ビルド — 段階の名前\nlist_phase_names :: proc() -> list[str] {\n  [\"準備\", \"実行\"]\n}\n",
        )
        .linted(),
        main_case(
            "warn/a_needless_return",
            "this return is the body's last value",
            "import \"std:io\"\n\nphase_names :: proc() -> list[str] {\n  return [\"準備\", \"実行\"]\n}\n\nmain :: proc() {\n  for name in phase_names() {\n    io.println(name)\n  }\n}\n",
        )
        .linted(),
        main_case(
            "warn/an_import_nothing_names",
            "fs is imported but never used",
            "// 読み込み — nothing here reads a file\nimport \"std:fs\"\n\nmain :: proc() {\n  $ echo 日本\n}\n",
        )
        .linted(),
    ]
}

/// Where the golden lives.
fn golden_path() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/catalogue.txt")
}

#[test]
fn catalogue_matches_the_golden() {
    let mut actual = String::new();
    for case in cases() {
        let _ = writeln!(actual, "== {} ==", case.name);
        actual.push_str(&case.run().text);
    }
    let path = golden_path();
    let golden = fs::read_to_string(&path).unwrap_or_default();
    if actual == golden {
        return;
    }
    if std::env::var_os("AFKD_BLESS").is_some_and(|v| v == "1") {
        fs::write(&path, &actual).unwrap();
        return;
    }
    assert_eq!(
        actual,
        golden,
        "the catalogue changed; review the diff, then rerun with AFKD_BLESS=1 to rewrite {}",
        path.display()
    );
}

#[test]
fn every_error_says_what_to_do() {
    let mut problems = Vec::new();
    for case in cases() {
        let run = case.run();
        let Some(first) = run.diagnostics.first() else {
            problems.push(format!("{}: raises nothing", case.name));
            continue;
        };
        if !first.message.contains(case.expect) {
            problems.push(format!(
                "{}: the first diagnostic is not the one the case is for:\n{}",
                case.name, run.text
            ));
        }
        if case.bare.is_some() {
            continue;
        }
        for diagnostic in &run.diagnostics {
            let hinted = diagnostic.labels.iter().any(|l| l.kind == LabelKind::Hint);
            if diagnostic.severity == Severity::Error && !hinted {
                problems.push(format!(
                    "{}: an error with no hint, {:?}:\n{}",
                    case.name, diagnostic.message, run.text
                ));
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn the_reference_quotes_the_hints_a_missing_variable_gets() {
    // The reference's error lists (§5.2, §15.1) quote the hint of a call at load that fails
    // and of a computed password that is nil word for word, so each is read off what its case
    // renders, and a reworded hint fails here until its entry follows.
    const REFERENCE: &str = include_str!("../../../docs/language/reference.md");
    let cases = cases();
    let mut unquoted = Vec::new();
    for name in [
        "consts/proc_fails_at_load",
        "settings/password_nil_fallback",
    ] {
        let case = cases
            .iter()
            .find(|case| case.name == name)
            .unwrap_or_else(|| panic!("no case {name}"));
        let run = case.run();
        let first = run
            .diagnostics
            .first()
            .unwrap_or_else(|| panic!("{name} raises nothing"));
        let hints: Vec<&str> = first
            .labels
            .iter()
            .filter(|label| label.kind == LabelKind::Hint)
            .map(|label| label.message.as_str())
            .collect();
        let [hint] = hints[..] else {
            panic!("{name}: one hint, not {hints:?}");
        };
        let quoted = format!("Hint: `{hint}`");
        if !REFERENCE.contains(&quoted) {
            unquoted.push(format!("{name}: {quoted}"));
        }
    }
    assert!(
        unquoted.is_empty(),
        "docs/language/reference.md does not quote these hints:\n{}",
        unquoted.join("\n")
    );
}

/// Whether `line` prints a retired container word as a type: `List[`, `Map[` or `Result[`
/// where a word starts, or a bare `List` or `Map` straight after `found ` or `expected `,
/// an empty literal's type.
fn prints_a_retired_type_word(line: &str) -> bool {
    let bytes = line.as_bytes();
    let word_byte = |b: &u8| b.is_ascii_alphanumeric() || *b == b'_';
    ["List", "Map", "Result"].iter().any(|word| {
        line.match_indices(word).any(|(at, _)| {
            let end = at + word.len();
            let starts = at == 0 || !(word_byte(&bytes[at - 1]) || bytes[at - 1] == b'.');
            let bracketed = bytes.get(end) == Some(&b'[');
            let bare = *word != "Result"
                && ["found ", "expected "]
                    .iter()
                    .any(|before| line[..at].ends_with(before))
                && !bytes.get(end).is_some_and(word_byte);
            starts && (bracketed || bare)
        })
    })
}

#[test]
fn no_message_prints_a_retired_type_word() {
    let text = fs::read_to_string(golden_path()).unwrap();
    let tags = ["error: ", "warning: ", "note: ", "hint: "];
    let messages: Vec<&str> = text
        .lines()
        .filter(|line| tags.iter().any(|tag| line.contains(tag)))
        .collect();
    let retired: Vec<&str> = messages
        .iter()
        .copied()
        .filter(|line| prints_a_retired_type_word(line))
        .collect();
    assert!(
        retired.is_empty(),
        "messages that print a retired type word:\n{}",
        retired.join("\n")
    );
    for printed in ["found map", "list["] {
        assert!(
            messages.iter().any(|line| line.contains(printed)),
            "no message prints {printed:?}, so the scan read nothing it guards"
        );
    }
}

#[test]
fn a_retired_type_word_is_found_only_where_a_type_is_printed() {
    for line in [
        "error: expected List[str], found list[str]",
        "hint: type the local: x: Result[int, E] = f()",
        "error: expected Repo, found Map",
        "error: expected List, found int",
        "note: (Map[int])",
    ] {
        assert!(prints_a_retired_type_word(line), "{line:?} is missed");
    }
    for line in [
        "error: unknown type \"List\"",
        "hint: write map",
        "error: expected a list, map or str, found int",
        "error: expected Repo, found map",
        "error: unknown name \"MyList\"",
        "error: unknown type \"afkd.Result\"",
        "hint: read it with x.Map[k]",
        "error: expected Repo, found Maps",
        "hint: declare it as str, int, float, bool, an enum, a struct, or a list, map or optional of them",
    ] {
        assert!(!prints_a_retired_type_word(line), "{line:?} is found");
    }
}

/// Whether `text`, a message, hint or note, tells the reader a name changed (`X is Y now`,
/// `X is now Y`, `is gone`, `was split`, or a spelling called renamed, retired, moved, old,
/// earlier, former or no longer valid) rather than what is wrong as the language stands.
fn says_a_name_changed(text: &str) -> bool {
    let ends_on_now = text.match_indices(" now").any(|(at, word)| {
        let after = text[at + word.len()..].chars().next();
        matches!(after, None | Some(':' | ';' | ')'))
    });
    let phrases = [
        " is now ",
        " are now ",
        "is gone",
        "was split",
        "renamed",
        "retired",
        "moved to",
        "is in the svc collection",
        "old spelling",
        "old name",
        " of old",
        "earlier name",
        "former",
        "no longer",
        "used to",
        "was replaced",
        "replaced by",
    ];
    ends_on_now || phrases.iter().any(|phrase| text.contains(phrase))
}

/// The text after each `error:`, `warning:`, `note:`, `hint:` and `refused:` tag of `line`, a
/// golden line or a conformance annotation, each up to the next ` // ` marker.
fn told(line: &str) -> Vec<&str> {
    let tags = [
        "error: ",
        "warning: ",
        "note: ",
        "hint: ",
        "error-next: ",
        "warning-next: ",
        "refused: ",
    ];
    line.split(" // ")
        .flat_map(|part| {
            tags.iter()
                .filter_map(move |tag| part.find(tag).map(|at| &part[at + tag.len()..]))
                .take(1)
        })
        .collect()
}

/// Every file under `dir`, nested ones too, in path order.
fn files_under(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .expect("read dir")
        .map(|entry| entry.expect("a directory entry").path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            files_under(&path, out);
        } else {
            out.push(path);
        }
    }
}

#[test]
fn no_message_says_a_name_changed() {
    // No version of the language has been released, so no message tells the reader a name
    // was once another: it says what is wrong as the language stands, and the hint names
    // what was meant. Read over the golden and every conformance case's annotations.
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut sources = vec![golden_path()];
    files_under(&root.join("conformance"), &mut sources);
    files_under(&root.join("conformance_plugins"), &mut sources);
    let mut changed = Vec::new();
    let mut read = 0;
    for path in sources {
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        for (n, line) in text.lines().enumerate() {
            for said in told(line) {
                read += 1;
                if says_a_name_changed(said) {
                    let shown = path.strip_prefix(&root).unwrap_or(&path).display();
                    changed.push(format!("{shown}:{}: {said}", n + 1));
                }
            }
        }
    }
    assert!(
        read > 1000,
        "only {read} messages read, so the scan guards nothing"
    );
    assert!(
        changed.is_empty(),
        "{} message(s) say a name changed; say what is wrong now, with a hint that names \
         what was meant:\n{}",
        changed.len(),
        changed.join("\n")
    );
}

#[test]
fn a_changed_name_is_found_only_where_a_message_says_so() {
    for said in [
        "string is str now",
        "Ok is Ok now",
        "fs.read is now fs.read_file",
        "\"std:strconv\" is gone",
        "\"core:schedule\" was split so that each schedule kind is its own package",
        "\"core:cron\" is not a core package: service kind cron is in the svc collection",
        "declares setting `team` on kind `linear` with type `string`; `string` is `str` now: \
         write `str`",
        "the retired words Ok and Err",
    ] {
        assert!(says_a_name_changed(said), "{said:?} is missed");
    }
    for said in [
        "unknown type \"string\"",
        "write str",
        "call time.now in a slot",
        "its members are sleep, now, since, to_unix, from_unix, today, add, weekday, format, \
         parse and to_str",
        "time.now() cannot run at load",
        "std namespace fs has no member \"read\"",
        "\"List\" is read as the global type list and cannot be declared",
    ] {
        assert!(!says_a_name_changed(said), "{said:?} is found");
    }
    assert_eq!(
        told("x := 1 // error: a is b now // hint: write b // note: c"),
        vec!["a is b now", "write b", "c"]
    );
    assert_eq!(told("  hint: write str"), vec!["write str"]);
}

#[test]
fn case_names_are_unique() {
    let cases = cases();
    let mut names: Vec<&str> = cases.iter().map(|c| c.name).collect();
    names.sort_unstable();
    let before = names.len();
    names.dedup();
    assert_eq!(names.len(), before, "two cases share a name");
}

/// The diagnostic sites of the twenty-nine in-scope sources: each `Diagnostic::error(` and
/// `Diagnostic::warning(` in them. A new site needs a catalogue case, and then this bump.
///
/// One site raises more than one kind and is not catalogued whole: `Unread::diagnostic`
/// in package.rs raises the OS's own `cannot read the file: <error>`, uncatalogued since
/// its text is the OS's and an unreadable file cannot be made reliably when tests run as
/// root, and `the file is not UTF-8 text` and `file larger than 4 MiB`, which are
/// catalogued. Package.rs's `cannot read
/// the directory: <error>` is uncatalogued for the same reason; both are exempt from the
/// hint rule, since the message alone is the fix.
///
/// Three sites in schema.rs are guards no tree reaches, so they are uncatalogued and
/// exempt from the hint rule: `FileCx::settings` reads a settings file only once it
/// checked clean, so its `cannot read this value at load` and its two `a settings file
/// value is a literal or env.get(…)` for a jitter range and a slot cannot fire. The IR
/// builder's two sites in ir/build.rs are out of scope: it lowers only a program that
/// checked clean.
const SITES: usize = 541;

#[test]
fn the_catalogue_covers_every_site() {
    let sources = [
        include_str!("../src/lexer.rs"),
        include_str!("../src/parser.rs"),
        include_str!("../src/package.rs"),
        include_str!("../src/collection.rs"),
        include_str!("../src/resolve.rs"),
        include_str!("../src/resolve/alias.rs"),
        include_str!("../src/naming.rs"),
        include_str!("../src/positionals.rs"),
        include_str!("../src/returns.rs"),
        include_str!("../src/proc_lines.rs"),
        include_str!("../src/consts.rs"),
        include_str!("../src/consts/run.rs"),
        include_str!("../src/check.rs"),
        include_str!("../src/check/bound.rs"),
        include_str!("../src/check/generic.rs"),
        include_str!("../src/check/generic_struct.rs"),
        include_str!("../src/check/higher.rs"),
        include_str!("../src/check/instance.rs"),
        include_str!("../src/check/members.rs"),
        include_str!("../src/check/push_loop.rs"),
        include_str!("../src/check/rebuilt_arm.rs"),
        include_str!("../src/check/reply.rs"),
        include_str!("../src/check/settings.rs"),
        include_str!("../src/check/sh_interp.rs"),
        include_str!("../src/check/tools.rs"),
        include_str!("../src/check/value.rs"),
        include_str!("../src/schema.rs"),
        include_str!("../src/unused.rs"),
        include_str!("../src/needless_return.rs"),
    ];
    let sites: usize = sources
        .iter()
        .map(|src| {
            src.matches("Diagnostic::error(").count() + src.matches("Diagnostic::warning(").count()
        })
        .sum();
    assert_eq!(
        sites, SITES,
        "the diagnostic sites changed: give a new one a case in cases(), then update SITES"
    );
}

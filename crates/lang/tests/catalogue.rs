//! The catalogue: every diagnostic the lexer, parser, package loader and resolver raise
//! (lang-v2 §18.1, §18.2), each raised once by the smallest tree that shows it, rendered
//! into one golden, `catalogue.txt`, so a reviewer reads every message in one place and a
//! changed message shows up as a diff. `AFKD_BLESS=1 cargo test -p afkd-lang --test
//! catalogue` rewrites the golden.
//!
//! Alongside the golden, every error must say what to do: a `hint:` line, unless its case
//! is marked bare because the message alone is the fix. A drift guard counts the
//! diagnostic sites in the five sources, so a new one cannot land without its case.

mod support;

use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use afkd_lang::{
    load, resolve, Diagnostic, InstalledPlugin, LabelKind, LoadOptions, PluginShape, Severity,
};
use support::{config_dir, env_of, with_env};

/// The entry file every case's tree has.
const D: &str = "daemon.afkd";

/// One diagnostic kind, raised once.
struct Case {
    /// The `== name ==` header in the golden.
    name: &'static str,
    /// A piece of the headline the case exists for, which the first diagnostic it raises
    /// must carry, so a cascade or a fixture typo cannot stand in for it.
    expect: &'static str,
    /// The config tree, each file a `/`-separated path and its text.
    files: Vec<(&'static str, String)>,
    /// Files written after `files`, as bytes a `&str` cannot hold.
    raw: Vec<(&'static str, &'static [u8])>,
    /// The installed plugins, by install name and shape.
    installed: Vec<(&'static str, PluginShape)>,
    /// The daemon's environment.
    env: Vec<(&'static str, &'static str)>,
    /// Why its error carries no hint, when the message alone is the fix.
    bare: Option<&'static str>,
}

/// The case `name`, whose tree is `files`.
fn case(name: &'static str, expect: &'static str, files: &[(&'static str, &str)]) -> Case {
    Case {
        name,
        expect,
        files: files.iter().map(|(p, t)| (*p, t.to_string())).collect(),
        raw: Vec::new(),
        installed: Vec::new(),
        env: Vec::new(),
        bare: None,
    }
}

/// The case `name`, whose tree is the entry file `text` alone.
fn main_case(name: &'static str, expect: &'static str, text: &str) -> Case {
    case(name, expect, &[(D, text)])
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

    fn env(mut self, vars: &[(&'static str, &'static str)]) -> Self {
        self.env = vars.to_vec();
        self
    }

    fn bare(mut self, why: &'static str) -> Self {
        self.bare = Some(why);
        self
    }

    /// Writes the tree, then loads and resolves it: the plugins as installed, and every
    /// diagnostic, the loader's then the resolver's, each rendered.
    fn run(&self) -> Run {
        let files: Vec<(&str, &str)> = self.files.iter().map(|(p, t)| (*p, t.as_str())).collect();
        let dir = config_dir(&files);
        for (path, bytes) in &self.raw {
            let path = dir.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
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
        let program = load(
            &dir.path().join(D),
            &LoadOptions {
                installed: &installed,
            },
        );
        let env = env_of(&self.env);
        let resolved = resolve(&program, &with_env(&installed, &env));
        let diagnostics = program
            .diagnostics
            .iter()
            .chain(&resolved.diagnostics)
            .map(|d| d.diagnostic.clone())
            .collect();
        Run {
            text: program.render_diagnostics() + &resolved.render_diagnostics(&program),
            diagnostics,
        }
    }
}

/// What one case raised.
struct Run {
    /// Every diagnostic in the §18.1 text form, back to back.
    text: String,
    diagnostics: Vec<Diagnostic>,
}

/// Every in-scope diagnostic kind, in the order of the sources: lexer, parser, package
/// loader, resolver, naming.
fn cases() -> Vec<Case> {
    use PluginShape::{Companion, ConfPack, Provider};
    let deep = format!("X :: {}1\n", "-".repeat(129));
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
            "# a v1 comment\nX :: 1\n",
        ),
        main_case(
            "lexer/unterminated_block_comment",
            "unterminated block comment",
            "X :: 1\n/* never closed\n",
        ),
        main_case(
            "lexer/dollar_mid_line",
            "must start its own line",
            "go :: proc() {\n  if true { $ make }\n  }\n}\n",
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
        main_case("lexer/invalid_duration", "invalid duration", "X :: 5d\n"),
        main_case(
            "lexer/invalid_identifier",
            "invalid identifier",
            "café :: 1\n",
        ),
        main_case("lexer/dot_dot", "`..` is not an operator", "X :: 2m..3m\n"),
        main_case(
            "lexer/question_mark",
            "unexpected `?`",
            "A :: 1\nB :: 2\nX :: A ? B\n",
        ),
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
                ("plugins/@test/notes.afkd", "notify() {\n  $ echo hi\n}\n"),
            ],
        )
        .installed(&[("@test/notes", Companion)]),
        case(
            "parser/settings_file_has_no_imports",
            "has no imports",
            &[
                (D, "\n"),
                ("plugins/@test/notes.afkd", "import \"shared\"\n"),
            ],
        )
        .installed(&[("@test/notes", Companion)]),
        case(
            "parser/settings_file_declares_nothing",
            "declares nothing",
            &[(D, "\n"), ("plugins/@test/notes.afkd", "X :: 1\n")],
        )
        .installed(&[("@test/notes", Companion)]),
        main_case(
            "parser/range_out_of_place",
            "unexpected `..<`",
            "X :: 0..<3\n",
        ),
        main_case(
            "parser/jitter_out_of_place",
            "unexpected `to`",
            "X :: 1m to 2m\n",
        ),
        main_case(
            "parser/single_pipe",
            "unexpected `|`",
            "go :: proc(a: bool, b: bool) {\n  ready := a | b\n}\n",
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
            "found `to`",
            "to :: 1\n",
        ),
        main_case("parser/unmatched", "unmatched `}`", "}\nX :: 1\n"),
        main_case(
            "parser/missing_semicolon",
            "missing `;`",
            "site :: agent(claude) { model \"opus\" effort high }\n",
        ),
        main_case("parser/unclosed", "unclosed `[`", "X :: [1, 2\n"),
        main_case("parser/nesting_too_deep", "nesting too deep", &deep),
        case(
            "parser/import_after_a_declaration",
            "imports come before",
            &[(D, "X :: 1\nimport \"shared\"\n"), ("shared/q.afkd", "\n")],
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
        case(
            "parser/renamed_package_import",
            "cannot be renamed",
            &[(D, "import \"shared\" as s\n"), ("shared/q.afkd", "\n")],
        ),
        main_case(
            "parser/parameter_without_type",
            "needs a type or a default",
            "go :: proc(path) {\n}\n",
        ),
        main_case(
            "parser/struct_without_fields",
            "at least one field",
            "Repo :: struct {}\n",
        ),
        main_case(
            "parser/struct_field_default",
            "fields have no defaults",
            "Repo :: struct { url: string = \"x\" }\n",
        ),
        main_case(
            "parser/interpolated_choice",
            "a choice is a plain string",
            "X :: \"b\"\ngo :: proc(m: \"a\" | \"#{X}\") {\n}\n",
        ),
        main_case(
            "parser/lowercase_builtin_type",
            "unknown type `agent`",
            "go :: proc(a: agent) {\n}\n",
        ),
        main_case(
            "parser/daemon_in_template_for",
            "holds only declarations",
            "for k in [\"a\"] {\n  daemon {\n  }\n}\n",
        ),
        main_case(
            "parser/for_binds_three",
            "binds one or two names",
            "go :: proc() {\n  for a, b, c in [1] {\n  }\n}\n",
        ),
        main_case(
            "parser/setting_without_value",
            "has no value",
            "site :: agent(claude) {\n  model\n}\n",
        ),
        main_case(
            "parser/fail_without_string",
            "`fail` takes a string",
            "go :: proc() {\n  fail 1\n}\n",
        ),
        main_case(
            "parser/else_without_if",
            "`else` without `if`",
            "go :: proc() {\n  else {\n  }\n}\n",
        ),
        main_case(
            "parser/colon_eq_into_a_field",
            "declares a plain name",
            "go :: proc() {\n  m := {a: 1}\n  m.a := 2\n}\n",
        ),
        main_case(
            "parser/assign_to_a_call",
            "cannot assign to this expression",
            "go :: proc() {\n  len(\"a\") = 2\n}\n",
        ),
        main_case(
            "parser/else_on_the_next_line",
            "must follow `}` on the same line",
            "go :: proc(a: bool) {\n  if a {\n  }\n  else {\n  }\n}\n",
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
            "A :: 1\nB :: 2\nX :: \"#{A B}\"\n",
        ),
        // --- Packages -------------------------------------------------------------------
        main_case("package/not_utf8", "not UTF-8", "import \"apps\"\n")
            .raw("apps/bad.afkd", b"X :: 1\n// caf\xe9\n"),
        case(
            "package/missing_directory_near",
            "no package directory",
            &[(D, "import \"sharde\"\n"), ("shared/q.afkd", "\n")],
        ),
        case(
            "package/missing_directory",
            "no package directory",
            &[(D, "import \"nothing\"\n"), ("shared/q.afkd", "\n")],
        ),
        case(
            "package/no_afkd_file",
            "holds no .afkd file",
            &[
                (D, "import \"empty\"\n"),
                ("empty/README.md", "# 空\n"),
                ("shared/q.afkd", "\n"),
            ],
        ),
        case(
            "package/two_packages_one_name",
            "two packages named",
            &[
                (D, "import \"a/tools\"\nimport \"b/tools\"\n"),
                ("a/tools/x.afkd", "\n"),
                ("b/tools/x.afkd", "\n"),
            ],
        ),
        case(
            "package/conf_pack_and_directory_one_name",
            "two packages named",
            &[
                (D, "import \"tools\"\nimport \"@local/tools\"\n"),
                ("tools/x.afkd", "\n"),
                ("plugins/@local/tools/x.afkd", "\n"),
            ],
        )
        .installed(&[("@local/tools", ConfPack)]),
        case(
            "package/two_conf_packs_one_leaf",
            "two packages named",
            &[
                (D, "import \"@local/tools\"\nimport \"@acme/tools\"\n"),
                ("plugins/@local/tools/x.afkd", "\n"),
                ("plugins/@acme/tools/x.afkd", "\n"),
            ],
        )
        .installed(&[("@local/tools", ConfPack), ("@acme/tools", ConfPack)]),
        case(
            "package/conf_pack_named_main",
            "two packages named",
            &[
                (D, "import \"@local/main\"\n"),
                ("plugins/@local/main/x.afkd", "\n"),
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
        main_case(
            "package/companion_import",
            "cannot be imported",
            "import \"@examples/web_ui\"\n",
        )
        .installed(&[("@examples/web_ui", Companion)]),
        case(
            "package/self_import",
            "import cycle: apps -> apps",
            &[
                (D, "import \"apps\"\n"),
                ("apps/x.afkd", "import \"apps\"\n"),
            ],
        ),
        case(
            "package/import_cycle",
            "import cycle: apps -> shared -> apps",
            &[
                (D, "import \"apps\"\n"),
                ("apps/x.afkd", "import \"shared\"\n"),
                ("shared/x.afkd", "import \"apps\"\n"),
            ],
        ),
        case(
            "package/daemon_outside_main",
            "belongs in package main",
            &[(D, "import \"apps\"\n"), ("apps/x.afkd", "daemon {\n}\n")],
        ),
        main_case(
            "package/two_daemon_blocks",
            "only one `daemon` block",
            "daemon {\n}\ndaemon {\n}\n",
        ),
        case(
            "package/ignored_plugin_config",
            "so this file is ignored",
            &[(D, "\n"), ("plugins/@test/kanban.afkd", "board \"b\"\n")],
        )
        .installed(&[("@test/kanban", Provider)]),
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
            &[(D, "import \"My-Tools\"\n"), ("My-Tools/x.afkd", "\n")],
        ),
        case(
            "package/directory_reserved",
            "cannot be a package",
            &[(D, "import \"queue\"\n"), ("queue/x.afkd", "\n")],
        ),
        // --- Resolver -------------------------------------------------------------------
        main_case(
            "resolve/reserved_name",
            "is a reserved word and cannot be a name",
            "go :: proc() {\n  sh := 1\n}\n",
        ),
        main_case(
            "resolve/afkd_as_a_name",
            "is a reserved word and cannot be a name",
            "go :: proc() {\n  afkd := 1\n}\n",
        ),
        main_case(
            "resolve/discard_declared",
            "binds only in a for",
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
                ("shared/q.afkd", "\n"),
            ],
        ),
        main_case(
            "resolve/plugin_imported_twice",
            "is imported twice",
            "import \"@test/kanban\"\nimport \"@test/kanban\"\n",
        )
        .installed(&[("@test/kanban", Provider)]),
        main_case(
            "resolve/plugin_named_afkd",
            "no plugin may be named afkd",
            "import \"@acme/afkd\"\n",
        )
        .installed(&[("@acme/afkd", Provider)]),
        main_case(
            "resolve/as_without_a_clash",
            "is only for a leaf clash",
            "import \"@test/kanban\" as board\n",
        )
        .installed(&[("@test/kanban", Provider)]),
        main_case(
            "resolve/plugin_named_like_std",
            "is a std namespace",
            "import \"@test/git\"\n",
        )
        .installed(&[("@test/git", Provider)]),
        case(
            "resolve/plugin_named_like_a_package",
            "is also a package imported",
            &[
                (D, "import \"tools\"\nimport \"@test/tools\"\n"),
                ("tools/x.afkd", "\n"),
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
            "is both a top-level name",
            &[
                (D, "import \"shared\"\n\nshared :: queue\n"),
                ("shared/q.afkd", "\n"),
            ],
        ),
        main_case(
            "resolve/top_level_named_like_a_plugin",
            "is both a top-level name",
            "import \"@test/kanban\" as board\nimport \"@acme/kanban\"\n\nboard :: queue\n",
        )
        .installed(&[("@test/kanban", Provider), ("@acme/kanban", Provider)]),
        main_case(
            "resolve/struct_in_template_for",
            "a struct is declared at the top level",
            "for k in [\"a\"] {\n  Repo :: struct { url: string }\n}\n",
        ),
        main_case(
            "resolve/indexed_outside_for",
            "an indexed name is declared only inside",
            "PORTS[\"api\"] :: 8080\n",
        ),
        main_case(
            "resolve/unindexed_in_template_for",
            "declares only indexed names",
            "for k in [\"a\"] {\n  site :: queue\n}\n",
        ),
        case(
            "resolve/declared_twice",
            "is declared twice in package",
            &[
                (D, "import \"apps\"\n"),
                ("apps/a.afkd", "REPO :: \"/srv/a\"\n"),
                ("apps/b.afkd", "\nREPO :: \"/srv/b\"\n"),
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
                ("apps/a.afkd", "import \"shared\"\n"),
                ("shared/q.afkd", "Y :: 1\n"),
            ],
        ),
        case(
            "resolve/own_package_qualified",
            "unknown name \"apps\"",
            &[
                (D, "import \"apps\"\n"),
                ("apps/a.afkd", "Y :: 1\nX :: apps.Y\n"),
            ],
        ),
        main_case(
            "resolve/unknown_name_of_a_std_function",
            "unknown name \"svc\"",
            "go :: proc() {\n  svc.stop()\n}\n",
        ),
        case(
            "resolve/unknown_package_member",
            "has no name",
            &[
                (D, "import \"shared\"\n\nX :: shared.REPOO\n"),
                ("shared/q.afkd", "REPO :: 1\n"),
            ],
        ),
        main_case(
            "resolve/unknown_expansion",
            "has no expansion",
            "for k in [\"blog\", \"api\"] {\n  sites[k] :: queue\n}\nX :: sites.blgo\n",
        ),
        case(
            "resolve/package_as_a_value",
            "is not a value",
            &[
                (D, "import \"shared\"\n\nX :: shared\n"),
                ("shared/q.afkd", "\n"),
            ],
        ),
        main_case(
            "resolve/env_not_set",
            "environment variable HOME_DIR is not set",
            "X :: env.HOME_DIR\n",
        ),
        main_case(
            "resolve/env_empty",
            "environment variable HOME_DIR is empty",
            "X :: env.HOME_DIR\n",
        )
        .env(&[("HOME_DIR", "")]),
        main_case(
            "resolve/field_declared_twice",
            "field \"url\" is declared twice",
            "Repo :: struct { url: string, url: string }\n",
        ),
        main_case(
            "resolve/local_only_type_as_a_parameter",
            "cannot be a parameter or return type",
            "go :: proc(r: afkd.Result) {\n}\n",
        ),
        main_case(
            "resolve/primitive_literal",
            "int is not a struct",
            "X :: int{ a: 1 }\n",
        ),
        main_case(
            "resolve/unknown_type",
            "unknown type \"Rpo\"",
            "go :: proc(r: Rpo) {\n}\nRepo :: struct { url: string }\n",
        ),
        main_case(
            "resolve/scratch_dir_listed",
            "scratch dir is bound automatically",
            "jail :: sandbox {\n  read_write [ \"/srv/リポ\", run.scratch_dir ]\n}\n",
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
            "go :: proc(path: string, path: string) {\n}\n",
        ),
        main_case(
            "resolve/local_declared_twice",
            "is already declared in this block",
            "go :: proc() {\n  a := 1\n  a := 2\n}\n",
        ),
        main_case(
            "resolve/loop_variable_twice",
            "\"key\" is already declared",
            "go :: proc() {\n  for key, key in {a: 1} {\n  }\n}\n",
        ),
        main_case(
            "resolve/shadowing",
            "\"path\" is already declared",
            "go :: proc(path: string) {\n  if true {\n    path := \"x\"\n  }\n}\n",
        ),
        main_case(
            "resolve/unknown_kind",
            "unknown service kind",
            "site :: service(manul) {\n}\n",
        ),
        main_case(
            "resolve/struct_as_a_value",
            "is a type, not a value",
            "Repo :: struct { url: string }\nX :: Repo\n",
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
            "resolve/case_only_top_level",
            "differ only in case",
            "REPO :: 1\nRepo :: struct { url: string }\n",
        ),
        // --- Naming ---------------------------------------------------------------------
        main_case(
            "naming/constant",
            "is not UPPER_SNAKE",
            "Repo_Path :: \"/srv\"\n",
        ),
        main_case(
            "naming/type",
            "is not Ada_Case",
            "repo :: struct { url: string }\n",
        ),
        main_case(
            "naming/lower_snake",
            "is not lower_snake",
            "Go :: proc() {\n}\n",
        ),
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
fn case_names_are_unique() {
    let cases = cases();
    let mut names: Vec<&str> = cases.iter().map(|c| c.name).collect();
    names.sort_unstable();
    let before = names.len();
    names.dedup();
    assert_eq!(names.len(), before, "two cases share a name");
}

/// The diagnostic sites of the five in-scope sources: each `Diagnostic::error(` and
/// `Diagnostic::warning(` in them. A new site needs a catalogue case, and then this bump.
///
/// One site raises more than one kind and is not catalogued whole: `Unread::diagnostic`
/// in package.rs raises the OS's own `cannot read the file: <error>`, uncatalogued since
/// its text is the OS's and an unreadable file cannot be made reliably when tests run as
/// root, and `the file is not UTF-8 text`, which is catalogued. Package.rs's `cannot read
/// the directory: <error>` is uncatalogued for the same reason; both are exempt from the
/// hint rule, since the message alone is the fix.
const SITES: usize = 115;

#[test]
fn the_catalogue_covers_every_site() {
    let sources = [
        include_str!("../src/lexer.rs"),
        include_str!("../src/parser.rs"),
        include_str!("../src/package.rs"),
        include_str!("../src/resolve.rs"),
        include_str!("../src/naming.rs"),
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

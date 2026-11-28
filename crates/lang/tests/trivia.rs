//! The comments and blank lines the parser keeps (`ast::Trivia`): every comment of every
//! v2 file in the repo lands on exactly one node, each placement rule as a
//! `support::attachments` golden, the blank-line counts per gap, what is not a comment,
//! the raw text of `$` lines and backtick strings, the descriptions `///` lines give,
//! and a check that nothing past the parser reads a plain comment.

use std::fs;
use std::path::Path;

use afkd_lang::ast::{
    Block, Body, Decl, DeclValue, Else, Expr, ExprKind, File, ForIter, ForStmt, Item, ParallelBody,
    SettingValue, Stmt, StmtKind, StrKind, StrLit, Trivia,
};
use afkd_lang::{lex, parse, parse_settings, Span};

use crate::support::{
    self, attachments, build_ir, comments, config_dir, holders, provider, settings_attachments,
    settings_holders, typecheck, v2_files, Held, Holder,
};

const SELFDEV_ENV: [(&str, &str); 4] = [
    ("HOME", "/home/user"),
    ("KANBAN_API_KEY", "key"),
    ("KANBAN_TOKEN", "token"),
    ("GH_TOKEN", "ghp_x"),
];

/// Asserts `src` parses without an error, keeps each of its comments once, and keeps
/// its comments and blank lines as `expected` shows them.
#[track_caller]
fn assert_attached(src: &str, expected: &str) {
    let parsed = parse(src, support::agents());
    assert_eq!(support::parse_diagnostics(src), "", "for {src:?}");
    assert_each_comment_once(src, &holders(&parsed.file), "the source");
    assert_eq!(attachments(src), expected, "for {src:?}");
}

/// Asserts `holders` hold exactly the comments `lex` found in `src`, each once, its text
/// the source it came from, and no `end` has a trailing comment.
#[track_caller]
fn assert_each_comment_once(src: &str, holders: &[Holder<'_>], what: &str) {
    let attached = comments(holders);
    let spans: Vec<Span> = attached.iter().map(|a| a.comment.span).collect();
    assert_eq!(spans, lex(src).comments, "{what}: the tree's comments");
    for a in &attached {
        let span = a.comment.span;
        assert_eq!(a.comment.text, &src[span.start..span.end], "{what}");
    }
    for holder in holders {
        if holder.held == Held::End {
            assert!(
                holder.trivia.trailing().is_empty(),
                "{what}: a trailing end"
            );
        }
    }
}

#[test]
fn every_comment_in_every_v2_file_is_in_the_tree_once() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut files = Vec::new();
    v2_files(&root, &mut files);
    let found: Vec<String> = files
        .iter()
        .map(|path| {
            let rel = path.strip_prefix(&root).unwrap();
            rel.to_string_lossy().replace('\\', "/")
        })
        .collect();
    for expected in [
        "crates/app/assets/default-config.afk",
        "crates/lang/tests/fixtures/selfdev/selfdev/selfdev.afk",
        "crates/cli/tests/fixtures/v2/tools/tools.afk",
    ] {
        assert!(
            found.iter().any(|f| f == expected),
            "{expected} not in {found:?}"
        );
    }
    let mut total = 0;
    for (path, name) in files.iter().zip(&found) {
        let src = fs::read_to_string(path).unwrap();
        let parsed = parse(&src, support::agents());
        assert_eq!(parsed.diagnostics, [], "{name} parses clean");
        assert_each_comment_once(&src, &holders(&parsed.file), name);

        // Independent of the lexer's list: outside the tokens, the comments and a `#!`
        // line, the file is whitespace, so the lexer recorded every comment in it.
        let lexed = lex(&src);
        let mut covered = vec![false; src.len()];
        if src.starts_with("#!") {
            let end = src.find('\n').unwrap_or(src.len());
            covered[..end].fill(true);
        }
        let tokens = lexed.tokens.iter().map(|t| t.span);
        for span in tokens.chain(lexed.comments.iter().copied()) {
            covered[span.start..span.end].fill(true);
        }
        for (i, byte) in src.bytes().enumerate() {
            assert!(
                covered[i] || byte.is_ascii_whitespace(),
                "{name}: byte {i} ({:?}) is in no token and no comment",
                byte as char
            );
        }
        total += lexed.comments.len();
    }

    // Not vacuous: the seeded config's walkthrough is 254 comment lines, all in the tree.
    let seeded = fs::read_to_string(root.join("crates/app/assets/default-config.afk")).unwrap();
    assert_eq!(lex(&seeded).comments.len(), 254);
    assert_eq!(
        comments(&holders(&parse(&seeded, support::agents()).file)).len(),
        254
    );
    assert!(total > 254, "{total} comments over {found:?}");
}

#[test]
fn own_line_comments_lead_the_next_node() {
    let src = "\
// config for the 名前 🦀 board
// second header line
import \"shared\"

// the shared repo
REPO :: \"/srv/afkd\"

Repo :: struct {
  // where it is checked out
  path: str,
  /* its branch */
  branch: str,
}

work_jail :: jail {
  // no network for agents
  // (they fetch through git)
  network []
}

tidy :: proc(
  // the run to tidy
  run: afkd.Run,
) {
  // start clean
  $ git reset --hard
  sh(
    \"git\",
    // é: the flag
    \"clean\",
  )
  names := [
    // the first
    \"a\",
    \"b\",
  ]
  repos := {
    // é
    main: REPO,
  }
}
";
    assert_attached(
        src,
        r#"leading "import \"shared\"" <- "// config for the 名前 🦀 board" blank=0
leading "import \"shared\"" <- "// second header line" blank=0
leading "REPO :: \"/srv/afkd\"" <- "// the shared repo" blank=1
blank=1 "Repo :: struct {"
leading "path: str" <- "// where it is checked out" blank=0
leading "branch: str" <- "/* its branch */" blank=0
blank=1 "work_jail :: jail {"
leading "network []" <- "// no network for agents" blank=0
leading "network []" <- "// (they fetch through git)" blank=0
blank=1 "tidy :: proc("
leading "run: afkd.Run" <- "// the run to tidy" blank=0
leading "$ git reset --hard" <- "// start clean" blank=0
leading "\"clean\"" <- "// é: the flag" blank=0
leading "\"a\"" <- "// the first" blank=0
leading "main: REPO" <- "// é" blank=0
"#,
    );
}

#[test]
fn a_comment_after_code_trails_its_node() {
    let src = "\
import \"shared\" // the entry é

X :: 1 // one
heavy :: queue { capacity 2; } // capacity two
lanes :: queue {
  capacity 2; // parallel lanes
}

p :: proc() {
  m := {
    a: 1, // the a
    b: 2,
  }
  if m.a > 0 {
    m.b = 3
  } // after the if
  $ echo // shell text, not a comment
}
";
    assert_attached(
        src,
        r#"trailing "import \"shared\"" <- "// the entry é" blank=0
blank=1 "X :: 1"
trailing "X :: 1" <- "// one" blank=0
trailing "heavy :: queue { capacity 2; }" <- "// capacity two" blank=0
trailing "capacity 2" <- "// parallel lanes" blank=0
blank=1 "p :: proc() {"
trailing "a: 1" <- "// the a" blank=0
trailing "if m.a > 0 {" <- "// after the if" blank=0
"#,
    );
}

#[test]
fn a_comment_before_a_closing_brace_ends_the_block() {
    let src = "\
work_jail :: jail {
  network []
  // more settings to come
}
open :: jail {
  // none yet
}
Repo :: struct {
  path: str,
  // more fields to come
}
p :: proc() {
  x := 1
  // done
}
q :: proc() {
  // nothing yet
}
// the end of the file
// é🦀
";
    assert_attached(
        src,
        r#"end {"work_jail :: jail {"} <- "// more settings to come" blank=0
end {"open :: jail {"} <- "// none yet" blank=0
end {"Repo :: struct {"} <- "// more fields to come" blank=0
end {"p :: proc() {"} <- "// done" blank=0
end {"q :: proc() {"} <- "// nothing yet" blank=0
end <file> <- "// the end of the file" blank=0
end <file> <- "// é🦀" blank=0
"#,
    );

    let settings = "\
theme Dark
keys {
  // only quit
  quit [\"ctrl-q\"]
  // more keys
}
// the end of the settings
";
    let parsed = parse_settings(settings, support::agents());
    assert_eq!(parsed.diagnostics, []);
    assert_each_comment_once(settings, &settings_holders(&parsed.body), "settings");
    assert_eq!(
        settings_attachments(settings),
        r#"leading "quit [\"ctrl-q\"]" <- "// only quit" blank=0
end {"keys {"} <- "// more keys" blank=0
end <file> <- "// the end of the settings" blank=0
"#
    );
}

#[test]
fn comments_right_after_an_opener_lead_the_first_child() {
    let src = "\
p :: proc(ok: bool) {
  if ok { // why it holds
    a()
  }
  xs := [ // the list
    1,
  ]
}
";
    assert_attached(
        src,
        r#"leading "a()" <- "// why it holds" blank=0
leading "1" <- "// the list" blank=0
"#,
    );
}

#[test]
fn comments_before_a_list_closer_trail_the_last_item() {
    let src = "\
XS :: [
  1,
  2,
  // more later
]
YS :: [
  // none yet
]
p :: proc() {
  sh(
    \"git\",
    \"status\",
    // more flags later
  )
  r := Repo{
    path: \"/srv\",
    // é more fields
  }
}
";
    assert_attached(
        src,
        r#"trailing "2" <- "// more later" blank=0
trailing "[" <- "// none yet" blank=0
trailing "\"status\"" <- "// more flags later" blank=0
trailing "path: \"/srv\"" <- "// é more fields" blank=0
"#,
    );
}

#[test]
fn a_comment_inside_an_expression_trails_its_innermost_node() {
    let src = "X :: (a\n// before the operator\n+ b)\n";
    assert_attached(
        src,
        r#"trailing "a" <- "// before the operator" blank=0
"#,
    );
    let parsed = parse(src, support::agents());
    let Item::Decl(decl) = &parsed.file.items[0] else {
        panic!("a declaration");
    };
    let DeclValue::Const(paren) = &decl.value else {
        panic!("a constant");
    };
    let ExprKind::Paren(sum) = &paren.kind else {
        panic!("a parenthesised sum");
    };
    assert!(matches!(sum.kind, ExprKind::Binary { .. }));
    assert_eq!(sum.trivia.trailing()[0].text, "// before the operator");
    assert!(paren.trivia.is_empty());
}

#[test]
fn a_comment_between_the_steps_of_a_pipe_trails_the_step_before() {
    // A `|>` starting its line closes the step before it, so an own-line comment before
    // it trails that step's piped value, as one after the step on its line does.
    let src = "\
p :: proc() {
  n := lines[1]
    // trimmed first — 先に
    |> str.trim // then parsed
    |> int.from_str
}
";
    assert_attached(
        src,
        r#"trailing "lines[1]" <- "// trimmed first — 先に" blank=0
trailing "lines[1]" <- "// then parsed" blank=0
"#,
    );
    let parsed = parse(src, support::agents());
    let Item::Decl(decl) = &parsed.file.items[0] else {
        panic!("a declaration");
    };
    let DeclValue::Proc(proc) = &decl.value else {
        panic!("a proc");
    };
    let StmtKind::Let { value, .. } = &proc.body.stmts[0].kind else {
        panic!("a `:=`");
    };
    let ExprKind::Call { args, .. } = &value.kind else {
        panic!("a call");
    };
    assert_eq!(args[0].trivia.trailing()[0].text, "// then parsed");
    let ExprKind::Call { args, .. } = &args[0].value.kind else {
        panic!("a call");
    };
    assert_eq!(args[0].trivia.trailing()[0].text, "// trimmed first — 先に");
}

#[test]
fn block_comments() {
    let src = "\
X :: a /* mid-line */ + b
/* a comment
   /* nested é */
   over lines */
Y :: 1
";
    assert_attached(
        src,
        r#"trailing "a" <- "/* mid-line */" blank=0
leading "Y :: 1" <- "/* a comment\n   /* nested é */\n   over lines */" blank=0
"#,
    );

    let crlf = "// crlf é\r\nX :: 1 // one\r\n";
    assert_attached(
        crlf,
        r#"leading "X :: 1" <- "// crlf é" blank=0
trailing "X :: 1" <- "// one" blank=0
"#,
    );
}

#[test]
fn blank_lines_are_counted_per_gap() {
    let src = "\n\nA :: 1\n\nB :: 2\n\n\n\nC :: 3\n// c\n\n// d\n \t\r\n\n\nD :: 4\nE :: 5\n\n\n\n";
    assert_attached(
        src,
        r#"blank=2 "A :: 1"
blank=1 "B :: 2"
blank=3 "C :: 3"
leading "D :: 4" <- "// c" blank=0
leading "D :: 4" <- "// d" blank=1
blank=3 "D :: 4"
blank=3 <file>
"#,
    );
    let src = "p :: proc() {\n  x := 1\n\n\n  // done\n\n}\n";
    assert_attached(
        src,
        r#"end {"p :: proc() {"} <- "// done" blank=2
blank=1 {"p :: proc() {"}
"#,
    );

    // A node at the very start has none, and one starting mid-line has none; neither
    // holds anything.
    let parsed = parse("X :: 1\n", support::agents());
    let Item::Decl(decl) = &parsed.file.items[0] else {
        panic!("a declaration");
    };
    let DeclValue::Const(one) = &decl.value else {
        panic!("a constant");
    };
    assert!(one.trivia.is_empty());
    assert!(decl.trivia.is_empty());
    assert!(parsed.file.end.is_empty());
}

/// A file whose `///` lines describe declarations and their fields, top-level and local,
/// beside every comment that describes nothing.
const DESCRIBED: &str = "\
/// A file afkd found wrong.
///
///  Indented once more.
/// パス — ünï \t
Bad_File :: struct {
  /// Where it is, from the repo root.
  path: str,
  // Why it is wrong.
  reason: str,
  /// Set apart by a blank line.

  lines: map[str, int],
  /// A doc line, then a plain one.
  // plain
  owner: str,
  // plain, then a doc line
  /// Only this line.
  team: str,
  //// Four slashes.
  four: str,
  /* /// inside a block comment */
  block: str,
  late: bool, /// Trails late.
  next: bool,
}

/// How bad a finding is.
Level :: enum {
  /// Worth a look.
  Low,
  High,
  /// The gate said no: why, and the exit code.
  Failed(str, int),
}

// A plain comment only.
Plain :: struct { a: int }

/// A proc is described by its lines.
sweep :: proc() {
  /// A local row.
  Row :: struct {
    /// Its cell.
    cell: str,
  }
  /// A local mark.
  Mark :: enum { On, Off }
  $ true
}

/// A constant is described too.
LIMIT :: 3

Target :: schema {
  /// A schema field is described too.
  retries := 3,
}
";

#[test]
fn a_doc_comment_describes_the_struct_enum_or_field_below_it() {
    let parsed = parse(DESCRIBED, support::agents());
    assert_eq!(support::parse_diagnostics(DESCRIBED), "");
    assert_each_comment_once(DESCRIBED, &holders(&parsed.file), "the source");
    assert_eq!(
        support::tree(DESCRIBED),
        r#"Bad_File :: struct { path: str /// "Where it is, from the repo root.", reason: str, lines: map[str, int], owner: str, team: str /// "Only this line.", four: str, block: str, late: bool, next: bool } /// "A file afkd found wrong.\n\n Indented once more.\nパス — ünï"
Level :: enum { Low /// "Worth a look.", High, Failed(str, int) /// "The gate said no: why, and the exit code." } /// "How bad a finding is."
Plain :: struct { a: int }
sweep :: proc() /// "A proc is described by its lines."
  Row :: struct { cell: str /// "Its cell." } /// "A local row."
  Mark :: enum { On, Off } /// "A local mark."
  $ true
LIMIT :: 3 /// "A constant is described too."
Target :: schema { retries: <none> = 3 /// "A schema field is described too." }
"#
    );
}

#[test]
fn a_doc_comment_line_keeps_crlf_out() {
    let crlf = DESCRIBED.replace('\n', "\r\n");
    assert_eq!(support::tree(&crlf), support::tree(DESCRIBED));
}

#[test]
fn text_inside_strings_is_not_a_comment() {
    let src = "\
A :: \"// no\"
B :: \"#{ a /* no */ }\"
C :: ```
  // no
  /* no */
  ```
p :: proc() {
  $ echo // no /* no */
}
";
    let parsed = parse(src, support::agents());
    assert_eq!(lex(src).comments, Vec::<Span>::new());
    let holders = holders(&parsed.file);
    assert!(holders.iter().all(|h| h.trivia.leading().is_empty()));
    assert!(holders.iter().all(|h| h.trivia.trailing().is_empty()));
    assert_eq!(attachments(src), "");
}

#[test]
fn shell_lines_and_backtick_strings_keep_their_raw_text() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut files = Vec::new();
    v2_files(&root, &mut files);
    let mut seen = 0;
    for path in &files {
        let src = fs::read_to_string(path).unwrap();
        for lit in string_literals(&parse(&src, support::agents()).file) {
            let raw = &src[lit.span.start..lit.span.end];
            match lit.kind {
                // From the `$` to the end of its last line, a CRLF's `\r` left out.
                StrKind::Shell => {
                    assert!(raw.starts_with('$'), "{raw:?}");
                    let rest = &src[lit.span.end..];
                    assert!(
                        rest.is_empty() || rest.starts_with('\n') || rest.starts_with("\r\n"),
                        "{raw:?}"
                    );
                }
                // From the opening fence through the closing one, on a line of its own.
                StrKind::Fenced => {
                    let fence = &raw[..raw.len() - raw.trim_start_matches('`').len()];
                    let (_, closer) = raw.rsplit_once('\n').expect("a multi-line string");
                    assert_eq!(closer.trim_start(), fence, "{raw:?}");
                }
                StrKind::Quoted => continue,
            }
            seen += 1;
        }
    }
    assert!(seen > 10, "{seen} raw literals");

    // selfdev's continued `$` line: both lines, the `\` and the line break kept.
    let selfdev = include_str!("fixtures/selfdev/selfdev/selfdev.afk");
    let lines: Vec<&str> = selfdev.lines().collect();
    let first = lines
        .iter()
        .position(|line| line.trim_start().starts_with('$') && line.ends_with('\\'))
        .expect("a continued `$` line");
    let expected = format!("{}\n{}", lines[first].trim_start(), lines[first + 1]);
    let shell: Vec<&str> = string_literals(&parse(selfdev, support::agents()).file)
        .iter()
        .filter(|lit| lit.kind == StrKind::Shell)
        .map(|lit| &selfdev[lit.span.start..lit.span.end])
        .collect();
    assert!(
        shell.contains(&expected.as_str()),
        "{expected:?} in {shell:#?}"
    );

    let crlf = "p :: proc() {\r\n  $ echo hi // é\r\n}\r\n";
    let lits = string_literals(&parse(crlf, support::agents()).file);
    assert_eq!(
        &crlf[lits[0].span.start..lits[0].span.end],
        "$ echo hi // é"
    );
}

/// Every string-like literal in `file`'s tree, outside interpolations.
fn string_literals(file: &File) -> Vec<StrLit> {
    let mut out = Vec::new();
    for item in &file.items {
        lits_in_item(item, &mut out);
    }
    out
}

fn lits_in_body(body: &Body, out: &mut Vec<StrLit>) {
    for setting in &body.settings {
        match &setting.value {
            SettingValue::Expr(value) => lits_in_expr(value, out),
            SettingValue::Jitter { lo, hi, .. } => {
                lits_in_expr(lo, out);
                lits_in_expr(hi, out);
            }
            SettingValue::Block(code) => lits_in_block(code, out),
            SettingValue::Slot(slot) => lits_in_block(&slot.body, out),
            SettingValue::Body(inner) => lits_in_body(inner, out),
        }
    }
}
fn lits_in_block(block: &Block, out: &mut Vec<StrLit>) {
    for stmt in &block.stmts {
        lits_in_stmt(stmt, out);
    }
}
fn lits_in_stmt(stmt: &Stmt, out: &mut Vec<StrLit>) {
    match &stmt.kind {
        StmtKind::Shell(line) => out.push(line.command.clone()),
        StmtKind::Let { value, .. } | StmtKind::LetMany { value, .. } | StmtKind::Expr(value) => {
            lits_in_expr(value, out);
        }
        StmtKind::Return(values) => {
            for value in values {
                lits_in_expr(value, out);
            }
        }
        StmtKind::Assign { target, value, .. } => {
            lits_in_expr(target, out);
            lits_in_expr(value, out);
        }
        StmtKind::AssignMany { targets, value } => {
            for target in targets {
                lits_in_expr(target, out);
            }
            lits_in_expr(value, out);
        }
        StmtKind::If(stmt) => {
            let mut next = Some(stmt);
            while let Some(stmt) = next {
                lits_in_expr(&stmt.cond, out);
                lits_in_block(&stmt.then, out);
                next = match &stmt.else_ {
                    Some(Else::If(stmt)) => Some(stmt),
                    Some(Else::Block(code)) => {
                        lits_in_block(code, out);
                        None
                    }
                    None => None,
                };
            }
        }
        StmtKind::Match(stmt) => {
            lits_in_expr(&stmt.value, out);
            for arm in &stmt.arms {
                lits_in_stmt(&arm.body, out);
            }
        }
        StmtKind::For(stmt) => lits_in_for(stmt, out),
        StmtKind::Parallel {
            body: ParallelBody::For(stmt),
            ..
        } => lits_in_for(stmt, out),
        StmtKind::Parallel {
            body: ParallelBody::Block(code),
            ..
        }
        | StmtKind::Block(code) => lits_in_block(code, out),
        StmtKind::With { scope, body } => {
            lits_in_expr(scope, out);
            lits_in_block(body, out);
        }
        StmtKind::Jailed { jail, body } => {
            lits_in_expr(jail, out);
            lits_in_block(body, out);
        }
        StmtKind::Decl(decl) => lits_in_decl(decl, out),
        StmtKind::Break | StmtKind::Continue => {}
    }
}
fn lits_in_for(stmt: &ForStmt, out: &mut Vec<StrLit>) {
    match &stmt.head.iter {
        ForIter::Expr(value) => lits_in_expr(value, out),
        ForIter::Range { lo, hi } => {
            lits_in_expr(lo, out);
            lits_in_expr(hi, out);
        }
    }
    lits_in_block(&stmt.body, out);
}

fn lits_in_expr(e: &Expr, out: &mut Vec<StrLit>) {
    match &e.kind {
        ExprKind::Str(lit) => out.push(lit.clone()),
        ExprKind::Shell(line) => out.push(line.command.clone()),
        ExprKind::List(items) => items.iter().for_each(|item| lits_in_expr(item, out)),
        ExprKind::Map(entries) => entries.iter().for_each(|e| lits_in_expr(&e.value, out)),
        ExprKind::StructLit { fields, .. } => {
            for f in fields {
                lits_in_expr(&f.value, out);
            }
        }
        ExprKind::Call { callee, args } => {
            lits_in_expr(callee, out);
            for arg in args {
                lits_in_expr(&arg.value, out);
            }
        }
        ExprKind::Paren(inner) | ExprKind::Unary { operand: inner, .. } => lits_in_expr(inner, out),
        ExprKind::Binary { lhs, rhs, .. }
        | ExprKind::Index {
            base: lhs,
            index: rhs,
        } => {
            lits_in_expr(lhs, out);
            lits_in_expr(rhs, out);
        }
        ExprKind::Field { base, .. } => lits_in_expr(base, out),
        _ => {}
    }
}
fn lits_in_item(item: &Item, out: &mut Vec<StrLit>) {
    match item {
        Item::Decl(decl) => lits_in_decl(decl, out),
        Item::Daemon(daemon) => lits_in_body(&daemon.body, out),
        Item::Test(test) => lits_in_block(&test.body, out),
    }
}
fn lits_in_decl(decl: &Decl, out: &mut Vec<StrLit>) {
    match &decl.value {
        DeclValue::Const(value) => lits_in_expr(value, out),
        DeclValue::Def(def) => {
            def.call.iter().for_each(|c| lits_in_expr(c, out));
            def.body.iter().for_each(|b| lits_in_body(b, out));
        }
        DeclValue::Proc(proc) => lits_in_block(&proc.body, out),
        DeclValue::Struct(decl) => decl
            .fields
            .iter()
            .filter_map(|f| f.default.as_ref())
            .for_each(|d| lits_in_expr(d, out)),
        DeclValue::Schema(decl) => decl
            .fields
            .iter()
            .filter_map(|f| f.default.as_ref())
            .for_each(|d| lits_in_expr(d, out)),
        DeclValue::Instance(decl) => lits_in_body(&decl.body, out),
        DeclValue::Enum(_) | DeclValue::Alias(_) => {}
    }
}

#[test]
fn comments_change_nothing_after_parsing() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/selfdev");
    let written: Vec<(&str, String)> = ["daemon.afk", "shared/queues.afk", "selfdev/selfdev.afk"]
        .into_iter()
        .map(|name| (name, fs::read_to_string(root.join(name)).unwrap()))
        .collect();
    // Every comment byte but a line break blanked, so offsets and lines stay put.
    let blank = |src: &str| {
        let mut bytes = src.as_bytes().to_vec();
        for span in lex(src).comments {
            for byte in &mut bytes[span.start..span.end] {
                if *byte != b'\n' {
                    *byte = b' ';
                }
            }
        }
        String::from_utf8(bytes).unwrap()
    };
    let blanked: Vec<(&str, String)> = written
        .iter()
        .map(|(name, src)| (*name, blank(src)))
        .collect();
    assert!(written != blanked, "the fixture has comments");
    assert!(blanked.iter().all(|(_, src)| lex(src).comments.is_empty()));

    // One directory, rewritten in place, so every path the output names is the same.
    let dir = config_dir(&[]);
    let installed = [provider(dir.path(), "@test/kanban")];
    let run = |tree: &[(&str, String)]| {
        for (name, src) in tree {
            let path = dir.path().join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, src).unwrap();
        }
        let checked = typecheck(dir.path(), &installed, &SELFDEV_ENV);
        let ir = build_ir(dir.path(), &installed, &SELFDEV_ENV)
            .unwrap_or_else(|errors| panic!("expected a clean build, got:\n{errors}"));
        (checked, ir)
    };
    let (checked, ir) = run(&written);
    assert_eq!(checked, "");
    let (checked_blanked, ir_blanked) = run(&blanked);
    assert_eq!(checked_blanked, checked);
    assert_eq!(ir_blanked, ir);
}

/// Two `///` lines, wide and unicode.
const DOC: &str = "\
/// Where 日本 ✓ jobs run, however ｗｉｄｅ this line is, and how long it goes on.
/// A second line, 日本 ✓, as ｗｉｄｅ as the first, and so is this line.
";

/// What [`DOC`] describes.
const DOC_TEXT: &str =
    "Where 日本 ✓ jobs run, however ｗｉｄｅ this line is, and how long it goes on.\n\
A second line, 日本 ✓, as ｗｉｄｅ as the first, and so is this line.";

/// The declaration `src` makes named `name`, top-level or in a proc's block, after
/// asserting `src` parses without a diagnostic.
#[track_caller]
fn declaration(src: &str, name: &str) -> Decl {
    let parsed = parse(src, support::agents());
    assert_eq!(support::parse_diagnostics(src), "", "for {src:?}");
    let in_block = |block: &Block| {
        block.stmts.iter().find_map(|stmt| match &stmt.kind {
            StmtKind::Decl(decl) if decl.name.name == name => Some((**decl).clone()),
            _ => None,
        })
    };
    parsed
        .file
        .items
        .iter()
        .find_map(|item| match item {
            Item::Decl(decl) if decl.name.name == name => Some(decl.clone()),
            Item::Decl(decl) => match &decl.value {
                DeclValue::Proc(proc) => in_block(&proc.body),
                _ => None,
            },
            Item::Daemon(_) | Item::Test(_) => None,
        })
        .unwrap_or_else(|| panic!("no declaration {name} in {src:?}"))
}

/// The description of declaration `name` of `src`.
#[track_caller]
fn description_of(src: &str, name: &str) -> Option<String> {
    declaration(src, name).description
}

/// `text` with each line indented one level, as a proc's body holds it.
fn indented(text: &str) -> String {
    text.lines().flat_map(|line| ["  ", line, "\n"]).collect()
}

/// Asserts `decl`, a declaration named `name` written after `prelude`, reads [`DOC`] as its
/// description at the top level and in a proc's block.
#[track_caller]
fn assert_described_top_and_local(prelude: &str, decl: &str, name: &str) {
    let top = format!("{prelude}{DOC}{decl}\n");
    assert_eq!(
        description_of(&top, name).as_deref(),
        Some(DOC_TEXT),
        "at the top level of {top:?}"
    );
    let local = format!(
        "{prelude}holder :: proc() {{\n{}{}}}\n",
        indented(DOC),
        indented(decl)
    );
    assert_eq!(
        description_of(&local, name).as_deref(),
        Some(DOC_TEXT),
        "in the block of {local:?}"
    );
}

#[test]
fn a_constant_takes_a_description() {
    assert_described_top_and_local("", "LIMIT :: 3", "LIMIT");
}

#[test]
fn a_proc_takes_its_summary_as_its_description() {
    assert_described_top_and_local("", "run :: proc() { }", "run");
    let described = "\
/// Where 日本 ✓ jobs run, however ｗｉｄｅ this line is,
/// and how long it goes on.
///
/// Parameters:
///   host : The host, ｗｉｄｅ as it is,
///          and 日本 ✓.
///
/// Returns the 日本 ✓ jobs.
run :: proc(host: str) -> int { 1 }
";
    let summary = "Where 日本 ✓ jobs run, however ｗｉｄｅ this line is,\nand how long it goes on.";
    assert_eq!(
        description_of(described, "run").as_deref(),
        Some(summary),
        "at the top level"
    );
    let local = format!("holder :: proc() {{\n{}}}\n", indented(described));
    assert_eq!(
        description_of(&local, "run").as_deref(),
        Some(summary),
        "in a proc's block"
    );
    assert_eq!(description_of("run :: proc() { }\n", "run"), None);
}

#[test]
fn a_schema_and_its_fields_and_slots_take_descriptions() {
    let schema = "\
Target :: schema {
  /// The host.
  /// 日本 ✓ kept as text, ｗｉｄｅ as it is.
  host: str,
  // not a description
  retries := 3,
  /// What runs when it is done.
  on_done: proc(),
  /// Set apart.

  plain: int = 1,
  /// 日本 ✓
  pick: proc(hosts: list[str]) -> str,
}";
    assert_described_top_and_local("", schema, "Target");
    let fields = |src: &str| -> Vec<(String, Option<String>)> {
        let DeclValue::Schema(decl) = declaration(src, "Target").value else {
            panic!("a schema in {src:?}");
        };
        decl.fields
            .into_iter()
            .map(|field| (field.name.name, field.description))
            .collect()
    };
    let expected = [
        (
            "host",
            Some("The host.\n日本 ✓ kept as text, ｗｉｄｅ as it is."),
        ),
        ("retries", None),
        ("on_done", Some("What runs when it is done.")),
        ("plain", None),
        ("pick", Some("日本 ✓")),
    ]
    .map(|(name, text)| (name.to_owned(), text.map(str::to_owned)));
    assert_eq!(fields(&format!("{schema}\n")), expected);
    let local = format!("holder :: proc() {{\n{}}}\n", indented(schema));
    assert_eq!(fields(&local), expected);
    // A `:=` field reads its description as a field with a type does.
    let walked = "Target :: schema {\n  /// Tries.\n  retries := 3,\n}\n";
    let DeclValue::Schema(decl) = declaration(walked, "Target").value else {
        panic!("a schema");
    };
    assert_eq!(decl.fields[0].description.as_deref(), Some("Tries."));
}

#[test]
fn a_schema_instance_takes_a_description() {
    assert_described_top_and_local(
        "Target :: schema { host: str }\n\n",
        "staging :: Target {\n  host \"staging.example.com\"\n}",
        "staging",
    );
}

#[test]
fn a_queue_takes_a_description() {
    assert_described_top_and_local("", "heavy :: queue { capacity 2 }", "heavy");
}

#[test]
fn a_jail_takes_a_description() {
    assert_described_top_and_local(
        "",
        "work_jail :: jail {\n  read_only \"/usr\"\n}",
        "work_jail",
    );
}

#[test]
fn an_agent_block_takes_a_description() {
    assert_described_top_and_local(
        "import \"ai:claude\"\n\n",
        "builder :: agent(claude) {\n  model \"opus\"\n}",
        "builder",
    );
}

#[test]
fn an_agent_made_by_a_call_takes_a_description() {
    assert_described_top_and_local(
        "import \"ai:claude\"\n\n",
        "reviewer :: claude.agent(model=\"opus\")",
        "reviewer",
    );
}

#[test]
fn a_service_takes_a_description() {
    let service = "\
nightly :: service(manual) {
  description \"Shown by the dashboard\"
  on_run proc(run) {
    $ true
  }
}";
    assert_described_top_and_local("import \"svc:manual\"\n\n", service, "nightly");
    // The `description` setting is a setting, not the `///` description.
    let plain = format!("import \"svc:manual\"\n\n{service}\n");
    assert_eq!(description_of(&plain, "nightly"), None);
}

/// Asserts `///` above what `src` holds is a plain comment: `held` finds the trivia of the
/// node it leads in the parsed file, whose leading comments are exactly `comments`.
#[track_caller]
fn assert_plain_comment(src: &str, comments: &[&str], held: impl Fn(&File) -> &Trivia) {
    let parsed = parse(src, support::agents());
    assert_eq!(support::parse_diagnostics(src), "", "for {src:?}");
    let texts: Vec<&str> = held(&parsed.file)
        .leading()
        .iter()
        .map(|comment| comment.text.as_str())
        .collect();
    assert_eq!(texts, comments, "for {src:?}");
}

#[test]
fn a_doc_comment_is_a_plain_comment_above_anything_that_is_no_declaration() {
    // Above a statement.
    let src = "p :: proc() {\n  /// x\n  y := 1\n}\n";
    assert_plain_comment(src, &["/// x"], |file| {
        let Item::Decl(decl) = &file.items[0] else {
            panic!("a declaration");
        };
        let DeclValue::Proc(proc) = &decl.value else {
            panic!("a proc");
        };
        &proc.body.stmts[0].trivia
    });
    assert_eq!(description_of(src, "p"), None);

    // Above an import.
    assert_plain_comment("/// x\nimport \"std:fs\"\n", &["/// x"], |file| {
        &file.imports[0].trivia
    });

    // Above a setting inside a service's body.
    let src = "\
import \"svc:manual\"

s :: service(manual) {
  /// x
  description \"d\"
  on_run proc(run) { }
}
";
    assert_plain_comment(src, &["/// x"], |file| {
        let Item::Decl(decl) = &file.items[0] else {
            panic!("a declaration");
        };
        let DeclValue::Def(def) = &decl.value else {
            panic!("a service");
        };
        &def.body.as_ref().expect("a body").settings[0].trivia
    });
    assert_eq!(description_of(src, "s"), None);

    // Above the `daemon` block.
    let src = "/// x\ndaemon {\n  state_dir \"d\"\n}\n";
    assert_plain_comment(src, &["/// x"], |file| {
        let Item::Daemon(daemon) = &file.items[0] else {
            panic!("the daemon block");
        };
        &daemon.trivia
    });

    // A `////` line above a constant, and a blank line between `///` lines and one.
    for (src, comments) in [
        ("//// x\nA :: 1\n", &["//// x"][..]),
        ("/// x\n/// y\n\nA :: 1\n", &["/// x", "/// y"][..]),
    ] {
        assert_plain_comment(src, comments, |file| {
            let Item::Decl(decl) = &file.items[0] else {
                panic!("a declaration");
            };
            &decl.trivia
        });
        assert_eq!(description_of(src, "A"), None, "for {src:?}");
    }
}

/// The description of the file `src`, after asserting it parses without a diagnostic.
#[track_caller]
fn file_description(src: &str) -> Option<String> {
    let parsed = parse(src, support::agents());
    assert_eq!(support::parse_diagnostics(src), "", "for {src:?}");
    parsed.file.description
}

#[test]
fn a_leading_doc_block_with_a_blank_line_after_it_describes_the_file() {
    for first in ["import \"std:fs\"\n", "LIMIT :: 3\n"] {
        let src = format!("{DOC}\n{first}");
        assert_eq!(
            file_description(&src).as_deref(),
            Some(DOC_TEXT),
            "for {src:?}"
        );
        let crlf = src.replace('\n', "\r\n");
        assert_eq!(
            file_description(&crlf).as_deref(),
            Some(DOC_TEXT),
            "for {crlf:?}"
        );
    }
    let src = format!("{DOC}\nLIMIT :: 3\n");
    assert_eq!(description_of(&src, "LIMIT"), None);
}

#[test]
fn a_blank_line_before_the_first_nodes_own_comments_ends_the_file_description() {
    let src = "/// a\n\n/// b\nX :: 1\n";
    assert_eq!(file_description(src).as_deref(), Some("a"));
    assert_eq!(description_of(src, "X").as_deref(), Some("b"));

    let src = "/// a\n\n// b\nimport \"std:fs\"\n";
    assert_eq!(file_description(src).as_deref(), Some("a"));
}

#[test]
fn a_leading_doc_block_without_a_blank_line_after_it_is_read_as_before() {
    let src = "/// a\n/// b\nX :: 1\n";
    assert_eq!(file_description(src), None);
    assert_eq!(description_of(src, "X").as_deref(), Some("a\nb"));

    let src = "/// a\nimport \"std:fs\"\n";
    assert_eq!(file_description(src), None);
    assert_plain_comment(src, &["/// a"], |file| &file.imports[0].trivia);
}

#[test]
fn anything_but_a_doc_block_and_a_blank_line_gives_the_file_no_description() {
    for src in [
        "/// a\n// b\n\nX :: 1\n",
        "//// a\n\nX :: 1\n",
        "// a\n\nX :: 1\n",
        "// a\n\nimport \"std:fs\"\n",
        "/// a\n/// b\n",
        "/// a\n\n",
        "",
    ] {
        assert_eq!(file_description(src), None, "for {src:?}");
    }
}

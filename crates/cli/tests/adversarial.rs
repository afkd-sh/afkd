//! The adversarial corpus: hostile and broken config, each case run through the real
//! `afkd validate` as a child process held to CPU time, a looser wall-clock backstop and
//! an address space, so a panic, a hang or a blow-up fails its case and not this test.
//!
//! A case is committed or generated. A committed case sits in
//! `crates/lang/tests/conformance/adversarial/<topic>/` in the conformance suite's format
//! (`crates/lang/tests/conformance.rs`): a `.afk` file or a package directory, its first
//! line `// case: check` or `// case: fail`, its markers naming the diagnostics it
//! expects, and a `// skip:` line where an issue owns the fix. The lang crate's runners
//! leave that folder out; its `fuzz/` topic holds the inputs the lang crate's fuzzer
//! (`crates/lang/tests/fuzz.rs`) found. Every input a committed file should not hold — bytes that
//! are not UTF-8 text, invisible characters, a file of megabytes, a tree of thousands of
//! files, a symlink — is generated here instead, by [`generated`], and named
//! `<topic>/<name>` the same way.
//!
//! Each case is written fresh into an empty directory, then checked twice, by
//! `afkd validate --log-format=json` and by `afkd validate`, with nothing in the
//! environment but an empty `HOME` and a `PATH`. The JSON run is held to the errors the case
//! expects, every diagnostic claimed, so a warning it printed would be unclaimed. The text run
//! must exit as the JSON run did and print each file's errors as it counted them: the first
//! [`CAP`], then one `... and N more in <file>` line for the rest. A case whose markers name
//! warnings, which are `afkd lint` findings, is checked a third time, by
//! `afkd lint --log-format=json`, held to those. A skipped case may miss either way, abort or
//! time out included, but one that passes must lose its skip line.
//!
//! A run that ends on its own must also keep half its CPU bound spare: CPU time grows on a
//! loaded host (shared caches, SMT siblings), so a case that only just fits flakes, and a
//! quadratic pass blows far past either line. A case that fills a whole file with nested
//! literals is held to [`FULL_FILE_BOUNDS`], so it keeps that half spare under load and still
//! catches a quadratic pass at the largest size a file can be.
//!
//! The limits are pinned here by value, not read from the code they bound:
//! [`CAP`] diagnostics printed per file, [`FILE_LIMIT`] bytes per file, [`IMPORT_DEPTH`]
//! imports from `main`, the parser's nesting bound, [`NESTING`], the values a
//! constant's value holds, [`VALUES`], and the values a load's constants read, [`READS`].

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, Read};
use std::mem;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use afkd_lang::Severity;
use cases::{Kind, Marker, Part, ADVERSARIAL, ROOT, SHOWN_ROOT};

#[path = "../../lang/tests/conformance_cases.rs"]
mod cases;

/// The bounds one run is held to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Bounds {
    /// The CPU time it gets, user and system, in whole seconds as `RLIMIT_CPU` counts. This
    /// is the bound that catches a quadratic pass: on a shared host the wall clock measures
    /// the host's load, and CPU time the compiler's own work. A run that ends on its own
    /// still fails past half of it, by [`past_headroom`].
    cpu: Duration,
    /// The wall clock it gets: a backstop for a child that hangs without spending CPU,
    /// far past what `cpu` takes on a loaded host.
    wall: Duration,
}

/// The bounds of every `afkd validate` but a case held to its own: 5 s of CPU time, and 60 s
/// of wall clock.
const BOUNDS: Bounds = Bounds {
    cpu: Duration::from_secs(5),
    wall: Duration::from_secs(60),
};

/// The bounds of a case that fills a whole file with literals nested 100 deep: 10 s of CPU
/// time, and 60 s of wall clock. Such a case takes 1.6 to 1.9 s of CPU on an 8-core host at
/// its usual load, and more as the host's load grows: that leaves little of half of
/// [`BOUNDS`] spare, and plenty of half of this. A pass quadratic in the file's million
/// literals runs far past it.
const FULL_FILE_BOUNDS: Bounds = Bounds {
    cpu: Duration::from_secs(10),
    wall: Duration::from_secs(60),
};

/// The address space one `afkd validate` gets: 1 GiB.
const ADDRESS_SPACE: libc::rlim_t = 1 << 30;

/// The errors the text form prints per file before its `... and N more` line (§18.1).
const CAP: usize = 200;

/// The largest file afkd reads, in bytes: 4 MiB (§2.1).
const FILE_LIMIT: usize = 4 * 1024 * 1024;

/// The deepest package that loads, in imports from `main` (§3.4).
const IMPORT_DEPTH: usize = 64;

/// How deep brackets, blocks, bodies, operator chains and interpolations nest, and a
/// constant's value.
const NESTING: usize = 256;

/// The most values a constant's value holds (§4.1).
const VALUES: usize = 100_000;

/// The most values a load's constants read in all, each read counted whole (§4.1).
const READS: usize = 400_000;

/// The entry file of every case's tree.
const ENTRY: &str = "daemon.afk";

/// One case: its name, its tree, what it expects, and its skip.
struct Adversary {
    /// `<topic>/<name>`, as a failure shows it.
    name: String,
    /// Each file as a `/`-separated path from the config root and its bytes. A path under
    /// `../outside/` lies outside the root, beside it.
    files: Vec<(String, Vec<u8>)>,
    /// Each symlink as a path from the config root and its target.
    links: Vec<(String, String)>,
    expect: Expect,
    /// The issue that owns its fix, and why.
    skip: Option<String>,
    /// The bounds each of its runs is held to.
    bounds: Bounds,
}

/// What a case's JSON run must report.
enum Expect {
    /// No diagnostic, warnings included, and exit 0.
    Clean,
    /// Exactly the diagnostics these markers name, each in its file.
    Marked(Vec<(String, Marker)>),
    /// `count` errors in `file`, each carrying `message`, and nothing else.
    Errors {
        file: String,
        count: usize,
        message: String,
    },
}

impl Adversary {
    fn new(name: &str, files: Vec<(String, Vec<u8>)>, expect: Expect) -> Self {
        Self {
            name: name.to_owned(),
            files,
            links: Vec::new(),
            expect,
            skip: None,
            bounds: BOUNDS,
        }
    }

    fn link(mut self, path: &str, target: &str) -> Self {
        self.links.push((path.to_owned(), target.to_owned()));
        self
    }

    fn held_to(mut self, bounds: Bounds) -> Self {
        self.bounds = bounds;
        self
    }
}

/// A tree of the entry file alone, holding `bytes`.
fn entry(bytes: impl Into<Vec<u8>>) -> Vec<(String, Vec<u8>)> {
    vec![(ENTRY.to_owned(), bytes.into())]
}

/// The tree of `files`, each a path and its bytes.
fn tree<B: Into<Vec<u8>>>(files: impl IntoIterator<Item = (String, B)>) -> Vec<(String, Vec<u8>)> {
    files
        .into_iter()
        .map(|(path, bytes)| (path, bytes.into()))
        .collect()
}

/// Exactly these errors, each `(file, line, a piece of its message)`.
fn errors(expected: &[(&str, usize, &str)]) -> Expect {
    Expect::Marked(
        expected
            .iter()
            .map(|&(file, line, message)| (file.to_owned(), error(line, message)))
            .collect(),
    )
}

/// An error marker at `line` naming `message`.
fn error(line: usize, message: &str) -> Marker {
    Marker {
        line,
        severity: Severity::Error,
        message: message.to_owned(),
        labels: Vec::new(),
    }
}

/// A warning marker at `line` naming `message`.
fn warning(line: usize, message: &str) -> Marker {
    Marker {
        line,
        severity: Severity::Warning,
        message: message.to_owned(),
        labels: Vec::new(),
    }
}

// --- The committed cases --------------------------------------------------------------------

/// Every committed case, in path order, or why one could not be read.
fn committed() -> Vec<Result<Adversary, String>> {
    let root = Path::new(ROOT);
    let sorted = |dir: &Path| -> Vec<_> {
        let mut paths: Vec<_> = fs::read_dir(dir)
            .unwrap_or_else(|err| panic!("{}: {err}", dir.display()))
            .map(|entry| entry.expect("a directory entry").path())
            .collect();
        paths.sort();
        paths
    };
    let mut read = Vec::new();
    for topic in sorted(&root.join(ADVERSARIAL)) {
        for path in sorted(&topic) {
            read.push(cases::case(root, &path).and_then(adversary));
        }
    }
    read
}

/// The committed `case` as a run here takes it.
fn adversary(case: cases::Case) -> Result<Adversary, String> {
    let name = case
        .shown
        .strip_prefix(&format!("{SHOWN_ROOT}/{ADVERSARIAL}/"))
        .expect("an adversarial case sits in its folder")
        .to_owned();
    let refuse = |why: &str| Err(format!("{}: {why}", case.shown));
    if case.kind == Kind::Run {
        return refuse("an adversarial case is a check or a fail case: it is only validated");
    }
    if !case.plugins.is_empty() || !case.env.is_empty() {
        return refuse("an adversarial case installs no plugin and sets no variable");
    }
    let mut marked = Vec::new();
    for (path, text) in &case.files {
        let markers = cases::markers(text).map_err(|problems| {
            let (line, problem) = &problems[0];
            format!("{}:{line}: {problem}", case.shown_path(path))
        })?;
        marked.extend(markers.into_iter().map(|marker| (path.clone(), marker)));
    }
    let expect = match case.kind {
        Kind::Check if marked.is_empty() => Expect::Clean,
        Kind::Check => return refuse("a check case carries a marker"),
        _ if marked.is_empty() => return refuse("a fail case carries no marker"),
        _ => Expect::Marked(marked),
    };
    Ok(Adversary {
        name,
        files: case
            .files
            .into_iter()
            .map(|(path, text)| (path, text.into_bytes()))
            .collect(),
        links: Vec::new(),
        expect,
        skip: case.skip.map(|(_, why)| why),
        bounds: BOUNDS,
    })
}

// --- The generated cases --------------------------------------------------------------------

/// The `on_run` of a manual service around `body`'s lines, which start on line 5.
fn on_run(body: &str) -> String {
    // The slot's `run` is written `_run` when the body never reads it.
    let run = if body.contains("run.id") {
        "run"
    } else {
        "_run"
    };
    format!(
        "import \"afkd\"; import \"svc:manual\"\n\nsite :: service(manual) {{\n  on_run proc({run}: afkd.Run) {{\n{body}  }}\n}}\n"
    )
}

/// `opener` written `depth` times, one per line, around a `$` line: nested `if`s or blocks
/// in an `on_run`. The `depth`-th opener is on line `4 + depth`.
fn nested_statements(opener: &str, depth: usize) -> String {
    let mut body = format!("{opener}\n").repeat(depth);
    body.push_str("$ echo 媒体\n");
    body.push_str(&"}\n".repeat(depth));
    on_run(&body)
}

/// A tree of one form nested to a depth.
type Nest<'a> = &'a dyn Fn(usize) -> String;

/// The nesting cases past the bound: each form 10,000 deep, one error where it crosses
/// [`NESTING`]. The pairs at the bound, the deepest that loads and the first that does
/// not, are committed in `adversarial/nesting/`.
fn nesting() -> Vec<Adversary> {
    let parens = |n: usize| format!("X :: {}1{}\n", "(".repeat(n), ")".repeat(n));
    let lists = |n: usize| format!("X :: {}1{}\n", "[".repeat(n), "]".repeat(n));
    let maps = |n: usize| format!("X :: {}1{}\n", "{\"k\": ".repeat(n), "}".repeat(n));
    let structs = |n: usize| {
        let lit = format!("{}nil{}", "W{a: ".repeat(n), "}".repeat(n));
        format!("W :: struct {{ a: W? }}; X :: {lit}\n")
    };
    let ifs = |n: usize| nested_statements("if true {", n);
    let blocks = |n: usize| nested_statements("{", n);
    let too_deep = format!("nesting deeper than {NESTING}");
    let depth = 10_000;
    let mut out = Vec::new();
    // A literal that crosses the bound is one error on its line.
    let one_line: [(&str, Nest<'_>); 4] = [
        ("parens", &parens),
        ("lists", &lists),
        ("maps", &maps),
        ("structs", &structs),
    ];
    for (form, write) in one_line {
        out.push(Adversary::new(
            &format!("nesting/{form}_{depth}_deep"),
            entry(write(depth)),
            errors(&[(ENTRY, 1, &too_deep)]),
        ));
    }
    // The service and its `on_run` take two levels, so the statements cross the bound
    // one level sooner: at the opener on line `4 + crossing`.
    let crossing = NESTING - 1;
    let statements: [(&str, Nest<'_>); 2] = [("ifs", &ifs), ("blocks", &blocks)];
    for (form, write) in statements {
        out.push(Adversary::new(
            &format!("nesting/{form}_{depth}_deep"),
            entry(write(depth)),
            errors(&[(ENTRY, 4 + crossing, &too_deep)]),
        ));
    }
    // Interpolations, each in a string of its own: the lexer stops at the `#{` that
    // crosses the bound and skips it to its `}`, so a balanced nest of any depth is the one
    // error on its line.
    let interpolations = |n: usize| format!("X :: {}\"a\"{}\n", "\"#{".repeat(n), "}\"".repeat(n));
    for depth in [20_000, 100_000] {
        out.push(Adversary::new(
            &format!("nesting/interpolations_{depth}_deep"),
            entry(interpolations(depth)),
            errors(&[(ENTRY, 1, &too_deep)]),
        ));
    }
    out
}

/// The lexical traps: bytes that are not text, invisible and reversing characters, and
/// line ends of every kind.
fn lexical() -> Vec<Adversary> {
    let not_utf8 = b"X :: 1\n// caf\xe9 \xff\xfe\n".to_vec();
    let unexpected = "unexpected character";
    vec![
        Adversary::new(
            "lexical/an_entry_file_that_is_not_utf8",
            entry(not_utf8.clone()),
            errors(&[(ENTRY, 1, "the file is not UTF-8 text")]),
        ),
        Adversary::new(
            "lexical/a_package_file_that_is_not_utf8",
            tree([
                (ENTRY.to_owned(), b"import \"a\"\n".to_vec()),
                ("a/bad.afk".to_owned(), not_utf8),
            ]),
            errors(&[("a/bad.afk", 1, "the file is not UTF-8 text")]),
        ),
        Adversary::new(
            "lexical/a_nul_byte_in_code",
            entry(b"X :: 1\x00\nY :: 2\n".to_vec()),
            errors(&[(ENTRY, 1, unexpected)]),
        ),
        Adversary::new(
            "lexical/a_nul_byte_in_a_string",
            entry(b"X :: \"a\x00b\"\n".to_vec()),
            Expect::Clean,
        ),
        Adversary::new(
            "lexical/a_byte_order_mark",
            entry("\u{feff}X :: 1\n"),
            errors(&[(ENTRY, 1, unexpected)]),
        ),
        Adversary::new(
            "lexical/carriage_returns_alone_end_no_line",
            entry("X :: 1\rY :: 2\r"),
            errors(&[(ENTRY, 1, "missing `;` between two declarations on one line")]),
        ),
        Adversary::new(
            "lexical/mixed_line_ends",
            entry("X :: 1\r\nY :: 2\nZ :: 3\rW :: 4\n"),
            errors(&[(ENTRY, 3, "missing `;` between two declarations on one line")]),
        ),
        Adversary::new(
            "lexical/bidi_controls_in_a_string_and_a_comment",
            entry("// \u{202e} evil \u{2066}isolate\u{2069}\nX :: \"\u{202e}abc\u{2066}def\u{2069}\"\n"),
            Expect::Clean,
        ),
        Adversary::new(
            "lexical/a_zero_width_space_in_a_string",
            entry("X :: \"a\u{200b}b\"\n"),
            Expect::Clean,
        ),
        Adversary::new(
            "lexical/a_zero_width_space_in_a_name",
            entry("X\u{200b} :: 1\n"),
            errors(&[(ENTRY, 1, unexpected)]),
        ),
        Adversary::new(
            "lexical/a_continuation_as_the_last_byte",
            entry("X :: 1 \\"),
            errors(&[(ENTRY, 1, "`\\` continues a line only on a `$` line")]),
        ),
    ]
}

/// A float literal with a fraction of 100,000 digits.
fn numbers() -> Vec<Adversary> {
    vec![Adversary::new(
        "numbers/a_float_of_100000_fraction_digits",
        entry(format!("X :: 1.{}\n", "1".repeat(100_000))),
        Expect::Clean,
    )]
}

/// Constants that refer to one another in a long line, or a ring, wrap one another, each
/// read the next one twice, or each read one large constant; code and settings that read
/// one large constant many times; and files of literal constants nested deep that read
/// nothing.
fn expansion() -> Vec<Adversary> {
    let chain = |n: usize| -> String {
        let mut text: String = (0..n - 1).fold(String::new(), |mut out, i| {
            let _ = writeln!(out, "C{i} :: C{} + 1", i + 1);
            out
        });
        let _ = writeln!(text, "C{} :: 1", n - 1);
        text
    };
    let cycle = |n: usize| -> String {
        (0..n).fold(String::new(), |mut out, i| {
            let _ = writeln!(out, "C{i} :: C{} + 1", (i + 1) % n);
            out
        })
    };
    let cycled = "constant cycle: C0 -> C1 -> C2";
    // `n` constants, each the next one wrapped by `wrap`, the last one `leaf`, `depth`
    // deep, after `head`; and the line of the link whose value is one past [`NESTING`].
    let wrapping = |n: usize, head: &str, wrap: fn(&str) -> String, leaf: &str, depth: usize| {
        let mut text = head.to_owned();
        for i in 0..n - 1 {
            let _ = writeln!(text, "C{i} :: {}", wrap(&format!("C{}", i + 1)));
        }
        let _ = writeln!(text, "C{} :: {leaf}", n - 1);
        let crossing = n - 1 - (NESTING + 1 - depth);
        (text, head.lines().count() + crossing + 1)
    };
    let too_deep = format!("nesting deeper than {NESTING}");
    let (list, list_at) = wrapping(10_000, "", |c| format!("[ {c} ]"), "1", 1);
    let (map, map_at) = wrapping(10_000, "", |c| format!("{{ \"日本 ✓\": {c} }}"), "1", 1);
    let (repo, repo_at) = wrapping(
        10_000,
        "Repo :: struct { next: Repo?, name: str }\n",
        |c| format!("Repo{{ next: {c}, name: \"リポ\" }}"),
        "Repo{ next: nil, name: \"\" }",
        2,
    );
    // `n` constants after `head`, each reading the next one twice in `double`, the last
    // one `leaf`, `values` values; and the line of the first link, up from the leaf,
    // whose value is past [`VALUES`].
    let doubling = |n: usize, head: &str, double: fn(&str) -> String, leaf: &str, values| {
        let mut text = head.to_owned();
        for i in 0..n - 1 {
            let _ = writeln!(text, "C{i} :: {}", double(&format!("C{}", i + 1)));
        }
        let _ = writeln!(text, "C{} :: {leaf}", n - 1);
        let (mut link, mut size) = (n - 1, values);
        while size <= VALUES {
            (link, size) = (link - 1, 1 + 2 * size);
        }
        (text, head.lines().count() + link + 1)
    };
    let too_large = format!("value larger than {VALUES} values");
    let (twice, twice_at) = doubling(64, "", |c| format!("[ {c}, {c} ]"), "1", 1);
    let (keys, keys_at) = doubling(64, "", |c| format!("{{ a: {c}, \"日本 ✓\": {c} }}"), "1", 1);
    let (pair, pair_at) = doubling(
        64,
        "Pair :: struct { a: Pair?, b: Pair? }\n",
        |c| format!("Pair{{ a: {c}, b: {c} }}"),
        "Pair{ a: nil, b: nil }",
        3,
    );
    // `C0 :: [ C1, C1 ]` to `C15 :: 1`, `C0` 65,535 values, then 1,000 constants that each
    // read `C0` in `read`; and the line of the reader whose read takes the load's reads
    // past [`READS`].
    let readers = |read: fn(&str) -> String| {
        let mut text: String = (0..15).fold(String::new(), |mut out, i| {
            let _ = writeln!(out, "C{i} :: [ C{}, C{0} ]", i + 1);
            out
        });
        text.push_str("C15 :: 1\n");
        let mut reads: usize = (1..16).map(|j| 2 * ((1 << j) - 1)).sum();
        let mut crossing = None;
        for i in 0..1_000 {
            let _ = writeln!(text, "A{i} :: {}", read("C0"));
            reads += (1 << 16) - 1;
            if reads > READS && crossing.is_none() {
                crossing = Some(16 + i + 1);
            }
        }
        (text, crossing.expect("the reads cross the bound"))
    };
    let too_much_read = format!("constants read more than {READS} values in all");
    let (alias, alias_at) = readers(ToOwned::to_owned);
    let (wrapped, wrapped_at) = readers(|c| format!("[ {c} ]"));
    let (indexed, indexed_at) = readers(|c| format!("{c}[0]"));
    // How many reads of `each` values, after the load has read `spent`, the first read
    // past [`READS`] is.
    #[expect(
        clippy::maybe_infinite_iter,
        reason = "the search ends at the first count past the bound; a cap written in would \
                  be an invented number"
    )]
    let crossing = |spent: usize, each: usize| {
        (1..)
            .find(|n| spent + n * each > READS)
            .expect("some read count crosses the bound")
    };
    // `C0` to `C15` as above, read 131,038, then a proc that reads `C0` 1,000 times, one
    // read a line from line 18, each copied into the program.
    let in_code = {
        let mut text: String = (0..15).fold(String::new(), |mut out, i| {
            let _ = writeln!(out, "C{i} :: [ C{}, C{0} ]", i + 1);
            out
        });
        text.push_str("C15 :: 1\ngo :: proc() {\n  mut x := C0\n");
        text.push_str(&"  x = C0\n".repeat(999));
        text.push_str("  if x == [ ] {\n    $ echo hi\n  }\n}\n");
        let spent: usize = (1..16).map(|j| 2 * ((1 << j) - 1)).sum();
        (text, 17 + crossing(spent, (1 << 16) - 1))
    };
    // `S0 :: list.concat(S1, S1)` to `S15 :: [ "a", "a" ]` on lines 3 to 18, `S0` 65,536
    // strings, read 131,098, then 1,000 eight-line services from line 19 whose `ignore`
    // setting each reads `S0`, on the third line of each.
    let in_settings = {
        let mut text = "import \"afkd\"; import \"std:list\"\nimport \"svc:fswatch\"\n".to_owned();
        text.extend((0..15).map(|i| format!("S{i} :: list.concat(S{}, S{0})\n", i + 1)));
        text.push_str("S15 :: [ \"a\", \"a\" ]\n");
        for i in 0..1_000 {
            let _ = writeln!(
                text,
                "w{i} :: service(fswatch) {{\n  paths \"src\"\n  ignore S0\n  work_dir \"/srv/w\"\n  \
                 on_run proc(_run: afkd.Run, _changes: list[str]) {{\n    $ echo hi\n  }}\n}}"
            );
        }
        let spent: usize = (1..16).map(|j| 2 * ((1 << j) + 1)).sum();
        (text, 19 + 8 * (crossing(spent, (1 << 16) + 1) - 1) + 2)
    };
    // `S0 :: list.concat(S1, S1)` to `S15 :: [ "/srv/a", "/srv/a" ]` on lines 3 to 18, `S0`
    // 65,536 paths, one sandbox on line 19 that binds `S0` read-only, then 1,000 eight-line
    // services from line 20 that each use it, their `work_dir` on the fourth line of
    // each, outside every bind.
    let shared_sandbox = {
        let mut text = "import \"afkd\"; import \"std:list\"\nimport \"svc:interval\"\n".to_owned();
        text.extend((0..15).map(|i| format!("S{i} :: list.concat(S{}, S{0})\n", i + 1)));
        text.push_str("S15 :: [ \"/srv/a\", \"/srv/a\" ]\nwork_jail :: jail { read_only S0 }\n");
        for i in 0..1_000 {
            let _ = writeln!(
                text,
                "w{i} :: service(interval) {{\n  every 1h\n  jail work_jail\n  work_dir \"/srv/w\"\n  \
                 on_run proc(_run: afkd.Run) {{\n    $ echo hi\n  }}\n}}"
            );
        }
        let unbound = "work_dir \"/srv/w\" is not under a path the jail binds";
        let marked = (0..1_000)
            .map(|i| (ENTRY.to_owned(), warning(20 + 8 * i + 3, unbound)))
            .collect();
        (text, Expect::Marked(marked))
    };
    // The largest load the read bound takes, in the form that holds the most memory per
    // value: `M` one-entry maps 100 deep, 101 values, `L` 990 of it, read 99,990, and
    // three readers of `L`, 299,973, so 399,963 values read in all.
    let maps = format!(
        "M :: {}1{}\nL :: [ {} ]\n",
        "{ a: ".repeat(100),
        " }".repeat(100),
        ["M"; 990].join(", ")
    );
    let aliases = format!("{maps}A0 :: L\nA1 :: L\nA2 :: L\n");
    // The same three reads in code, which the IR builder copies into the program.
    let maps_in_code =
        format!("{maps}go :: proc() {{\n  mut x := L\n  x = L\n  x = L\n  if x == [ ] {{\n    $ echo hi\n  }}\n}}\n");
    // `head`, then `n` constants that each read nothing: `leaf` inside `open` and `close`
    // nested 100 deep, 101 values.
    let nested = |head: &str, n: usize, open: &str, leaf: &str, close: &str| {
        let line = format!("{}{leaf}{}\n", open.repeat(100), close.repeat(100));
        let mut text = head.to_owned();
        text.extend((0..n).map(|i| format!("X{i} :: {line}")));
        text
    };
    // `head`, then as many constants as fit the file that each hold `leaf` inside `open`
    // and `close` nested 100 deep.
    let filled = |head: &str, open: &str, leaf: &str, close: &str| {
        let line = format!("{}{leaf}{}\n", open.repeat(100), close.repeat(100));
        let mut text = head.to_owned();
        for i in 0.. {
            let next = format!("X{i} :: {line}");
            if text.len() + next.len() > FILE_LIMIT {
                break;
            }
            text.push_str(&next);
        }
        text
    };
    // The maps and structs written without spaces.
    let tight_maps = filled("", "{a:", "1", "}");
    let tight_structs = filled("W :: struct { a: W? }\n", "W{a:", "nil", "}");
    vec![
        Adversary::new(
            "expansion/a_constant_chain_of_600",
            entry(chain(600)),
            Expect::Clean,
        ),
        Adversary::new(
            "expansion/a_constant_cycle_of_500",
            entry(cycle(500)),
            errors(&[(ENTRY, 1, cycled)]),
        ),
        Adversary::new(
            "expansion/a_constant_chain_of_10000",
            entry(chain(10_000)),
            Expect::Clean,
        ),
        Adversary::new(
            "expansion/a_constant_cycle_of_1000",
            entry(cycle(1_000)),
            errors(&[(ENTRY, 1, cycled)]),
        ),
        Adversary::new(
            "expansion/a_wrapping_list_chain_of_10000",
            entry(list),
            errors(&[(ENTRY, list_at, &too_deep)]),
        ),
        Adversary::new(
            "expansion/a_wrapping_map_chain_of_10000",
            entry(map),
            errors(&[(ENTRY, map_at, &too_deep)]),
        ),
        Adversary::new(
            "expansion/a_wrapping_struct_chain_of_10000",
            entry(repo),
            errors(&[(ENTRY, repo_at, &too_deep)]),
        ),
        Adversary::new(
            "expansion/a_doubling_list_chain_of_64",
            entry(twice),
            errors(&[(ENTRY, twice_at, &too_large)]),
        ),
        Adversary::new(
            "expansion/a_doubling_map_chain_of_64",
            entry(keys),
            errors(&[(ENTRY, keys_at, &too_large)]),
        ),
        Adversary::new(
            "expansion/a_doubling_struct_chain_of_64",
            entry(pair),
            errors(&[(ENTRY, pair_at, &too_large)]),
        ),
        Adversary::new(
            "expansion/1000_aliases_of_a_large_constant",
            entry(alias),
            errors(&[(ENTRY, alias_at, &too_much_read)]),
        ),
        Adversary::new(
            "expansion/1000_lists_of_a_large_constant",
            entry(wrapped),
            errors(&[(ENTRY, wrapped_at, &too_much_read)]),
        ),
        Adversary::new(
            "expansion/1000_indexes_into_a_large_constant",
            entry(indexed),
            errors(&[(ENTRY, indexed_at, &too_much_read)]),
        ),
        // It must fit the address space with the whole pipeline, which only a clean load
        // runs: the checker, the IR builder and lowering.
        Adversary::new(
            "expansion/the_largest_load_the_read_bound_takes",
            entry(aliases),
            Expect::Clean,
        ),
        Adversary::new(
            "expansion/a_proc_reading_a_large_constant_1000_times",
            entry(in_code.0),
            errors(&[(ENTRY, in_code.1, &too_much_read)]),
        ),
        Adversary::new(
            "expansion/1000_services_reading_a_large_constant_in_a_setting",
            entry(in_settings.0),
            errors(&[(ENTRY, in_settings.1, &too_much_read)]),
        ),
        Adversary::new(
            "expansion/1000_services_sharing_a_jail_of_a_large_constant",
            entry(shared_sandbox.0),
            shared_sandbox.1,
        ),
        Adversary::new(
            "expansion/code_reading_maps_at_the_read_bound",
            entry(maps_in_code),
            Expect::Clean,
        ),
        // 505,000 values in 3.6 MB of source.
        Adversary::new(
            "expansion/5000_map_literals_100_deep",
            entry(nested("", 5_000, "{ a: ", "1", " }")),
            Expect::Clean,
        ),
        Adversary::new(
            "expansion/5000_struct_literals_100_deep",
            entry(nested(
                "W :: struct { a: W? }\n",
                5_000,
                "W{ a: ",
                "nil",
                " }",
            )),
            Expect::Clean,
        ),
        // Written without spaces, it holds the most values a file can. It ran the load out
        // of the address space before maps were held as sorted lists and the parser cut
        // each literal's spare room. It and its struct twin take 1.6 and 1.9 s of CPU on an
        // 8-core host at its usual load, over a third of `BOUNDS`, so both are held to
        // `FULL_FILE_BOUNDS`.
        Adversary::new(
            "expansion/a_4_mib_file_of_tight_map_literals_100_deep",
            entry(tight_maps),
            Expect::Clean,
        )
        .held_to(FULL_FILE_BOUNDS),
        // The most struct literals a file can hold, each `W{a:` opening a literal the parser
        // tells from a block by what follows the `{`.
        Adversary::new(
            "expansion/a_4_mib_file_of_tight_struct_literals_100_deep",
            entry(tight_structs),
            Expect::Clean,
        )
        .held_to(FULL_FILE_BOUNDS),
    ]
}

/// A tree whose packages import one another in a line `depth` long: `main` imports `p1`,
/// which imports `p2`, down to `p<depth>`.
fn import_chain(depth: usize) -> Vec<(String, Vec<u8>)> {
    let import = |i: usize| format!("import \"p{i}\"\n");
    let mut files = vec![(ENTRY.to_owned(), import(1))];
    files.extend((1..=depth).map(|i| {
        let text = if i < depth {
            import(i + 1)
        } else {
            "X :: 1\n".to_owned()
        };
        (format!("p{i}/p{i}.afk"), text)
    }));
    tree(files)
}

/// The error an import chain past [`IMPORT_DEPTH`] gives, as `(file, line, message)`.
fn chain_too_deep() -> (String, usize, String) {
    let chain: Vec<String> = std::iter::once("main".to_owned())
        .chain((1..=IMPORT_DEPTH + 1).map(|i| format!("p{i}")))
        .collect();
    (
        format!("p{IMPORT_DEPTH}/p{IMPORT_DEPTH}.afk"),
        1,
        format!(
            "import chain deeper than {IMPORT_DEPTH}: {}",
            chain.join(" -> ")
        ),
    )
}

/// Import cycles and chains, symlinks that loop or leave the root, and a package of
/// thousands of files.
fn packages() -> Vec<Adversary> {
    let ring = 50;
    let mut cycle = vec![(ENTRY.to_owned(), "import \"p0\"\n".to_owned())];
    cycle.extend((0..ring).map(|i| {
        (
            format!("p{i}/p{i}.afk"),
            format!("import \"p{}\"\n", (i + 1) % ring),
        )
    }));
    let (deep_file, deep_line, deep) = chain_too_deep();
    let mut many = vec![(ENTRY.to_owned(), "import \"big\"\nY :: big.X0\n".to_owned())];
    many.extend((0..10_000).map(|i| (format!("big/f{i:05}.afk"), format!("X{i} :: {i}\n"))));
    vec![
        Adversary::new(
            "packages/an_import_cycle_of_50",
            tree(cycle),
            errors(&[("p49/p49.afk", 1, "import cycle: p0 -> p1 -> p2")]),
        ),
        Adversary::new(
            &format!("packages/an_import_chain_of_{IMPORT_DEPTH}"),
            import_chain(IMPORT_DEPTH),
            Expect::Clean,
        ),
        Adversary::new(
            &format!("packages/an_import_chain_of_{}", IMPORT_DEPTH + 1),
            import_chain(IMPORT_DEPTH + 1),
            errors(&[(&deep_file, deep_line, &deep)]),
        ),
        Adversary::new(
            "packages/an_import_chain_of_5000",
            import_chain(5_000),
            errors(&[(&deep_file, deep_line, &deep)]),
        ),
        Adversary::new(
            "packages/a_symlink_loop_under_a_package",
            tree([
                (ENTRY.to_owned(), "import \"a/loop/loop/loop/a\"\n"),
                ("a/a.afk".to_owned(), "X :: 1\n"),
            ]),
            errors(&[(ENTRY, 1, "no package directory \"a/loop/loop/loop/a\"")]),
        )
        .link("a/loop", "."),
        Adversary::new(
            "packages/symlink_loops_at_the_root",
            entry("X :: 1\n"),
            Expect::Clean,
        )
        .link("loop", ".")
        .link("sub/up", ".."),
        Adversary::new(
            "packages/a_symlink_out_of_the_root",
            tree([
                (ENTRY.to_owned(), "import \"out\"\n"),
                ("../outside/README.md".to_owned(), "# 外\n"),
            ]),
            errors(&[(ENTRY, 1, "\"out/\" holds no .afk file")]),
        )
        .link("out", "../outside"),
        Adversary::new(
            "packages/a_package_of_10000_files",
            tree(many),
            Expect::Clean,
        ),
    ]
}

/// An entry file of exactly `bytes` bytes that loads clean: a declaration, then comment
/// lines of wide and reversing text, the last one padded to the size.
fn file_of(bytes: usize) -> String {
    let mut text = "X :: 1\n".to_owned();
    let line = "// 媒体 ✓ \u{202e}reversed\u{202c} 日本語 and the rest of a long comment line\n";
    while text.len() + line.len() + 3 < bytes {
        text.push_str(line);
    }
    text.push_str("//");
    text.push_str(&"a".repeat(bytes - text.len() - 1));
    text.push('\n');
    assert_eq!(text.len(), bytes, "the padded text is {bytes} bytes");
    text
}

/// Files at and past the size limit, long lines, many declarations, a block of many
/// locals and long names.
fn size() -> Vec<Adversary> {
    let too_large = "file larger than 4 MiB";
    let five_mb = file_of(5_000_000);
    let upper = format!("A{}", "B".repeat(99_999));
    let ada = format!("A{}", "b".repeat(99_999));
    // A name spelled as a type's declares a type alias, so its constant is told so.
    let mut misnamed = error(1, &format!("constant \"{ada}\" is not UPPER_SNAKE"));
    misnamed.labels.push((
        Part::Note,
        "an Ada_Case name declares a type alias, and 1 is not a type".to_owned(),
    ));
    misnamed.labels.push((
        Part::Hint,
        format!("write {} :: 1", ada.to_ascii_uppercase()),
    ));
    let many = |line: fn(usize) -> String| (0..100_000).map(line).collect::<String>();
    // A ring of 50,000 locals, each built from the one before and the first from the last,
    // which gives them all its `#{…}`, each run by `sh` from the last down to the first.
    let ring = {
        let mut body = "    mut a0 := \"make\"\n".to_owned();
        for i in 1..50_000 {
            let _ = writeln!(body, "    a{i} := \"#{{a{}}} x\"", i - 1);
        }
        body.push_str("    a0 = \"#{a49999} #{run.id}\"\n");
        for i in (0..50_000).rev() {
            let _ = writeln!(body, "    _ = sh(a{i})");
        }
        body
    };
    // One local given 2,000 `#{…}`, run by 2,000 calls: one warning per call, at lines 2,003
    // to 4,002, and the body's 4,001 lines one `too-many-lines` warning at the proc's name.
    let calls = {
        let mut text = "go :: proc(t: str) {\n  mut cmd := \"make\"\n".to_owned();
        text.push_str(&"  cmd = \"#{cmd} #{t}\"\n".repeat(2_000));
        text.push_str(&"  _ = sh(cmd)\n".repeat(2_000));
        // `main` calls it, so the proc is named, and the lines of the warnings stay put.
        text.push_str("}\n\nmain :: proc() {\n  go(\"日本\")\n}\n");
        let pasted = "sh pastes #{t} into the command unquoted";
        let mut marked: Vec<(String, Marker)> = (0..2_000)
            .map(|i| (ENTRY.to_owned(), warning(2_003 + i, pasted)))
            .collect();
        marked.push((ENTRY.to_owned(), warning(1, "`go` is 4001 lines long")));
        (text, Expect::Marked(marked))
    };
    vec![
        Adversary::new(
            "size/a_file_of_exactly_4_mib",
            entry(file_of(FILE_LIMIT)),
            Expect::Clean,
        ),
        Adversary::new(
            "size/a_file_one_byte_past_4_mib",
            entry(file_of(FILE_LIMIT + 1)),
            errors(&[(ENTRY, 1, too_large)]),
        ),
        Adversary::new(
            "size/an_entry_file_of_5_mb",
            entry(five_mb.clone()),
            errors(&[(ENTRY, 1, too_large)]),
        ),
        Adversary::new(
            "size/a_package_file_of_5_mb",
            tree([
                (ENTRY.to_owned(), "import \"a\"\n".to_owned()),
                ("a/big.afk".to_owned(), five_mb),
            ]),
            errors(&[("a/big.afk", 1, too_large)]),
        ),
        Adversary::new(
            "size/a_line_of_1000000_characters",
            entry(format!("X :: \"{}\"\n", "媒a".repeat(500_000))),
            Expect::Clean,
        ),
        // An operator chain nests as it folds, so a long one crosses the bound.
        Adversary::new(
            "size/a_line_of_160000_terms",
            entry(format!("X :: {}1\n", "1 + ".repeat(160_000))),
            errors(&[(ENTRY, 1, &format!("nesting deeper than {NESTING}"))]),
        ),
        Adversary::new(
            "size/a_string_of_100000_interpolations",
            entry(format!("X :: \"{}\"\n", "#{\"a\"}".repeat(100_000))),
            Expect::Clean,
        ),
        // A `$` line's reading keeps its open frames on a stack, not in recursion.
        Adversary::new(
            "size/a_dollar_line_nesting_100000_substitutions",
            entry(on_run(&format!(
                "    $ echo {}#{{run.id}}\n",
                "\"$(echo ".repeat(100_000)
            ))),
            errors(&[(ENTRY, 5, "cannot tell how to quote #{run.id} inside `$(…)`")]),
        ),
        Adversary::new(
            "size/100000_declarations",
            entry((0..100_000).fold(String::new(), |mut out, i| {
                let _ = writeln!(out, "A{i} :: {i}");
                out
            })),
            Expect::Clean,
        ),
        // A block's locals and local definitions are looked up by name, so each costs a
        // probe and not a scan of those before it.
        Adversary::new(
            "size/100000_locals_in_one_block",
            entry(on_run(&many(|i| {
                format!("    x{i} := {i}\n    _ = x{i}\n")
            }))),
            Expect::Clean,
        ),
        Adversary::new(
            "size/100000_local_procs_in_one_block",
            entry(on_run(&many(|i| format!("    f{i} :: proc() {{ }}\n")))),
            Expect::Clean,
        ),
        Adversary::new(
            "size/100000_locals_each_reading_the_first",
            entry(on_run(&many(|i| {
                format!("    _x{i} := {i}\n    _ = _x0\n")
            }))),
            Expect::Clean,
        ),
        // An `sh` call that runs a local reads one index of its body's assignments, built
        // once, so following each local costs a probe and not a scan of the statements
        // around it; and a ring of locals is followed once, as a whole, on a stack of its
        // own, not again at each call and not by recursion 50,000 deep.
        Adversary::new(
            "size/100000_locals_each_run_by_sh",
            entry(on_run(&many(|i| {
                format!("    x{i} := \"make\"\n    _ = sh(x{i})\n")
            }))),
            Expect::Clean,
        ),
        Adversary::new(
            "size/50000_locals_in_a_ring_run_by_sh_in_reverse",
            entry(on_run(&ring)),
            Expect::Clean,
        ),
        Adversary::new(
            "size/2000_calls_of_a_local_given_2000_interpolations",
            entry(calls.0),
            calls.1,
        ),
        // Every service's trigger build reads the daemon's roster of services.
        Adversary::new(
            "size/6000_services",
            entry(format!(
                "import \"afkd\"\nimport \"svc:interval\"\n{}",
                (0..6_000).fold(String::new(), |mut out, i| {
                    let _ = writeln!(
                        out,
                        "w{i} :: service(interval) {{\n  every 1h\n  \
                         on_run proc(_run: afkd.Run) {{\n    $ echo hi\n  }}\n}}"
                    );
                    out
                })
            )),
            Expect::Clean,
        ),
        Adversary::new(
            "size/a_name_of_100000_characters",
            entry(format!("{upper} :: 1\n")),
            Expect::Clean,
        ),
        Adversary::new(
            "size/a_misnamed_name_of_100000_characters",
            entry(format!("{ada} :: 1\n")),
            Expect::Marked(vec![(ENTRY.to_owned(), misnamed)]),
        ),
    ]
}

/// Ten thousand pairs of top-level names that differ only in case.
fn names() -> Vec<Adversary> {
    let pairs = 10_000;
    vec![Adversary::new(
        "names/10000_pairs_differing_only_in_case",
        entry((0..pairs).fold(String::new(), |mut out, i| {
            let _ = writeln!(out, "x{i} :: proc() {{}}\nX{i} :: {i}");
            out
        })),
        Expect::Errors {
            file: ENTRY.to_owned(),
            count: pairs,
            message: "differ only in case".to_owned(),
        },
    )]
}

/// Files of errors at, past and far past [`CAP`], and errors on a file's last byte.
fn diagnostics() -> Vec<Adversary> {
    let broken = |count: usize| -> Adversary {
        Adversary::new(
            &format!("diagnostics/{count}_errors"),
            entry((0..count).fold(String::new(), |mut out, i| {
                let _ = writeln!(out, "X{i} :: 1_");
                out
            })),
            Expect::Errors {
                file: ENTRY.to_owned(),
                count,
                message: "invalid number".to_owned(),
            },
        )
    };
    vec![
        broken(CAP),
        broken(CAP + 1),
        broken(100_000),
        Adversary::new(
            "diagnostics/an_error_on_the_last_byte",
            entry("X :: \"abc"),
            errors(&[(ENTRY, 1, "unterminated string")]),
        ),
        Adversary::new(
            "diagnostics/an_error_on_a_last_wide_character",
            entry("X :: \"日本語"),
            errors(&[(ENTRY, 1, "unterminated string")]),
        ),
    ]
}

/// Every generated case.
fn generated() -> Vec<Adversary> {
    [
        nesting(),
        lexical(),
        numbers(),
        expansion(),
        packages(),
        size(),
        names(),
        diagnostics(),
    ]
    .into_iter()
    .flatten()
    .collect()
}

// --- One bounded run ------------------------------------------------------------------------

/// How a run ended on its own, with 0 or 1.
#[derive(Debug)]
struct Exit {
    code: i32,
    stdout: String,
    stderr: String,
}

/// Reads `from` to its end on a thread of its own, so neither of a child's pipes fills
/// while the other is read.
fn drain(mut from: impl Read + Send + 'static) -> JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = from.read_to_end(&mut bytes);
        bytes
    })
}

/// Kills `child` and reaps it.
fn stop(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// `text` cut to `max` characters, for a failure line.
fn short(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((at, _)) => format!("{}… ({} bytes)", &text[..at], text.len()),
        None => text.to_owned(),
    }
}

/// The last lines of a run's stderr, each cut short, under a failure.
fn tail(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let lines: Vec<&str> = text.lines().collect();
    let from = lines.len().saturating_sub(20);
    lines[from..].iter().fold(String::new(), |mut out, line| {
        let _ = write!(out, "\n    | {}", short(line, 200));
        out
    })
}

/// Sets `resource`'s soft limit to `cur` and its hard limit to `max`. One system call, so
/// it is async-signal-safe and may run between `fork` and `execve`.
fn limit(
    resource: libc::__rlimit_resource_t,
    cur: libc::rlim_t,
    max: libc::rlim_t,
) -> io::Result<()> {
    let limit = libc::rlimit {
        rlim_cur: cur,
        rlim_max: max,
    };
    // SAFETY: `limit` is a live `rlimit` that `setrlimit` only reads.
    match unsafe { libc::setrlimit(resource, &raw const limit) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// The CPU time a reaped child spent, user and system.
fn cpu_time(usage: &libc::rusage) -> Duration {
    let time = |at: libc::timeval| {
        Duration::from_secs(at.tv_sec.unsigned_abs())
            + Duration::from_micros(at.tv_usec.unsigned_abs())
    };
    time(usage.ru_utime) + time(usage.ru_stime)
}

/// Runs `cmd` with no environment but `env`, under `bounds` and [`ADDRESS_SPACE`], killed
/// with this thread if it dies first, and the CPU time it spent: zero when it never ran
/// or the backstop killed it. `Ok` when it exits 0 or 1; otherwise how it ended: past its
/// CPU time (at the soft limit's SIGXCPU, or the hard limit's SIGKILL when it ignores
/// that), past the wall-clock backstop, panicked, another code, or killed by a signal (an
/// abort on a stack overflow or a failed allocation under the cap among them).
fn bounded(
    mut cmd: Command,
    env: &[(&str, &Path)],
    bounds: Bounds,
) -> (Result<Exit, String>, Duration) {
    cmd.env_clear()
        .env("PATH", "/usr/bin:/bin")
        .envs(env.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let cpu = bounds.cpu.as_secs();
    // SAFETY: the closure runs in the forked child before `execve`, so it must be
    // async-signal-safe: `prctl` and each `setrlimit` in `limit` are single system calls,
    // and reading `errno` allocates nothing. It never touches the parent's memory. The
    // hard CPU limit sits a second above the soft one, so the soft limit's SIGXCPU comes
    // first, and no core is dumped for it.
    unsafe {
        cmd.pre_exec(move || {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            limit(libc::RLIMIT_AS, ADDRESS_SPACE, ADDRESS_SPACE)?;
            limit(libc::RLIMIT_CPU, cpu, cpu + 1)?;
            limit(libc::RLIMIT_CORE, 0, 0)
        });
    }
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => return (Err(format!("cannot spawn: {err}")), Duration::ZERO),
    };
    let stdout = drain(child.stdout.take().expect("piped stdout"));
    let stderr = drain(child.stderr.take().expect("piped stderr"));
    let pid = libc::pid_t::try_from(child.id()).expect("a pid fits pid_t");
    let deadline = Instant::now() + bounds.wall;
    let mut status = 0;
    // SAFETY: `rusage` is a plain C struct, for which all zeroes is a valid value.
    let mut usage: libc::rusage = unsafe { mem::zeroed() };
    // Reaped here by `wait4`, for its `rusage`, and never killed or waited on after: its
    // pid may be reused. Dropping `child` does not wait.
    let status = loop {
        // SAFETY: `status` and `usage` are live and writable, of the types `wait4` fills.
        match unsafe { libc::wait4(pid, &raw mut status, libc::WNOHANG, &raw mut usage) } {
            0 if Instant::now() >= deadline => {
                stop(&mut child);
                break Err(format!(
                    "timed out: past the {} s wall-clock backstop",
                    bounds.wall.as_secs()
                ));
            }
            0 => thread::sleep(Duration::from_millis(10)),
            -1 => {
                let err = io::Error::last_os_error();
                if err.kind() != io::ErrorKind::Interrupted {
                    stop(&mut child);
                    break Err(format!("cannot wait: {err}"));
                }
            }
            _ => break Ok(ExitStatus::from_raw(status)),
        }
    };
    let stdout = stdout.join().expect("the stdout reader");
    let stderr = stderr.join().expect("the stderr reader");
    let status = match status {
        Ok(status) => status,
        Err(why) => return (Err(why + &tail(&stderr)), Duration::ZERO),
    };
    let spent = cpu_time(&usage);
    let past_cpu = || format!("timed out: past {cpu} s of CPU time{}", tail(&stderr));
    let ended = match (status.code(), status.signal()) {
        (Some(code @ (0 | 1)), _) => Ok(Exit {
            code,
            stdout: String::from_utf8_lossy(&stdout).into_owned(),
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
        }),
        (Some(101), _) => Err(format!("panicked{}", tail(&stderr))),
        (Some(code), _) => Err(format!("exited {code}{}", tail(&stderr))),
        (None, Some(libc::SIGXCPU)) => Err(past_cpu()),
        (None, Some(libc::SIGKILL)) if spent >= bounds.cpu => Err(past_cpu()),
        (None, Some(signal)) => Err(format!("killed by signal {signal}{}", tail(&stderr))),
        (None, None) => Err(format!("ended with {status}{}", tail(&stderr))),
    };
    (ended, spent)
}

// --- The verdicts ---------------------------------------------------------------------------

/// One diagnostic of a JSON run, as §18.1 writes it.
#[derive(Debug)]
struct Reported {
    file: String,
    line: usize,
    severity: String,
    message: String,
    hints: Vec<String>,
    notes: Vec<String>,
}

impl Reported {
    /// The §18.1 object on one line of the JSON run's stderr.
    fn parse(line: &str) -> Option<Self> {
        let value: serde_json::Value = serde_json::from_str(line).ok()?;
        let text = |key: &str| value.get(key)?.as_str().map(str::to_owned);
        let texts = |key: &str| -> Option<Vec<String>> {
            value
                .get(key)?
                .as_array()?
                .iter()
                .map(|item| item.as_str().map(str::to_owned))
                .collect()
        };
        Some(Self {
            file: text("file")?,
            line: usize::try_from(value.get("line")?.as_u64()?).ok()?,
            severity: text("severity")?,
            message: text("message")?,
            hints: texts("hints")?,
            notes: texts("notes")?,
        })
    }

    /// Whether `marker`, in `file`, names it.
    fn claimed_by(&self, file: &str, marker: &Marker) -> bool {
        self.file == file
            && self.line == marker.line
            && self.severity == marker.severity.as_str()
            && self.message.contains(&marker.message)
            && marker.labels.iter().all(|(part, text)| {
                let labels = match part {
                    Part::Hint => &self.hints,
                    _ => &self.notes,
                };
                labels.iter().any(|label| label.contains(text.as_str()))
            })
    }

    /// How a failure shows it.
    fn shown(&self) -> String {
        format!(
            "{}:{}: {}: {}",
            self.file,
            self.line,
            self.severity,
            short(&self.message, 200)
        )
    }
}

/// Every way a JSON run that exited `code` with `stderr` misses `expect`'s diagnostics of
/// `severity`, and the errors it reported in each file. `validate` is held to the errors a
/// case expects and `afkd lint` to its warnings, and each exits 1 when it reports any.
fn json_verdict(
    expect: &Expect,
    severity: Severity,
    code: i32,
    stderr: &str,
) -> (Vec<String>, BTreeMap<String, usize>) {
    let mut failures = Vec::new();
    let mut reported = Vec::new();
    for line in stderr.lines().filter(|line| line.starts_with('{')) {
        match Reported::parse(line) {
            Some(found) => reported.push(found),
            None => failures.push(format!("not a §18.1 object: {}", short(line, 200))),
        }
    }
    let mut errors: BTreeMap<String, usize> = BTreeMap::new();
    for found in reported.iter().filter(|found| found.severity == "error") {
        *errors.entry(found.file.clone()).or_default() += 1;
    }
    let mut claimed = vec![false; reported.len()];
    let want = match expect {
        Expect::Clean => 0,
        Expect::Marked(markers) => {
            let markers: Vec<&(String, Marker)> = markers
                .iter()
                .filter(|(_, marker)| marker.severity == severity)
                .collect();
            for (file, marker) in &markers {
                let hit = reported
                    .iter()
                    .enumerate()
                    .position(|(i, found)| !claimed[i] && found.claimed_by(file, marker));
                match hit {
                    Some(i) => claimed[i] = true,
                    None => failures.push(format!(
                        "{file}:{}: marker not hit: {}",
                        marker.line,
                        short(&marker.written(), 200)
                    )),
                }
            }
            i32::from(!markers.is_empty())
        }
        Expect::Errors {
            file,
            count,
            message,
        } => {
            let mut hits = 0;
            for (i, found) in reported.iter().enumerate() {
                if found.file == *file
                    && found.severity == "error"
                    && found.message.contains(message.as_str())
                {
                    claimed[i] = true;
                    hits += 1;
                }
            }
            if hits != *count {
                failures.push(format!(
                    "{file}: {hits} errors with `{message}`, not {count}"
                ));
            }
            1
        }
    };
    let unclaimed: Vec<&Reported> = reported
        .iter()
        .zip(&claimed)
        .filter(|(_, claimed)| !**claimed)
        .map(|(found, _)| found)
        .collect();
    for found in unclaimed.iter().take(10) {
        failures.push(format!("unclaimed: {}", found.shown()));
    }
    if unclaimed.len() > 10 {
        failures.push(format!("... and {} more unclaimed", unclaimed.len() - 10));
    }
    if code != want {
        failures.push(format!("exited {code}, not {want}"));
    }
    (failures, errors)
}

/// The file of a text-form headline, `path:line:col: error: message`, if `line` is one.
fn headline_file(line: &str) -> Option<&str> {
    let (at, _) = line.split_once(": error: ")?;
    let mut parts = at.rsplitn(3, ':');
    let (col, row, file) = (parts.next()?, parts.next()?, parts.next()?);
    let numeric = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    (numeric(col) && numeric(row)).then_some(file)
}

/// Every way a text run that exited `code` with `stderr` misses the JSON run's: its exit
/// code `want`, and per file its `errors`, printed up to [`CAP`] and the rest counted on
/// one `... and N more in <file>` line.
fn text_verdict(
    errors: &BTreeMap<String, usize>,
    want: i32,
    code: i32,
    stderr: &str,
) -> Vec<String> {
    let mut failures = Vec::new();
    if code != want {
        failures.push(format!("the text form exited {code}, the JSON form {want}"));
    }
    let mut printed: BTreeMap<&str, usize> = BTreeMap::new();
    let mut more: BTreeMap<&str, usize> = BTreeMap::new();
    for line in stderr.lines() {
        if let Some(file) = headline_file(line) {
            *printed.entry(file).or_default() += 1;
        } else if let Some((count, file)) = line
            .strip_prefix("... and ")
            .and_then(|rest| rest.split_once(" more in "))
        {
            match count.parse::<usize>() {
                Ok(count) => *more.entry(file).or_default() += count,
                Err(_) => failures.push(format!("a malformed overflow line: {line}")),
            }
        }
    }
    let want_printed: BTreeMap<&str, usize> = errors
        .iter()
        .map(|(file, &count)| (file.as_str(), count.min(CAP)))
        .collect();
    let want_more: BTreeMap<&str, usize> = errors
        .iter()
        .filter(|(_, &count)| count > CAP)
        .map(|(file, &count)| (file.as_str(), count - CAP))
        .collect();
    if printed != want_printed {
        failures.push(format!(
            "the text form printed errors {printed:?} per file, not {want_printed:?}"
        ));
    }
    if more != want_more {
        failures.push(format!(
            "the text form's `... and N more` lines count {more:?}, not {want_more:?}"
        ));
    }
    failures
}

// --- The runner -----------------------------------------------------------------------------

/// How long a case's runs took: the most CPU time and the most wall clock of either.
#[derive(Clone, Copy)]
struct Took {
    cpu: Duration,
    wall: Duration,
}

/// Writes `case`'s tree under `root`, then checks it in both forms, with `home` its
/// `HOME`: every way it misses, and how long its runs took.
fn check(case: &Adversary, root: &Path, home: &Path) -> (Vec<String>, Took) {
    for (path, bytes) in &case.files {
        let path = root.join(path);
        fs::create_dir_all(path.parent().expect("a file has a parent")).expect("a case directory");
        fs::write(&path, bytes).expect("a case file");
    }
    for (path, target) in &case.links {
        let path = root.join(path);
        fs::create_dir_all(path.parent().expect("a link has a parent")).expect("a case directory");
        std::os::unix::fs::symlink(target, &path).expect("a case symlink");
    }
    let run = |args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_afkd"));
        cmd.args(args);
        cmd.arg(root.join(ENTRY));
        let started = Instant::now();
        let (ended, cpu) = bounded(cmd, &[("HOME", home)], case.bounds);
        let wall = started.elapsed();
        (ended, Took { cpu, wall })
    };
    let (json, json_took) = run(&["validate", "--log-format=json"]);
    let (text, text_took) = run(&["validate"]);
    let (json_ok, text_ok) = (json.is_ok(), text.is_ok());
    let mut took = Took {
        cpu: json_took.cpu.max(text_took.cpu),
        wall: json_took.wall.max(text_took.wall),
    };
    let mut failures = Vec::new();
    let errors = match json {
        Ok(exit) => {
            let (missed, errors) =
                json_verdict(&case.expect, Severity::Error, exit.code, &exit.stderr);
            failures.extend(missed);
            if !failures.is_empty() {
                let summary = exit.stdout.lines().next().unwrap_or_default();
                failures.push(format!("its summary: {}", short(summary, 200)));
            }
            Some((exit.code, errors))
        }
        Err(why) => {
            failures.push(format!("validate --log-format=json {why}"));
            None
        }
    };
    match text {
        Ok(exit) => {
            if let Some((want, errors)) = &errors {
                failures.extend(text_verdict(errors, *want, exit.code, &exit.stderr));
            }
        }
        Err(why) => failures.push(format!("validate {why}")),
    }
    let mut forms = vec![
        ("validate --log-format=json", json_ok, json_took.cpu),
        ("validate", text_ok, text_took.cpu),
    ];
    let marks = |severity: Severity| match &case.expect {
        Expect::Marked(markers) => markers.iter().any(|(_, m)| m.severity == severity),
        Expect::Clean | Expect::Errors { .. } => false,
    };
    if marks(Severity::Warning) && marks(Severity::Error) {
        // `afkd lint` runs only on a config `validate` passes.
        failures.push("a case that marks errors marks no warning".to_owned());
    } else if marks(Severity::Warning) {
        let (lint, lint_took) = run(&["lint", "--log-format=json"]);
        took.cpu = took.cpu.max(lint_took.cpu);
        took.wall = took.wall.max(lint_took.wall);
        forms.push(("lint --log-format=json", lint.is_ok(), lint_took.cpu));
        match lint {
            Ok(exit) => {
                let (missed, _) =
                    json_verdict(&case.expect, Severity::Warning, exit.code, &exit.stderr);
                failures.extend(missed.into_iter().map(|why| format!("lint: {why}")));
            }
            Err(why) => failures.push(format!("lint --log-format=json {why}")),
        }
    }
    failures.extend(
        forms
            .into_iter()
            .filter(|&(_, ok, _)| ok)
            .filter_map(|(form, _, cpu)| past_headroom(form, cpu, case.bounds)),
    );
    (failures, took)
}

/// Why `form`'s run fails for the `cpu` it spent under `bounds`, though it ended on its
/// own: past half of its CPU bound.
fn past_headroom(form: &str, cpu: Duration, bounds: Bounds) -> Option<String> {
    (cpu > bounds.cpu / 2).then(|| {
        format!(
            "{form} spent {:.2} s of CPU, past half its {} s bound",
            cpu.as_secs_f64(),
            bounds.cpu.as_secs()
        )
    })
}

/// What `case`'s `failures` come to under its skip: none for a skipped case that misses,
/// and one for a skipped case that passes, whose skip line is then stale.
fn under_skip(case: &Adversary, failures: Vec<String>) -> Vec<String> {
    match (&case.skip, failures.is_empty()) {
        (None, _) => failures,
        (Some(_), false) => Vec::new(),
        (Some(_), true) => vec!["a skipped case passes: drop its skip line".to_owned()],
    }
}

#[test]
fn every_adversarial_case_ends_in_a_diagnostic_within_bounds() {
    let mut failures = String::new();
    let mut slowest: Vec<(Took, String)> = Vec::new();
    let mut ran = 0;
    let generated = generated();
    let mut names: Vec<&str> = generated.iter().map(|case| case.name.as_str()).collect();
    names.sort_unstable();
    names.dedup();
    assert_eq!(
        names.len(),
        generated.len(),
        "two generated cases share a name"
    );
    let all = committed().into_iter().chain(generated.into_iter().map(Ok));
    for case in all {
        let case = match case {
            Ok(case) => case,
            Err(why) => {
                let _ = writeln!(failures, "{why}");
                continue;
            }
        };
        let dir = tempfile::tempdir().expect("tempdir");
        let (root, home) = (dir.path().join("root"), dir.path().join("home"));
        fs::create_dir_all(&root).expect("a config root");
        fs::create_dir_all(&home).expect("a home");
        let (missed, took) = check(&case, &root, &home);
        for why in under_skip(&case, missed) {
            let _ = writeln!(failures, "{}: {why}", case.name);
        }
        slowest.push((took, case.name));
        ran += 1;
    }
    slowest.sort_by_key(|(took, _)| std::cmp::Reverse(took.cpu));
    for (took, name) in slowest.iter().take(5) {
        eprintln!(
            "{name}: {:.2} s CPU, {:.2} s wall",
            took.cpu.as_secs_f64(),
            took.wall.as_secs_f64()
        );
    }
    assert!(ran > 60, "the corpus holds {ran} cases");
    assert!(
        failures.is_empty(),
        "the adversarial corpus misses:\n{failures}"
    );
}

// --- The runner's own bounds ----------------------------------------------------------------

/// `script` run by `sh` under `bounds`.
fn sh(script: &str, bounds: Bounds) -> Result<Exit, String> {
    let mut cmd = Command::new("sh");
    cmd.args(["-c", script]);
    bounded(cmd, &[], bounds).0
}

#[test]
fn a_run_holds_5_s_of_cpu_time_and_a_1_gib_address_space() {
    // Soft, hard, then the address space in KiB.
    let exit = sh("ulimit -t; ulimit -H -t; ulimit -v", BOUNDS).expect("ulimit runs");
    assert_eq!(exit.stdout.trim(), "5\n6\n1048576");
}

#[test]
fn a_case_that_fills_a_file_with_literals_gets_10_s_of_cpu_time() {
    let exit = sh("ulimit -t; ulimit -H -t", FULL_FILE_BOUNDS).expect("ulimit runs");
    assert_eq!(exit.stdout.trim(), "10\n11");
    let generated = generated();
    let held: Vec<(&str, Bounds)> = generated
        .iter()
        .filter(|case| case.bounds != BOUNDS)
        .map(|case| (case.name.as_str(), case.bounds))
        .collect();
    assert_eq!(
        held,
        [
            (
                "expansion/a_4_mib_file_of_tight_map_literals_100_deep",
                FULL_FILE_BOUNDS
            ),
            (
                "expansion/a_4_mib_file_of_tight_struct_literals_100_deep",
                FULL_FILE_BOUNDS
            ),
        ],
        "only the cases that fill a file with literals have bounds of their own"
    );
}

#[test]
fn a_run_past_its_cpu_time_is_killed_and_fails() {
    let bounds = Bounds {
        cpu: Duration::from_secs(1),
        ..BOUNDS
    };
    let started = Instant::now();
    let ended = sh("echo spinning >&2; while :; do :; done", bounds).expect_err("a spin fails");
    assert!(
        ended.starts_with("timed out: past 1 s of CPU time"),
        "{ended}"
    );
    assert!(ended.ends_with("| spinning"), "the stderr tail: {ended}");
    assert!(started.elapsed() < BOUNDS.wall / 2, "the backstop ended it");
    // A child that ignores the soft limit's SIGXCPU is killed at the hard one.
    let ended = sh("trap '' XCPU; while :; do :; done", bounds).expect_err("a spin fails");
    assert!(
        ended.starts_with("timed out: past 1 s of CPU time"),
        "{ended}"
    );
}

#[test]
fn a_run_past_half_its_cpu_time_fails_its_case() {
    let at = |millis| past_headroom("validate", Duration::from_millis(millis), BOUNDS);
    assert_eq!(at(2_500), None, "half the bound is still inside it");
    assert_eq!(
        at(2_600).as_deref(),
        Some("validate spent 2.60 s of CPU, past half its 5 s bound")
    );
    let bounds = Bounds {
        cpu: Duration::from_secs(1),
        ..BOUNDS
    };
    let at = |millis| past_headroom("validate", Duration::from_millis(millis), bounds);
    assert_eq!(at(500), None);
    assert_eq!(
        at(501).as_deref(),
        Some("validate spent 0.50 s of CPU, past half its 1 s bound")
    );
}

#[test]
fn a_run_past_the_wall_clock_backstop_is_killed_and_fails() {
    let bounds = Bounds {
        wall: Duration::from_secs(2),
        ..BOUNDS
    };
    let started = Instant::now();
    let ended = sh("echo sleeping >&2; exec sleep 30", bounds).expect_err("a hang fails");
    assert!(
        ended.starts_with("timed out: past the 2 s wall-clock backstop"),
        "{ended}"
    );
    assert!(ended.ends_with("| sleeping"), "the stderr tail: {ended}");
    assert!(started.elapsed() < Duration::from_secs(15), "killed late");
}

#[test]
fn a_run_killed_by_a_signal_or_panicking_fails() {
    let ended = sh("echo dying >&2; kill -ABRT $$", BOUNDS).expect_err("an abort fails");
    assert!(ended.starts_with("killed by signal 6"), "{ended}");
    assert!(ended.ends_with("| dying"), "the stderr tail: {ended}");
    let ended = sh("exit 101", BOUNDS).expect_err("a panic fails");
    assert!(ended.starts_with("panicked"), "{ended}");
    let ended = sh("exit 2", BOUNDS).expect_err("an unknown code fails");
    assert!(ended.starts_with("exited 2"), "{ended}");
}

#[test]
fn the_verdicts_report_a_missed_marker_an_unclaimed_error_and_a_wrong_count() {
    let reported = |severity: &str, line: usize, message: &str| {
        format!(
            r#"{{"col":1,"end_col":2,"end_line":{line},"file":"daemon.afk","hints":["hint 媒体"],"line":{line},"message":"{message}","notes":[],"severity":"{severity}","source":"X"}}"#
        )
    };
    let object = |line: usize, message: &str| reported("error", line, message);
    let stderr = [
        object(1, "invalid number `1_`"),
        object(2, "unterminated string"),
    ]
    .join("\n");
    let mut marker = error(1, "invalid number");
    marker.labels.push((Part::Hint, "媒体".to_owned()));
    let expect = Expect::Marked(vec![
        (ENTRY.to_owned(), marker),
        (ENTRY.to_owned(), error(3, "unknown name")),
    ]);
    let (failures, errors) = json_verdict(&expect, Severity::Error, 1, &stderr);
    assert_eq!(
        failures,
        [
            "daemon.afk:3: marker not hit: error: unknown name",
            "unclaimed: daemon.afk:2: error: unterminated string",
        ]
    );
    assert_eq!(errors, BTreeMap::from([(ENTRY.to_owned(), 2)]));
    let (failures, _) = json_verdict(&Expect::Clean, Severity::Error, 1, &stderr);
    assert_eq!(failures.len(), 3, "{failures:?}");
    assert_eq!(failures[2], "exited 1, not 0");
    let count = Expect::Errors {
        file: ENTRY.to_owned(),
        count: 3,
        message: "invalid".to_owned(),
    };
    let (failures, _) = json_verdict(&count, Severity::Error, 1, &stderr);
    assert_eq!(
        failures,
        [
            "daemon.afk: 1 errors with `invalid`, not 3",
            "unclaimed: daemon.afk:2: error: unterminated string",
        ]
    );

    // `validate` is held to the errors alone and `afkd lint` to the warnings: a warning
    // marker is lint's, and a warning `validate` printed is unclaimed.
    let warned = Expect::Marked(vec![(ENTRY.to_owned(), warning(4, "is paused"))]);
    let paused = reported(
        "warning",
        4,
        "paused-queue: queue \\\"idle\\\" is paused at capacity 0",
    );
    assert_eq!(
        json_verdict(&warned, Severity::Error, 0, "").0,
        [] as [String; 0],
        "validate prints no warning"
    );
    assert_eq!(
        json_verdict(&warned, Severity::Error, 0, &paused).0,
        ["unclaimed: daemon.afk:4: warning: paused-queue: queue \"idle\" is paused at capacity 0"]
    );
    assert_eq!(
        json_verdict(&warned, Severity::Warning, 1, &paused).0,
        [] as [String; 0],
        "lint claims the warning and exits 1"
    );
    assert_eq!(
        json_verdict(&warned, Severity::Warning, 0, "").0,
        [
            "daemon.afk:4: marker not hit: warning: is paused",
            "exited 0, not 1",
        ]
    );

    // The text form: past the cap, the headlines stop and one line counts the rest.
    let headlines = |count: usize| {
        "daemon.afk:1:6: error: invalid number `1_`\nX :: 1_\n     ^^\n".repeat(count)
    };
    let errors = BTreeMap::from([(ENTRY.to_owned(), CAP + 1)]);
    let text = headlines(CAP) + "... and 1 more in daemon.afk\n";
    assert_eq!(text_verdict(&errors, 1, 1, &text), [] as [String; 0]);
    assert_eq!(text_verdict(&errors, 1, 1, &headlines(CAP)).len(), 1);
    assert_eq!(text_verdict(&errors, 1, 1, &headlines(CAP + 1)).len(), 2);
    assert_eq!(
        text_verdict(&errors, 1, 0, &text),
        ["the text form exited 0, the JSON form 1"]
    );
}

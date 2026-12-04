//! The compiler's fuzzer: random and mutated sources driven through the whole front end —
//! load (lex and parse), resolve, constants, check, and the IR build when that is clean —
//! with every diagnostic rendered as text and as JSON. For every input:
//!
//! - nothing panics;
//! - each run takes at most [`CPU_BOUND`] of the thread's CPU time (a [`BACKSTOP`] of wall
//!   clock catches a hang that spends none);
//! - every diagnostic's span, and every label's, lies inside its file, runs forwards and
//!   sits on character boundaries, and rendering it never panics;
//! - two runs of the same input give the same diagnostics and the same IR, so nothing
//!   reads a map's order.
//!
//! Three generators make the inputs. The **mutation** one takes a seed — a conformance
//! case, an adversarial case or a doc's `afkd` or `conf` fence — and flips, inserts and
//! deletes bytes, deletes, duplicates and swaps tokens, and splices in another seed. The
//! **grammar** one writes plausible programs, type by type, to reach the checker rather
//! than the parser's error path; a sloppy one slips once on purpose. The **tokens** one
//! joins random keywords, punctuation, literals and comments.
//!
//! `cargo test` runs [`DEFAULT_CASES`] per property from a fixed seed, so the gate is a
//! regression check that a diff cannot red by luck. `AFKD_FUZZ_CASES=<n>` runs `n` from a
//! random seed, to explore:
//!
//! ```text
//! AFKD_FUZZ_CASES=100000 cargo test -p afkd-lang --test lang_tests fuzz:: -- --nocapture
//! ```
//!
//! An input that fails is shrunk, then saved as a case of the conformance suite's
//! `adversarial/fuzz/` folder, `// case: fail` and no marker, which the adversarial runner
//! refuses until it has them: whoever fixes the crash trims the input, names it for what it
//! is and writes the markers of the diagnostics it ends in. Proptest's own regression files
//! are off; that folder replaces them.

use std::any::Any;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, LazyLock};
use std::thread;
use std::time::Duration;

use afkd_lang::fence::{build_tree, Found, Frame, Plugins, Shape, DOC_HOME, ENTRY_FILE};
use afkd_lang::parser::LOAD_STACK;
use afkd_lang::{ir, lex, parse, Keyword, Severity, SourceFile, Span};
use proptest::collection::vec;
use proptest::prelude::*;
use proptest::sample::Index;
use proptest::strategy::ValueTree;
use proptest::test_runner::{Config, RngSeed, TestCaseError, TestError, TestRunner};

use crate::conformance_cases::{self, case, cases, installed, shared, Kind, ADVERSARIAL, ROOT};

/// A package tree, as `(path, text)` from the config root; the entry is [`ENTRY_FILE`].
type Tree = Vec<(String, String)>;

/// The CPU time one front-end run may take.
const CPU_BOUND: Duration = Duration::from_secs(2);

/// The wall clock both runs of an input may take, past which it hangs.
const BACKSTOP: Duration = Duration::from_secs(30);

/// The cases a property runs without `AFKD_FUZZ_CASES`.
const DEFAULT_CASES: u32 = 256;

/// The rng seed of a run without `AFKD_FUZZ_CASES`.
const DEFAULT_SEED: u64 = 0xAFCD;

/// The plugins every input sees: those of every conformance case.
static PLUGINS: LazyLock<Plugins> =
    LazyLock::new(|| installed(&shared(), &[]).unwrap_or_else(|err| panic!("{err}")));

// --- The front end and its invariants -------------------------------------------------------

/// What one front-end run of a tree came to.
#[derive(Debug, PartialEq)]
struct Run {
    /// Each diagnostic as its path, its text form and its JSON object.
    lines: Vec<String>,
    /// The IR, when the tree built.
    ir: Option<ir::Program>,
    /// Every span that lies off its file, as [`span_problems`] names it.
    problems: Vec<String>,
}

/// `tree` through the whole front end, as `afk validate` checks it, every diagnostic
/// rendered. One whose span is off its file is reported instead of rendered.
fn front_end(tree: &Tree) -> Run {
    let env = |name: &str| (name == "HOME").then(|| DOC_HOME.to_owned());
    let (found, ir) = build_tree(tree, &PLUGINS, &env, None);
    let mut run = Run {
        lines: Vec::new(),
        ir,
        problems: Vec::new(),
    };
    for found in &found {
        let problems = span_problems(found);
        if problems.is_empty() {
            let rendered = found.diagnostic.render(&found.file);
            run.lines.push(format!(
                "{}\n{rendered}{}",
                found.file.path(),
                found.to_json()
            ));
        }
        run.problems.extend(problems);
    }
    run
}

/// Each way `found`'s span, or one of its labels' spans, is off its file: backwards, past
/// its end, or inside a character.
fn span_problems(found: &Found) -> Vec<String> {
    let diagnostic = &found.diagnostic;
    let text = found.file.text();
    let labels = diagnostic
        .labels
        .iter()
        .filter_map(|label| label.at.map(|at| ("a label's span", at)));
    let mut problems = Vec::new();
    for (what, span) in std::iter::once(("the span", diagnostic.span)).chain(labels) {
        let problem = if span.start > span.end {
            "runs backwards".to_owned()
        } else if span.end > text.len() {
            format!("ends past the file's {} bytes", text.len())
        } else if !text.is_char_boundary(span.start) || !text.is_char_boundary(span.end) {
            "splits a character".to_owned()
        } else {
            continue;
        };
        problems.push(format!(
            "{}: {:?}: {what} {}..{} {problem}",
            found.file.path(),
            diagnostic.message,
            span.start,
            span.end
        ));
    }
    problems
}

/// The CPU time the calling thread has spent.
fn thread_cpu() -> Duration {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `now` is a valid, writable timespec, and the clock id is a constant libc names.
    let read = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &raw mut now) };
    assert_eq!(read, 0, "the thread's CPU clock reads");
    Duration::new(now.tv_sec as u64, now.tv_nsec as u32)
}

/// The CPU time the calling thread has spent since [`thread_cpu`] read `start`.
fn cpu_since(start: Duration) -> Duration {
    thread_cpu()
        .checked_sub(start)
        .expect("the thread's CPU clock does not run backwards")
}

/// Whether `tree` keeps every invariant under `body`, run twice on a thread of
/// [`LOAD_STACK`], the stack `afk validate` loads on: each run within `cpu_bound` of the
/// thread's CPU time, both within `backstop` of wall clock, no span off its file and the
/// two alike. A worker past the backstop is left behind, as a thread cannot be stopped.
fn verdict(
    tree: &Tree,
    body: fn(&Tree) -> Run,
    cpu_bound: Duration,
    backstop: Duration,
) -> Result<(), String> {
    let (send, receive) = mpsc::channel();
    let tree = tree.clone();
    let worker = thread::Builder::new()
        .stack_size(LOAD_STACK)
        .spawn(move || {
            let timed = || {
                let start = thread_cpu();
                let run = body(&tree);
                (run, cpu_since(start))
            };
            let first = timed();
            let second = timed();
            // The receiver is gone only past the backstop.
            let _ = send.send((first, second));
        })
        .expect("a worker thread");
    let ((first, first_cpu), (second, second_cpu)) = match receive.recv_timeout(backstop) {
        Ok(runs) => runs,
        Err(mpsc::RecvTimeoutError::Timeout) => {
            return Err(format!("timed out: past {backstop:?} of wall clock"));
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            let payload = worker
                .join()
                .expect_err("a worker that sends nothing panicked");
            return Err(format!("panicked: {}", panic_message(&*payload)));
        }
    };
    let cpu = first_cpu.max(second_cpu);
    if cpu > cpu_bound {
        return Err(format!("took {cpu:?} of CPU, past {cpu_bound:?}"));
    }
    if !first.problems.is_empty() {
        return Err(format!(
            "spans off the file:\n{}",
            first.problems.join("\n")
        ));
    }
    if first != second {
        let differs = first
            .lines
            .iter()
            .zip(&second.lines)
            .find(|(one, two)| one != two)
            .map(|(one, two)| format!("{one}\nthen\n{two}"));
        return Err(match differs {
            Some(lines) => format!("two runs disagree:\n{lines}"),
            None if first.lines.len() != second.lines.len() => format!(
                "two runs disagree: {} diagnostics, then {}",
                first.lines.len(),
                second.lines.len()
            ),
            None => "two runs disagree on the IR".to_owned(),
        });
    }
    Ok(())
}

/// The message a panic carried.
fn panic_message(payload: &(dyn Any + Send)) -> String {
    match (
        payload.downcast_ref::<&str>(),
        payload.downcast_ref::<String>(),
    ) {
        (Some(message), _) => message.to_string(),
        (_, Some(message)) => message.clone(),
        _ => "a panic with no message".to_owned(),
    }
}

// --- The runner, and the saving of a failure ------------------------------------------------

/// The runner's config: `AFKD_FUZZ_CASES` cases from a random seed, or [`DEFAULT_CASES`]
/// from [`DEFAULT_SEED`].
fn config() -> Config {
    let cases = std::env::var("AFKD_FUZZ_CASES").ok().map(|cases| {
        cases
            .parse::<u32>()
            .unwrap_or_else(|_| panic!("AFKD_FUZZ_CASES is a number of cases, not `{cases}`"))
    });
    Config {
        cases: cases.unwrap_or(DEFAULT_CASES),
        rng_seed: match cases {
            Some(_) => RngSeed::Random,
            None => RngSeed::Fixed(DEFAULT_SEED),
        },
        failure_persistence: None,
        max_shrink_iters: 4096,
        max_shrink_time: 120_000,
        ..Config::default()
    }
}

/// The adversarial folder a found input is saved in.
fn fuzz_dir() -> PathBuf {
    Path::new(ROOT).join(ADVERSARIAL).join("fuzz")
}

/// Runs `property` over `strategy`, every tree held to `check`. A tree that fails is
/// shrunk, saved under `save_to` and named in the panic.
fn fuzz(
    property: &str,
    strategy: impl Strategy<Value = Tree>,
    check: impl Fn(&Tree) -> Result<(), String>,
    save_to: &Path,
) {
    let mut runner = TestRunner::new(config());
    match runner.run(&strategy, |tree| check(&tree).map_err(TestCaseError::fail)) {
        Ok(()) => eprintln!("fuzz {property}: {} cases", runner.config().cases),
        Err(TestError::Fail(why, tree)) => {
            let path = save(property, &tree, save_to);
            panic!(
                "{property}: {}\nsaved as {}; fix it, trim it and write its markers",
                why.message(),
                path.display()
            );
        }
        Err(TestError::Abort(why)) => panic!("{property}: {}", why.message()),
    }
}

/// Saves `tree` under `dir` as a `fail` case with no marker, named for `property` and the
/// tree's hash: `<name>.afk` for an entry file alone, or a directory `<name>/` of its files.
fn save(property: &str, tree: &Tree, dir: &Path) -> PathBuf {
    let name = format!("{property}_{:016x}", fnv1a(tree));
    let alone = matches!(tree.as_slice(), [(path, _)] if path == ENTRY_FILE);
    let path = if alone {
        dir.join(format!("{name}.afk"))
    } else {
        dir.join(&name)
    };
    for (file, text) in tree {
        let to = if alone { path.clone() } else { path.join(file) };
        let text = if file == ENTRY_FILE {
            format!("// case: fail\n{text}")
        } else {
            text.clone()
        };
        fs::create_dir_all(to.parent().expect("a file sits in a directory"))
            .unwrap_or_else(|err| panic!("{}: {err}", dir.display()));
        fs::write(&to, text).unwrap_or_else(|err| panic!("{}: {err}", to.display()));
    }
    path
}

/// The 64-bit FNV-1a hash of `tree`'s paths and texts: stable from run to run and build to
/// build, as a saved case's name must be.
fn fnv1a(tree: &Tree) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for (path, text) in tree {
        for &byte in path.as_bytes().iter().chain(&[0]).chain(text.as_bytes()) {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    }
    hash
}

// --- Generator 1: mutation ------------------------------------------------------------------

/// Every seed the mutator starts from: each conformance case, each committed adversarial
/// case, and each doc fence.
static SEEDS: LazyLock<Vec<Tree>> = LazyLock::new(|| {
    let mut seeds: Vec<Tree> = cases(Path::new(ROOT))
        .into_iter()
        // The conformance runner reports a case that does not read.
        .filter_map(Result::ok)
        .map(|case| case.files)
        .collect();
    seeds.extend(adversarial_cases().into_iter().map(|case| case.files));
    seeds.extend(
        doc_fences()
            .into_iter()
            .map(|text| vec![(ENTRY_FILE.to_owned(), text)]),
    );
    seeds
});

/// Every committed adversarial case that reads.
fn adversarial_cases() -> Vec<conformance_cases::Case> {
    let root = Path::new(ROOT);
    let sorted = |dir: &Path| -> Vec<PathBuf> {
        let mut paths: Vec<_> = fs::read_dir(dir)
            .unwrap_or_else(|err| panic!("{}: {err}", dir.display()))
            .map(|entry| entry.expect("a directory entry").path())
            .collect();
        paths.sort();
        paths
    };
    sorted(&root.join(ADVERSARIAL))
        .iter()
        .flat_map(|topic| sorted(topic))
        .filter_map(|path| case(root, &path).ok())
        .collect()
}

/// The repository's root, where `docs/`, `llms.txt` and `README.md` are.
const REPO: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");

/// The text of every ```` ```afk ````, ```` ```afk fragment ```` and ```` ```conf ````
/// fence of the docs: every page under `docs/`, `llms.txt` and `README.md`. A fence under a
/// `<!-- validate: decl -->` or `steps` directive is the whole file its [`Frame`] checks.
fn doc_fences() -> Vec<String> {
    let mut pages = vec![
        Path::new(REPO).join("llms.txt"),
        Path::new(REPO).join("README.md"),
    ];
    markdown_under(&Path::new(REPO).join("docs"), &mut pages);
    let mut fences = Vec::new();
    for page in pages {
        let text =
            fs::read_to_string(&page).unwrap_or_else(|err| panic!("{}: {err}", page.display()));
        let lines: Vec<&str> = text.lines().collect();
        let mut at = 0;
        while at < lines.len() {
            let opens = matches!(lines[at].trim(), "```afk" | "```afk fragment" | "```conf");
            if !opens {
                at += 1;
                continue;
            }
            let shape = at
                .checked_sub(1)
                .and_then(|above| lines[above].trim().strip_prefix("<!-- validate: "))
                .and_then(|directive| directive.split_whitespace().next())
                .and_then(Shape::parse)
                .unwrap_or(Shape::Complete);
            let close = (at + 1..lines.len())
                .find(|&line| lines[line].trim() == "```")
                .unwrap_or(lines.len());
            let block: String = lines[at + 1..close]
                .iter()
                .fold(String::new(), |mut out, line| {
                    let _ = writeln!(out, "{line}");
                    out
                });
            fences.push(Frame::new(shape, &block, conformance_cases::agents()).text);
            at = close + 1;
        }
    }
    fences
}

/// Every `*.md` file under `dir`, in path order, appended to `pages`.
fn markdown_under(dir: &Path, pages: &mut Vec<PathBuf>) {
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap_or_else(|err| panic!("{}: {err}", dir.display()))
        .map(|entry| entry.expect("a directory entry").path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            markdown_under(&path, pages);
        } else if path.extension().is_some_and(|ext| ext == "md") {
            pages.push(path);
        }
    }
}

/// One edit of a tree's file. A position is an [`Index`], read against the text as it is
/// when the edit applies, so it stays inside as the edits before it change the text.
#[derive(Debug, Clone)]
enum Mutation {
    FlipBit {
        file: Index,
        at: Index,
        bit: u8,
    },
    InsertByte {
        file: Index,
        at: Index,
        byte: u8,
    },
    DeleteBytes {
        file: Index,
        at: Index,
        len: usize,
    },
    DeleteToken {
        file: Index,
        token: Index,
    },
    DuplicateToken {
        file: Index,
        token: Index,
    },
    SwapTokens {
        file: Index,
        one: Index,
        two: Index,
    },
    /// The text up to `cut`, then another seed's entry from `from` on.
    Splice {
        file: Index,
        seed: Index,
        cut: Index,
        from: Index,
    },
}

/// The bytes the lexer turns on, which an inserted byte is most often.
const PUNCTUATION: &[u8] = b"\"`#{}()[]$\\/*:=\n\r";

fn mutation() -> impl Strategy<Value = Mutation> {
    let byte = prop_oneof![
        2 => proptest::sample::select(PUNCTUATION),
        1 => any::<u8>(),
    ];
    prop_oneof![
        (any::<Index>(), any::<Index>(), 0..8u8).prop_map(|(file, at, bit)| Mutation::FlipBit {
            file,
            at,
            bit
        }),
        (any::<Index>(), any::<Index>(), byte).prop_map(|(file, at, byte)| Mutation::InsertByte {
            file,
            at,
            byte
        }),
        (any::<Index>(), any::<Index>(), 1..=8usize)
            .prop_map(|(file, at, len)| Mutation::DeleteBytes { file, at, len }),
        (any::<Index>(), any::<Index>())
            .prop_map(|(file, token)| Mutation::DeleteToken { file, token }),
        (any::<Index>(), any::<Index>())
            .prop_map(|(file, token)| Mutation::DuplicateToken { file, token }),
        (any::<Index>(), any::<Index>(), any::<Index>())
            .prop_map(|(file, one, two)| Mutation::SwapTokens { file, one, two }),
        (
            any::<Index>(),
            any::<Index>(),
            any::<Index>(),
            any::<Index>()
        )
            .prop_map(|(file, seed, cut, from)| Mutation::Splice {
                file,
                seed,
                cut,
                from
            }),
    ]
}

impl Mutation {
    /// The file the edit applies to.
    fn file(&self) -> Index {
        match self {
            Self::FlipBit { file, .. }
            | Self::InsertByte { file, .. }
            | Self::DeleteBytes { file, .. }
            | Self::DeleteToken { file, .. }
            | Self::DuplicateToken { file, .. }
            | Self::SwapTokens { file, .. }
            | Self::Splice { file, .. } => *file,
        }
    }

    /// `text` after the edit, back to text as `afk validate` reads a file's bytes.
    fn apply(&self, text: &str) -> String {
        let mut bytes = text.as_bytes().to_vec();
        let tokens = || -> Vec<Span> {
            lex(text)
                .tokens
                .into_iter()
                .map(|token| token.span)
                .filter(|span| span.start < span.end)
                .collect()
        };
        match self {
            Self::FlipBit { at, bit, .. } => {
                if !bytes.is_empty() {
                    bytes[at.index(text.len())] ^= 1 << bit;
                }
            }
            Self::InsertByte { at, byte, .. } => bytes.insert(at.index(text.len() + 1), *byte),
            Self::DeleteBytes { at, len, .. } => {
                if !bytes.is_empty() {
                    let start = at.index(text.len());
                    bytes.drain(start..(start + len).min(text.len()));
                }
            }
            Self::DeleteToken { token, .. } => {
                if let Some(span) = pick(&tokens(), *token) {
                    bytes.drain(span.start..span.end);
                }
            }
            Self::DuplicateToken { token, .. } => {
                if let Some(span) = pick(&tokens(), *token) {
                    let copy = bytes[span.start..span.end].to_vec();
                    bytes.splice(span.end..span.end, copy);
                }
            }
            Self::SwapTokens { one, two, .. } => {
                let tokens = tokens();
                if let (Some(a), Some(b)) = (pick(&tokens, *one), pick(&tokens, *two)) {
                    let (a, b) = if a.start <= b.start { (a, b) } else { (b, a) };
                    // A token inside another, as an interpolation's are, swaps with nothing.
                    if a.end <= b.start {
                        bytes = [
                            &text.as_bytes()[..a.start],
                            &text.as_bytes()[b.start..b.end],
                            &text.as_bytes()[a.end..b.start],
                            &text.as_bytes()[a.start..a.end],
                            &text.as_bytes()[b.end..],
                        ]
                        .concat();
                    }
                }
            }
            Self::Splice {
                seed, cut, from, ..
            } => {
                let seed = &SEEDS[seed.index(SEEDS.len())];
                let other = seed
                    .iter()
                    .find(|(path, _)| path == ENTRY_FILE)
                    .map_or("", |(_, text)| text.as_str());
                let cut = text.floor_char_boundary(cut.index(text.len() + 1));
                let from = other.floor_char_boundary(from.index(other.len() + 1));
                return format!("{}{}", &text[..cut], &other[from..]);
            }
        }
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

/// The span `index` picks of `spans`, if there are any.
fn pick(spans: &[Span], index: Index) -> Option<Span> {
    (!spans.is_empty()).then(|| spans[index.index(spans.len())])
}

/// A seed with one to eight mutations applied, each to the file it picks.
fn mutated() -> impl Strategy<Value = Tree> {
    (any::<Index>(), vec(mutation(), 1..=8)).prop_map(|(seed, mutations)| {
        let mut tree = SEEDS[seed.index(SEEDS.len())].clone();
        for mutation in &mutations {
            let file = mutation.file().index(tree.len());
            tree[file].1 = mutation.apply(&tree[file].1);
        }
        tree
    })
}

// --- Generator 2: grammar -------------------------------------------------------------------

/// The types a generated value has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ty {
    Int,
    Text,
    Bool,
    Duration,
    Ints,
    Texts,
}

impl Ty {
    const ALL: [Self; 6] = [
        Self::Int,
        Self::Text,
        Self::Bool,
        Self::Duration,
        Self::Ints,
        Self::Texts,
    ];

    fn pick(index: Index) -> Self {
        Self::ALL[index.index(Self::ALL.len())]
    }

    fn spelled(self) -> &'static str {
        match self {
            Self::Int => "int",
            Self::Text => "str",
            Self::Bool => "bool",
            Self::Duration => "duration",
            Self::Ints => "list[int]",
            Self::Texts => "map[str, str]",
        }
    }

    /// The literals of the type, multi-byte text among them.
    fn literals(self) -> &'static [&'static str] {
        match self {
            Self::Int => &["0", "1", "42", "-7", "1_000"],
            Self::Text => &[
                r#""""#,
                r#""plain""#,
                r#""日本 ✓""#,
                r#""Zoë — ×2""#,
                r#""tab\t \"quoted\" \\ ##{not}""#,
            ],
            Self::Bool => &["true", "false"],
            Self::Duration => &["1s", "250ms", "5m", "2h", "1d"],
            Self::Ints => &["[ 1, 2, 3 ]", "[ -1 ]"],
            Self::Texts => &[r#"{ k: "v", "日本": "✓" }"#, r#"{ "web-ui": "" }"#],
        }
    }
}

/// An expression's shape, which [`Writer::expr`] reads against the type it wants: a leaf
/// is a literal or a name in scope, a unary or binary form an operation of that type.
#[derive(Debug, Clone)]
enum Form {
    Leaf(Index),
    Unary(Index, Box<Self>),
    Binary(Index, Box<Self>, Box<Self>),
}

fn form() -> impl Strategy<Value = Form> {
    any::<Index>()
        .prop_map(Form::Leaf)
        .prop_recursive(4, 24, 2, |inner| {
            prop_oneof![
                (any::<Index>(), inner.clone()).prop_map(|(op, a)| Form::Unary(op, Box::new(a))),
                (any::<Index>(), inner.clone(), inner).prop_map(|(op, a, b)| Form::Binary(
                    op,
                    Box::new(a),
                    Box::new(b)
                )),
            ]
        })
}

/// One statement of a generated block.
#[derive(Debug, Clone)]
enum Step {
    /// `v := e`, of the type it picks.
    Local(Index, Form),
    /// `v := Rec{ … }`, of the struct it picks, its fields from the forms.
    Record(Index, Vec<Form>),
    If(Form, Vec<Self>, Vec<Self>),
    /// `for it in <list> { … }`.
    For(Form, Vec<Self>),
    /// `$ echo #{e}`.
    Shell(Form),
    /// `v := p(…)`, of an earlier proc, its arguments from the forms.
    Call(Index, Vec<Form>),
    /// `_ = ask coder(e)`.
    Ask(Form),
}

fn block() -> impl Strategy<Value = Vec<Step>> {
    let leaf = prop_oneof![
        3 => (any::<Index>(), form()).prop_map(|(ty, value)| Step::Local(ty, value)),
        1 => (any::<Index>(), vec(form(), 3)).prop_map(|(of, fields)| Step::Record(of, fields)),
        1 => form().prop_map(Step::Shell),
        1 => (any::<Index>(), vec(form(), 4)).prop_map(|(of, args)| Step::Call(of, args)),
        1 => form().prop_map(Step::Ask),
    ];
    let step = leaf.prop_recursive(3, 24, 4, |inner| {
        prop_oneof![
            (form(), vec(inner.clone(), 0..4), vec(inner.clone(), 0..3))
                .prop_map(|(cond, then, other)| Step::If(cond, then, other)),
            (form(), vec(inner, 0..4)).prop_map(|(list, body)| Step::For(list, body)),
        ]
    });
    vec(step, 0..5)
}

/// A generated proc: its parameters' types, whether it takes an enum parameter last, its
/// return type, its body and what it returns.
#[derive(Debug, Clone)]
struct ProcDef {
    params: Vec<Index>,
    choice: Option<Index>,
    ret: Index,
    body: Vec<Step>,
    value: Form,
}

/// The mistake a sloppy program makes, once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slip {
    /// A name nothing declares, in place of the first leaf.
    UndeclaredName,
    /// A `bool` operand of the first arithmetic.
    WrongOperand,
    /// The first proc's `return` left out.
    MissingReturn,
    /// A constant declared twice.
    DuplicateName,
}

/// A generated program, which [`Writer::program`] writes as one `daemon.afk`.
#[derive(Debug, Clone)]
struct Program {
    consts: Vec<(Index, Form)>,
    /// Each struct's fields' types.
    structs: Vec<Vec<Index>>,
    /// Each enum's number of variants.
    enums: Vec<usize>,
    procs: Vec<ProcDef>,
    /// Each service: whether it is an interval one, and its `on_run`.
    services: Vec<(bool, Vec<Step>)>,
    agent: bool,
    daemon: bool,
    slip: Option<Slip>,
}

fn program() -> impl Strategy<Value = Program> {
    let proc_def = (
        vec(any::<Index>(), 0..4),
        proptest::option::of(any::<Index>()),
        any::<Index>(),
        block(),
        form(),
    )
        .prop_map(|(params, choice, ret, body, value)| ProcDef {
            params,
            choice,
            ret,
            body,
            value,
        });
    let slip = prop_oneof![
        3 => Just(None),
        1 => proptest::sample::select(&[
            Slip::UndeclaredName,
            Slip::WrongOperand,
            Slip::MissingReturn,
            Slip::DuplicateName,
        ][..])
        .prop_map(Some),
    ];
    (
        vec((any::<Index>(), form()), 0..=6),
        vec(vec(any::<Index>(), 1..=3), 0..=2),
        vec(1..=4usize, 0..=2),
        vec(proc_def, 0..=4),
        vec((any::<bool>(), block()), 0..=2),
        any::<bool>(),
        any::<bool>(),
        slip,
    )
        .prop_map(
            |(consts, structs, enums, procs, services, agent, daemon, slip)| Program {
                consts,
                structs,
                enums,
                procs,
                services,
                agent,
                daemon,
                slip,
            },
        )
}

/// What a name in scope holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Holds {
    /// A value of the type; `true` for a constant, whose list and map are not read.
    Value(Ty, bool),
    /// An instance of the struct.
    Record(usize),
    /// A value of the enum.
    Choice(usize),
}

/// Writes a [`Program`] as text, reading each form against the type it wants and the
/// names in scope.
struct Writer<'a> {
    program: &'a Program,
    scopes: Vec<Vec<(String, Holds)>>,
    /// Writing a constant's value, where nothing is called.
    in_constant: bool,
    /// The slip still to make.
    slip: Option<Slip>,
    /// The locals written so far, which number the next.
    locals: usize,
    out: String,
}

/// The agent a generated program asks.
const AGENT: &str = "coder";

impl<'a> Writer<'a> {
    fn program(program: &'a Program) -> String {
        let mut writer = Writer {
            program,
            scopes: vec![Vec::new()],
            in_constant: false,
            slip: program.slip,
            locals: 0,
            out: String::from(
                "import \"afkd\"; import \"svc:interval\"; import \"svc:manual\"; import \"ai:claude\"\n\
                 import \"std:duration\"; import \"std:int\"\n\n",
            ),
        };
        writer.write();
        writer.out
    }

    fn write(&mut self) {
        let program = self.program;
        for (k, fields) in program.structs.iter().enumerate() {
            let _ = writeln!(self.out, "Rec_{k} :: struct {{");
            for (f, ty) in fields.iter().enumerate() {
                let _ = writeln!(self.out, "  f{f}: {},", Ty::pick(*ty).spelled());
            }
            self.out.push_str("}\n\n");
        }
        for (k, variants) in program.enums.iter().enumerate() {
            let variants: Vec<String> = (0..*variants).map(|v| format!("V{v}")).collect();
            let _ = writeln!(self.out, "Col_{k} :: enum {{ {} }}\n", variants.join(", "));
        }
        self.in_constant = true;
        for (k, (ty, value)) in program.consts.iter().enumerate() {
            let ty = Ty::pick(*ty);
            let value = self.expr(value, ty);
            let _ = writeln!(self.out, "CONST_{k} :: {value}");
            self.bind(format!("CONST_{k}"), Holds::Value(ty, true));
        }
        if self.slip == Some(Slip::DuplicateName) {
            self.slip = None;
            let twice = if program.consts.is_empty() { 2 } else { 1 };
            self.out.push_str(&"CONST_0 :: 0\n".repeat(twice));
        }
        self.in_constant = false;
        self.out.push('\n');
        if program.agent {
            let _ = writeln!(self.out, "{AGENT} :: agent(claude) {{ timeout 10m }}\n");
        }
        for (k, def) in program.procs.iter().enumerate() {
            self.proc_def(k, def);
        }
        for (k, (interval, body)) in program.services.iter().enumerate() {
            match interval {
                true => {
                    let _ = writeln!(self.out, "svc_{k} :: service(interval) {{\n  every 1s");
                }
                false => {
                    let _ = writeln!(self.out, "svc_{k} :: service(manual) {{");
                }
            }
            self.out.push_str("  on_run proc(run: afkd.Run) {\n");
            self.block(body, 2);
            self.out.push_str("  }\n}\n\n");
        }
        if program.daemon {
            self.out.push_str("daemon {\n}\n");
        }
    }

    fn proc_def(&mut self, k: usize, def: &ProcDef) {
        let mut params: Vec<String> = Vec::new();
        self.scopes.push(Vec::new());
        for (p, ty) in def.params.iter().enumerate() {
            let ty = Ty::pick(*ty);
            params.push(format!("a{p}: {}", ty.spelled()));
            self.bind(format!("a{p}"), Holds::Value(ty, false));
        }
        if let Some(of) = self.choice(def) {
            params.push(format!("pick: Col_{of} = V0"));
            self.bind("pick".to_owned(), Holds::Choice(of));
        }
        let ret = Ty::pick(def.ret);
        let _ = writeln!(
            self.out,
            "p_{k} :: proc({}) -> {} {{",
            params.join(", "),
            ret.spelled()
        );
        self.block(&def.body, 1);
        if self.slip == Some(Slip::MissingReturn) {
            self.slip = None;
        } else {
            let value = self.expr(&def.value, ret);
            let _ = writeln!(self.out, "  return {value}");
        }
        self.scopes.pop();
        self.out.push_str("}\n\n");
        // A later proc and every service may call it.
        self.bind(format!("p_{k}"), Holds::Value(ret, false));
    }

    /// The enum `def`'s last parameter takes, if it takes one and there is an enum.
    fn choice(&self, def: &ProcDef) -> Option<usize> {
        let enums = self.program.enums.len();
        def.choice.filter(|_| enums > 0).map(|of| of.index(enums))
    }

    fn bind(&mut self, name: String, holds: Holds) {
        self.scopes.last_mut().expect("a scope").push((name, holds));
    }

    /// Every name in scope, innermost last.
    fn names(&self) -> impl Iterator<Item = &(String, Holds)> {
        self.scopes.iter().flatten()
    }

    fn line(&mut self, depth: usize, text: &str) {
        self.out.push_str(&"  ".repeat(depth));
        self.out.push_str(text);
        self.out.push('\n');
    }

    fn fresh(&mut self) -> String {
        self.locals += 1;
        format!("v_{}", self.locals)
    }

    fn block(&mut self, steps: &[Step], depth: usize) {
        self.scopes.push(Vec::new());
        for step in steps {
            self.step(step, depth);
        }
        self.scopes.pop();
    }

    /// `v := value`, a fresh local of type `ty`, then `_ = v`, which reads it: a local nothing
    /// reads is a load error.
    fn local(&mut self, ty: Ty, value: &Form, depth: usize) {
        let value = self.expr(value, ty);
        let name = self.fresh();
        self.line(depth, &format!("{name} := {value}"));
        self.line(depth, &format!("_ = {name}"));
        self.bind(name, Holds::Value(ty, false));
    }

    fn step(&mut self, step: &Step, depth: usize) {
        match step {
            Step::Local(ty, value) => self.local(Ty::pick(*ty), value, depth),
            Step::Record(of, fields) if !self.program.structs.is_empty() => {
                let of = of.index(self.program.structs.len());
                let mut written = Vec::new();
                for (f, ty) in self.program.structs[of].iter().enumerate() {
                    let value = self.expr(&fields[f % fields.len()], Ty::pick(*ty));
                    written.push(format!("f{f}: {value}"));
                }
                let name = self.fresh();
                self.line(
                    depth,
                    &format!("{name} := Rec_{of}{{ {} }}", written.join(", ")),
                );
                self.line(depth, &format!("_ = {name}"));
                self.bind(name, Holds::Record(of));
            }
            Step::Record(_, fields) => self.local(Ty::Int, &fields[0], depth),
            Step::If(cond, then, other) => {
                let cond = self.expr(cond, Ty::Bool);
                self.line(depth, &format!("if {cond} {{"));
                self.block(then, depth + 1);
                if !other.is_empty() {
                    self.line(depth, "} else {");
                    self.block(other, depth + 1);
                }
                self.line(depth, "}");
            }
            Step::For(list, body) => {
                let list = self.expr(list, Ty::Ints);
                self.locals += 1;
                let item = format!("it_{}", self.locals);
                self.line(depth, &format!("for {item} in {list} {{"));
                self.line(depth + 1, &format!("_ = {item}"));
                self.scopes.push(vec![(item, Holds::Value(Ty::Int, false))]);
                self.block(body, depth + 1);
                self.scopes.pop();
                self.line(depth, "}");
            }
            Step::Shell(value) => {
                let value = self.expr(value, Ty::Text);
                self.line(depth, &format!("$ echo #{{{value}}}"));
            }
            Step::Call(of, args) => {
                let procs: Vec<(usize, &ProcDef)> = self
                    .program
                    .procs
                    .iter()
                    .enumerate()
                    .filter(|(k, _)| self.names().any(|(name, _)| *name == format!("p_{k}")))
                    .collect();
                if procs.is_empty() {
                    return self.local(Ty::Int, &args[0], depth);
                }
                let (k, def) = procs[of.index(procs.len())];
                let written: Vec<String> = def
                    .params
                    .iter()
                    .enumerate()
                    .map(|(p, ty)| self.expr(&args[p % args.len()], Ty::pick(*ty)))
                    .collect();
                let ret = Ty::pick(def.ret);
                let name = self.fresh();
                self.line(depth, &format!("{name} := p_{k}({})", written.join(", ")));
                self.line(depth, &format!("_ = {name}"));
                self.bind(name, Holds::Value(ret, false));
            }
            Step::Ask(prompt) if self.program.agent => {
                let prompt = self.expr(prompt, Ty::Text);
                self.line(depth, &format!("_ = ask {AGENT}({prompt})"));
            }
            Step::Ask(prompt) => self.step(&Step::Shell(prompt.clone()), depth),
        }
    }

    /// `form` as an expression of type `want`.
    fn expr(&mut self, form: &Form, want: Ty) -> String {
        match form {
            Form::Leaf(pick) => self.leaf(*pick, want),
            Form::Unary(op, a) => self.unary(*op, a, want),
            Form::Binary(op, a, b) => self.binary(*op, a, b, want),
        }
    }

    /// `form` as an operand of an operator: in parentheses when it is an operation itself.
    fn operand(&mut self, form: &Form, want: Ty) -> String {
        let written = self.expr(form, want);
        match form {
            Form::Leaf(_) => written,
            _ => format!("({written})"),
        }
    }

    fn leaf(&mut self, pick: Index, want: Ty) -> String {
        if self.slip == Some(Slip::UndeclaredName) {
            self.slip = None;
            return "nowhere".to_owned();
        }
        let mut choices: Vec<String> = want.literals().iter().map(ToString::to_string).collect();
        for (name, holds) in self.names() {
            if name.starts_with("p_") {
                continue;
            }
            match *holds {
                Holds::Value(ty, _) if ty == want => choices.push(name.clone()),
                Holds::Value(Ty::Ints, false) if want == Ty::Int => {
                    choices.push(format!("({name}[0] ?? 0)"));
                }
                Holds::Value(Ty::Texts, false) if want == Ty::Text => {
                    choices.push(format!("({name}[\"k\"] ?? \"none\")"));
                }
                Holds::Record(of) => {
                    for (f, ty) in self.program.structs[of].iter().enumerate() {
                        if Ty::pick(*ty) == want {
                            choices.push(format!("{name}.f{f}"));
                        }
                    }
                }
                Holds::Choice(of) if want == Ty::Bool => {
                    let last = self.program.enums[of] - 1;
                    choices.push(format!("({name} == V{last})"));
                }
                _ => {}
            }
        }
        choices.swap_remove(pick.index(choices.len()))
    }

    fn unary(&mut self, op: Index, a: &Form, want: Ty) -> String {
        let op = op.index(3);
        match want {
            // A constant calls nothing, so it has no `len`.
            Ty::Int if self.in_constant => self.operand(a, Ty::Int),
            Ty::Int => {
                let of = [Ty::Ints, Ty::Texts, Ty::Text][op];
                format!("len({})", self.expr(a, of))
            }
            Ty::Text => {
                let of = [Ty::Int, Ty::Text, Ty::Duration][op];
                let inner = self.expr(a, of);
                let text = match of {
                    Ty::Int => format!("int.to_str({inner})"),
                    Ty::Duration => format!("duration.to_str({inner})"),
                    _ => inner,
                };
                format!("\"✓ #{{{text}}} 日本\"")
            }
            Ty::Bool => format!("!{}", self.operand(a, Ty::Bool)),
            Ty::Duration => self.operand(a, Ty::Duration),
            Ty::Ints => format!("[ {} ]", self.expr(a, Ty::Int)),
            Ty::Texts => format!("{{ k: {} }}", self.expr(a, Ty::Text)),
        }
    }

    fn binary(&mut self, op: Index, a: &Form, b: &Form, want: Ty) -> String {
        let arithmetic = |writer: &mut Self, symbol: &str, of: Ty| {
            let left = writer.operand(a, of);
            let right = if writer.slip == Some(Slip::WrongOperand) {
                writer.slip = None;
                "true".to_owned()
            } else {
                writer.operand(b, of)
            };
            format!("{left} {symbol} {right}")
        };
        match want {
            Ty::Int => arithmetic(self, ["+", "-"][op.index(2)], Ty::Int),
            // A string is built by interpolation: `+` joins none, so the slip keeps it.
            Ty::Text if self.slip == Some(Slip::WrongOperand) => arithmetic(self, "+", Ty::Text),
            Ty::Text => {
                let left = self.operand(a, Ty::Text);
                let right = self.operand(b, Ty::Text);
                format!("\"#{{{left}}}#{{{right}}}\"")
            }
            Ty::Duration => arithmetic(self, "+", Ty::Duration),
            Ty::Bool => {
                let (symbol, of) = [
                    ("&&", Ty::Bool),
                    ("||", Ty::Bool),
                    ("<", Ty::Int),
                    ("==", Ty::Int),
                    ("!=", Ty::Text),
                    (">=", Ty::Duration),
                ][op.index(6)];
                format!("{} {symbol} {}", self.operand(a, of), self.operand(b, of))
            }
            Ty::Ints => format!("[ {}, {} ]", self.expr(a, Ty::Int), self.expr(b, Ty::Int)),
            Ty::Texts => format!(
                "{{ k: {}, \"日本 ✓\": {} }}",
                self.expr(a, Ty::Text),
                self.expr(b, Ty::Text)
            ),
        }
    }
}

/// A generated program as a tree of its one entry file.
fn generated() -> impl Strategy<Value = Tree> {
    program().prop_map(|program| vec![(ENTRY_FILE.to_owned(), Writer::program(&program))])
}

// --- Generator 3: tokens --------------------------------------------------------------------

/// The pieces a token soup is made of, besides [`Keyword::ALL`]: definition and setting
/// words, punctuation and operators, names, literals in and out of range, strings open and
/// closed, backtick blocks, `$` lines and comments.
const PIECES: &[&str] = &[
    "agent",
    "service",
    "daemon",
    "jail",
    "lane",
    "queue",
    "on_run",
    "every",
    "timeout",
    "struct",
    "enum",
    "::",
    ":=",
    "=",
    "+=",
    "-=",
    "<-",
    "->",
    "(",
    ")",
    "[",
    "]",
    "{",
    "}",
    ",",
    ";",
    ":",
    ".",
    "~",
    "|",
    "<",
    "<=",
    ">",
    ">=",
    "==",
    "!=",
    "&&",
    "||",
    "??",
    "|>",
    "+",
    "-",
    "*",
    "/",
    "!",
    "..<",
    "?",
    "x",
    "_",
    "snake_case",
    "Pascal",
    "UPPER",
    "名前",
    "run",
    "afkd",
    "0",
    "1",
    "42",
    "1_000",
    "1.5",
    "0.0",
    "18446744073709551616",
    "99999999999999999999999",
    "1e400",
    "5m",
    "250ms",
    "1d",
    "99999999999999999999h",
    "\"s\"",
    "\"s #{x}\"",
    "\"#{",
    "\"open",
    "\"日本 ✓\"",
    "\"\\q\"",
    "\"##{x}\"",
    "`\n  t\n  `\n",
    "`",
    "``",
    "`#{x}`",
    "$ echo\n",
    "$ echo #{x}\n",
    "$",
    "#",
    "#{",
    "// c é\n",
    "/* c */",
    "/*\n*/",
    "/*",
    "*/",
    "#!/usr/bin/env afk\n",
    "\r\n",
    "\t",
    "import \"afkd\"",
    "\"svc:manual\"",
    "\"ai:claude\"",
];

/// Random keywords and pieces, each followed by nothing, a space or a line break.
fn token_soup() -> impl Strategy<Value = Tree> {
    let words: Vec<&'static str> = Keyword::ALL
        .iter()
        .map(|keyword| keyword.as_str())
        .chain(PIECES.iter().copied())
        .collect();
    let piece = (
        proptest::sample::select(words),
        proptest::sample::select(&["", " ", "\n"][..]),
    );
    vec(piece, 0..64).prop_map(|pieces| {
        let text: String = pieces
            .iter()
            .flat_map(|(word, gap)| [*word, *gap])
            .collect();
        vec![(ENTRY_FILE.to_owned(), text)]
    })
}

// --- The properties -------------------------------------------------------------------------

/// Whether `tree` keeps every invariant through the front end.
fn holds(tree: &Tree) -> Result<(), String> {
    verdict(tree, front_end, CPU_BOUND, BACKSTOP)
}

#[test]
fn mutated_sources_never_break_the_front_end() {
    fuzz("mutation", mutated(), holds, &fuzz_dir());
}

#[test]
fn generated_programs_never_break_the_front_end() {
    fuzz("grammar", generated(), holds, &fuzz_dir());
}

#[test]
fn token_soups_never_break_the_front_end() {
    fuzz("tokens", token_soup(), holds, &fuzz_dir());
}

// --- The harness's own tests ----------------------------------------------------------------

#[test]
fn a_failing_input_is_shrunk_and_saved_as_an_adversarial_case() {
    let dir = tempfile::tempdir().unwrap();
    let check = |tree: &Tree| {
        if tree[0].1.contains("proc") {
            Err("holds a proc".to_owned())
        } else {
            Ok(())
        }
    };
    let panic = std::panic::catch_unwind(|| fuzz("tokens", token_soup(), check, dir.path()))
        .expect_err("a soup holding `proc` fails");
    let message = panic_message(&*panic);
    let saved: Vec<PathBuf> = fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(saved.len(), 1, "{saved:?}");
    assert!(
        message.contains(&saved[0].display().to_string()),
        "{message}"
    );
    let text = fs::read_to_string(&saved[0]).unwrap();
    let input = text
        .strip_prefix("// case: fail\n")
        .expect("the fail header");
    assert!(input.contains("proc"), "{input:?}");
    // Shrunk: the one piece that fails, and at most its gap.
    assert!(input.trim() == "proc", "{input:?}");
    let read = case(dir.path(), &saved[0]).unwrap();
    assert_eq!(read.kind, Kind::Fail);
}

#[test]
fn a_multi_file_input_is_saved_as_a_directory_case() {
    let dir = tempfile::tempdir().unwrap();
    let tree: Tree = vec![
        (ENTRY_FILE.to_owned(), "import \"shared\"\n".to_owned()),
        (
            "shared/queues.afk".to_owned(),
            "light :: queue // 日本\n".to_owned(),
        ),
    ];
    let path = save("mutation", &tree, dir.path());
    assert!(path.is_dir(), "{}", path.display());
    let read = case(dir.path(), &path).unwrap();
    assert_eq!(read.kind, Kind::Fail);
    let files: BTreeMap<String, String> = read.files.into_iter().collect();
    assert_eq!(files[ENTRY_FILE], "// case: fail\nimport \"shared\"\n");
    assert_eq!(files["shared/queues.afk"], tree[1].1);
}

#[test]
fn a_span_off_the_file_inside_a_character_or_backwards_is_reported() {
    let file = Arc::new(SourceFile::new(ENTRY_FILE, "é ✓\n"));
    let found = |span: Span, label: Option<Span>| {
        let mut diagnostic = afkd_lang::Diagnostic::error(span, "probe");
        if let Some(at) = label {
            diagnostic = diagnostic.note_at("there", at);
        }
        Found {
            file: Arc::clone(&file),
            diagnostic,
        }
    };
    let problems = |found: Found| span_problems(&found);
    assert_eq!(problems(found(Span::new(0, 2), None)), Vec::<String>::new());
    let past = problems(found(Span::new(5, 9), None));
    assert_eq!(past.len(), 1, "{past:?}");
    assert!(past[0].contains("ends past the file's 7 bytes"), "{past:?}");
    let split = problems(found(Span::new(1, 2), None));
    assert_eq!(split.len(), 1, "{split:?}");
    assert!(split[0].contains("splits a character"), "{split:?}");
    let backwards = problems(found(Span { start: 3, end: 1 }, None));
    assert_eq!(backwards.len(), 1, "{backwards:?}");
    assert!(backwards[0].contains("runs backwards"), "{backwards:?}");
    let label = problems(found(Span::new(0, 2), Some(Span::new(0, 1))));
    assert_eq!(label.len(), 1, "{label:?}");
    assert!(
        label[0].contains("a label's span 0..1 splits a character"),
        "{label:?}"
    );
}

/// A tree [`verdict`]'s own tests hand their bodies.
fn probe() -> Tree {
    vec![(ENTRY_FILE.to_owned(), "X :: 1\n".to_owned())]
}

/// A run of nothing.
fn quiet() -> Run {
    Run {
        lines: Vec::new(),
        ir: None,
        problems: Vec::new(),
    }
}

#[test]
fn a_panic_fails_with_its_message() {
    fn panics(_: &Tree) -> Run {
        panic!("the checker trips on 日本");
    }
    let verdict = verdict(&probe(), panics, CPU_BOUND, BACKSTOP);
    assert_eq!(
        verdict,
        Err("panicked: the checker trips on 日本".to_owned())
    );
}

#[test]
fn a_hang_fails_at_the_wall_clock_backstop() {
    fn sleeps(_: &Tree) -> Run {
        thread::sleep(Duration::from_secs(2));
        quiet()
    }
    let verdict = verdict(&probe(), sleeps, CPU_BOUND, Duration::from_millis(50));
    assert_eq!(
        verdict,
        Err("timed out: past 50ms of wall clock".to_owned())
    );
}

#[test]
fn a_run_past_its_cpu_bound_fails() {
    fn spins(_: &Tree) -> Run {
        let start = thread_cpu();
        while cpu_since(start) < Duration::from_millis(40) {
            std::hint::spin_loop();
        }
        quiet()
    }
    let verdict = verdict(&probe(), spins, Duration::from_millis(20), BACKSTOP);
    let why = verdict.expect_err("40 ms of CPU is past 20 ms");
    assert!(
        why.starts_with("took ") && why.ends_with("of CPU, past 20ms"),
        "{why}"
    );
}

#[test]
fn two_runs_that_disagree_fail() {
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    fn counts(_: &Tree) -> Run {
        let call = CALLS.fetch_add(1, Ordering::SeqCst);
        Run {
            lines: vec![format!("call {call}")],
            ..quiet()
        }
    }
    let verdict = verdict(&probe(), counts, CPU_BOUND, BACKSTOP);
    assert_eq!(
        verdict,
        Err("two runs disagree:\ncall 0\nthen\ncall 1".to_owned())
    );
}

#[test]
fn the_front_end_holds_over_every_seed() {
    // The seeds themselves, unmutated, keep every invariant.
    for seed in SEEDS.iter() {
        if let Err(why) = holds(seed) {
            panic!("{}: {why}\n{}", seed[0].0, seed[0].1);
        }
    }
}

#[test]
fn the_seeds_hold_every_conformance_case_and_every_doc_fence() {
    let fences = doc_fences();
    assert!(fences.len() >= 150, "{} doc fences", fences.len());
    let conformance = cases(Path::new(ROOT)).len();
    let adversarial = adversarial_cases().len();
    assert!(adversarial >= 20, "{adversarial} adversarial cases");
    assert!(
        SEEDS.len() >= conformance + adversarial + fences.len(),
        "{} seeds of {conformance} cases, {adversarial} adversarial ones and {} fences",
        SEEDS.len(),
        fences.len()
    );
    // A `decl` or `steps` fence is seeded in its frame, its imports first.
    assert!(
        fences.iter().any(|fence| fence.starts_with("import ")
            && fence.contains(
                "doc :: service(manual) {\n  jail unconfined\n\n  on_run proc(run: afkd.Run) {\n"
            )),
        "no fence is seeded in a steps frame"
    );
}

#[test]
fn the_grammar_generator_writes_programs_the_checker_reaches() {
    let mut runner = TestRunner::deterministic();
    let strategy = program();
    let env = |name: &str| (name == "HOME").then(|| DOC_HOME.to_owned());
    let (mut parsed, mut built, mut checker_errors) = (0, 0, 0);
    let samples = 256;
    for _ in 0..samples {
        let program = strategy.new_tree(&mut runner).unwrap().current();
        let text = Writer::program(&program);
        let clean_parse = parse(&text, conformance_cases::agents())
            .diagnostics
            .is_empty();
        parsed += usize::from(clean_parse);
        let tree = vec![(ENTRY_FILE.to_owned(), text)];
        let (found, ir) = build_tree(&tree, &PLUGINS, &env, None);
        built += usize::from(ir.is_some());
        let erred = found
            .iter()
            .any(|found| found.diagnostic.severity == Severity::Error);
        checker_errors += usize::from(program.slip.is_some() && clean_parse && erred);
    }
    assert!(parsed * 10 >= samples * 9, "{parsed} of {samples} parse");
    assert!(built * 4 >= samples, "{built} of {samples} build");
    assert!(checker_errors >= 1, "no sloppy program reaches the checker");
}

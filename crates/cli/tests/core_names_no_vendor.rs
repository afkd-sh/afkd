//! The core's vendor contract: **the code of `lang`, `engine`, `sandbox` and `system` names
//! no agent vendor.**
//!
//! CONTRIBUTING.md's workspace section holds that the core knows no vendor: an agent kind reaches
//! it as a declaration, and its sends reach the worker `app::factories` wires for that kind.
//! So no identifier and no literal in the four crates' `src/` may hold `claude` or `codex`, in
//! any case: not `claude_worker`, not `"Codex CLI"`, not a raw or byte string.
//!
//! What is left, and why:
//!
//! - **comments**, doc comments included: a comment may explain a vendor's convention, as
//!   `engine::skills` explains Claude Code's `.claude/` directory;
//! - **test code**: an item under `#[cfg(test)]` or `#[cfg(any(test, feature = "testutil"))]`,
//!   and every file of a module declared under one of them. A test loads the real kinds'
//!   manifests and drives them by name.
//!
//! Any other `cfg` is read as code, so a new spelling of a test gate is a loud false hit,
//! never a silent miss. This file is outside the core, so it may spell the names.

use std::fs;
use std::path::{Path, PathBuf};

use proc_macro2::{Delimiter, LexError, TokenStream, TokenTree};

/// The repository root, reached from this crate the way the `llms.txt` contract
/// reaches it.
const REPO_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");

/// The core crates, under `crates/`.
const CORE: [&str; 4] = ["lang", "engine", "sandbox", "system"];

/// The vendor names, matched lower-cased inside a token's text.
const NAMES: [&str; 2] = ["claude", "codex"];

/// The two spellings of a test gate's predicate, whitespace removed.
const TEST_GATES: [&str; 2] = ["test", "any(test,feature=\"testutil\")"];

/// The item keywords whose item ends at its first brace group or `;`, never a `,`.
const BLOCK_ITEMS: [&str; 8] = [
    "fn",
    "mod",
    "impl",
    "struct",
    "enum",
    "union",
    "trait",
    "macro_rules",
];

/// The item keywords whose item ends only at its `;`.
const SEMI_ITEMS: [&str; 6] = ["const", "static", "use", "type", "let", "extern"];

/// What one file's tokens hold.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Scan {
    /// Each identifier or literal outside test code that names a vendor, with its line.
    hits: Vec<(usize, String)>,
    /// The file modules a test gate declares, as `mod NAME;`.
    pub(crate) test_mods: Vec<String>,
}

/// Reads `source`'s tokens: its vendor hits outside test code, and its test file modules.
pub(crate) fn scan(source: &str) -> Result<Scan, LexError> {
    let mut scan = Scan::default();
    walk(source.parse()?, &mut scan);
    Ok(scan)
}

/// Reads the token trees of `tokens` into `scan`, skipping comments' `doc` attributes and
/// test items, and reading every group inside.
fn walk(tokens: TokenStream, scan: &mut Scan) {
    let trees: Vec<TokenTree> = tokens.into_iter().collect();
    let mut at = 0;
    while at < trees.len() {
        if let Some((inner, attr, next)) = attribute(&trees, at) {
            match gate(&attr) {
                Gate::Doc => at = next,
                // An inner test gate makes the rest of its module test code.
                Gate::Test if inner => return,
                Gate::Test => at = skip_item(&trees, next, scan),
                Gate::Code => {
                    walk(attr, scan);
                    at = next;
                }
            }
            continue;
        }
        match &trees[at] {
            TokenTree::Group(group) => walk(group.stream(), scan),
            TokenTree::Ident(ident) => hit(&ident.to_string(), ident.span().start().line, scan),
            TokenTree::Literal(literal) => {
                hit(&literal.to_string(), literal.span().start().line, scan);
            }
            TokenTree::Punct(_) => {}
        }
        at += 1;
    }
}

/// Records `text` as a hit on `line` when it holds a vendor name.
fn hit(text: &str, line: usize, scan: &mut Scan) {
    let lower = text.to_lowercase();
    if NAMES.iter().any(|name| lower.contains(name)) {
        scan.hits.push((line, text.to_owned()));
    }
}

/// The attribute at `at`, `#[…]` or `#![…]`: whether it is inner, its bracket's tokens, and
/// the index after it.
fn attribute(trees: &[TokenTree], at: usize) -> Option<(bool, TokenStream, usize)> {
    let TokenTree::Punct(hash) = trees.get(at)? else {
        return None;
    };
    if hash.as_char() != '#' {
        return None;
    }
    let inner = matches!(trees.get(at + 1), Some(TokenTree::Punct(p)) if p.as_char() == '!');
    let bracket = at + 1 + usize::from(inner);
    match trees.get(bracket)? {
        TokenTree::Group(group) if group.delimiter() == Delimiter::Bracket => {
            Some((inner, group.stream(), bracket + 1))
        }
        _ => None,
    }
}

/// What an attribute is to the guard.
#[derive(Debug)]
enum Gate {
    /// A comment, as the lexer hands a doc comment over.
    Doc,
    /// A test gate: what it covers is test code.
    Test,
    /// Anything else, read as code.
    Code,
}

/// Reads the attribute whose bracket holds `attr`.
fn gate(attr: &TokenStream) -> Gate {
    let mut trees = attr.clone().into_iter();
    let Some(TokenTree::Ident(name)) = trees.next() else {
        return Gate::Code;
    };
    if name == "doc" {
        return Gate::Doc;
    }
    if name != "cfg" {
        return Gate::Code;
    }
    match (trees.next(), trees.next()) {
        (Some(TokenTree::Group(predicate)), None)
            if predicate.delimiter() == Delimiter::Parenthesis =>
        {
            let spelled: String = predicate
                .stream()
                .to_string()
                .chars()
                .filter(|c| !c.is_whitespace())
                .collect();
            if TEST_GATES.contains(&spelled.as_str()) {
                Gate::Test
            } else {
                Gate::Code
            }
        }
        _ => Gate::Code,
    }
}

/// Skips the test item starting at `at`, its other attributes included, and returns the
/// index after it. A `mod NAME;` it declares goes to `scan`'s test modules.
///
/// A block item (`fn`, `mod`, `impl`, …) ends at its first brace group or `;`, a `const`,
/// `static`, `use`, `type`, `let` or `extern` item at its `;`, and anything else, a field,
/// a match arm or a statement, at the first of the three. A `,` inside a field's generics
/// ends it early, and the rest reads as code: a loud hit, never a silent skip.
fn skip_item(trees: &[TokenTree], mut at: usize, scan: &mut Scan) -> usize {
    while let Some((_, _, next)) = attribute(trees, at) {
        at = next;
    }
    let keyword = trees[at..].iter().find_map(|tree| match tree {
        TokenTree::Ident(ident) => {
            let word = ident.to_string();
            let qualifier = ["pub", "unsafe", "async", "default"].contains(&word.as_str());
            (!qualifier).then_some(word)
        }
        TokenTree::Group(group) if group.delimiter() == Delimiter::Parenthesis => None,
        _ => Some(String::new()),
    });
    let keyword = keyword.unwrap_or_default();
    // A `const fn` and an `extern "C" fn` are fns.
    let fn_like = trees[at..]
        .iter()
        .take_while(|tree| !matches!(tree, TokenTree::Group(_) | TokenTree::Punct(_)))
        .any(|tree| matches!(tree, TokenTree::Ident(ident) if ident == "fn"));
    let block = fn_like || BLOCK_ITEMS.contains(&keyword.as_str());
    let semi_only = !block && SEMI_ITEMS.contains(&keyword.as_str());
    while let Some(tree) = trees.get(at) {
        at += 1;
        match tree {
            TokenTree::Group(group) if group.delimiter() == Delimiter::Brace && !semi_only => {
                return at;
            }
            TokenTree::Punct(p) if p.as_char() == ';' => {
                if keyword == "mod" {
                    if let Some(TokenTree::Ident(name)) = trees.get(at - 2) {
                        scan.test_mods.push(name.to_string());
                    }
                }
                return at;
            }
            TokenTree::Punct(p) if p.as_char() == ',' && !block && !semi_only => {
                return at;
            }
            _ => {}
        }
    }
    at
}

/// Every `.rs` file under `dir`, sorted.
fn rust_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut dirs = vec![dir.to_owned()];
    while let Some(dir) = dirs.pop() {
        let entries =
            fs::read_dir(&dir).unwrap_or_else(|err| panic!("reading {}: {err}", dir.display()));
        for entry in entries {
            let path = entry
                .unwrap_or_else(|err| panic!("reading {}: {err}", dir.display()))
                .path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

/// Where the test modules `test_mods` that `file` declares live, as rustc finds a
/// `mod NAME;` with no `#[path]`: each module's file, then the directory of its children.
///
/// # Panics
///
/// When a module has no file where rustc would look, so a resolution slip is loud.
pub(crate) fn test_files(file: &Path, test_mods: &[String]) -> Vec<PathBuf> {
    let parent = file.parent().expect("a source file is in a directory");
    let stem = file
        .file_stem()
        .and_then(|stem| stem.to_str())
        .expect("a source file has a UTF-8 name");
    let dir = if ["lib", "main", "mod"].contains(&stem) {
        parent.to_owned()
    } else {
        parent.join(stem)
    };
    let mut found = Vec::new();
    for name in test_mods {
        let flat = dir.join(format!("{name}.rs"));
        let nested = dir.join(name).join("mod.rs");
        let module = if flat.is_file() {
            flat
        } else if nested.is_file() {
            nested
        } else {
            panic!(
                "{} declares test module `{name}`, but neither {} nor {} exists",
                file.display(),
                flat.display(),
                nested.display()
            )
        };
        found.push(module);
        found.push(dir.join(name));
    }
    found
}

#[test]
fn the_core_names_no_vendor() {
    let root = Path::new(REPO_ROOT)
        .canonicalize()
        .expect("the repository root resolves");
    let mut scanned = Vec::new();
    let mut hits = Vec::new();
    for krate in CORE {
        let files = rust_files(&root.join("crates").join(krate).join("src"));
        let mut test_paths = Vec::new();
        let mut found = Vec::new();
        for file in &files {
            let source = fs::read_to_string(file)
                .unwrap_or_else(|err| panic!("reading {}: {err}", file.display()));
            let scan = scan(&source)
                .unwrap_or_else(|err| panic!("{} does not lex: {err}", file.display()));
            test_paths.extend(test_files(file, &scan.test_mods));
            found.push((file, scan.hits));
        }
        for (file, file_hits) in found {
            if test_paths.iter().any(|test| file.starts_with(test)) {
                continue;
            }
            let shown = file
                .strip_prefix(&root)
                .expect("a core file is in the repository");
            for (line, token) in file_hits {
                hits.push(format!("{}:{line}: {token}", shown.display()));
            }
            scanned.push(shown.to_owned());
        }
    }

    for file in ["crates/engine/src/eval/stdlib.rs", "crates/lang/src/lib.rs"] {
        assert!(
            scanned.contains(&PathBuf::from(file)),
            "the guard did not read {file}, so it reads less of the core than it should"
        );
    }
    for file in [
        "crates/engine/src/eval/tests.rs",
        "crates/engine/src/eval/tests/parity.rs",
        "crates/engine/src/testutil.rs",
        "crates/lang/src/testload.rs",
    ] {
        assert!(
            !scanned.contains(&PathBuf::from(file)),
            "the guard read {file}, test code it should leave"
        );
    }
    assert!(
        scanned.len() > 100,
        "the guard read only {} files of the core",
        scanned.len()
    );
    assert!(
        hits.is_empty(),
        "the core names a vendor, which CONTRIBUTING.md's workspace section forbids: route the \
         behaviour through the agent kind's declaration or the worker `app::factories` wires \
         for it, never a vendor name in lang, engine, sandbox or system\n{}",
        hits.join("\n")
    );
}

/// `source`'s hits, without their test modules.
fn hits(source: &str) -> Vec<(usize, String)> {
    scan(source).expect("the fixture lexes").hits
}

/// A hit a fixture wants: its line and its token.
type Wanted = (usize, &'static str);

#[test]
fn a_vendor_name_is_a_hit_in_code_and_nowhere_else() {
    let rows: [(&str, &[Wanted], &str); 6] = [
        (
            "//! codex\n// claude\n/* codex /* nested claude */ */\n\
             /// Claude Code's `.claude/`\n/** claude */\nfn f() {}\n",
            &[],
            "a comment is not code",
        ),
        (
            "fn claude_worker() {}\nconst K: &str = \"Codex CLI\";\n\
             const R: &str = r#\"a \"quoted\" CLAUDE\"#;\nconst B: &[u8] = b\"codex\";\n\
             fn f() { format!(\"{}\", \"claude\"); }\n",
            &[
                (1, "claude_worker"),
                (2, "\"Codex CLI\""),
                (3, "r#\"a \"quoted\" CLAUDE\"#"),
                (4, "b\"codex\""),
                (5, "\"claude\""),
            ],
            "each token naming a vendor is a hit at its line",
        ),
        (
            "#[cfg(not(test))]\nconst A: &str = \"claude\";\n\
             #[cfg(target_os = \"linux\")]\nfn codex() {}\n",
            &[(2, "\"claude\""), (4, "codex")],
            "only the two test gates skip an item: another cfg is code",
        ),
        (
            "#[cfg(test)]\nconst A: u8 = 1;\nconst claude: u8 = 2;\n",
            &[(3, "claude")],
            "the test item ends at its `;`, and the item after it is read",
        ),
        (
            "#[expect(dead_code, reason = \"claude\")]\nfn f() {}\n",
            &[(1, "\"claude\"")],
            "an attribute other than a comment is code: its literal is read",
        ),
        (
            "mod a {\n  #![cfg(test)]\n  const X: &str = \"claude\";\n}\nfn codex() {}\n",
            &[(5, "codex")],
            "an inner test gate covers the rest of its module only",
        ),
    ];
    for (source, wanted, why) in rows {
        let wanted: Vec<(usize, String)> = wanted
            .iter()
            .map(|&(line, text)| (line, text.to_owned()))
            .collect();
        assert_eq!(hits(source), wanted, "{why}");
    }
}

#[test]
fn test_code_names_a_vendor_freely() {
    let source = "#[cfg(test)]\nmod tests { const X: &str = \"claude\"; }\n\
                  #[cfg(test)]\nfn f() -> &'static str { \"codex\" }\n\
                  #[cfg(test)]\nuse claude::{x, y};\n\
                  #[cfg(any(test, feature = \"testutil\"))]\npub mod testutil;\n\
                  #[cfg(test)]\n#[derive(Debug)]\nstruct Claude<A, B> { a: A, b: B }\n\
                  impl S {\n  #[cfg(test)]\n  fn claude<A, B>(&self) -> Option<(A, B)> { None }\n}\n\
                  struct T {\n  #[cfg(test)]\n  claude: Arc<AtomicUsize>,\n  kept: u8,\n}\n\
                  #[cfg(test)]\nmod tests;\n";
    assert_eq!(
        scan(source).unwrap(),
        Scan {
            hits: Vec::new(),
            test_mods: vec!["testutil".to_owned(), "tests".to_owned()],
        },
        "every test item is skipped and its file modules listed"
    );
}

#[test]
fn a_test_module_is_found_where_rustc_looks() {
    let root = Path::new(REPO_ROOT);
    let eval = root.join("crates/engine/src/eval.rs");
    assert_eq!(
        test_files(&eval, &["tests".to_owned()]),
        [
            root.join("crates/engine/src/eval/tests.rs"),
            root.join("crates/engine/src/eval/tests"),
        ],
        "a non-root file's module is in the directory named for it"
    );
    let lib = root.join("crates/engine/src/lib.rs");
    assert_eq!(
        test_files(&lib, &["testutil".to_owned()]),
        [
            root.join("crates/engine/src/testutil.rs"),
            root.join("crates/engine/src/testutil"),
        ],
        "a crate root's module is beside it"
    );
}

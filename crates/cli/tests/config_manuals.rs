//! The config-manual contract: afkd's **two** full-length config manuals —
//! `llms.txt` at the repo root and `docs/configuration.md` — stay true to afkd's features
//! they document, and therefore to each other, and leave the language itself to the
//! reference and the guide, which name every word of it.
//!
//! Both are prose, so nothing but a test keeps them honest. Four properties are
//! machine-checked here, each over the page set its claim is about: the snippet gate (1)
//! over [`SNIPPET_PAGES`] — every published page whose `conf` or `afk` fences are real
//! config, so `README.md`, `docs/concepts.md`, `docs/cli.md`, `docs/getting-started.md`,
//! `docs/glossary.md`, `docs/plugins.md`, `docs/language/overview.md`,
//! `docs/language/guide.md`, `docs/language/reference.md` and `docs/language/idioms.md` join
//! the two manuals — the key-inventory pair (2, 3) over [`MANUALS`], with 2's language half
//! over [`LANGUAGE_PAGES`], and property 4 `llms.txt`-only for the reason given:
//!
//! 1. **Every ```` ```conf ```` and ```` ```afk ```` block in [`SNIPPET_PAGES`] is config
//!    language that `afk validate` accepts**, and each block declares its own shape
//!    in-band. The two tags are read alike; the language pages write `afk`. A fence
//!    with no comment above it is a **complete** file, validated byte-for-byte as the
//!    entry file `daemon.afk`, so it carries its own imports, and no `package` line:
//!    no file has one, since its directory names its package. A
//!    partial one carries `<!-- validate: <shape> -->` on the line immediately above the
//!    fence — invisible in the rendered page, never part of the fence info string — and
//!    [`Frame`] supplies the frame around it: a `decl` fence is top-level declarations,
//!    as the spec's own examples are, and a `steps`
//!    fence is the statements of one slot. That frame also brings the
//!    [`frame_definitions`] the fragment references — an agent it sends to, a jail, a
//!    lane or a service it names — so a reference fragment resolves at load without
//!    growing definitions it is not about. A complete fence gets none. Two shapes are
//!    whole files rather than fragments: `file PATH` fences form one package tree, entry
//!    file first, each fence's package the directory of its PATH ([`validation_units`]); and a
//!    `companion` fence is a plugin's config file. An unknown directive, an orphaned one, a
//!    `file` fence outside a tree, a path a tree cannot hold, and an unbalanced `each`
//!    alternative are all hard failures rather than silent skips, and so is an `afk` fence
//!    whose info string is neither `afk` nor `afk fragment`. Blocks fenced as
//!    ```` ```text ```` are grammar sketches, shell transcripts and wire samples, and
//!    ```` ```afk fragment ```` ones are code that cannot stand alone; neither is
//!    validated. The *real binary* is the oracle rather than an in-process load, because
//!    it is what an operator runs. The shapes, the frames, the stand-in plugins and the fence
//!    scanner live in `afkd_lang::fence`, which the site's in-browser checker runs too, so
//!    the in-process check of the same fences ([`fence::check`]) is held to the same
//!    corpus here: what the browser shows a reader is what this test accepts. Both set each
//!    of [`DOC_SECRETS`] to [`fence::DOC_SECRET`]: a fence that reads a secret at load fails
//!    the load without it, as it does on a machine that lacks the secret.
//!    **Every such fence is also in `afk fmt`'s style**, and so is every
//!    ```` ```afk fragment ```` one: its text is exactly what [`fence::format_block`] prints
//!    for it, formatted inside the frame its shape is checked in with only its own lines
//!    compared, a fragment in the first frame it parses in. A fragment that parses in none
//!    is named in [`UNFORMATTED_FRAGMENTS`]. `AFKD_BLESS=1` writes `afk fmt`'s text back
//!    over each fence that differs. The gallery and the tour under `examples/` are held to
//!    the real `afk fmt --check` in the same run.
//!    **A quoted position is the one `afk` prints**: where a page shows a whole file and
//!    quotes in a `text` block what the binary says about it, or about it with a mistake the
//!    page describes, the binary prints the same lines, line and column included. Guide 10.4
//!    shows only the line at fault, so its quote is held to a file of the test's own.
//! 2. **Every word is documented where it belongs.** Every key and kind of afkd's features
//!    in each manual ([`feature_rows`] → each manual), so a key documented in one manual and
//!    missing from the other is red; and every word of the language itself — its keywords,
//!    prelude, std names and primitive types — in the reference and the guide
//!    ([`language_rows`] → each of [`LANGUAGE_PAGES`]), where the manuals send a reader.
//! 3. **Every key a manual names exists in the language** (each manual →
//!    [`inventory`] ∪ [`language_words`] ∪ [`NON_KEY_TOKENS`]). This closes the
//!    universe: an invented key cannot reach a *table* — where no snippet would catch it
//!    — without someone deliberately allowlisting it here.
//! 4. **No secrets, and no stray `~`-paths.** `llms.txt` only — it is the file an
//!    LLM is handed wholesale.
//!
//! A fifth property covers the **CLI** manuals — `docs/cli.md` and the
//! `docs/getting-started.md` / `docs/concepts.md` / `docs/language/guide.md` pages that
//! invoke commands in passing ([`CLI_PAGES`]): every command word and every option they name is one
//! the **real binary** accepts, and the exit codes `docs/cli.md` tabulates are exactly the ones a
//! probe of that binary produces. Same oracle as property 1 — the binary, not a
//! re-reading of `args.rs`.
//!
//! A sixth is house style rather than correctness: **every ```` ```conf ```` fence in
//! `llms.txt`, and every config file under `examples/`, defines a name above its first
//! use**. Top-level names are order-independent within a package, so either order loads;
//! but `llms.txt` is served verbatim at <https://afkd.sh/llms.txt> and the examples are
//! the gallery a reader copies from, so a name defined further down is what a reader —
//! and a model — meets first.
//!
//! A seventh keeps secrets honest: **no page or example gives a secret a literal
//! fallback or writes one in place**. No line of a published page under `docs/`,
//! `README.md`, `llms.txt`, an `.afk` file under `examples/` or the seeded template, comments
//! included, reads a secret's variable as `env.get("NAME") ?? "…"`, or writes a webhook's
//! `secret` as a literal other than [`PLACEHOLDER`]: each reads it so that an unset variable
//! fails the load, naming it.
//!
//! An eighth runs what a new reader runs: **the getting-started page's own service is run as
//! the page shows it**, every command against a real daemon on a freshly seeded home, and
//! every output is the page's, but for its digits and home directory.
//!
//! The inventory is read **live** off the schemas in `afkd_lang::schema`, so a key a
//! schema gains reddens here until both manuals name it. What the schemas do not hold is
//! listed by hand, each row naming its source: the language pages' §2.5 reserved words, each
//! held to `afkd_lang::is_reserved_word` so a stale row reddens, and primitive type words.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use afkd_engine::trace::{NodeKind, NodeStatus};
use afkd_lang::fence::{
    self, define_before_use, frame_definitions, stand_ins, tree_path_fault, Frame, Shape,
    DOC_SECRETS, ENTRY_FILE,
};
use afkd_lang::schema::{self, ValueType};
use afkd_lang::FormatError;

use crate::common::{
    afk_path, clear_layout_env, config_dir, daemon_afk, daemon_log, dir_with_config,
    doc_secret_env, home_env, run_daemon_args, run_subcommand, run_subcommand_args,
    run_subcommand_with_env, signal_child, spawn_headless, spawn_headless_streaming, wait_for,
    wait_or_kill, Daemon, DRAIN_NOTICE, NEUTRAL,
};

/// The value a doc writes for every credential: a doc never needs a real secret.
const PLACEHOLDER: &str = "REPLACE_ME";

/// The repo-root manual, read at compile time.
const LLMS_TXT: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../llms.txt"));

/// The `docs/` manual, read at compile time.
const CONFIGURATION_MD: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../docs/configuration.md"
));

/// The manuals the key-inventory pair runs over: the two full-length config
/// references, which must name the same key set.
const MANUALS: &[(&str, &str)] = &[
    ("llms.txt", LLMS_TXT),
    ("docs/configuration.md", CONFIGURATION_MD),
];

/// The pages that teach and specify the language itself, which must name every word of it
/// ([`language_rows`]): the manuals send a reader here for the language.
const LANGUAGE_PAGES: &[(&str, &str)] = &[
    ("docs/language/reference.md", REFERENCE_MD),
    ("docs/language/guide.md", GUIDE_MD),
];

/// `README.md`, the repository's front door: what afkd is, how to install it, a first config
/// and where the manual is.
const README: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../README.md"));

/// `CONTRIBUTING.md`, which holds what the README handed over: the workspace, the
/// confinement seam, working on the code and the site.
const CONTRIBUTING: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../CONTRIBUTING.md"
));

/// The workspace manifest, whose `members` list is the only authority on what a product
/// crate is. Included at compile time so a member added here rebuilds — and rechecks —
/// the counted claims below.
const CARGO_TOML: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../Cargo.toml"));

/// The CLI reference — the page that documents the command surface in full.
const CLI_MD: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/cli.md"));

/// The getting-started page — the site's front door, which drives the reader through a
/// handful of real invocations.
const GETTING_STARTED_MD: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../docs/getting-started.md"
));

/// The concepts page, which names commands in passing while explaining the pieces.
const CONCEPTS_MD: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../docs/concepts.md"
));

/// The glossary — the one word per concept the other pages use.
const GLOSSARY_MD: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../docs/glossary.md"
));

/// The plugin authoring guide, whose operator-side fences import the guide's own plugin.
const PLUGINS_MD: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../docs/plugins.md"
));

/// The language overview, which tours the language a feature per section, most of its
/// ```` ```afk ```` examples a complete config.
const OVERVIEW_MD: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../docs/language/overview.md"
));

/// The language reference, which specifies the language construct by construct; its
/// examples are complete files and `decl` and `steps` fences.
const REFERENCE_MD: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../docs/language/reference.md"
));

/// The language guide, which teaches the language task by task; chapters 1 to 13 each end
/// in a complete config, and their other examples are mostly `decl` and `steps` fences.
const GUIDE_MD: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../docs/language/guide.md"
));

/// The language idioms, which teaches an agent to write afk the way afk is written: each
/// right form is a `decl` fence.
const IDIOMS_MD: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../docs/language/idioms.md"
));

/// The design record the language was built from, read at compile time.
const RECORD_MD: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../docs/lang-design.md"
));

/// The published pages that put words in an operator's shell. Every command word and
/// option they name has to be one the binary accepts, and — taken together — they must
/// name **every** command it has: a CLI page that silently drops `status` or
/// `self-uninstall` re-creates the gap the pages exist to close.
const CLI_PAGES: &[(&str, &str)] = &[
    ("docs/cli.md", CLI_MD),
    ("docs/getting-started.md", GETTING_STARTED_MD),
    ("docs/concepts.md", CONCEPTS_MD),
    ("docs/language/guide.md", GUIDE_MD),
];

/// The only `~`-anchored paths the manual may name — one per family it has to reach
/// (ADR-0075). The entry file, the plugins root and the user skills tier are
/// **config**-family files, hand-edited beside each other; the codex session map, the daemon
/// log and the due record are afkd-rewritten **state**.
const ALLOWED_HOME_PATHS: &[&str] = &[
    // Config family: the directory itself (the layout table and a tree listing name it),
    // the entry file, the plugins root a companion's config file sits in, and the user skills
    // tier.
    "~/.config/afkd",
    "~/.config/afkd/",
    "~/.config/afkd/daemon.afk",
    "~/.config/afkd/plugins/",
    "~/.config/afkd/skills",
    // State family: the directory — the run corpus's parent too, since the data family is
    // retired (ADR-0075) — and the three leaves the manual names by hand.
    "~/.local/state/afkd",
    "~/.local/state/afkd/codex-sessions.json",
    "~/.local/state/afkd/daemon.log",
    "~/.local/state/afkd/due.json",
    // The operator's own codex config home, which the per-run `CODEX_HOME` deliberately
    // replaces (§9) — vendor-owned, and unaffected by the split: the codex provider reads
    // the real `$HOME`, never afkd's anchors.
    "~/.codex",
];

/// The repo root, reached from this crate the way the manuals above are.
const REPO_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");

/// The packaged systemd unit, read at compile time.
const AFKD_SERVICE: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../packaging/afkd.service"
));

/// The **historical record**, which keeps its pre-ADR-0075 path literals verbatim, and the
/// generated/vendored trees the layout sweep has no business walking.
///
/// `docs/adr/` is the deliberate carve-out (ADR-0075): an ADR body records what was true
/// when it was written, and `docs/adr/README.md`'s rows are one-line summaries *of those
/// ADRs*. Rewriting either would falsify the record it exists to keep. Everything else —
/// production code, tests, live docs, the seeded template, `examples/`, `packaging/`,
/// `tools/vscode-afkd/` — must reach zero.
const SWEEP_EXEMPT: &[&str] = &[
    "docs/adr/",
    // Generated, vendored, or scratch — never tracked, and huge.
    ".git/",
    ".afkd/",
    "target/",
    // This file: the consts above and the needles below quote the forbidden spellings
    // verbatim, so scanning it would report itself.
    "crates/cli/tests/config_manuals.rs",
];

/// The path prefixes that make a `.afkd` literal **home-anchored** — i.e. one of the files
/// ADR-0075 places elsewhere, so such a literal is wrong. `/home/` catches the rendered
/// fixture spellings (`/home/u/.afkd/runs/…`) the placeholder prefixes miss.
///
/// The bare `.afkd/` of ADR-0019's per-project namespace (`<service root>/.afkd/skills`,
/// `work_dir/.afkd/runs`, `.afkd/worktrees/`) hangs off no such prefix, so it is deliberately
/// **not** matched — it is a different directory, one afkd still writes, and needs no allowlist.
const HOME_ANCHORS: &[&str] = &["~/", "$HOME/", "<home>/", "<afkd-home>/", "/home/"];

/// The socket's retired leaf (ADR-0060 §4, ADR-0075): the containing directory is named
/// `afkd`, so the stem is redundant and `afkd.conf` is the rule's last member.
const RETIRED_SOCKET_LEAF: &str = "afkd.sock";

/// The retired **data family**'s two spellings (ADR-0075): the directory afkd never creates,
/// and the variable no code path reads. Both needles in one guard, so "no `~/.local/share/afkd`
/// survives" and "a tree-wide search for `$XDG_DATA_HOME` finds nothing" are discharged
/// together — they are the same drift.
///
/// Deliberately literal, like [`RETIRED_SOCKET_LEAF`]: a regex wide enough to catch a
/// novel spelling would start flagging the historical record's own prose about them.
const RETIRED_DATA_FAMILY: &[&str] = &[".local/share/afkd", "XDG_DATA_HOME"];

/// The test files that must still **spell** the retired socket leaf, because their whole
/// job is to assert its *absence*: the inverted `e2e_headless` guard ("the daemon
/// creates no file named `afkd.sock`") and the `common` helper doc that says which leaf it
/// returns and which it does not. Named individually so the carve-out is a stated decision
/// rather than a blanket "tests are exempt" — [`the_sweep_guards_are_not_vacuous`] proves each
/// one really denies.
const RETIRED_LEAF_DENIERS: &[&str] = &[
    "crates/cli/tests/common.rs",
    "crates/cli/tests/e2e_headless.rs",
];

/// The `conf` blocks `llms.txt` carries — the per-feature ones and the four worked
/// examples — so the snippet test cannot pass vacuously against a file that lost some.
const MIN_CONF_SNIPPETS: usize = 15;

/// Every published page whose ```` ```conf ```` or ```` ```afk ```` fences are real
/// config, with the floor each must keep so a page that loses its examples reds instead of
/// passing on an empty set. All are shipped to a reader: `llms.txt` wholesale, `README.md` as
/// the repository's front door, and the rest onto afkd.sh, which publishes the manual pages, so
/// a snippet that does not load is on the public manual. Every fence is checked with
/// [`seed_plugins`]' plugins installed.
const SNIPPET_PAGES: &[(&str, &str, usize)] = &[
    ("llms.txt", LLMS_TXT, MIN_CONF_SNIPPETS),
    ("docs/configuration.md", CONFIGURATION_MD, 29),
    // The front door keeps exactly one: the first config a stranger reads. The `welcome`
    // service the first run seeds is in `docs/getting-started.md`, and the worked examples
    // belong to `docs/configuration.md` and `examples/gallery/`, which is where the README
    // sends a reader who wants more than a shape.
    ("README.md", README, 1),
    ("docs/concepts.md", CONCEPTS_MD, 4),
    // The companion's settings file, where the page explains how a companion is armed, and
    // the `on({"*": n(1)})` pacer and build of several machines in one configuration.
    ("docs/cli.md", CLI_MD, 3),
    // The service the reader adds, which
    // `the_getting_started_page_s_own_service_runs_as_it_shows` runs.
    ("docs/getting-started.md", GETTING_STARTED_MD, 1),
    // A floor of 0: the page carries no fence of config, and any it grows is validated.
    ("docs/glossary.md", GLOSSARY_MD, 0),
    // The trigger service that imports the guide's own `inbox`, the agent naming its
    // skill, the worker config sending to the guide's own `echoer`, the interval service
    // calling an `inbox` action from any slot, the nightly build editing the message its
    // `telegram` sent, the triage commenting on each issue its `tracker` listed, the ordering
    // passing a listed issue in several parameters, the watch escalating the ticket its `desk`
    // opened, the on-call service opening a ticket with its `helpdesk` account, the
    // `@afkd/telegram` service answering and editing its answer, and the companion's
    // settings file; `e2e_plugin_docs.rs` runs the guide's own plugins' fences live.
    ("docs/plugins.md", PLUGINS_MD, 11),
    // One `afk` fence per section of the tour, the package tree's two files among them;
    // the handle-types, sessions and tracker-plugin fences import the made-up `@acme/kanban`.
    ("docs/language/overview.md", OVERVIEW_MD, 67),
    // The reference's examples, every one a fence that loads: a construct that does not
    // load is shown as a `text` diagnostic instead.
    ("docs/language/reference.md", REFERENCE_MD, 95),
    // The guide's examples: the steps of chapters 1 to 13 as `decl` and `steps` fences, the
    // complete config each ends in, two of them package trees of `file` fences, and chapter
    // 14's scripts.
    ("docs/language/guide.md", GUIDE_MD, 69),
    // The idioms page's right forms: one `decl` fence for each of the seven habits and each of
    // the five calls no lint makes. Its wrong forms are `text` fences, which are not read.
    ("docs/language/idioms.md", IDIOMS_MD, 12),
];

/// The manifest of the companion the manuals' `companion` fences configure, the repo's own
/// example plugin's, which [`stand_ins`] reads rather than retypes.
const WEB_UI_MANIFEST: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../examples/plugins/@examples/web_ui/afkd-plugin.toml"
));

/// Installs the plugins the manuals' fences import or configure under `home`: the
/// [`stand_ins`] `afkd_lang::fence` checks a fence against in process, each manifest written
/// to its install dir and each skill it ships planted under its `skills/`. Nothing is
/// executed — `validate` reads a manifest and never runs the plugin — so no executable is
/// planted beside any of them.
fn seed_plugins(home: &Path) {
    let plugins = config_dir(home).join("plugins");
    let stand_ins = stand_ins(PLUGINS_MD, WEB_UI_MANIFEST).unwrap_or_else(|err| panic!("{err}"));
    for stand_in in stand_ins {
        let dir = plugins.join(&stand_in.install);
        std::fs::create_dir_all(&dir).expect("mk the plugin's dir");
        std::fs::write(dir.join("afkd-plugin.toml"), &stand_in.manifest)
            .expect("write the manifest");
        for skill in &stand_in.skills {
            let skill_dir = dir.join("skills").join(skill);
            std::fs::create_dir_all(&skill_dir).expect("mk the plugin's skill dir");
            std::fs::write(
                skill_dir.join("SKILL.md"),
                format!("---\nname: {skill}\ndescription: Sort one inbox item.\n---\n"),
            )
            .expect("write the skill");
        }
    }
}

/// A hand row's words, as a set.
fn words(words: &[&str]) -> BTreeSet<String> {
    words.iter().map(ToString::to_string).collect()
}

/// Every key and kind of afkd's own features, grouped by where it is read from: the
/// settings of its definitions, and its trigger and agent kinds.
/// **Every** manual in [`MANUALS`] must name every one of them in a backtick span.
///
/// Most rows are read live off the schemas, so the inventory moves with them. Rows are a
/// **union**, so a word that is a key in two places (`timeout`, `jail`, `at`) is one
/// requirement, and a word that is both a key and a value (`host`) is harmless.
fn feature_rows() -> Vec<(String, BTreeSet<String>)> {
    let names = |schema: &schema::Schema| -> BTreeSet<String> {
        schema.names().into_iter().map(str::to_owned).collect()
    };
    let mut rows = vec![
        ("schema::queue()".to_owned(), names(&schema::queue())),
        ("schema::sandbox()".to_owned(), names(&schema::sandbox())),
    ];
    for decl in afkd_app::agents() {
        rows.push((
            format!("afkd_app::agents()[{:?}].schema()", decl.kind),
            names(&decl.schema()),
        ));
    }
    // The agent kinds' one parameter that is no setting: the procs an agent calls as
    // tools, which no schema holds, since a proc is not data (reference §7.6).
    rows.push(("reference §7.6: tools".to_owned(), words(&["tools"])));
    rows.push((
        "schema::service_reserved()".to_owned(),
        names(&schema::service_reserved()),
    ));
    rows.push((
        "schema::service_hooks()".to_owned(),
        names(&schema::service_hooks()),
    ));
    for kind in schema::TRIGGER_KINDS {
        let trigger = schema::trigger(kind).expect("a compiled-in trigger kind has a schema");
        rows.push((
            format!("schema::trigger({kind:?})"),
            names(&trigger.settings),
        ));
    }
    rows.extend([
        (
            "schema::claim_common()".to_owned(),
            names(&schema::claim_common()),
        ),
        ("schema::daemon()".to_owned(), names(&schema::daemon())),
        (
            "schema::TRIGGER_KINDS".to_owned(),
            words(&schema::TRIGGER_KINDS),
        ),
        (
            "afkd_app::agents()".to_owned(),
            words(
                &afkd_app::agents()
                    .iter()
                    .map(|decl| decl.kind.as_str())
                    .collect::<Vec<_>>(),
            ),
        ),
    ]);
    rows
}

/// Every word of the language itself: its keywords, the §2.5 reserved words the keyword
/// table does not hold, the names the std imports bind and the primitive types. The pages
/// that teach and specify the language, [`LANGUAGE_PAGES`], must name every one of them in
/// a backtick span; the manuals document afkd's features and send a reader there for these.
///
/// The §2.5 rows are held to `is_reserved_word` here, so a word the language stops
/// reserving reddens its row rather than lingering in it.
fn language_rows() -> Vec<(String, BTreeSet<String>)> {
    let mut rows = vec![(
        "lexer::Keyword::ALL".to_owned(),
        afkd_lang::Keyword::ALL
            .iter()
            .map(|keyword| keyword.as_str().to_owned())
            .collect(),
    )];
    // Reference §1.6's reserved words the keyword table does not hold.
    for (source, reserved) in [
        // `match` is a keyword the lexer reads as a name, so it still keys a setting.
        ("reference §1.6: match", &["match"][..]),
        // `test` is read by its spelling, like `service`: it starts a test only at the top level
        // before a string.
        ("reference §1.6: test", &["test"][..]),
        (
            "reference §1.6: definition kinds",
            &["jail", "queue", "service"][..],
        ),
        (
            "reference §1.6: prelude",
            &[
                "sh", "exec", "jail", "len", "int", "float", "fail", "inspect", "ok",
            ],
        ),
    ] {
        for word in reserved {
            assert!(
                afkd_lang::is_reserved_word(word),
                "`{word}` ({source}) is no longer a reserved word — drop it from the row"
            );
        }
        rows.push((source.to_owned(), words(reserved)));
    }
    rows.extend([
        // Reference §12.5: the names the std imports bind (`afkd`, `fs`, `git`, …), which are
        // not reserved but are the language's own words.
        (
            "reference §12.5: std package names".to_owned(),
            words(&afkd_lang::std_names(afkd_app::agents())),
        ),
        // Reference §15.1: the word that opens the daemon's settings block, which no schema
        // keys.
        (
            "reference §15.1: the daemon block".to_owned(),
            words(&["daemon"]),
        ),
        // Reference §2.2: the primitive type words, which a type position reads bare.
        (
            "reference §2.2: primitive types".to_owned(),
            words(&["int", "float", "bool", "str", "duration"]),
        ),
        // Reference §2.1: the global types that take other types in brackets, written in small
        // letters as the primitives are.
        (
            "reference §2.1: global types".to_owned(),
            words(&["list", "map", "result"]),
        ),
    ]);
    rows
}

/// The words a manual may name without an allowlist entry, and need not: every bare enum
/// word the live schemas accept as a value (`effort High`, `network []`, a monthly `day`
/// token — sixty-odd of those in prose would be noise, not a reference), the forms
/// `instances` takes (`n`, `on`), the
/// fields every handle carries, the parameters the compiled-in kinds pass their slots (`run`,
/// `changes`, `request`, `outcome`), the std collections (`std`, `svc`, `ai`), and the case
/// everything but a type or a constant is written in. All read live, so a word the language drops
/// reddens the manual that still names it.
fn language_words() -> BTreeSet<String> {
    fn walk(ty: &ValueType, into: &mut BTreeSet<String>) {
        match ty {
            ValueType::Enum(words) => into.extend(words.iter().cloned()),
            ValueType::DeclaredEnum(e) => into.extend(e.members.iter().cloned()),
            ValueType::Or(base, words) => {
                into.extend(words.iter().cloned());
                walk(base, into);
            }
            ValueType::List(item) | ValueType::Map(item, _) => walk(item, into),
            ValueType::Instances => {
                into.extend(schema::INSTANCES_FORMS.iter().map(ToString::to_string));
            }
            _ => {}
        }
    }
    let mut schemas = vec![
        schema::queue(),
        schema::sandbox(),
        schema::service_reserved(),
        schema::claim_common(),
        schema::daemon(),
    ];
    schemas.extend(afkd_app::agents().iter().map(afkd_lang::AgentDecl::schema));
    schemas.extend(
        schema::TRIGGER_KINDS
            .iter()
            .filter_map(|kind| schema::trigger(kind))
            .map(|kind| kind.settings),
    );
    let mut words = BTreeSet::new();
    for schema in &schemas {
        for key in &schema.keys {
            walk(&key.ty, &mut words);
        }
    }
    words.extend(schema::HANDLE_CORE.iter().map(ToString::to_string));
    let slot_params = schema::TRIGGER_KINDS
        .iter()
        .filter_map(|kind| schema::trigger(kind))
        .flat_map(|kind| kind.on_run)
        .chain(schema::hook_params(schema::Timing::PostRun, None));
    words.extend(slot_params.map(|param| param.name));
    words.extend(afkd_lang::collection::COLLECTIONS.map(String::from));
    words.insert(afkd_lang::Case::Lower.label().to_owned());
    words
}

/// Every backticked lowercase-identifier token in either manual's prose that is
/// legitimately **not** a key and that [`language_words`] cannot read live. The list is
/// shared, so an entry earned by one manual is allowlisted in both; the doc→language test
/// is only as strong as this list is small, so each group is deliberate and names what
/// justifies it. An example name — a service, a lane, a package — never belongs here: the
/// prose names it inside a longer span (`develop.0`, `shared.heavy`) instead.
const NON_KEY_TOKENS: &[&str] = &[
    // The fields of the built-in types (reference §2.8, §2.9; `crates/lang/src/types.rs`
    // `PROCESS_RESULT_FIELDS`, `ERROR_FIELDS`, `RUN_FIELDS`, `WEBHOOK_FIELDS` and the reply
    // fields), which the lang crate keeps private, and `ok`, which the manuals name as the
    // field no result, reply or outcome has. `text` is also the plugin wire's answer, which
    // a reply reads as its `value`. `id`, `duration`, `session` and `service` need no row:
    // they are a handle's field, a primitive type, an agent key and a definition kind.
    "ok",
    "error",
    "message",
    "method",
    "path",
    "body",
    "headers",
    "text",
    "value",
    "cost",
    "turns",
    // The `fswatch` key that does not exist — depth is the glob's job.
    "recursive",
    // A tracker plugin's hooks, declared by its manifest rather than by afkd's schemas.
    "on_claim",
    "on_done",
    "on_park",
    "on_fail",
    // The key `session Shared` keeps its conversation under, a word of no schema since the
    // setting's own words are written in Ada_Case (reference §7.5).
    "shared",
    // `main`, the entry file's package (reference §12.2), and `as`, the contextual word of an
    // import's rename (§12.4, §13.2), which the lexer does not reserve.
    "main",
    "as",
    // The binary itself, `afkd`, which the prose names bare; it names nothing in the
    // language, whose runtime types come from `import "afkd"` (§3.4).
    "afkd",
    // `password`'s refused bare word (reference §15.1), which the manuals name where they
    // list the password errors; no schema takes it as a word.
    "none",
    // Stock chord letters that are also duration units.
    "s",
    "h",
    // Named keys the dashboard's key tables name (`crates/lang/src/keymap.rs`
    // `NamedKey::from_token`); `up`/`down` are also action names, so the inventory carries
    // them. A `ctrl-u` spelling never reaches the token scan: `is_lower_ident` rejects a `-`.
    "enter",
    "space",
    "esc",
    "tab",
    "pageup",
    "pagedown",
    "backspace",
    "left",
    "right",
    // Stock chord letters the prose names; `s`/`h` are above.
    "t",
    "r",
    "x",
    "o",
    "i",
    "k",
    "l",
    // The CLI surface: the three checking commands, and the `--log-format` default.
    "validate",
    "doctor",
    "lint",
    "console",
    // The plugin shape word the companion file is named for (ADR-0082 §1); `conf-pack`, the
    // third, needs no row, since `is_lower_ident` rejects its `-`.
    "companion",
    // Markdown fence info strings `llms.txt` explains.
    "conf",
    // Service state words `afk top` / `afk status` print, and the peek's placeholder.
    "queued",
    "checking",
    "empty",
    // External vocabulary the prose quotes: the jail backend, and what a pid namespace
    // closes (`setsid`, `ps`).
    "bwrap",
    "setsid",
    "ps",
];

/// Strips fenced code blocks, returning the surviving prose lines as
/// `(1-based line number, text)`.
///
/// The doc→language claim is about **prose and tables** — that is where an
/// unvalidated key hides, since `every_conf_snippet_passes_afkd_validate` already
/// proves every identifier *inside* a snippet. Stripping first also keeps the fence
/// info strings and every shell word on a `$` line out of the token scan.
fn prose_lines(doc: &str) -> Vec<(usize, &str)> {
    let mut out = Vec::new();
    let mut in_fence = false;
    for (idx, line) in doc.lines().enumerate() {
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if !in_fence {
            out.push((idx + 1, line));
        }
    }
    out
}

/// A unit of `shape` carrying an **unknown name** where the shape puts its code — the
/// denial probe [`every_harness_denies_an_unknown_step_in_the_binary_and_in_process`] checks.
///
/// Slot-shaped rather than a bare `frobnicate`: a bare word is a parse error about the
/// frame, which would prove the harness trips over itself rather than that the block
/// reached the checker.
fn denial_unit(shape: Shape) -> Unit {
    let fence = |body: &str, path: Option<&str>| Snippet {
        line: 1,
        body: body.to_owned(),
        shape,
        each: false,
        path: path.map(str::to_owned),
    };
    match shape {
        Shape::Complete => Unit::Fence(fence(
            "doc :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    frobnicate()\n  }\n}\n",
            None,
        )),
        Shape::Decl => Unit::Fence(fence(
            "doc :: service(manual) {\n  frobnicate true\n  on_run proc(run: afkd.Run) { }\n}\n",
            None,
        )),
        Shape::Steps => Unit::Fence(fence("frobnicate()\n", None)),
        Shape::File => Unit::Tree(vec![
            fence("import \"tools\"\n", Some(ENTRY_FILE)),
            fence(
                "nightly :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    frobnicate()\n  }\n}\n",
                Some("tools/tools.afk"),
            ),
        ]),
        Shape::Companion => Unit::Fence(fence("port 8080\nfrobnicate 3\n", None)),
    }
}

/// One extracted ```` ```conf ```` or ```` ```afk ```` block: where it sits, what it
/// holds, and whether its lines are mutually-exclusive alternatives.
#[derive(Clone, Debug)]
struct Snippet {
    /// 1-based line of the block's **own** opening fence — the only line a failure
    /// message may name, since the harness shifts every line inside the wrapper.
    line: usize,
    /// The fence body, newline-terminated.
    body: String,
    shape: Shape,
    /// The `each` modifier: every non-blank line is a separate alternative, wrapped and
    /// validated on its own, because they cannot coexist in one config.
    each: bool,
    /// Where a [`Shape::File`] fence sits in its package tree, relative to the config
    /// directory; `None` for every other shape.
    path: Option<String>,
}

/// What one `<!-- validate: … -->` line declares about the fence below it.
#[derive(Debug, PartialEq, Eq)]
struct Directive {
    shape: Shape,
    each: bool,
    path: Option<String>,
}

/// The opening of a validate directive; the rest of the line is parsed by
/// [`parse_directive`], so a line that opens one and then malforms is a failure rather
/// than prose.
const DIRECTIVE_OPEN: &str = "<!-- validate:";

/// The opening fence lines of a validated block. The two tags are read alike: `conf` is
/// what the manuals write, `afk` what the language pages write.
const VALIDATED_OPENERS: &[&str] = &["```conf", "```afk"];

/// The opening fence line of code that cannot stand alone, which a language page marks as
/// such rather than framing it in a directive. Known, and never validated, like `text`.
const AFK_FRAGMENT: &str = "```afk fragment";

/// Extracts every ```` ```conf ```` and ```` ```afk ```` block from `page`, with the shape
/// declared above it. The info string must be exactly `conf` or `afk`, so ```` ```text ````
/// sketches and [`AFK_FRAGMENT`] fences are skipped; any other `afk…` info string is a
/// failure, so a mistyped tag cannot drop a fence from the gate unseen.
///
/// Fallible rather than panicking: the structural rejections (an unknown directive, an
/// orphaned one, an unclosed fence) are then *provable* in a unit test instead of needing
/// `catch_unwind`.
fn conf_snippets(page: &str, doc: &str) -> Result<Vec<Snippet>, String> {
    let mut out = Vec::new();
    let mut open: Option<(usize, Directive, Vec<&str>)> = None;
    // A directive line waiting for the fence it describes, as `(line, directive)`.
    let mut pending: Option<(usize, Directive)> = None;
    for (idx, line) in doc.lines().enumerate() {
        let trimmed = line.trim_end();
        match &mut open {
            None => {
                if VALIDATED_OPENERS.contains(&trimmed) {
                    let directive = pending.take().map_or(
                        Directive {
                            shape: Shape::Complete,
                            each: false,
                            path: None,
                        },
                        |(_, directive)| directive,
                    );
                    open = Some((idx + 1, directive, Vec::new()));
                } else if let Some((at, _)) = pending {
                    return Err(orphan_directive(page, at));
                } else if trimmed.starts_with("```afk") && trimmed != AFK_FRAGMENT {
                    return Err(format!(
                        "{page}:{}: unknown fence info string `{}` — an `afk` fence is \
                         ```afk, validated, or ```afk fragment, which is not",
                        idx + 1,
                        &trimmed[3..]
                    ));
                } else if trimmed.trim_start().starts_with(DIRECTIVE_OPEN) {
                    let directive = parse_directive(page, idx + 1, trimmed.trim_start())?;
                    pending = Some((idx + 1, directive));
                }
            }
            Some((start, directive, body)) => {
                if trimmed == "```" {
                    let mut text = body.join("\n");
                    text.push('\n');
                    out.push(Snippet {
                        line: *start,
                        body: text,
                        shape: directive.shape,
                        each: directive.each,
                        path: directive.path.take(),
                    });
                    open = None;
                } else {
                    body.push(line);
                }
            }
        }
    }
    if let Some((start, ..)) = open {
        return Err(format!(
            "{page} has an unclosed ```conf or ```afk fence opened at :{start}"
        ));
    }
    if let Some((at, _)) = pending {
        return Err(orphan_directive(page, at));
    }
    Ok(out)
}

/// The failure for a `<!-- validate: … -->` line that is not immediately above a
/// ```` ```conf ```` or ```` ```afk ```` fence — a mistyped fence, or an
/// [`AFK_FRAGMENT`] that is never validated, must not leave a directive silently doing
/// nothing.
fn orphan_directive(page: &str, at: usize) -> String {
    format!(
        "{page}:{at}: a `{DIRECTIVE_OPEN} … -->` line must sit immediately above a \
         ```conf or ```afk fence — this one does not, so it silently governs nothing"
    )
}

/// Parses one directive line (already trimmed of leading whitespace). The grammar is
/// `<!-- validate: SHAPE -->`, `<!-- validate: SHAPE each -->`, `<!-- validate: each -->`
/// (a complete file written as alternatives), or `<!-- validate: file PATH -->`.
fn parse_directive(page: &str, at: usize, line: &str) -> Result<Directive, String> {
    let malformed = |detail: &str| {
        format!(
            "{page}:{at}: malformed validate directive ({detail}) — write `{DIRECTIVE_OPEN} \
             <shape> [each] -->`, where <shape> is one of {}, or `{DIRECTIVE_OPEN} each -->` \
             for alternatives of a complete file:\n{line}",
            known_shapes()
        )
    };
    let body = line
        .strip_prefix(DIRECTIVE_OPEN)
        .and_then(|rest| rest.strip_suffix("-->"))
        .ok_or_else(|| malformed("the line does not close with `-->`"))?;
    let mut words: Vec<&str> = body.split_whitespace().collect();
    if words.first() == Some(&"file") {
        return match words[1..] {
            [] => Err(malformed("`file` names no path")),
            [path] => match tree_path_fault(path) {
                Some(why) => Err(format!(
                    "{page}:{at}: `file {path}` is not a path in the config tree ({why}) — \
                     write a relative path ending in `.afk`"
                )),
                None => Ok(Directive {
                    shape: Shape::File,
                    each: false,
                    path: Some(path.to_owned()),
                }),
            },
            [_, "each"] => Err(format!(
                "{page}:{at}: `each` does not combine with `file` — a tree's file is one \
                 file, so drop `each`"
            )),
            _ => Err(malformed("more words than `file PATH`")),
        };
    }
    let each = words.last() == Some(&"each");
    if each {
        words.pop();
    }
    let shape = match words.as_slice() {
        [] if each => Shape::Complete,
        [] => return Err(malformed("no shape and no `each`")),
        [word] => Shape::parse(word).ok_or_else(|| {
            format!(
                "{page}:{at}: unknown validate directive `{word}`; known: {}, plus the `each` \
                 modifier",
                known_shapes()
            )
        })?,
        _ => return Err(malformed("more words than `<shape> [each]`")),
    };
    if each && shape == Shape::Companion {
        return Err(format!(
            "{page}:{at}: a `{}` fence is one whole file, so `each` would split it into \
             fragments — drop `each`",
            words[0]
        ));
    }
    Ok(Directive {
        shape,
        each,
        path: None,
    })
}

/// The directive vocabulary, for an error message.
fn known_shapes() -> String {
    Shape::NAMED
        .iter()
        .map(|(name, shape)| match shape {
            Shape::File => format!("`{name} PATH`"),
            _ => format!("`{name}`"),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// What is validated together: one fence alone, or every file of one package tree.
#[derive(Debug)]
enum Unit {
    Fence(Snippet),
    /// The files of one tree, its entry file first.
    Tree(Vec<Snippet>),
}

/// Groups a page's fences into what is validated together: each fence on its own, except
/// that a `file daemon.afk` fence opens a package tree the `file` fences after it join —
/// until the next `conf` fence that is not a `file` one, or the next `file daemon.afk`.
/// Prose and `text` fences may sit between a tree's files, which is how a manual shows
/// the layout of the tree it is building.
///
/// A `file` fence that joins no tree and a path a tree already holds are hard failures:
/// either would otherwise validate a tree other than the one the page shows.
fn validation_units(page: &str, snippets: Vec<Snippet>) -> Result<Vec<Unit>, String> {
    let mut units = Vec::new();
    for snippet in snippets {
        let Some(path) = snippet.path.clone() else {
            units.push(Unit::Fence(snippet));
            continue;
        };
        if path == ENTRY_FILE {
            units.push(Unit::Tree(vec![snippet]));
            continue;
        }
        let Some(Unit::Tree(files)) = units.last_mut() else {
            return Err(format!(
                "{page}:{}: a `file {path}` fence joins the package tree a `file \
                 {ENTRY_FILE}` fence opens — this one follows none, so it would validate \
                 on its own",
                snippet.line
            ));
        };
        if files.iter().any(|file| file.path.as_deref() == Some(&path)) {
            return Err(format!(
                "{page}:{}: `file {path}` is already in the tree the fence at :{} opens — \
                 one tree holds one file per path",
                snippet.line, files[0].line
            ));
        }
        files.push(snippet);
    }
    Ok(units)
}

/// The alternatives inside a fence marked `each`, as `(0-based offset within the body,
/// text)` so a failure can name the alternative's own doc line.
///
/// Splitting on lines is sound only while every alternative is one line, so that is
/// **guarded** rather than trusted: a non-blank line whose braces do not balance would be
/// half of a multi-line alternative, and splitting it would hand the binary a fragment. It
/// fails instead. The brace count is naive (quotes are not parsed), so a legal line
/// carrying a brace inside a string also fails — the safe direction, and loud.
fn each_alternatives(body: &str) -> Result<Vec<(usize, String)>, String> {
    let mut out = Vec::new();
    for (offset, line) in body.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        if !braces_balance(line) {
            return Err(format!(
                "line {} of an `each` fence is not brace-balanced, so splitting on lines would \
                 hand the binary a fragment — keep every alternative on one line, or drop \
                 `each`:\n{line}",
                offset + 1
            ));
        }
        out.push((offset, line.to_owned()));
    }
    Ok(out)
}

/// Whether `{` and `}` balance across `line`, never dipping below zero.
fn braces_balance(line: &str) -> bool {
    let mut depth: i32 = 0;
    for c in line.chars() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth < 0 {
                    return false;
                }
            }
            _ => {}
        }
    }
    depth == 0
}

/// The exact text handed to `afk validate` for a fence of this `shape`: the [`Frame`]
/// `afkd_lang::fence` checks it in.
fn wrapped(shape: Shape, block: &str) -> String {
    Frame::new(shape, block, afkd_app::agents()).text
}

/// The failure message for a snippet the binary rejected. `at` names the page and the
/// line of the block's **own** opening fence — never a wrapped line number, which the
/// harness shifts — and the body shows both the raw block and the exact text validated,
/// so a reader can tell a broken snippet from a broken wrapper.
fn snippet_failure(at: &str, shape: Shape, block: &str, text: &str, output: &str) -> String {
    format!(
        "{at}: this snippet does not validate (shape: {shape:?}).\n\
         --- the block as written ---\n{block}\
         --- the text handed to the binary ---\n{text}\
         --- afk validate ---\n{output}"
    )
}

/// Writes `files` (config-dir-relative path, text) under a fresh `$HOME` with
/// [`seed_plugins`]' plugins installed, and runs `afk validate` there in the docs' check
/// environment ([`doc_secret_env`]), as [`fence::check`] reads it: whether it exited 0, and
/// everything it printed. Exit 0 is the criterion; warnings are tolerated.
fn validate_files(files: &[(&str, &str)]) -> (bool, String) {
    let home = tempfile::TempDir::new().expect("tempdir");
    seed_plugins(home.path());
    for (path, text) in files {
        let path = config_dir(home.path()).join(path);
        std::fs::create_dir_all(path.parent().expect("has parent")).expect("mk the file's dir");
        std::fs::write(&path, text).expect("write the file");
    }
    assert!(
        daemon_afk(home.path()).is_file(),
        "every check writes the entry file, or `validate` would load nothing"
    );
    let out = run_subcommand_with_env(home.path(), "validate", &doc_secret_env());
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.code() == Some(0), combined)
}

/// Checks one fence of `shape` as its shape says: `Ok`, or the failure message naming `at`.
fn check_fence(at: &str, shape: Shape, block: &str) -> Result<(), String> {
    let (text, verdict) = match shape {
        Shape::Complete | Shape::Decl | Shape::Steps => {
            let text = wrapped(shape, block);
            let (ok, output) = validate_files(&[(ENTRY_FILE, &text)]);
            (text, ok.then_some(()).ok_or(output))
        }
        Shape::Companion => {
            let path = fence::companion_path();
            let (ok, output) = validate_files(&[(ENTRY_FILE, ""), (&path, block)]);
            (block.to_owned(), ok.then_some(()).ok_or(output))
        }
        Shape::File => unreachable!("a `file` fence is checked with its tree"),
    };
    verdict.map_err(|output| snippet_failure(at, shape, block, &text, &output))
}

/// [`validate_files`] on a package tree, each fence written at its path.
fn validate_tree(files: &[Snippet]) -> (bool, String) {
    let written: Vec<(&str, &str)> = files
        .iter()
        .map(|file| {
            (
                file.path.as_deref().expect("a tree file has a path"),
                file.body.as_str(),
            )
        })
        .collect();
    validate_files(&written)
}

/// Checks one package tree: every file written at its path, then one `afk validate`. A
/// failure names the page and line of the tree's first fence and prints every file.
fn check_tree(page: &str, files: &[Snippet]) -> Result<(), String> {
    let (ok, output) = validate_tree(files);
    if ok {
        return Ok(());
    }
    let shown: String = files.iter().fold(String::new(), |mut out, file| {
        let _ = write!(
            out,
            "--- {} (the fence at :{}) ---\n{}",
            file.path.as_deref().unwrap_or_default(),
            file.line,
            file.body
        );
        out
    });
    Err(format!(
        "{page}:{}: this package tree does not validate.\n{shown}--- afk validate ---\n{output}",
        files[0].line
    ))
}

/// Checks one [`Unit`] of `page`: a tree as one load, an `each` fence one alternative at a
/// time, anything else as its shape says.
fn check_unit(page: &str, unit: &Unit) -> Result<(), String> {
    let snippet = match unit {
        Unit::Tree(files) => return check_tree(page, files),
        Unit::Fence(snippet) => snippet,
    };
    // An empty file is a valid config, so an emptied fence would pass unseen.
    if snippet.body.trim().is_empty() {
        return Err(format!("{page}:{}: this fence is empty", snippet.line));
    }
    if !snippet.each {
        return check_fence(
            &format!("{page}:{}", snippet.line),
            snippet.shape,
            &snippet.body,
        );
    }
    let alternatives = each_alternatives(&snippet.body)
        .map_err(|err| format!("{page}:{}: {err}", snippet.line))?;
    for (offset, alternative) in alternatives {
        let at = format!(
            "{page}:{} (one alternative of the `each` fence at :{})",
            snippet.line + offset + 1,
            snippet.line
        );
        check_fence(&at, snippet.shape, &alternative)?;
    }
    Ok(())
}

/// The `afk fragment` fences `afk fmt` cannot format, as `(page, the fence's first
/// non-blank line)`. A fragment is formatted in the first frame it parses in, a whole file
/// and then a slot's statements; one that parses in neither is left as written, and must be
/// named here, so none is skipped unseen. Empty: every fragment the pages hold formats.
const UNFORMATTED_FRAGMENTS: &[(&str, &str)] = &[];

/// How a reader brings a fence back into `afk fmt`'s style.
const BLESS_HINT: &str = "rerun with AFKD_BLESS=1 to write `afk fmt`'s text over every such \
                          fence: AFKD_BLESS=1 cargo test -p afkd --test cli_tests \
                          config_manuals::every_conf_fence_is_in_afkd_fmt_style";

/// A fence, or one alternative of an `each` fence, whose text is not what `afk fmt`
/// prints for it.
#[derive(Debug)]
struct Drift {
    /// The failure, naming the page and line.
    message: String,
    /// What a bless writes over the page, or `None` when no rewrite of these lines fixes it.
    rewrite: Option<Rewrite>,
}

/// `afk fmt`'s text for some lines of a page.
#[derive(Debug, Clone)]
struct Rewrite {
    /// The 1-based page line the written text starts on.
    first: usize,
    /// How many lines the written text takes.
    lines: usize,
    /// What `afk fmt` prints for them, newline-terminated.
    text: String,
}

/// `text`'s first non-blank line, trimmed: the line a format failure quotes, and the key
/// of an [`UNFORMATTED_FRAGMENTS`] entry.
fn first_line(text: &str) -> &str {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default()
}

/// The failure message for a fence that is not in `afk fmt`'s style: `at` names the page
/// and the fence's opening line, the fence's first line is quoted, and both texts are shown.
fn fmt_failure(at: &str, shape: Shape, written: &str, formatted: &str) -> String {
    format!(
        "{at}: this fence is not in `afk fmt`'s style (shape: {shape:?}); it opens with\n  {}\n\
         --- the fence as written ---\n{written}\
         --- as `afk fmt` prints it ---\n{formatted}\
         --- to fix ---\n{BLESS_HINT}",
        first_line(written)
    )
}

/// `text` of `shape`, written from page line `first` on, against `afk fmt`'s text for it:
/// `None` when the two agree. A fence `afk fmt` cannot format is a drift no rewrite fixes.
fn drift_of(at: &str, shape: Shape, text: &str, first: usize) -> Option<Drift> {
    match fence::format_block(shape, text, afkd_app::agents()) {
        Ok(formatted) if formatted == text => None,
        Ok(formatted) => Some(Drift {
            message: fmt_failure(at, shape, text, &formatted),
            rewrite: Some(Rewrite {
                first,
                lines: text.lines().count(),
                text: formatted,
            }),
        }),
        Err(err) => {
            let detail = match &err {
                FormatError::Syntax(diagnostics) => {
                    diagnostics.iter().fold(String::new(), |mut out, d| {
                        let _ = write!(out, "\n  {}", d.message);
                        out
                    })
                }
                FormatError::Unsound(_) => String::new(),
            };
            Some(Drift {
                message: format!(
                    "{at}: `afk fmt` cannot format this fence (shape: {shape:?}): {err}{detail}\n\
                     it opens with\n  {}\n--- the fence as written ---\n{text}",
                    first_line(text)
                ),
                rewrite: None,
            })
        }
    }
}

/// The formatting leg of one fence of `page`: every way its text differs from what
/// `afk fmt` prints for it, formatted in its shape's frame ([`fence::format_block`]). A
/// `file` fence is formatted on its own, as `afk fmt` formats a tree file by file, and an
/// `each` fence one alternative at a time, each of which must come back as its own one line.
fn format_leg(page: &str, snippet: &Snippet) -> Vec<Drift> {
    let shape = snippet.shape;
    if !snippet.each {
        let at = format!("{page}:{}", snippet.line);
        return drift_of(&at, shape, &snippet.body, snippet.line + 1)
            .into_iter()
            .collect();
    }
    let alternatives = match each_alternatives(&snippet.body) {
        Ok(alternatives) => alternatives,
        Err(err) => {
            return vec![Drift {
                message: format!("{page}:{}: {err}", snippet.line),
                rewrite: None,
            }]
        }
    };
    let mut drifts = Vec::new();
    for (offset, alternative) in alternatives {
        let line = snippet.line + offset + 1;
        let at = format!(
            "{page}:{line} (one alternative of the `each` fence at :{})",
            snippet.line
        );
        let Some(drift) = drift_of(&at, shape, &format!("{alternative}\n"), line) else {
            continue;
        };
        let lines = drift.rewrite.as_ref().map_or(1, |r| r.text.lines().count());
        drifts.push(match drift.rewrite {
            Some(rewrite) if lines > 1 => Drift {
                message: format!(
                    "{at}: `afk fmt` prints this alternative on {lines} lines, so it cannot \
                     stay one line of an `each` fence — drop `each`, and write the fence as \
                     `afk fmt` prints its alternatives; it opens with\n  {}\n\
                     --- as `afk fmt` prints it ---\n{}",
                    first_line(&alternative),
                    rewrite.text
                ),
                rewrite: None,
            },
            _ => drift,
        });
    }
    drifts
}

/// Every [`AFK_FRAGMENT`] fence of `page`, as `(1-based line of its opening fence, body)`,
/// the body newline-terminated.
fn fragment_fences(page: &str, doc: &str) -> Result<Vec<(usize, String)>, String> {
    let mut out = Vec::new();
    let mut open: Option<(usize, Vec<&str>)> = None;
    for (idx, line) in doc.lines().enumerate() {
        let trimmed = line.trim_end();
        match &mut open {
            None if trimmed == AFK_FRAGMENT => open = Some((idx + 1, Vec::new())),
            None => {}
            Some((start, body)) if trimmed == "```" => {
                out.push((*start, format!("{}\n", body.join("\n"))));
                open = None;
            }
            Some((_, body)) => body.push(line),
        }
    }
    match open {
        Some((start, _)) => Err(format!(
            "{page} has an unclosed ```afk fragment fence opened at :{start}"
        )),
        None => Ok(out),
    }
}

/// The formatting leg of `page`'s [`AFK_FRAGMENT`] fences: each one formatted in the first
/// frame it parses in — a whole file, then a slot's statements — must already be in
/// `afk fmt`'s style. One that parses in neither must be in `exempt`, and one in `exempt`
/// that parses is a stale entry.
fn fragment_leg(page: &str, doc: &str, exempt: &[(&str, &str)]) -> Result<Vec<Drift>, String> {
    let mut drifts = Vec::new();
    for (line, body) in fragment_fences(page, doc)? {
        let at = format!("{page}:{line}");
        let first = first_line(&body);
        let listed = exempt.contains(&(page, first));
        let parses = |shape: &Shape| {
            !matches!(
                fence::format_block(*shape, &body, afkd_app::agents()),
                Err(FormatError::Syntax(_))
            )
        };
        let message = |message: String| Drift {
            message,
            rewrite: None,
        };
        let frame = [Shape::Complete, Shape::Steps].into_iter().find(parses);
        match (frame, listed) {
            (None, true) => {}
            (None, false) => drifts.push(message(format!(
                "{at}: `afk fmt` cannot parse this `afk fragment` fence as a whole file or as \
                 a slot's statements, and it is not in `UNFORMATTED_FRAGMENTS` — make it \
                 parse, or add `({page:?}, {first:?})` there to leave it as written; it opens \
                 with\n  {first}"
            ))),
            (Some(shape), true) => drifts.push(message(format!(
                "{at}: `({page:?}, {first:?})` is in `UNFORMATTED_FRAGMENTS`, but `afk fmt` \
                 parses this fragment in the `{}` frame — drop it from the list",
                shape.name()
            ))),
            (Some(shape), false) => drifts.extend(drift_of(&at, shape, &body, line + 1)),
        }
    }
    Ok(drifts)
}

/// `doc` with each of `rewrites` written over the lines it names, last first so the lines
/// above each one stay where they are.
fn rewritten(doc: &str, rewrites: &[Rewrite]) -> String {
    let mut lines: Vec<&str> = doc.lines().collect();
    let mut rewrites = rewrites.to_vec();
    rewrites.sort_by_key(|rewrite| std::cmp::Reverse(rewrite.first));
    for rewrite in &rewrites {
        let at = rewrite.first - 1;
        lines.splice(at..at + rewrite.lines, rewrite.text.lines());
    }
    let mut text = lines.join("\n");
    if doc.ends_with('\n') {
        text.push('\n');
    }
    text
}

/// Writes `rewrites` over `page` on disk under [`REPO_ROOT`]. The page on disk must still
/// be the `doc` this test was built with, or the line numbers would name other lines.
fn bless(page: &str, doc: &str, rewrites: &[Rewrite]) {
    if rewrites.is_empty() {
        return;
    }
    let path = PathBuf::from(REPO_ROOT).join(page);
    let on_disk =
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    assert!(
        on_disk == doc,
        "{page} changed since this test was built; rerun it, so it rewrites the page it read"
    );
    std::fs::write(&path, rewritten(doc, rewrites))
        .unwrap_or_else(|e| panic!("write {}: {e}", path.display()));
}

/// `text` with one space put before its first non-blank line: the smallest drift from
/// `afk fmt`'s style, which every fence must be caught with.
fn with_an_extra_space(text: &str) -> String {
    let at = text.len() - text.trim_start().len();
    let line_start = text[..at].rfind('\n').map_or(0, |nl| nl + 1);
    format!("{} {}", &text[..line_start], &text[line_start..])
}

/// Every single-backtick span interior on `line`, e.g. `` `sh("<cmd>")` `` → `sh("<cmd>")`.
/// Splitting on backticks makes the odd-indexed pieces the span interiors; a line with an
/// unbalanced backtick yields a trailing piece that is not a span, which every caller's own
/// shape test rejects anyway.
fn inline_code_spans(line: &str) -> Vec<&str> {
    line.split('`')
        .enumerate()
        .filter_map(|(i, piece)| (i % 2 == 1).then_some(piece))
        .collect()
}

/// Every single-backtick span in `line` whose whole content is a lowercase
/// identifier, e.g. `` `work_dir` `` — the shape a key is written in.
/// A span with a space, a quote, or a placeholder (`` `sh("<cmd>")` ``) is not
/// a key claim and is skipped.
fn inline_code_tokens(line: &str) -> Vec<String> {
    inline_code_spans(line)
        .into_iter()
        .filter(|piece| is_lower_ident(piece))
        .map(str::to_owned)
        .collect()
}

/// Every inline code span on `line` that is a whole identifier, any case: what a page
/// names.
fn inline_code_words(line: &str) -> Vec<String> {
    inline_code_spans(line)
        .into_iter()
        .filter(|piece| {
            piece.starts_with(|c: char| c.is_ascii_alphabetic())
                && piece.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
        .map(str::to_owned)
        .collect()
}

/// A `[a-z][a-z0-9_]*` token.
fn is_lower_ident(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_lowercase() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// The union of every [`feature_rows`] and [`language_rows`] row: every word the language
/// and afkd's features recognize as a key, a keyword or a kind.
fn inventory() -> BTreeSet<String> {
    feature_rows()
        .into_iter()
        .chain(language_rows())
        .flat_map(|(_, keys)| keys)
        .collect()
}

/// The widest line `llms.txt` may carry, in terminal columns.
const LLMS_TXT_MAX_COLUMNS: usize = 100;

/// The display column of every table pipe on `line`: each `|` not escaped as `\|`,
/// measured as the terminal width of the text before it. Measuring the prefix as one
/// string (rather than summing per-char widths) keeps an emoji with its VS16 at the width
/// a terminal gives it.
fn pipe_columns(line: &str) -> Vec<usize> {
    let bytes = line.as_bytes();
    (0..bytes.len())
        .filter(|&i| bytes[i] == b'|' && (i == 0 || bytes[i - 1] != b'\\'))
        .map(|i| unicode_width::UnicodeWidthStr::width(&line[..i]))
        .collect()
}

#[test]
fn llms_txt_is_laid_out_for_a_raw_text_reader() {
    // The site serves `llms.txt` byte for byte and nothing renders it, so its plain-text
    // layout is the only one it has: a table is readable only if every pipe of a column
    // sits at one display column, and a line past 100 columns wraps in a reader's pager.
    let mut offenders = Vec::new();

    // (a) Consecutive `|` lines outside a fence are one table; each row's pipes must land
    // where the header's do.
    let prose = prose_lines(LLMS_TXT);
    let mut header: Option<(usize, Vec<usize>)> = None;
    for (line, text) in prose {
        if !text.starts_with('|') {
            header = None;
            continue;
        }
        let columns = pipe_columns(text);
        match &header {
            Some((prev, want)) if *prev + 1 == line => {
                if columns != *want {
                    offenders.push(format!(
                        "llms.txt:{line}: pipes at {columns:?}, the header's at {want:?}"
                    ));
                }
                header = Some((line, want.clone()));
            }
            _ => header = Some((line, columns)),
        }
    }

    // (b) Every line, fenced or not.
    for (idx, text) in LLMS_TXT.lines().enumerate() {
        let width = unicode_width::UnicodeWidthStr::width(text);
        if width > LLMS_TXT_MAX_COLUMNS {
            offenders.push(format!("llms.txt:{}: {width} columns", idx + 1));
        }
    }

    assert!(
        offenders.is_empty(),
        "llms.txt is read as raw text: pad every table cell so each column's pipes share a \
         display column (an emoji is 2 cells), and wrap every line at \
         {LLMS_TXT_MAX_COLUMNS} columns:\n{}",
        offenders.join("\n")
    );
}

#[test]
fn every_conf_snippet_passes_afkd_validate() {
    // The real binary is the oracle, over every published page rather than
    // `llms.txt` alone: each fence is written into a controlled `$HOME` with the manuals'
    // plugins installed — as the entry file when it is complete, inside its frame when it
    // is partial, at its path when it is one file of a tree — and validated on its own.
    // Every failure is collected, so one run names every broken fence.
    let mut failures = Vec::new();
    for (page, doc, floor) in SNIPPET_PAGES {
        let snippets = conf_snippets(page, doc).unwrap_or_else(|err| panic!("{err}"));
        assert!(
            snippets.len() >= *floor,
            "{page} has only {} validated snippets; it is supposed to carry at least {floor}, so \
             this test cannot pass vacuously against a page that lost its examples",
            snippets.len()
        );
        for unit in validation_units(page, snippets).unwrap_or_else(|err| panic!("{err}")) {
            if let Err(failure) = check_unit(page, &unit) {
                failures.push(failure);
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} fence(s) do not validate:\n\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}

/// The plugins [`seed_plugins`] installs, as [`fence::check`] takes them in process.
fn in_process_plugins() -> fence::Plugins {
    let stand_ins = stand_ins(PLUGINS_MD, WEB_UI_MANIFEST).unwrap_or_else(|err| panic!("{err}"));
    fence::Plugins::new(&stand_ins, afkd_app::agents()).unwrap_or_else(|err| panic!("{err}"))
}

/// Checks `input` with [`fence::check`]: `Err` with every error rendered, naming `at`.
/// Warnings are tolerated, as `afk validate`'s exit code tolerates them.
fn check_in_process(
    at: &str,
    input: &fence::Input,
    plugins: &fence::Plugins,
) -> Result<(), String> {
    let errors: String = fence::check(input, plugins)
        .iter()
        .filter(|found| found.diagnostic.severity == afkd_lang::Severity::Error)
        .map(|found| found.diagnostic.render(&found.file))
        .collect();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(format!("{at}: does not check clean in process:\n{errors}"))
    }
}

/// The in-process checks one [`Unit`] of `page` is, the way [`check_unit`] hands it to the
/// binary: a tree as one check, an `each` fence one alternative at a time. Each comes with
/// where it is, to name it.
fn unit_inputs(page: &str, unit: &Unit) -> Result<Vec<(String, fence::Input)>, String> {
    let snippet = match unit {
        Unit::Tree(files) => {
            let tree = files
                .iter()
                .map(|file| {
                    (
                        file.path.clone().expect("a tree file has a path"),
                        file.body.clone(),
                    )
                })
                .collect();
            let at = format!("{page}:{} (a package tree)", files[0].line);
            return Ok(vec![(at, fence::Input::Tree(tree))]);
        }
        Unit::Fence(snippet) => snippet,
    };
    let block = |source: &str| fence::Input::Block {
        shape: snippet.shape,
        source: source.to_owned(),
    };
    if !snippet.each {
        return Ok(vec![(
            format!("{page}:{}", snippet.line),
            block(&snippet.body),
        )]);
    }
    let alternatives = each_alternatives(&snippet.body)
        .map_err(|err| format!("{page}:{}: {err}", snippet.line))?;
    Ok(alternatives
        .into_iter()
        .map(|(offset, alternative)| {
            let at = format!("{page}:{}", snippet.line + offset + 1);
            (at, block(&alternative))
        })
        .collect())
}

/// Checks one [`Unit`] of `page` in process, as [`unit_inputs`] splits it.
fn check_unit_in_process(page: &str, unit: &Unit, plugins: &fence::Plugins) -> Result<(), String> {
    for (at, input) in unit_inputs(page, unit)? {
        check_in_process(&at, &input, plugins)?;
    }
    Ok(())
}

/// Every `.afk` file of gallery lesson `slug`, as a package tree's `(path, text)` from
/// the lesson's directory, the entry file first.
fn lesson_tree(slug: &str) -> Vec<(String, String)> {
    fn walk(root: &Path, dir: &Path, into: &mut Vec<(String, String)>) {
        let entries =
            std::fs::read_dir(dir).unwrap_or_else(|e| panic!("read {}: {e}", dir.display()));
        for entry in entries {
            let path = entry.expect("a readable dir entry").path();
            if path.is_dir() {
                walk(root, &path, into);
            } else if path.extension().is_some_and(|ext| ext == "afk") {
                let rel = path.strip_prefix(root).expect("under the lesson");
                let rel = rel
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy())
                    .collect::<Vec<_>>()
                    .join("/");
                let text = std::fs::read_to_string(&path)
                    .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
                into.push((rel, text));
            }
        }
    }
    let root = PathBuf::from(REPO_ROOT).join("examples/gallery").join(slug);
    let mut files = Vec::new();
    walk(&root, &root, &mut files);
    files.sort_by_key(|(path, _)| (path != ENTRY_FILE, path.clone()));
    files
}

#[test]
fn every_conf_snippet_and_lesson_checks_clean_in_process() {
    // The site's checker runs `fence::check` in the browser, where no binary is; this test
    // never builds WebAssembly, so it holds that code to the corpus the binary is held to
    // above: every fence of every snippet page, and every gallery lesson as the tree it
    // is, comes back with no error. Every failure is collected.
    let plugins = in_process_plugins();
    let mut failures = Vec::new();
    let mut fences = 0;
    for (page, doc, _) in SNIPPET_PAGES {
        let snippets = conf_snippets(page, doc).unwrap_or_else(|err| panic!("{err}"));
        fences += snippets.len();
        for unit in validation_units(page, snippets).unwrap_or_else(|err| panic!("{err}")) {
            if let Err(failure) = check_unit_in_process(page, &unit, &plugins) {
                failures.push(failure);
            }
        }
    }
    let floor: usize = SNIPPET_PAGES.iter().map(|(_, _, floor)| floor).sum();
    assert!(
        fences >= floor,
        "only {fences} fences checked, under the pages' summed floor of {floor}"
    );
    let lessons = gallery_lesson_slugs();
    assert!(!lessons.is_empty(), "no gallery lesson was found");
    for slug in &lessons {
        let at = format!("examples/gallery/{slug}");
        if let Err(failure) =
            check_in_process(&at, &fence::Input::Tree(lesson_tree(slug)), &plugins)
        {
            failures.push(failure);
        }
    }
    assert!(
        failures.is_empty(),
        "{} unit(s) do not check clean in process:\n\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}

/// Every `.afk` package file the repo ships or tests with: under `examples/`, each
/// crate's `tests/fixtures/` and the app's `assets/`, sorted. A settings-only file, anything
/// under a `plugins/` directory, takes no imports and is left out.
fn repo_package_files() -> Vec<PathBuf> {
    fn walk(dir: &Path, into: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries {
            let path = entry.expect("a readable dir entry").path();
            if path.is_dir() {
                if path.file_name().is_some_and(|name| name != "plugins") {
                    walk(&path, into);
                }
            } else if path.extension().is_some_and(|ext| ext == "afk") {
                into.push(path);
            }
        }
    }
    let root = PathBuf::from(REPO_ROOT);
    let mut files = Vec::new();
    walk(&root.join("examples"), &mut files);
    walk(&root.join("crates/app/assets"), &mut files);
    let crates = std::fs::read_dir(root.join("crates")).expect("read crates/");
    for crate_dir in crates {
        walk(
            &crate_dir
                .expect("a crate dir")
                .path()
                .join("tests/fixtures"),
            &mut files,
        );
    }
    files.sort();
    files
}

/// The diagnostics `input` loads with that `kept` picks, each rendered and named by `at`.
fn found_in_process(
    at: &str,
    input: &fence::Input,
    plugins: &fence::Plugins,
    kept: fn(&afkd_lang::Diagnostic) -> bool,
) -> Vec<String> {
    fence::check(input, plugins)
        .iter()
        .filter(|found| kept(&found.diagnostic))
        .map(|found| rendered(at, found))
        .collect()
}

/// `found` as a failure shows it, named by `at`.
fn rendered(at: &str, found: &fence::Found) -> String {
    format!("{at}:\n{}", found.diagnostic.render(&found.file))
}

/// Every diagnostic of every fence of a snippet page and every package file the repo ships
/// or tests with ([`repo_package_files`]), with where it is. Each is checked alone, since its
/// imports are its own.
fn checked_repo(plugins: &fence::Plugins) -> Vec<(String, fence::Found)> {
    let mut inputs = Vec::new();
    for (page, doc, _) in SNIPPET_PAGES {
        let snippets = conf_snippets(page, doc).unwrap_or_else(|err| panic!("{err}"));
        for unit in validation_units(page, snippets).unwrap_or_else(|err| panic!("{err}")) {
            inputs.extend(unit_inputs(page, &unit).unwrap_or_else(|err| panic!("{err}")));
        }
    }
    let files = repo_package_files();
    assert!(
        files.len() > 60,
        "only {} package files were found: the walk is not reaching the tree",
        files.len()
    );
    for path in &files {
        let at = path
            .strip_prefix(REPO_ROOT)
            .unwrap_or(path)
            .display()
            .to_string();
        let source = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {at}: {e}"));
        let input = fence::Input::Block {
            shape: Shape::Complete,
            source,
        };
        inputs.push((at, input));
    }
    inputs
        .iter()
        .flat_map(|(at, input)| {
            fence::check(input, plugins)
                .into_iter()
                .map(move |found| (at.clone(), found))
        })
        .collect()
}

/// Whether `line` reads a field `text` off a value, `r.text` or `a(p).text`, and not
/// a method's call, `out.text()`, or a longer name, `r.texts`.
fn reads_text(line: &str) -> bool {
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    line.match_indices(".text").any(|(at, found)| {
        let before = line[..at].chars().next_back();
        let after = line[at + found.len()..].chars().next();
        before.is_some_and(|c| word(c) || c == ')') && !after.is_some_and(|c| word(c) || c == '(')
    })
}

#[test]
fn no_manual_reads_a_reply_s_text() {
    // A reply's answer is its `value` (reference §7.4), read one way: no afk fence of a
    // published page or the spec reads `.text` off a value, the spec's unvalidated
    // untagged fences included, and no field table gives a reply a `text` row.
    let pages: &[(&str, &str)] = &[
        ("llms.txt", LLMS_TXT),
        ("docs/configuration.md", CONFIGURATION_MD),
        ("docs/language/reference.md", REFERENCE_MD),
        ("docs/language/guide.md", GUIDE_MD),
        ("docs/language/overview.md", OVERVIEW_MD),
        ("docs/plugins.md", PLUGINS_MD),
        ("docs/cli.md", CLI_MD),
        ("docs/lang-design.md", RECORD_MD),
    ];
    let mut found = Vec::new();
    for (page, doc) in pages {
        let mut fence: Option<&str> = None;
        for (i, line) in doc.lines().enumerate() {
            if let Some(info) = line.trim_start().strip_prefix("```") {
                fence = match fence {
                    None => Some(info.trim()),
                    Some(_) => None,
                };
                continue;
            }
            let read = match fence {
                Some("" | "afk" | "conf") => reads_text(line),
                Some(_) => false,
                None => line.trim_start().starts_with("| `text` "),
            };
            if read {
                found.push(format!("{page}:{}: {line}", i + 1));
            }
        }
    }
    assert!(
        found.is_empty(),
        "a call's answer is its result's value, as reference §7.4 says:\n{}",
        found.join("\n")
    );
    // The scan itself: a field read is one, a method's call and a longer name are not.
    for (line, reads) in [
        ("$ echo #{r.text} > review.md", true),
        ("return critic(\"go\").text", true),
        ("if reply.text == \"yes\" {", true),
        ("let text = out.text();", false),
        ("x := r.texts", false),
        ("x := r.value ?? \"\"", false),
    ] {
        assert_eq!(reads_text(line), reads, "{line}");
    }
}

/// Whether `line` declares an agent by its call, `name :: claude.agent(` or
/// `name :: kanban.fast_agent(`, at any indent: at the top level or in a block. A call with
/// the retired brackets after `agent` counts too.
fn declares_an_agent_by_call(line: &str) -> bool {
    let ident = |s: &str| s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    let Some((name, value)) = line.split_once("::") else {
        return false;
    };
    let name = name.trim_matches(' ');
    let value = value.trim_start_matches(' ');
    let Some((leaf, rest)) = value.split_once('.') else {
        return false;
    };
    let member_end = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(rest.len());
    let (member, after) = rest.split_at(member_end);
    name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && ident(name)
        && leaf.starts_with(|c: char| c.is_ascii_lowercase() || c == '_')
        && ident(leaf)
        && (member == "agent" || member.ends_with("_agent"))
        && (after.starts_with('(') || after.starts_with('['))
}

#[test]
fn no_doc_or_afk_file_declares_an_agent_by_call() {
    // An agent declared with `::` is its block, `name :: agent(claude) { … }`, at the top level
    // and in a proc's block alike (reference §5.4, §7.1, lang-design decision 279): no page, manual
    // or config file in the tree, untracked ones included, declares one by its call; the call
    // is for a `:=` local. A text scan, so lang-design's bare fences and a file no fence test
    // parses are read too. A conformance line that pins an error is the error's case. The one
    // directory exempt by path declares constants by calls on a package's and a plugin's
    // leaves, which make no agent (§7.1, "Making an agent").
    const EXEMPT: &str =
        "crates/lang/tests/conformance/agents/a_call_whose_leaf_is_no_agent_kind_declares_a_constant/";
    fn walk(dir: &Path, into: &mut Vec<PathBuf>) {
        let entries =
            std::fs::read_dir(dir).unwrap_or_else(|e| panic!("read {}: {e}", dir.display()));
        for entry in entries {
            let path = entry.expect("a readable dir entry").path();
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            if path.is_dir() {
                if !(name.starts_with('.') || name == "target" || name == "node_modules") {
                    walk(&path, into);
                }
            } else if path
                .extension()
                .is_some_and(|ext| ext == "md" || ext == "afk")
                || name == "llms.txt"
            {
                into.push(path);
            }
        }
    }
    assert!(
        declares_an_agent_by_call("critic :: claude.agent[Verdict](model=\"opus\")")
            && declares_an_agent_by_call("fast::kanban.fast_agent()")
            && declares_an_agent_by_call("  inner :: claude.agent()")
            && !declares_an_agent_by_call("critic :: agent(claude) { model \"opus\" }")
            && !declares_an_agent_by_call("  writer := claude.agent()")
            && !declares_an_agent_by_call("K :: team.new_agent_list()"),
        "the scan tells an agent declared by its call apart"
    );
    let root = PathBuf::from(REPO_ROOT);
    let mut files = Vec::new();
    walk(&root, &mut files);
    let mut calls = Vec::new();
    for file in &files {
        let path = file
            .strip_prefix(&root)
            .unwrap_or(file)
            .display()
            .to_string();
        if path.starts_with(EXEMPT) {
            continue;
        }
        let pins = path.starts_with("crates/lang/tests/conformance/");
        let source = std::fs::read_to_string(file)
            .unwrap_or_else(|e| panic!("read {}: {e}", file.display()));
        for (at, line) in source.lines().enumerate() {
            if declares_an_agent_by_call(line) && !(pins && line.contains("// error:")) {
                calls.push(format!("  {path}:{}: {line}", at + 1));
            }
        }
    }
    assert!(
        files.len() > 100,
        "the scan reads the repo's pages and config files: {}",
        files.len()
    );
    assert!(
        calls.is_empty(),
        "{} agent(s) declared with :: and made by a call: write name :: agent(<kind>) {{ … }} \
         (reference §5.4, §7.1, lang-design decision 279), or a := local for a call:\n{}",
        calls.len(),
        calls.join("\n")
    );
}

/// A finding that no fence or package file of the repo may get.
struct Forbidden {
    /// Whether a diagnostic is this finding.
    finds: fn(&afkd_lang::Diagnostic) -> bool,
    /// What is wrong with a hit and how to fix it, read after the number of hits.
    fix: &'static str,
    /// Code that gets the finding exactly once, so the scan is not vacuous.
    probe: Option<String>,
}

/// What a reader copies loads, lints clean and runs every line it shows, so the repo writes
/// none of these.
fn forbidden_in_repo() -> [Forbidden; 16] {
    let long_proc = (0..101).fold(String::new(), |mut text, i| {
        let _ = writeln!(text, "  $ echo \"steg {i}: #{{tag}} — 日本\"");
        text
    });
    let probed = |source: &str| Some(source.to_owned());
    [
        // Reference §12.5: the repo writes the std imports it uses. Other errors are other
        // tests' business, as an invalid fixture fails on purpose.
        Forbidden {
            finds: afkd_lang::needs_std_import,
            fix: "missing std import: add the std import or write the new name each names",
            probe: None,
        },
        // Reference §12.5: the service kinds are the `svc` collection.
        Forbidden {
            finds: afkd_lang::imports_a_service_kind_from_core,
            fix: "service kind imports name core: write import \"svc:<kind>\"",
            probe: None,
        },
        // Reference §12.5, §14: the library is the `std` collection.
        Forbidden {
            finds: afkd_lang::imports_the_library_from_core,
            fix: "library imports name core: write import \"std:<name>\"",
            probe: None,
        },
        // Reference §12.5, §14: the runtime's own package is `afkd`.
        Forbidden {
            finds: afkd_lang::writes_core,
            fix: "retired core spellings: write import \"afkd\", afkd.<Type> and \
                  afkd.<call>(…), as each hint says",
            probe: None,
        },
        // Reference §12.5, §7.1, §7.3, §7.5: the agent kinds are the `ai` collection.
        Forbidden {
            finds: |d| afkd_lang::writes_a_retired_agent_spelling(d, afkd_app::agents()),
            fix: "retired agent spellings: write import \"ai:<kind>\", claude.Agent, \
                  ask agent[T](…) for a reply type, claude.session(…), a local agent as \
                  claude.agent(…) and an agent declared with :: as a block, as each hint says",
            probe: None,
        },
        // Reference §16.4: nothing follows a `return`, `break` or `fail(…)` in its block.
        Forbidden {
            finds: afkd_lang::is_code_that_never_runs,
            fix: "blocks hold code that never runs: remove it",
            probe: None,
        },
        // Reference §16.4: a local never read is a load error, a parameter a warning.
        Forbidden {
            finds: |d| {
                afkd_lang::is_unread_local(d) || d.lint == Some(afkd_lang::Lint::UnusedParameter)
            },
            fix: "names are bound and never read: read them, or rename each _name",
            probe: probed("ship :: proc(tag: str) {\n  $ echo 日本\n}\n"),
        },
        // Reference §4.2: a result is matched, or dropped on purpose.
        Forbidden {
            finds: afkd_lang::is_unread_result,
            fix: "results are never read: match each, or drop it with _ =",
            probe: probed("ship :: proc() {\n  sh(\"make 日本\")\n}\n"),
        },
        // Reference §16.4: a file imports only what it names.
        Forbidden {
            finds: |d| d.lint == Some(afkd_lang::Lint::UnusedImport),
            fix: "imports are named by nothing in their file: remove the line of each",
            probe: probed(
                "import \"std:env\"\nimport \"std:io\"\n\n\
                 HOME_DIR :: env.get(\"HOME\") ?? fail(\"日本\")\n",
            ),
        },
        // Reference §10.3: a slot is a setting whose value is a proc.
        Forbidden {
            finds: afkd_lang::writes_a_slot_without_proc,
            fix: "slots are written without proc: write key proc(params) { … }",
            probe: None,
        },
        // Reference §16.4, this row and the ones below: the lints.
        Forbidden {
            finds: |d| d.lint == Some(afkd_lang::Lint::TooManyPositionals),
            fix: "procs take more than three positional parameters: make the rest \
                  named-only with ~",
            probe: probed(
                "ship :: proc(tag: str, site: str, dir: str, owner: str) {\n  \
                 $ echo \"#{owner} ships #{tag} to #{site} — 日本\" #{dir}\n}\n",
            ),
        },
        // The conformance cases, the conf packs among them, are held by the conformance
        // runner's no-unclaimed-warning rule instead.
        Forbidden {
            finds: |d| d.lint == Some(afkd_lang::Lint::TooManyReturns),
            fix: "procs return more than two values: return one struct",
            probe: probed(
                "measure :: proc(line: str) -> int, str, bool {\n  \
                 return len(line), \"日本 — #{line}\", line != \"\"\n}\n",
            ),
        },
        Forbidden {
            finds: |d| d.lint == Some(afkd_lang::Lint::TooManyLines),
            fix: "procs run past 100 lines: split each into procs that each do one step",
            probe: Some(format!("deploy :: proc(tag: str) {{\n{long_proc}}}\n")),
        },
        Forbidden {
            finds: |d| d.lint == Some(afkd_lang::Lint::ShInterpolation),
            fix: "`sh` commands paste a value unquoted: write each as the $ line or the exec \
                  list the hint gives",
            probe: probed(
                "go :: proc(branch: str) {\n  _ = sh(\"git checkout #{branch} — 日本\")\n}\n",
            ),
        },
        Forbidden {
            finds: |d| d.lint == Some(afkd_lang::Lint::PushLoop),
            fix: "lists are built by `list.push` in a `for`: write each as the list.map or \
                  list.filter call the hint gives",
            probe: probed(
                "import \"std:list\"\n\nshow :: proc(labels: list[str]) -> int {\n  \
                 mut names: list[str] = [ ]\n  for l in labels {\n    \
                 list.push(mut names, \"#{l} ✓ — 日本\")\n  }\n  len(names)\n}\n",
            ),
        },
        // The conformance cases are not walked: one of them writes the long form on purpose,
        // to hold the warning.
        Forbidden {
            finds: |d| d.lint == Some(afkd_lang::Lint::RebuiltArm),
            fix: "arms take a value apart only to build it again: write each as the hint's \
                  last `name => name` arm",
            probe: probed(
                "show :: proc(r: result[str, str]) -> result[str, str] {\n  match r {\n    \
                 Err(e) => Err(e)\n    Ok(tag) => Ok(\"#{tag} ✓ — 日本\")\n  }\n}\n",
            ),
        },
    ]
}

#[test]
fn no_repo_afk_file_or_fence_gets_a_forbidden_finding() {
    // No fence of a snippet page, and no example, gallery lesson, `crates/app/assets` config
    // or fixture, gets any finding of `forbidden_in_repo`.
    let plugins = in_process_plugins();
    let repo = checked_repo(&plugins);
    let mut failures = Vec::new();
    for Forbidden { finds, fix, probe } in forbidden_in_repo() {
        if let Some(source) = probe {
            let input = fence::Input::Block {
                shape: Shape::Complete,
                source,
            };
            let found = found_in_process("probe.afk", &input, &plugins, finds);
            if found.len() != 1 {
                failures.push(format!(
                    "the probe for \"{fix}\" is not found exactly once: {found:?}"
                ));
            }
        }
        let hits: Vec<String> = repo
            .iter()
            .filter(|(_, found)| finds(&found.diagnostic))
            .map(|(at, found)| rendered(at, found))
            .collect();
        if !hits.is_empty() {
            failures.push(format!("{} {fix}:\n{}", hits.len(), hits.join("\n")));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// The `unused-declaration` and `unused-import` findings `afk lint` gives the tree `files`, each
/// rendered and named by `at`.
fn unnamed_in_tree(at: &str, files: &[(String, String)], plugins: &fence::Plugins) -> Vec<String> {
    afkd_lang::lint::lint_tree(files, plugins, &fence::doc_env)
        .iter()
        .filter(|found| {
            matches!(
                found.diagnostic.lint,
                Some(afkd_lang::Lint::UnusedDeclaration | afkd_lang::Lint::UnusedImport)
            )
        })
        .map(|found| format!("{at}:\n{}", found.diagnostic.render(&found.file)))
        .collect()
}

#[test]
fn no_doc_tree_declares_or_imports_what_nothing_names() {
    // Each package tree a doc page shows whole, a `<!-- validate: file … -->` unit, is a
    // config of its own: nothing in it declares or imports what nothing in it names (reference
    // §16.4). A one-fence excerpt shows a declaration out of its config, so nothing could name
    // it, and is not read.
    let plugins = in_process_plugins();
    let mut trees = 0;
    let mut left = Vec::new();
    for (page, doc, _) in SNIPPET_PAGES {
        let snippets = conf_snippets(page, doc).unwrap_or_else(|err| panic!("{err}"));
        for unit in validation_units(page, snippets).unwrap_or_else(|err| panic!("{err}")) {
            for (at, input) in unit_inputs(page, &unit).unwrap_or_else(|err| panic!("{err}")) {
                if let fence::Input::Tree(files) = input {
                    trees += 1;
                    left.extend(unnamed_in_tree(&at, &files, &plugins));
                }
            }
        }
    }
    assert!(
        trees > 0,
        "no doc page shows a package tree, so the scan reads nothing"
    );
    assert!(
        left.is_empty(),
        "{} declaration(s) or import(s) of a doc tree are named by nothing: remove each, or name \
         it where it is meant to be used:\n\n{}",
        left.len(),
        left.join("\n")
    );

    // The scan is not vacuous: a tree with a proc nothing calls is found.
    let probe = [(
        "daemon.afk".to_owned(),
        "list_phase_names :: proc() -> list[str] {\n  return [ \"準備\" ]\n}\n".to_owned(),
    )];
    assert_eq!(
        unnamed_in_tree("probe", &probe, &plugins).len(),
        1,
        "an unused proc is found"
    );
}

/// The fewest `.afk` files [`repo_afk_files`] finds: the conformance cases alone are more.
const MIN_REPO_AFK_FILES: usize = 1000;

/// Every `.afk` file under the repo root, sorted: the examples, the app's assets, the
/// fixtures and the language's conformance cases. `target/` and every dot-directory, such as
/// `.git` and afkd's runtime dir, are left out.
fn repo_afk_files() -> Vec<PathBuf> {
    fn walk(dir: &Path, into: &mut Vec<PathBuf>) {
        let entries =
            std::fs::read_dir(dir).unwrap_or_else(|e| panic!("read {}: {e}", dir.display()));
        for entry in entries {
            let path = entry.expect("a readable dir entry").path();
            let name = path.file_name().map(|n| n.to_string_lossy().into_owned());
            if path.is_dir() {
                if name.is_some_and(|n| n != "target" && !n.starts_with('.')) {
                    walk(&path, into);
                }
            } else if path.extension().is_some_and(|ext| ext == "afk") {
                into.push(path);
            }
        }
    }
    let mut files = Vec::new();
    walk(&PathBuf::from(REPO_ROOT), &mut files);
    files.sort();
    files
}

/// The `digit-grouping` findings in `source`, each rendered and named by `at`.
fn ungrouped_in(at: &str, source: &str) -> Vec<String> {
    let file = afkd_lang::SourceFile::new(at, source);
    afkd_lang::lint::text_findings(&file)
        .into_iter()
        .filter(|d| d.lint == Some(afkd_lang::Lint::DigitGrouping))
        .map(|d| format!("{at}:\n{}", d.named().render(&file)))
        .collect()
}

#[test]
fn no_repo_afk_file_or_fence_writes_a_long_number_ungrouped() {
    // No fence of a snippet page and no `.afk` file in the repo, the language's conformance
    // cases included, writes a number of five or more digits before any `.` with no `_`
    // (reference §16.4): what a reader copies passes `afk lint`. A long number, checked the
    // same way, is found, so the scan is not vacuous.
    let found = ungrouped_in("probe.afk", "X :: 20000\n");
    assert_eq!(found.len(), 1, "a long number is found: {found:?}");

    let mut ungrouped = Vec::new();
    for (page, doc, _) in SNIPPET_PAGES {
        let snippets = conf_snippets(page, doc).unwrap_or_else(|err| panic!("{err}"));
        for unit in validation_units(page, snippets).unwrap_or_else(|err| panic!("{err}")) {
            for (at, input) in unit_inputs(page, &unit).unwrap_or_else(|err| panic!("{err}")) {
                match input {
                    fence::Input::Block { source, .. } => {
                        ungrouped.extend(ungrouped_in(&at, &source));
                    }
                    fence::Input::Tree(files) => {
                        for (path, source) in files {
                            ungrouped.extend(ungrouped_in(&format!("{at} {path}"), &source));
                        }
                    }
                }
            }
        }
    }
    let files = repo_afk_files();
    assert!(
        files.len() >= MIN_REPO_AFK_FILES,
        "only {} .afk files were found: the walk is not reaching the tree",
        files.len()
    );
    for path in &files {
        let at = path
            .strip_prefix(REPO_ROOT)
            .unwrap_or(path)
            .display()
            .to_string();
        let source = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {at}: {e}"));
        ungrouped.extend(ungrouped_in(&at, &source));
    }
    assert!(
        ungrouped.is_empty(),
        "{} number(s) of five or more digits have no _: \
         group each in threes from the right:\n\n{}",
        ungrouped.len(),
        ungrouped.join("\n")
    );
}

#[test]
fn every_conf_fence_is_in_afkd_fmt_style() {
    // The formatting leg of the snippet gate: every validated fence of every snippet page
    // is exactly what `afk fmt` prints for it, formatted in the frame its shape is checked
    // in with only its own lines compared, and so is every `afk fragment` fence. With
    // AFKD_BLESS=1 each fence a rewrite fixes is written back to its page instead; what no
    // rewrite fixes still fails.
    let bless_pages = std::env::var_os("AFKD_BLESS").is_some_and(|v| v == "1");
    let mut failures = Vec::new();
    for (page, doc, floor) in SNIPPET_PAGES {
        let snippets = conf_snippets(page, doc).unwrap_or_else(|err| panic!("{err}"));
        assert!(
            snippets.len() >= *floor,
            "{page} has only {} validated snippets; it is supposed to carry at least {floor}, so \
             this test cannot pass vacuously against a page that lost its examples",
            snippets.len()
        );
        let mut drifts: Vec<Drift> = snippets
            .iter()
            .flat_map(|snippet| format_leg(page, snippet))
            .collect();
        drifts.extend(
            fragment_leg(page, doc, UNFORMATTED_FRAGMENTS).unwrap_or_else(|err| panic!("{err}")),
        );
        if bless_pages {
            let rewrites: Vec<Rewrite> = drifts.iter().filter_map(|d| d.rewrite.clone()).collect();
            bless(page, doc, &rewrites);
            drifts.retain(|drift| drift.rewrite.is_none());
        }
        failures.extend(drifts.into_iter().map(|drift| drift.message));
    }
    for (page, first) in UNFORMATTED_FRAGMENTS {
        let held = SNIPPET_PAGES
            .iter()
            .filter(|(name, ..)| name == page)
            .filter_map(|(_, doc, _)| fragment_fences(page, doc).ok())
            .flatten()
            .any(|(_, body)| first_line(&body) == *first);
        if !held {
            failures.push(format!(
                "`({page:?}, {first:?})` is in `UNFORMATTED_FRAGMENTS`, but no `afk fragment` \
                 fence of {page} opens with that line — drop it from the list"
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "{} fence(s) are not in `afk fmt`'s style:\n\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}

#[test]
fn the_guide_shows_what_afk_fmt_writes_for_its_unformatted_file() {
    // Guide 13.6 shows a file before and after `afk fmt`: the one example that is out of
    // style on purpose, and its pair, which no other test ties to it.
    let fence = |lang, needle| {
        fenced_block_containing(GUIDE_MD, lang, needle)
            .unwrap_or_else(|| panic!("guide 13.6 has no `{lang}` fence holding {needle:?}"))
            + "\n"
    };
    let before = fence("text", "timeout 20m; model");
    let after = fence("afk", "reviewer :: agent(claude) {\n  timeout 20m\n");
    assert_eq!(
        fence::format_block(Shape::Complete, &before, afkd_app::agents()).expect("it parses"),
        after
    );
}

#[test]
fn one_extra_space_in_any_fence_fails_the_format_leg() {
    // The gate is only as good as its smallest catch: one space put before the first line
    // of any fence of the corpus, or of any one alternative of an `each` fence, fails the
    // leg, naming the page, the fence's own line and the line it opens with.
    let mut checked = 0;
    for (page, doc, _) in SNIPPET_PAGES {
        for snippet in conf_snippets(page, doc).unwrap_or_else(|err| panic!("{err}")) {
            let first = first_line(&snippet.body).to_owned();
            if !snippet.each {
                let mutated = Snippet {
                    body: with_an_extra_space(&snippet.body),
                    ..snippet.clone()
                };
                let drifts = format_leg(page, &mutated);
                let at = format!("{page}:{}: ", snippet.line);
                assert!(
                    drifts
                        .iter()
                        .any(|d| d.message.starts_with(&at) && d.message.contains(&first)),
                    "one extra space before `{first}` at {page}:{} went unseen: {drifts:?}",
                    snippet.line
                );
                checked += 1;
                continue;
            }
            let alternatives = each_alternatives(&snippet.body).expect("the fence splits");
            for (offset, alternative) in alternatives {
                let mut lines: Vec<String> = snippet.body.lines().map(str::to_owned).collect();
                lines[offset] = format!(" {alternative}");
                let mutated = Snippet {
                    body: format!("{}\n", lines.join("\n")),
                    ..snippet.clone()
                };
                let at = format!("{page}:{} (one alternative", snippet.line + offset + 1);
                assert!(
                    format_leg(page, &mutated)
                        .iter()
                        .any(|d| d.message.starts_with(&at) && d.message.contains(&alternative)),
                    "one extra space before the alternative at {at}) went unseen"
                );
                checked += 1;
            }
        }
    }
    let floor: usize = SNIPPET_PAGES.iter().map(|(_, _, floor)| floor).sum();
    assert!(
        checked >= floor,
        "only {checked} fences mutated, under the pages' summed floor of {floor}"
    );
}

#[test]
fn every_example_passes_afkd_fmt_check() {
    // The gallery and the tour are `.afk` files a reader copies whole, so the real
    // command holds them: `afk fmt --check` over `examples/` changes nothing and says
    // nothing — and does say so of a lesson one space out of style.
    assert!(
        !example_config_files().is_empty(),
        "no `.afk` file was found under examples/"
    );
    let home = tempfile::TempDir::new().expect("tempdir");
    let examples = format!("{REPO_ROOT}/examples");
    let out = run_subcommand_args(home.path(), &["fmt", "--check", &examples]);
    let (stdout, stderr) = (
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "afk fmt --check would change these files under examples/:\n{stdout}{stderr}\n\
         run `afk fmt examples` and commit the result"
    );
    assert_eq!(stdout, "", "{stderr}");

    let lesson = home.path().join("06-jail");
    std::fs::create_dir_all(&lesson).expect("mk the lesson dir");
    let written = std::fs::read_to_string(
        PathBuf::from(REPO_ROOT).join("examples/gallery/06-jail/daemon.afk"),
    )
    .expect("read the jail lesson");
    std::fs::write(lesson.join(ENTRY_FILE), with_an_extra_space(&written))
        .expect("write the lesson");
    let lesson = lesson.to_string_lossy().into_owned();
    let out = run_subcommand_args(home.path(), &["fmt", "--check", &lesson]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("{lesson}/{ENTRY_FILE}\n")
    );
}

/// The `hint:` lines of `found`, as its §18.1 JSON gives them.
fn found_hints(found: &fence::Found) -> Vec<String> {
    found.to_json()["hints"]
        .as_array()
        .expect("hints are a list")
        .iter()
        .map(|hint| hint.as_str().expect("a hint is a string").to_owned())
        .collect()
}

/// A fence with a known error, with what `afk validate` says about it, recorded: `{shape, source,
/// message, line, col, start, end, hints}`, positions in the block's own text.
const KNOWN_ERROR_FENCE: &str = include_str!("fixtures/known-error-fence.json");

#[test]
fn the_known_error_fence_reads_the_same_in_validate_and_in_process() {
    // One half of "a broken block shows the message `afk validate` prints": the binary
    // and `fence::check`, the code the browser runs, agree on the fixture's message, and
    // the in-process check places it where the fixture says, in the block's own text. The
    // node test holds the WebAssembly module to the same fixture, so the three agree.
    let fixture: serde_json::Value =
        serde_json::from_str(KNOWN_ERROR_FENCE).expect("the fixture is JSON");
    let field = |name: &str| fixture[name].as_str().expect("a string field").to_owned();
    let number = |name: &str| fixture[name].as_u64().expect("a number field") as usize;
    let shape = Shape::parse(&field("shape")).expect("the fixture names a shape");
    let (source, message) = (field("source"), field("message"));

    let (ok, output) = validate_files(&[(ENTRY_FILE, &wrapped(shape, &source))]);
    assert!(!ok, "the known-error fence validates:\n{output}");
    assert!(
        output.contains(&format!("error: {message}")),
        "afk validate does not print the fixture's message {message:?}:\n{output}"
    );

    let input = fence::Input::Block {
        shape,
        source: source.clone(),
    };
    let found = fence::check(&input, &in_process_plugins());
    let errors: Vec<_> = found
        .iter()
        .filter(|found| found.diagnostic.severity == afkd_lang::Severity::Error)
        .collect();
    assert_eq!(errors.len(), 1, "{found:#?}");
    let error = errors[0];
    let at = error.file.position(error.diagnostic.span.start);
    assert_eq!(
        error.file.text(),
        source,
        "the diagnostic is about the block's own text"
    );
    assert_eq!(error.diagnostic.message, message);
    assert_eq!(
        (
            at.line,
            at.col,
            error.diagnostic.span.start,
            error.diagnostic.span.end
        ),
        (
            number("line"),
            number("col"),
            number("start"),
            number("end")
        ),
        "{}",
        error.diagnostic.render(&error.file)
    );
    let hints: Vec<&str> = fixture["hints"]
        .as_array()
        .expect("the fixture lists its hints")
        .iter()
        .map(|hint| hint.as_str().expect("a hint is a string"))
        .collect();
    assert_eq!(
        found_hints(error),
        hints,
        "a hint names the block's lines, not the frame's"
    );
    assert_ne!(
        at.col - 1,
        error.diagnostic.span.start
            - (source[..error.diagnostic.span.start]
                .rfind('\n')
                .map_or(0, |n| n + 1)),
        "the fixture's error line must carry a non-ASCII character before the span, so a \
         byte offset read as a column shows"
    );
}

/// A page's quote of what `afk` prints about a file that the page shows whole, or shows the
/// one line at fault of.
struct Quote {
    page: &'static str,
    doc: &'static str,
    /// The message the quoted `text` block holds, which finds it.
    message: &'static str,
    /// What the real binary prints for that file.
    output: String,
}

impl Quote {
    /// The page's quoted block.
    fn block(&self) -> String {
        fenced_block_containing(self.doc, "text", self.message)
            .unwrap_or_else(|| panic!("{} quotes no {:?}", self.page, self.message))
    }

    /// The lines of `quoted` that are no line of the output, but for those that name the
    /// reader's own place: the command typed, the verdict on the file at fault and the
    /// scratch directory.
    fn unprinted<'a>(&self, quoted: &'a str) -> Vec<&'a str> {
        quoted
            .lines()
            .filter(|line| {
                !["$ ", "✗ ", "afk: the run's scratch dir"]
                    .iter()
                    .any(|own| line.starts_with(own))
            })
            .filter(|line| !self.output.lines().any(|printed| printed == *line))
            .collect()
    }
}

/// `headline` with a digit put before its line number, and then before its column where it
/// has one.
fn moved_positions(headline: &str) -> Vec<String> {
    let line = headline.find(".afk:").expect("a headline names its file") + ".afk:".len();
    let column = line
        + headline[line..]
            .find(':')
            .expect("a colon ends the line number")
        + 1;
    let has_column = headline[column..].starts_with(|c: char| c.is_ascii_digit());
    [Some(line), has_column.then_some(column)]
        .into_iter()
        .flatten()
        .map(|at| format!("{}1{}", &headline[..at], &headline[at..]))
        .collect()
}

/// The first complete fence of `page` that holds `needle`.
fn complete_fence(page: &str, doc: &str, needle: &str) -> String {
    conf_snippets(page, doc)
        .unwrap_or_else(|err| panic!("{err}"))
        .into_iter()
        .find(|snippet| snippet.shape == Shape::Complete && snippet.body.contains(needle))
        .unwrap_or_else(|| panic!("{page} shows no whole file holding {needle:?}"))
        .body
}

/// `text` with `from` replaced by `to`, which must change it.
fn edited(text: &str, from: &str, to: &str) -> String {
    let edited = text.replace(from, to);
    assert_ne!(edited, text, "the page's file holds no {from:?} to edit");
    edited
}

/// What `afk validate` prints for guide 1.1's file with the setting section 1.2 misspells.
fn misspelt_setting_output() -> String {
    let service = "hello :: service(manual) {\n";
    let file = complete_fence("docs/language/guide.md", GUIDE_MD, service);
    let file = edited(&file, service, &format!("{service}  workdir \"/tmp\"\n"));
    validate_files(&[(ENTRY_FILE, &file)]).1
}

/// What `afk validate` prints for guide 11.5's package tree with the lane section 11.4
/// misspells.
fn misspelt_lane_output() -> String {
    let page = "docs/language/guide.md";
    let snippets = conf_snippets(page, GUIDE_MD).unwrap_or_else(|err| panic!("{err}"));
    let mut tree = validation_units(page, snippets)
        .unwrap_or_else(|err| panic!("{err}"))
        .into_iter()
        .find_map(|unit| match unit {
            Unit::Tree(files) if files.iter().any(|f| f.body.contains("shared.heavy")) => {
                Some(files)
            }
            _ => None,
        })
        .expect("the guide shows a tree that joins `shared.heavy`");
    let services = tree
        .iter_mut()
        .find(|file| file.path.as_deref() == Some("build/services.afk"))
        .expect("the tree holds build/services.afk");
    services.body = edited(&services.body, "shared.heavy", "shared.hevy");
    validate_tree(&tree).1
}

/// A file whose line 9 is the one line guide 10.4 shows at fault.
const TWO_VALUES_FILE: &str = r#"import "std:fs"
import "svc:manual"

// The guide shows only the line at fault, so this file holds it where its message says.
report :: service(manual) {
  work_dir "/tmp"

  on_run proc(_run) {
    notes, err := fs.read_file("NOTES.md")
  }
}
"#;

/// What `afk` prints on stderr for `page`'s script run with no argument.
fn script_without_a_branch_output(page: &str, doc: &str) -> String {
    let script = complete_fence(page, doc, r#"fail("usage: do_something.afk <branch>")"#);
    let home = tempfile::TempDir::new().expect("tempdir");
    std::fs::write(home.path().join("do_something.afk"), script).expect("write the script");
    let out = run_subcommand_args(home.path(), &["do_something.afk"]);
    assert_eq!(out.status.code(), Some(1), "{page}: {out:?}");
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn every_quoted_position_is_the_one_afk_prints() {
    // Where a page shows a whole file and quotes what `afk` says about it, the real binary
    // says the same, line and column included, so an edit of the example cannot leave a wrong
    // position behind. Guide 10.4 shows only the line at fault, which `TWO_VALUES_FILE` holds.
    let guide = |message, output| Quote {
        page: "docs/language/guide.md",
        doc: GUIDE_MD,
        message,
        output,
    };
    let mut quotes = vec![
        guide(r#"unknown setting "workdir""#, misspelt_setting_output()),
        guide(
            "gives one result[str, fs.Error], not 2 values",
            validate_files(&[(ENTRY_FILE, TWO_VALUES_FILE)]).1,
        ),
        guide(
            r#"package shared has no name "hevy""#,
            misspelt_lane_output(),
        ),
    ];
    quotes.extend(
        [
            ("docs/language/guide.md", GUIDE_MD),
            ("docs/language/reference.md", REFERENCE_MD),
            ("docs/cli.md", CLI_MD),
        ]
        .map(|(page, doc)| Quote {
            page,
            doc,
            message: "usage: do_something.afk <branch>",
            output: script_without_a_branch_output(page, doc),
        }),
    );

    let mut failures = Vec::new();
    for quote in &quotes {
        let block = quote.block();
        for line in quote.unprinted(&block) {
            failures.push(format!(
                "{} quotes\n{line}\nwhich afk does not print. It printed:\n{}",
                quote.page, quote.output
            ));
        }

        // The comparison is not vacuous: a moved line or column is not printed.
        let headline = block
            .lines()
            .find(|line| line.contains(quote.message))
            .expect("the block holds its message on one line");
        for moved in moved_positions(headline) {
            assert_eq!(quote.unprinted(&moved), [moved.as_str()], "{}", quote.page);
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// A complete tracker fence, its settings run left as `{settings}`. `@acme/kanban` is the
/// tracker stand-in under a name this crate may spell.
const TRACKER_FENCE: &str = r##"import "afkd"
import "@acme/kanban"

develop :: service(kanban) {
{settings}

  on_claim proc(card: kanban.Card) {
    match kanban.move_to(card, "In Progress — 進行中", at=Top) {
      Ok() => { }
      Err(err) => fail(err.message)
    }
  }

  on_run proc(run: afkd.Run, card: kanban.Card) {
    $ echo "#{card.title}" > "#{run.scratch_dir}/task/README.md"
  }
}
"##;

#[test]
fn a_tracker_fence_without_pick_from_is_refused_as_one_without_api_key_is() {
    // The tracker plugin refuses a service with no `pick_from`, as it refuses one with no
    // `api_key`, so the docs fence check must too: the binary over the seeded stand-ins and
    // `fence::check`, the code the site runs, read one fixture and agree.
    let settings = [
        ("board", r#"board     "Engineering — エンジニアリング""#),
        ("api_key", r#"api_key   "REPLACE_ME""#),
        ("token", r#"token     "REPLACE_ME""#),
    ];
    let fence_with = |omit: &str, extra: &str| {
        let mut lines: Vec<String> = settings
            .iter()
            .filter(|(name, _)| *name != omit)
            .map(|(_, line)| format!("  {line}"))
            .collect();
        if !extra.is_empty() {
            lines.push(format!("  {extra}"));
        }
        TRACKER_FENCE.replace("{settings}", &lines.join("\n"))
    };
    let plugins = in_process_plugins();
    let verdicts = |source: &str| {
        let (ok, output) = validate_files(&[(ENTRY_FILE, &wrapped(Shape::Complete, source))]);
        let input = fence::Input::Block {
            shape: Shape::Complete,
            source: source.to_owned(),
        };
        let errors: Vec<String> = fence::check(&input, &plugins)
            .iter()
            .filter(|found| found.diagnostic.severity == afkd_lang::Severity::Error)
            .map(|found| found.diagnostic.message.clone())
            .collect();
        (ok, output, errors)
    };

    let pick_from = r#"pick_from "Up for Grabs — 募集中""#;
    for (omitted, source) in [
        ("pick_from", fence_with("", "")),
        ("api_key", fence_with("api_key", pick_from)),
    ] {
        let message = format!("missing required setting \"{omitted}\" for service(kanban)");
        let (ok, output, errors) = verdicts(&source);
        assert!(
            !ok,
            "a fence without {omitted} validates:\n{source}\n{output}"
        );
        assert!(
            output.contains(&format!("error: {message}")),
            "afk validate does not print {message:?}:\n{output}"
        );
        assert_eq!(errors, [message], "in process, for:\n{source}");
    }

    for source in [
        fence_with("", pick_from),
        fence_with(
            "",
            r#"pick_from ["Up for Grabs — 募集中", "Backlog — 積み残し"]"#,
        ),
    ] {
        let (ok, output, errors) = verdicts(&source);
        assert!(
            ok,
            "a fence with pick_from does not validate:\n{source}\n{output}"
        );
        assert!(errors.is_empty(), "in process, for:\n{source}\n{errors:#?}");
    }
}

/// How many same-fence uses `llms.txt` must resolve for this guard to mean anything. The
/// floor sits well below the real count, so a routine doc edit does not red the guard, and
/// well above zero, so a scanner gone blind does.
const MIN_RESOLVED_SNIPPET_REFS: usize = 8;

#[test]
fn every_conf_snippet_defines_a_name_before_it_uses_it() {
    // `llms.txt` is served verbatim at afkd.sh/llms.txt, so a fence that uses a name
    // declared further down is what a model ingests. Scoped per fence — a name declared in
    // one is invisible to another — and on source text, because the whole point is what a
    // reader meets first.
    let snippets = conf_snippets("llms.txt", LLMS_TXT).unwrap_or_else(|err| panic!("{err}"));
    let mut violations = Vec::new();
    let mut resolved = 0;
    for snippet in &snippets {
        let found = define_before_use(&snippet.body);
        for (line, name, declared) in found.violations {
            violations.push(format!(
                "  llms.txt:{} uses `{name}`, declared below at :{} (the `conf` fence at :{})",
                snippet.line + line,
                snippet.line + declared,
                snippet.line
            ));
        }
        resolved += found.resolved;
    }

    assert!(
        violations.is_empty(),
        "every `conf` fence must declare a name above its first use; move the declaration \
         up:\n{}",
        violations.join("\n")
    );
    assert!(
        resolved >= MIN_RESOLVED_SNIPPET_REFS,
        "the scan resolved only {resolved} same-fence uses across {} fences, under the \
         floor of {MIN_RESOLVED_SNIPPET_REFS} — the matcher has gone blind, so this test is \
         passing over nothing",
        snippets.len()
    );
}

/// How many same-file uses the shipped examples must resolve for
/// [`every_shipped_example_defines_a_name_before_it_uses_it`] to mean anything: half the
/// 38 they resolve today, so a reworded lesson does not red the guard and a blind scanner
/// does.
const MIN_RESOLVED_EXAMPLE_REFS: usize = 19;

/// Every config file under `examples/`, recursively and sorted, skipping the `plugins/`
/// directory, which holds an installable plugin rather than a config.
fn example_config_files() -> Vec<PathBuf> {
    fn walk(root: &Path, dir: &Path, into: &mut Vec<PathBuf>) {
        let entries =
            std::fs::read_dir(dir).unwrap_or_else(|e| panic!("read {}: {e}", dir.display()));
        for entry in entries {
            let path = entry.expect("a readable dir entry").path();
            if path.is_dir() {
                if path != root.join("plugins") {
                    walk(root, &path, into);
                }
            } else if path.extension().is_some_and(|ext| ext == "afk") {
                into.push(path);
            }
        }
    }
    let root = PathBuf::from(REPO_ROOT).join("examples");
    let mut files = Vec::new();
    walk(&root, &root, &mut files);
    files.sort();
    files
}

#[test]
fn every_shipped_example_defines_a_name_before_it_uses_it() {
    // `examples/README.md` promises that every example reads define-before-use: walking a
    // file top to bottom, a reader never meets a name the file has not shown yet. The
    // language does not require it (a package's names are order-independent, reference §5.1);
    // it is house style for the material we ship. Scoped per file, like the fences above:
    // a name another file of the package declares is that file's to show.
    let root = PathBuf::from(REPO_ROOT);
    let files = example_config_files();
    let mut violations = Vec::new();
    let mut resolved = 0;
    for file in &files {
        let source = std::fs::read_to_string(file)
            .unwrap_or_else(|e| panic!("read {}: {e}", file.display()));
        let found = define_before_use(&source);
        let path = file.strip_prefix(&root).unwrap_or(file).display();
        for (line, name, declared) in found.violations {
            violations.push(format!(
                "  {path}:{line} uses `{name}`, declared below at :{declared}"
            ));
        }
        resolved += found.resolved;
    }

    assert!(
        violations.is_empty(),
        "shipped examples must declare a name above its first use; move the declaration \
         up:\n{}",
        violations.join("\n")
    );
    assert!(
        resolved >= MIN_RESOLVED_EXAMPLE_REFS,
        "the scan resolved only {resolved} same-file uses across {} example files, under the \
         floor of {MIN_RESOLVED_EXAMPLE_REFS} — the matcher has gone blind, so this test is \
         passing over nothing",
        files.len()
    );
}

/// A config written to break the define-before-use scanner: a comment naming two names
/// declared below, a backtick prompt doing the same, a string carrying `//` and `#`, a `$`
/// line whose shell words spell a later name beside one whose `#{REPO}` is a real use, a
/// map key and a struct field spelled like a later lane, a named argument spelled like a
/// later proc, a `self`, unicode in strings, comments and shell words (names are ASCII,
/// reference §1.4), and exactly one genuine violation.
const DEFINE_BEFORE_USE_FIXTURE: &str = r#"// Adversarial fixture for the define-before-use scan. A comment that names
// api_server and nightwatch, both declared below, is not a use of either.
import "afkd"
import "std:fs"
import "svc:interval"
import "ai:claude"

REPO     :: "/srv/données/#cache//x"   // `//` and `#` inside the string, then a comment
CAPACITY :: { heavy: 2 }                // a map key spelled like the lane below

Target :: struct {
  heavy: str,                     // …and a struct field spelled like it
  path:  str,
}

scribe :: agent(claude) {
  model "opus"
}

repo_only :: jail {
  network    []
  read_write [ REPO ]
}

heavy :: queue { capacity 2 }

ship_task :: proc(run: afkd.Run) {
  jailed repo_only {
    _ = ask scribe(`
      Prose, never config: do not send to nightwatch or enter
      jailed scratch_only here, though both are declared below.
      Wide, and unicode: 世界 ✓. Write to #{run.scratch_dir}/plan.md.
      `
    )
  }
  // The shell's words spell a later name; the interpolation is a use.
  $ cp nightwatch.log #{REPO}/媒体/
}

watchdog :: service(interval) {
  every    10m
  work_dir "/srv/web"
  jail     repo_only
  queue    heavy

  on_run proc(run: afkd.Run) {
    ship_task(run)
    dest := Target{ heavy: "媒体", path: REPO }
    $ echo #{dest.path}
    _ = afkd.stop(self)
    _ = afkd.restart(api_server.name)  // …but this one is declared BELOW: the violation
  }
  on_stop proc() {
    _ = fs.remove_dir("/srv/web/cache", recursive=true, force=true)
  }
}

api_server :: service(interval) {
  every 30s
  on_run proc(run: afkd.Run) {
    $ curl -fsS http://localhost:8080/health
  }
}

nightwatch :: agent(claude) {
  model "sonnet"
}

scratch_only :: jail {
  network    []
  read_write [ "/tmp/scratch" ]
}

// A proc spelled like the named argument above, which is not a use of it.
recursive :: proc() {
  $ echo 再帰
}
"#;

#[test]
fn the_define_before_use_scan_reports_the_one_violation_in_an_adversarial_fence() {
    // The guard above is a positive over fences that are clean, so on its own it
    // cannot show the scan still REPORTS anything. This drives the negative — and every
    // trap that would make a lazier matcher either miss the real violation or invent a
    // fake one. Line numbers are body-relative, exactly as the guard consumes them.
    let found = define_before_use(DEFINE_BEFORE_USE_FIXTURE);

    assert_eq!(
        found.violations,
        [(51, "api_server".to_owned(), 58)],
        "exactly one violation, named with both line numbers: `afkd.restart(api_server.name)` \
         at :51 against `api_server ::` at :58. Anything else means the comment on :1-2, the \
         prompt on :30-33, the `$` line on :37, the map key on :9, the struct field on :12 or \
         the named argument on :54 leaked into the scan."
    );
    // REPO ×3 (the jail list, the `$` line's `#{REPO}`, the struct literal), Target,
    // scribe, repo_only ×2, heavy, ship_task and api_server: ten uses, and none of the
    // spellings above among them.
    assert_eq!(found.resolved, 10);

    // The fixture is a real config, not a lookalike: the same binary that validates every
    // fence accepts it, so the scan reads what afkd would load.
    let (ok, output) = validate_files(&[(ENTRY_FILE, DEFINE_BEFORE_USE_FIXTURE)]);
    assert!(ok, "the fixture must be a config afk validates:\n{output}");
}

#[test]
fn every_harness_denies_an_unknown_step_in_the_binary_and_in_process() {
    // In the spirit of `the_sweep_guards_are_not_vacuous`: the snippet tests are
    // positives over a corpus that is currently clean, so a harness that quietly wrapped
    // its block into something the checker never looks at would pass everything. Feed each
    // shape a unit carrying an unknown name and require a failure that **names** it — from
    // the binary and from the in-process check alike — so the denial is about the block's
    // own content, not the frame tripping over itself.
    //
    // `Shape::ALL` is hand-listed, so the proof is only as wide as it: every spellable
    // shape is in it, `Complete` (which no directive names) is too, and nothing is listed
    // twice. Without that a harness could silently stop being proved to deny.
    for (name, shape) in Shape::NAMED {
        assert!(
            Shape::ALL.contains(shape),
            "`{name}` parses to {shape:?}, which Shape::ALL omits — its harness would never \
             be proved to deny"
        );
    }
    assert!(Shape::ALL.contains(&Shape::Complete));
    let distinct: BTreeSet<String> = Shape::ALL.iter().map(|s| format!("{s:?}")).collect();
    assert_eq!(
        distinct.len(),
        Shape::ALL.len(),
        "Shape::ALL repeats a shape"
    );

    let plugins = in_process_plugins();
    for shape in Shape::ALL {
        let unit = denial_unit(*shape);
        let Err(failure) = check_unit("denial.md", &unit) else {
            panic!("the {shape:?} harness accepted an unknown name — it is not reaching the checker:\n{unit:?}");
        };
        assert!(
            failure.contains("frobnicate"),
            "the {shape:?} harness denied for its own reasons, not the block's:\n{failure}"
        );
        let Err(failure) = check_unit_in_process("denial.md", &unit, &plugins) else {
            panic!("the in-process {shape:?} check accepted an unknown name:\n{unit:?}");
        };
        assert!(
            failure.contains("frobnicate"),
            "the in-process {shape:?} check denied for its own reasons, not the block's:\n{failure}"
        );
    }
}

#[test]
fn a_partial_fence_gets_frame_definitions_but_a_complete_one_does_not() {
    // A reference resolves at load, so a **partial** fence's frame brings the definitions
    // the fragment names — otherwise every reference block would have to grow a definition
    // it is not about. A **complete** fence gets none: it is a file a reader copies, so an
    // undefined name there is its own bug. Both halves in one test, so the synthesis cannot
    // silently widen to the fences meant to stand alone. Realistic body: multi-line, one
    // use of each framed kind, a backtick prompt and a comment and a `$` line that name
    // other things (which the scanner must not read as code), unicode in the text, a
    // qualified name (defined by its own package), and a repeat of a name already framed.
    let partial = "_ = ask reviewer(`\n  Review the diff — 差分を確認して.\n  Then enter \
                   jailed nothing: this is prose.\n  `\n)\n\
                   // afkd.run(\"ghost\") in a comment frames nothing\n\
                   jailed repo_only {\n  $ cargo test -- jailed nothing\n}\n\
                   _ = afkd.set_capacity(\"heavy\", 1)\n\
                   _ = afkd.run(\"cleanup_pass\")\n\
                   _ = afkd.stop(self)\n\
                   _ = afkd.run(\"shared.nightly\")\n\
                   _ = ok(ask reviewer(\"again, #{run.id}\")) ?? fail(\"no review\")\n";
    let text = wrapped(Shape::Steps, partial);
    // One definition per distinct name, no duplicate for the repeated agent — and the
    // prompt's, the comment's and the command's prose never became a definition.
    let defined: Vec<&str> = text
        .lines()
        .filter(|l| !l.starts_with(' ') && l.contains(" :: "))
        .collect();
    assert_eq!(
        defined,
        [
            "reviewer :: agent(claude)",
            "repo_only :: jail { network [] }",
            "heavy :: queue",
            "cleanup_pass :: service(manual) {",
            // …then the service the frame holds the steps in.
            "doc :: service(manual) {",
        ],
        "{text}"
    );
    // A call of a parameter, a local or a loop variable frames nothing: the fence already
    // has that agent, and a second one of the same name would clash with it.
    let bound =
        "consult :: proc(a: claude.Agent, prompt: str) -> str {\n  r := ok(ask a(prompt)) ?? \"\"\n  \
                 for b in [ a ] {\n    _ = ask b(r)\n  }\n  return r\n}\n";
    assert_eq!(frame_definitions(bound, afkd_app::agents()), "");

    // The qualified name is not framed, so this half validates without it.
    let local = text.replace("_ = afkd.run(\"shared.nightly\")\n", "");
    let (ok, output) = validate_files(&[(ENTRY_FILE, &local)]);
    assert!(
        ok,
        "the partial frame must define what the fragment references:\n--- validated \
         ---\n{local}--- afk validate ---\n{output}"
    );

    // The same kind of reference inside a complete fence gets nothing — the fence stands
    // alone.
    let complete = "doc :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    ghost(\"p\")\n  \
                    }\n}\n";
    let text = wrapped(Shape::Complete, complete);
    assert_eq!(
        text, complete,
        "a complete fence is validated byte-for-byte"
    );
    let (ok, output) = validate_files(&[(ENTRY_FILE, &text)]);
    assert!(!ok, "{output}");
    assert!(output.contains("ghost"), "{output}");
}

/// A page whose fences exercise what a real manual throws at the scanner: a complete file
/// that is multi-line, unicode-bearing, over-wide and blank-line-carrying; a `text` sketch,
/// which is not a `conf` fence at all; a `decl each` fence of mutually-exclusive
/// alternatives; and an empty fence. Deliberately not `foo`/`bar` one-liners — those only
/// re-encode the blind spot the scanner already has.
const SYNTHETIC_PAGE: &str = r#"# A synthetic manual

Prose above the fence, mentioning `service` so a token scan has something to chew.

```conf
// a complete file: unicode, a wide line, and a blank line in the middle
import "afkd"
import "svc:interval"

GREETING :: "héllo — 世界 ✓"

ingest_from_a_very_long_service_name_that_runs_well_past_eighty_columns :: service(interval) {
  every 1h

  on_run proc(run: afkd.Run) {
    $ echo #{GREETING}
  }
}
```

A grammar sketch is `text`, never validated:

```text
name :: service(<kind>) { <settings and slots> }
```

<!-- validate: decl each -->
```conf
nightly :: service(interval) { every 24h; run_missed true; on_run proc(run: afkd.Run) { } }
sweep :: service(hourly) { at [ ":15" ]; run_missed true; on_run proc(run: afkd.Run) { } }
```

```conf
```
"#;

/// A one-fence page carrying `directive` immediately above the fence — the fixture the
/// directive-grammar cases vary.
fn page_with_directive(directive: &str) -> String {
    format!("Prose.\n\n{directive}\n```conf\nheavy :: queue {{ capacity 2 }}\n```\n")
}

#[test]
fn a_conf_fence_with_no_directive_is_validated_as_written() {
    // Absence of a directive means "complete file", and the harness
    // hands such a block to the binary byte-for-byte — no reindent, no frame, nothing
    // that could make a broken snippet pass or a working one fail.
    let snippets = conf_snippets("synthetic.md", SYNTHETIC_PAGE).expect("the page scans");
    assert_eq!(
        snippets.len(),
        3,
        "three `conf` fences — complete, each, empty; the `text` sketch is not one"
    );

    let complete = &snippets[0];
    assert_eq!(
        (complete.shape, complete.each, complete.path.as_deref()),
        (Shape::Complete, false, None)
    );
    assert_eq!(complete.line, 5);
    assert!(
        complete.body.contains("héllo — 世界 ✓") && complete.body.contains("\n\n"),
        "the body keeps its unicode and its interior blank line verbatim: {:?}",
        complete.body
    );
    assert_eq!(
        wrapped(Shape::Complete, &complete.body),
        complete.body,
        "an undirected block is validated exactly as written"
    );
    check_unit("synthetic.md", &Unit::Fence(complete.clone()))
        .unwrap_or_else(|failure| panic!("{failure}"));

    // The directive above the next fence is read, and never leaks into a body.
    assert_eq!((snippets[1].shape, snippets[1].each), (Shape::Decl, true));
    assert!(
        !snippets[1].body.contains(DIRECTIVE_OPEN) && snippets[1].body.starts_with("nightly "),
        "{:?}",
        snippets[1].body
    );
    check_unit("synthetic.md", &Unit::Fence(snippets[1].clone()))
        .unwrap_or_else(|failure| panic!("{failure}"));
    // …and it splits into the alternatives it means: one `run_missed` service per time kind.
    assert_eq!(each_alternatives(&snippets[1].body).map(|a| a.len()), Ok(2));
    // An empty fence is still a block, and still `Complete` — it is checked, not
    // skipped, and fails, so a fence that lost its contents cannot hide.
    assert_eq!(
        (snippets[2].shape, snippets[2].body.as_str()),
        (Shape::Complete, "\n")
    );
    assert!(check_unit("synthetic.md", &Unit::Fence(snippets[2].clone())).is_err());
}

/// Scans `doc` as the gate does — extracts its fences, groups them into units, splits each
/// unit into the inputs a check is handed — and returns the first failure.
fn scan(page: &str, doc: &str) -> Result<(), String> {
    for unit in validation_units(page, conf_snippets(page, doc)?)? {
        unit_inputs(page, &unit)?;
    }
    Ok(())
}

#[test]
fn the_fence_scanner_refuses_every_malformed_page() {
    // A page the scanner cannot read exactly is a
    // hard failure that names the page and the line — never prose, never a fence silently
    // dropped from the gate or validated as something the page does not show. Covered:
    // the directive vocabulary cannot be extended by typo; a directive must govern the
    // fence right below it; an `afk` info string is `afk` or `afk fragment`; a `file`
    // fence joins a tree, once per path, at a path a tree can hold; an `each` fence splits
    // only where every alternative is one line; and every fence closes.
    let fence = "```conf\nheavy :: queue { capacity 2 }\n```\n";
    let entry = "<!-- validate: file daemon.afk -->\n```conf\nimport \"tools\"\n```\n";
    let tools = "<!-- validate: file tools/tools.afk -->\n```conf\nnightly :: 1\n```\n";
    let mut rows: Vec<(String, &str, &str)> = Vec::new();
    for (directive, needle) in [
        (
            "<!-- validate: frobnicate -->",
            "unknown validate directive",
        ),
        // The shapes of the language before 1 are gone with it.
        ("<!-- validate: sketch -->", "unknown validate directive"),
        ("<!-- validate: trigger -->", "unknown validate directive"),
        ("<!-- validate: -->", "no shape and no `each`"),
        ("<!-- validate: decl", "does not close with `-->`"),
        ("<!-- validate: each decl -->", "more words than"),
        ("<!-- validate: decl steps each -->", "more words than"),
        ("<!-- validate: file -->", "`file` names no path"),
        (
            "<!-- validate: file a.afk b.afk -->",
            "more words than `file PATH`",
        ),
        ("<!-- validate: companion each -->", "one whole file"),
        ("<!-- validate: file ../x.afk -->", "climbs out"),
        ("<!-- validate: file /etc/afkd/x.afk -->", "absolute"),
        (
            "<!-- validate: file tools/notes.conf -->",
            "does not end in `.afk`",
        ),
        ("<!-- validate: file tools//x.afk -->", "empty segment"),
        (
            "<!-- validate: file x.afk each -->",
            "`each` does not combine with `file`",
        ),
    ] {
        rows.push((page_with_directive(directive), "page.md:3:", needle));
    }
    // A directive followed by anything but a validated fence: prose, a blank line, a
    // differently-fenced block, a second directive, a fragment (never validated, so a
    // directive above one would govern nothing), or end of file.
    for tail in [
        "Prose in between.\n<FENCE>",
        "\n<FENCE>",
        "```text\nname :: queue { capacity <n> }\n```\n<FENCE>",
        "<!-- validate: steps -->\n<FENCE>",
        "```afk fragment\ncoder(TASK)\n```\n<FENCE>",
        "",
    ] {
        let page = format!(
            "Prose.\n\n<!-- validate: decl -->\n{}",
            tail.replace("<FENCE>", fence)
        );
        rows.push((page, "page.md:3:", "must sit immediately above"));
    }
    for info in [
        "```afk fragments",
        "```afk  fragment",
        "```afk title=\"daemon.afk\"",
        "```afk conf",
        "```afkx",
    ] {
        let page = format!("Prose.\n\n{info}\nheavy :: queue {{ capacity 2 }}\n```\n");
        rows.push((page, "page.md:3:", "unknown fence info string"));
    }
    // A `file` fence that joins no tree: before any tree, and after a lone fence closed the
    // tree it would have joined (lines 1-4 are an entry file, 6-8 the lone fence). Then a
    // path the tree already holds.
    rows.push((format!("Prose.\n\n{tools}"), "page.md:4:", "follows none"));
    rows.push((
        format!("{entry}\n```conf\nlimit :: 2\n```\n\n{tools}"),
        "page.md:11:",
        "follows none",
    ));
    rows.push((
        format!("{entry}\n{tools}\n{tools}"),
        "page.md:12:",
        "already in the tree the fence at :2",
    ));
    // Lines that are halves of a multi-line alternative, which a split would hand the binary
    // as fragments it rejects for the wrong reason.
    rows.push((
        "Prose.\n\n<!-- validate: decl each -->\n```conf\nnightly :: service(interval) {\n  \
         every 1h; on_run proc(run: afkd.Run) { }\n}\n```\n"
            .to_owned(),
        "page.md:4:",
        "line 1 of an `each` fence is not brace-balanced",
    ));
    // An unclosed `afk` fence is the same failure as an unclosed `conf` one.
    rows.push((
        "Prose.\n\n```afk\nheavy :: queue\n".to_owned(),
        "opened at :3",
        "page.md has an unclosed ```conf or ```afk fence",
    ));
    for (page, at, needle) in &rows {
        let Err(err) = scan("page.md", page) else {
            panic!("the scan must refuse this page, not read past it:\n{page}");
        };
        assert!(
            err.contains(at) && err.contains(needle),
            "refused with the wrong place or reason, wanting {at} and {needle:?}: {err}\n{page}"
        );
    }

    // …and the legal spellings are accepted, so the rejection is not blanket.
    for (directive, want) in [
        ("<!-- validate: decl -->", (Shape::Decl, false, None)),
        ("<!-- validate: decl each -->", (Shape::Decl, true, None)),
        ("<!-- validate: steps -->", (Shape::Steps, false, None)),
        ("<!-- validate: each -->", (Shape::Complete, true, None)),
        (
            "<!-- validate: companion -->",
            (Shape::Companion, false, None),
        ),
        (
            "<!-- validate: file selfdev/pipeline.afk -->",
            (Shape::File, false, Some("selfdev/pipeline.afk")),
        ),
    ] {
        let snippets =
            conf_snippets("synthetic.md", &page_with_directive(directive)).expect("legal");
        assert_eq!(
            (
                snippets[0].shape,
                snippets[0].each,
                snippets[0].path.as_deref()
            ),
            want,
            "{directive}"
        );
    }
}

/// What [`conf_snippets`] extracts from `doc`, with every field a fence carries, so two
/// scans can be compared whole.
fn extracted(page: &str, doc: &str) -> Vec<(usize, String, Shape, bool, Option<String>)> {
    conf_snippets(page, doc)
        .unwrap_or_else(|err| panic!("{err}"))
        .into_iter()
        .map(|s| (s.line, s.body, s.shape, s.each, s.path))
        .collect()
}

#[test]
fn an_afk_fence_is_extracted_like_a_conf_fence() {
    // The language pages fence their examples as `afk`, the manuals as `conf`; the gate
    // reads both alike. Every fixture page — complete, `decl each`, empty, a package tree,
    // each directive — scans to the same snippets under either tag, so no shape, directive
    // or line number behaves differently for an `afk` page.
    let mut pages = vec![SYNTHETIC_PAGE.to_owned(), TREE_PAGE.to_owned()];
    for directive in [
        "<!-- validate: decl -->",
        "<!-- validate: steps -->",
        "<!-- validate: each -->",
        "<!-- validate: companion -->",
        "<!-- validate: file selfdev/pipeline.afk -->",
    ] {
        pages.push(page_with_directive(directive));
    }
    for conf in &pages {
        let afk = conf.replace("```conf", "```afk");
        assert_ne!(&afk, conf, "the fixture has no `conf` fence to retag");
        let want = extracted("synthetic.md", conf);
        assert_ne!(
            want,
            [] as [(usize, String, Shape, bool, Option<String>); 0]
        );
        assert_eq!(extracted("synthetic.md", &afk), want, "retagged:\n{afk}");
    }

    // One page may mix the two, and a tree may span them.
    let mixed = TREE_PAGE.replacen("```conf", "```afk", 1);
    let units = validation_units("tree.md", conf_snippets("tree.md", &mixed).expect("scans"))
        .expect("the page groups");
    check_unit("tree.md", &units[0]).unwrap_or_else(|failure| panic!("{failure}"));

    // `conf` keeps its exact match: any other `conf` info string is not a `conf` fence.
    assert_eq!(
        extracted("synthetic.md", "```conf title=x\nheavy :: queue\n```\n"),
        [] as [(usize, String, Shape, bool, Option<String>); 0]
    );
}

/// A page with an `afk fragment` between two validated fences: the fragment is a call
/// with no agent or service around it, which `afk validate` would reject on its own.
const FRAGMENT_PAGE: &str = r#"# Agents

```afk
coder :: agent(claude) {
  timeout 1h
}
```

A call is a statement in a slot:

```afk fragment
ask coder(`
  Implement task/README.md — keep it small, ünïcode and all.
  `
)
```

```afk
TASK :: "Implement task/README.md"
```
"#;

#[test]
fn an_afk_fragment_fence_is_not_validated() {
    // A fragment is known rather than mistyped, so it is skipped like a `text` fence: the
    // fences on either side are still read, at their own lines, and nothing of the
    // fragment's body leaks into either.
    let snippets = extracted("fragment.md", FRAGMENT_PAGE);
    assert_eq!(
        snippets
            .iter()
            .map(|(line, body, ..)| (*line, body.lines().next().unwrap_or_default()))
            .collect::<Vec<_>>(),
        [
            (3, "coder :: agent(claude) {"),
            (18, "TASK :: \"Implement task/README.md\"")
        ]
    );
    assert!(
        snippets
            .iter()
            .all(|(_, body, ..)| !body.contains("ünïcode")),
        "the fragment's call was extracted: {snippets:?}"
    );
}

/// A page that builds a package tree the way a manual does: the entry file, a `text`
/// sketch of the layout and a line of prose between its files, then a second tree.
const TREE_PAGE: &str = r#"Prose.

<!-- validate: file daemon.afk -->
```conf
import "tools"
```

The `tools` package is a directory of its own:

```text
~/.config/afkd/tools/tools.afk   the tools package's one file
```

<!-- validate: file tools/tools.afk -->
```conf
// ツール: a nightly job in its own package.
import "afkd"
import "svc:interval"

nightly :: service(interval) {
  every 24h
  on_run proc(run: afkd.Run) {
    $ echo tools ran
  }
}
```

<!-- validate: file daemon.afk -->
```conf
limit :: 2
```
"#;

#[test]
fn file_fences_form_one_tree() {
    // Decision 5 of the manuals' port to the afk language: a tree is several fences validated
    // as one load, so which fences make a tree has to be exact — a file that silently joined
    // the wrong tree would validate a config the page never shows. The fences that join no
    // tree are refused in `the_fence_scanner_refuses_every_malformed_page`.
    let snippets = conf_snippets("tree.md", TREE_PAGE).expect("the page scans");
    let units = validation_units("tree.md", snippets).expect("the page groups");
    let shape: Vec<Vec<(usize, &str)>> = units
        .iter()
        .map(|unit| match unit {
            Unit::Tree(files) => files
                .iter()
                .map(|file| (file.line, file.path.as_deref().unwrap_or_default()))
                .collect(),
            Unit::Fence(snippet) => panic!("a lone fence at :{}", snippet.line),
        })
        .collect();
    assert_eq!(
        shape,
        [
            vec![(4, "daemon.afk"), (15, "tools/tools.afk")],
            vec![(29, "daemon.afk")],
        ]
    );
    // The first tree is a real config: the entry file imports the package its sibling
    // fence declares.
    check_unit("tree.md", &units[0]).unwrap_or_else(|failure| panic!("{failure}"));
}

/// A page with one fence of each kind the formatting leg tells apart: a `decl` fence whose
/// settings and comments are out of line, an `each` fence with a canonical, a mis-spaced and
/// a multi-line alternative, and a complete fence already in style.
const UNFORMATTED_PAGE: &str = r#"# Out of style

<!-- validate: decl -->
```conf
nightly :: service(interval) {
  every 24h // once a day — 毎晩
  run_missed   true // a missed night is made up ✓
  on_run proc(run: afkd.Run) {
    $ echo "résumé"
  }
}
```

<!-- validate: decl each -->
```conf
TASK :: "Implement task/README.md — ünïcode and all"
LIMIT ::   3
sweep :: service(hourly) { at [ ":15" ]; run_missed true; on_run proc(run: afkd.Run) { } }
```

```conf
GREETING :: "héllo — 世界 ✓"
```
"#;

#[test]
fn an_each_fence_is_checked_one_alternative_at_a_time() {
    let snippets = conf_snippets("unformatted.md", UNFORMATTED_PAGE).expect("the page scans");
    let each = &snippets[1];
    assert!(each.each);
    let drifts = format_leg("unformatted.md", each);
    let [spaced, multi_line] = drifts.as_slice() else {
        panic!("the mis-spaced and the multi-line alternative: {drifts:?}");
    };
    assert!(
        spaced
            .message
            .starts_with("unformatted.md:17 (one alternative of the `each` fence at :15): "),
        "{}",
        spaced.message
    );
    let rewrite = spaced
        .rewrite
        .as_ref()
        .expect("a one-line rewrite fixes it");
    assert_eq!((rewrite.first, rewrite.lines), (17, 1));
    assert_eq!(rewrite.text, "LIMIT :: 3\n");
    assert!(
        multi_line.message.starts_with("unformatted.md:18 ")
            && multi_line.message.contains("drop `each`"),
        "{}",
        multi_line.message
    );
    assert!(multi_line.rewrite.is_none(), "{multi_line:?}");

    // A bless writes the one-line fix in place, and the page then reads with only the
    // multi-line alternative still out of style.
    let blessed = rewritten(UNFORMATTED_PAGE, std::slice::from_ref(rewrite));
    assert_eq!(
        blessed,
        UNFORMATTED_PAGE.replace("LIMIT ::   3", "LIMIT :: 3")
    );
    let again = conf_snippets("unformatted.md", &blessed).expect("the page scans");
    let drifts = format_leg("unformatted.md", &again[1]);
    assert_eq!(drifts.len(), 1, "{drifts:?}");
    assert!(drifts[0].message.contains("drop `each`"));
}

/// A page of `afk fragment` fences: statements out of style, statements in style, a
/// declaration in style, and code that parses in no frame.
const FRAGMENTS_PAGE: &str = r#"# Fragments

```afk fragment
reply := ask reviewer(`
  差分を確認して ✓
  `
)
if reply.error != nil{ fail("échec") }
```

```afk fragment
ask coder(`
  Implement task/README.md — keep it small, ünïcode and all.
  `
)
```

```afk fragment
TASK :: "Implement task/README.md"
```

```afk fragment
nightly :: service(interval) {
  every 1h
```
"#;

#[test]
fn a_fragment_fence_is_formatted_in_the_first_frame_that_parses() {
    let drifts = fragment_leg("fragments.md", FRAGMENTS_PAGE, &[]).expect("the page scans");
    let [statements, unparsed] = drifts.as_slice() else {
        panic!("the out-of-style fragment and the unparseable one: {drifts:?}");
    };
    assert!(
        statements.message.starts_with("fragments.md:3: ")
            && statements.message.contains("reply := ask reviewer(`"),
        "{}",
        statements.message
    );
    let rewrite = statements.rewrite.as_ref().expect("a rewrite fixes it");
    assert_eq!((rewrite.first, rewrite.lines), (4, 5));
    assert_eq!(
        rewrite.text,
        "reply := ask reviewer(`\n  差分を確認して ✓\n  `\n)\nif reply.error != nil { fail(\"échec\") }\n"
    );
    assert!(
        unparsed.message.starts_with("fragments.md:22: ")
            && unparsed.message.contains("not in `UNFORMATTED_FRAGMENTS`"),
        "{}",
        unparsed.message
    );
    assert!(unparsed.rewrite.is_none());

    // Listed, the unparseable one is left as written; a listed one that parses is stale.
    let exempt = [
        ("fragments.md", "nightly :: service(interval) {"),
        ("fragments.md", "TASK :: \"Implement task/README.md\""),
    ];
    let drifts = fragment_leg("fragments.md", FRAGMENTS_PAGE, &exempt).expect("the page scans");
    let messages: Vec<&str> = drifts.iter().map(|d| d.message.as_str()).collect();
    assert_eq!(messages.len(), 2, "{messages:#?}");
    assert!(messages[0].starts_with("fragments.md:3: "), "{messages:#?}");
    assert!(
        messages[1].starts_with("fragments.md:18: ")
            && messages[1].contains("in the `complete` frame — drop it from the list"),
        "{messages:#?}"
    );

    // The language pages' own fragment page is in style.
    assert!(fragment_leg("fragment.md", FRAGMENT_PAGE, &[])
        .expect("the page scans")
        .is_empty());
}

/// Every word of `rows` that a page of `pages` names in no prose backtick span, as
/// `page: `word` (row)`. A backtick span, not a bare substring: weak names (`env`, `at`,
/// `day`) would otherwise be satisfied by prose accident, and the point is to force the
/// author to actually list the word. Every page accumulates into one list, so a single run
/// reports every gap.
fn unnamed_words(pages: &[(&str, &str)], rows: &[(String, BTreeSet<String>)]) -> Vec<String> {
    let mut missing: Vec<String> = Vec::new();
    for (name, text) in pages {
        let documented: BTreeSet<String> = prose_lines(text)
            .into_iter()
            .flat_map(|(_, line)| inline_code_words(line))
            .collect();
        for (source, keys) in rows {
            for key in keys {
                if !documented.contains(key) {
                    missing.push(format!("{name}: `{key}` ({source})"));
                }
            }
        }
    }
    missing
}

#[test]
fn every_parser_key_is_documented() {
    // afkd's features → doc, over both manuals.
    let rows = feature_rows();
    let all: BTreeSet<&String> = rows.iter().flat_map(|(_, keys)| keys).collect();
    for live in ["capacity", "keep_runs", "secret", "on_run", "max_attempts"] {
        assert!(
            all.contains(&live.to_owned()),
            "the inventory lost `{live}` — it is no longer reading the schemas"
        );
    }
    let missing = unnamed_words(MANUALS, &rows);
    assert!(
        missing.is_empty(),
        "a manual documents no such key — add each as a `backticked` span in prose \
         or a table, in the file named:\n  {}",
        missing.join("\n  ")
    );
}

#[test]
fn every_language_word_is_named_by_the_reference_and_the_guide() {
    // The language → the pages that teach and specify it. The manuals send a reader to
    // these two for the language, so a keyword, a prelude word, a std name or a primitive
    // type that neither the reference nor the guide names is one no page names.
    let rows = language_rows();
    let all: BTreeSet<&String> = rows.iter().flat_map(|(_, words)| words).collect();
    for live in ["proc", "len", "fs", "duration"] {
        assert!(
            all.contains(&live.to_owned()),
            "the language rows lost `{live}` — a keyword, prelude, std or type row is gone"
        );
    }
    let missing = unnamed_words(LANGUAGE_PAGES, &rows);
    assert!(
        missing.is_empty(),
        "a language page never names a word of the language — add each as a `backticked` \
         span in prose or a table, in the file named:\n  {}",
        missing.join("\n  ")
    );
}

#[test]
fn the_manuals_send_the_reader_to_the_language_reference_and_guide() {
    // The manuals document afkd's features and leave the language to the reference and
    // the guide, so each must point there: llms.txt by repo path, for an agent in a
    // checkout, and by public address, for one that fetched the file alone.
    for needle in [
        "docs/language/reference.md",
        "docs/language/guide.md",
        "https://afkd.sh/docs/reference",
        "https://afkd.sh/docs/guide",
    ] {
        assert!(
            LLMS_TXT.contains(needle),
            "llms.txt never names {needle}, where the language now lives"
        );
    }
    for needle in ["(language/reference.md", "(language/guide.md"] {
        assert!(
            CONFIGURATION_MD.contains(needle),
            "docs/configuration.md never links {needle}), where the language now lives"
        );
    }
}

#[test]
fn every_documented_key_exists_in_the_parser() {
    // Doc → language, over both manuals. Closes the universe over each doc: this
    // is the test that catches a key living only in a table (`auto_start` for
    // `autostart`, an old `persist_runs` left behind), which no snippet contains and the
    // inventory cannot see.
    let mut known = inventory();
    known.extend(language_words());
    let mut strays: Vec<String> = Vec::new();
    for (name, doc) in MANUALS {
        for (line, text) in prose_lines(doc) {
            for tok in inline_code_tokens(text) {
                if !known.contains(&tok) && !NON_KEY_TOKENS.contains(&tok.as_str()) {
                    strays.push(format!("{name}:{line}: `{tok}`"));
                }
            }
        }
    }
    assert!(
        strays.is_empty(),
        "a manual backticks a lowercase token that is neither a key nor an \
         allowlisted non-key. Either it is a typo, or add it to NON_KEY_TOKENS on \
         purpose:\n  {}",
        strays.join("\n  ")
    );
}

/// The spellings of the language before 1 that no line of either manual may carry, prose
/// included: the retired step and the retired interpolation have no meaning now at all.
const OLD_ANYWHERE: &[&str] = &["run_cmd", "@{"];

/// The old keywords no manual may write **as code** — in a `conf` fence or a backtick span.
/// They are ordinary English words too ("include", "workflow"), which prose may still use.
const OLD_CODE_WORDS: &[&str] = &["workflow", "include", "const"];

/// Every old spelling `doc` carries, as `(1-based line, needle)`: a [`OLD_ANYWHERE`] needle
/// on any line, and a [`OLD_CODE_WORDS`] word, whole, on a `conf` fence line or inside a
/// prose backtick span.
fn old_spellings(doc: &str) -> Vec<(usize, &'static str)> {
    let whole_word = |text: &str, word: &str| {
        text.match_indices(word).any(|(at, _)| {
            let before = text[..at].chars().next_back();
            let after = text[at + word.len()..].chars().next();
            let joins = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
            !joins(before) && !joins(after)
        })
    };
    let mut hits = Vec::new();
    let mut fence: Option<&str> = None;
    for (idx, line) in doc.lines().enumerate() {
        let trimmed = line.trim();
        hits.extend(
            OLD_ANYWHERE
                .iter()
                .filter(|needle| line.contains(**needle))
                .map(|needle| (idx + 1, *needle)),
        );
        if let Some(info) = trimmed.strip_prefix("```") {
            fence = match fence {
                Some(_) => None,
                None => Some(info),
            };
            continue;
        }
        let code: Vec<&str> = match fence {
            Some("conf") => vec![line],
            Some(_) => Vec::new(),
            None => inline_code_spans(line),
        };
        for word in OLD_CODE_WORDS {
            if code.iter().any(|text| whole_word(text, word)) {
                hits.push((idx + 1, *word));
            }
        }
    }
    hits
}

#[test]
fn neither_manual_spells_the_old_syntax() {
    // Both manuals document the language and nothing older. The snippet gate already
    // refuses a fence the binary would not load, but prose and tables are not loaded,
    // so an old step or keyword left in a sentence would teach a reader — and a model — the
    // language afkd does not load.
    let mut offenders = Vec::new();
    for (name, doc) in MANUALS {
        for (line, needle) in old_spellings(doc) {
            offenders.push(format!("{name}:{line}: `{needle}`"));
        }
        // …and every fence is a file or fragment, with no `package` line: a file's
        // directory names its package.
        for snippet in conf_snippets(name, doc).unwrap_or_else(|err| panic!("{err}")) {
            if snippet.body.lines().any(is_package_line) {
                offenders.push(format!(
                    "{name}:{}: a fence has a `package` line; the directory names the package",
                    snippet.line
                ));
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "a manual still spells the language before 1:\n  {}",
        offenders.join("\n  ")
    );

    // Non-vacuity: the scanner finds each needle where it may not be, and leaves the
    // English words alone where they may.
    let sample = "Steps once were `run_cmd \"make\"`.\n\
                  Interpolation was \"@{REPO}\".\n\
                  Prose may include a workflow, and a constant.\n\
                  An `include \"x.conf\"` span is code.\n\
                  ```conf\n\
                  const REPO \"/srv\"\n\
                  ```\n\
                  ```text\n\
                  workflow w { }\n\
                  ```\n";
    assert_eq!(
        old_spellings(sample),
        [(1, "run_cmd"), (2, "@{"), (4, "include"), (6, "const"),]
    );
    let conf_workflow = "```conf\nworkflow w { }\n```\n";
    assert_eq!(old_spellings(conf_workflow), [(2, "workflow")]);
}

/// Every old service-identity or lane word in `doc`'s prose, as `(1-based line, word)`: a
/// whole-word `parallelism` in any case, and each `::`-qualified name — a `::` with an
/// identifier character directly on both sides — as its whole token (`docs::build`,
/// `a::b::c`). A declaration `name :: service` spaces its `::`, and a bare `` `::` ``
/// names the operator, so neither is a hit. Fences are skipped.
fn old_service_words(doc: &str) -> Vec<(usize, String)> {
    let ident = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let mut hits = Vec::new();
    for (line, text) in prose_lines(doc) {
        let mut found: Vec<(usize, String)> = Vec::new();
        let lower = text.to_ascii_lowercase();
        for (at, word) in lower.match_indices("parallelism") {
            let before = lower[..at].chars().next_back();
            let after = lower[at + word.len()..].chars().next();
            if !before.is_some_and(ident) && !after.is_some_and(ident) {
                found.push((at, text[at..at + word.len()].to_string()));
            }
        }
        let mut rest = 0;
        while let Some(found_at) = text[rest..].find("::") {
            let at = rest + found_at;
            let before = text[..at].chars().next_back();
            let after = text[at + 2..].chars().next();
            if !before.is_some_and(ident) || !after.is_some_and(ident) {
                rest = at + 2;
                continue;
            }
            let start = text[..at]
                .char_indices()
                .rfind(|&(_, c)| !ident(c) && c != ':')
                .map_or(0, |(i, c)| i + c.len_utf8());
            let end = text[at..]
                .find(|c: char| !ident(c) && c != ':')
                .map_or(text.len(), |i| at + i);
            found.push((start, text[start..end].to_string()));
            rest = end;
        }
        found.sort_by_key(|(at, _)| *at);
        hits.extend(found.into_iter().map(|(_, word)| (line, word)));
    }
    hits
}

#[test]
fn concepts_names_no_old_service_identity_or_lane_parallelism() {
    // The concepts page is where a reader first learns what a service *is*. The language
    // before 1 taught `::`-namespaced names and a lane's `parallelism`; the language has
    // `<package>.<name>` identities, a package being a directory, and a lane sized by
    // `capacity`. The `::` name holds no retired-word gate of its own, so this one keeps it off
    // the page, and keeps `parallelism` off it beside `no_retired_words.rs`, which reads every
    // page.
    let offenders: Vec<String> = old_service_words(CONCEPTS_MD)
        .into_iter()
        .map(|(line, word)| format!("docs/concepts.md:{line}: {word}"))
        .collect();
    assert!(
        offenders.is_empty(),
        "docs/concepts.md still teaches an old service name or lane size. An identity is \
         `<package>.<name>` and a lane's size is `capacity`:\n  {}",
        offenders.join("\n  ")
    );

    // Non-vacuity: every case and shape of the two words is found, wide text around them
    // included, while a declaration's spaced `::`, the bare operator, a longer identifier
    // and a fenced block are left alone.
    let sample = "Once — 日本語·docs::build· and `Docs::Build` were one.\n\
                  A three-part a::b::c name, then `nightly :: service(daily)`.\n\
                  Parallelism was a lane's size; PARALLELISM 0 held it.\n\
                  The bare `::` operator and parallelism_max stay.\n\
                  ```text\n\
                  x::y parallelism\n\
                  ```\n\
                  Last, x::y.\n";
    assert_eq!(
        old_service_words(sample),
        [
            (1, "docs::build".to_owned()),
            (1, "Docs::Build".to_owned()),
            (2, "a::b::c".to_owned()),
            (3, "Parallelism".to_owned()),
            (3, "PARALLELISM".to_owned()),
            (8, "x::y".to_owned()),
        ]
    );
}

/// The phrases that shrink afkd's language to a config format, matched case-insensitively.
/// "Config" keeps its narrow meaning — the package tree the daemon loads is still "your
/// config", and `afk validate` checks one — so only a phrase naming the *language* is
/// refused.
const SHRINKING_PHRASES: &[&str] = &[
    "config language",
    "configuration language",
    "config-language",
    "small config",
    "language v2",
];

/// The name the pages called the language by before it took its own, `afk`: afkd is the
/// daemon that runs it.
const OLD_LANGUAGE_NAME: &str = "afkd language";

/// Every [`SHRINKING_PHRASES`] hit in `doc`, as `(1-based line, phrase)`. A markdown link
/// target is a path, not prose: `adr/0083-config-language-v2.md` keeps the name the record
/// was filed under.
fn shrinking_phrases(doc: &str) -> Vec<(usize, &'static str)> {
    let mut hits = Vec::new();
    for (idx, line) in doc.lines().enumerate() {
        let mut prose = line.to_lowercase();
        while let Some(open) = prose.find("](") {
            let close = prose[open..]
                .find(')')
                .map_or(prose.len(), |at| open + at + 1);
            prose.replace_range(open + 1..close, "");
        }
        hits.extend(
            SHRINKING_PHRASES
                .iter()
                .filter(|phrase| prose.contains(**phrase))
                .map(|phrase| (idx + 1, *phrase)),
        );
    }
    hits
}

#[test]
fn no_page_calls_the_language_a_config_language() {
    // The language runs one-off scripts, scheduled services, agent calls and shell lines,
    // with types, procs and packages: it is a hybrid scripting language, and no page a reader
    // (or a model) is handed sells it as a small config format.
    let mut offenders = Vec::new();
    for (name, doc, _) in SNIPPET_PAGES {
        for (line, phrase) in shrinking_phrases(doc) {
            offenders.push(format!("{name}:{line}: {phrase:?}"));
        }
    }
    assert!(
        offenders.is_empty(),
        "a page still calls afkd's language a config language:\n  {}",
        offenders.join("\n  ")
    );

    // The language is afk, by its own name, and never the name it had before; afkd is the
    // daemon that runs it.
    let old_name: Vec<String> = SNIPPET_PAGES
        .iter()
        .flat_map(|(name, doc, _)| {
            doc.lines()
                .enumerate()
                .filter(|(_, line)| line.to_lowercase().contains(OLD_LANGUAGE_NAME))
                .map(move |(idx, _)| format!("{name}:{}", idx + 1))
        })
        .collect();
    assert!(
        old_name.is_empty(),
        "a page still calls the language {OLD_LANGUAGE_NAME:?} rather than the afk language:\n  {}",
        old_name.join("\n  ")
    );

    // Non-vacuity: each phrase is found in any casing, a link target is not prose, and the
    // narrow "config" is left alone.
    let sample = "afkd is configured in its own Small Config language.\n\
                  See [Config language v2](lang-design.md).\n\
                  One row per config-language surface.\n\
                  Written in [the afk language](adr/0083-config-language-v2.md).\n\
                  Your config is a tree of packages; `afk validate` checks a config.\n\
                  The Configuration Language is gone.\n";
    assert_eq!(
        shrinking_phrases(sample),
        [
            (1, "config language"),
            (1, "small config"),
            (2, "config language"),
            (2, "language v2"),
            (3, "config-language"),
            (6, "configuration language"),
        ]
    );
}

/// The lines that write `string` in a type's shape on purpose, as `(repo-relative path,
/// fragment of the line)`. A fragment, not a line number: the reference and lang-design change
/// in nearly every issue, and a text key still pins one line.
const STRING_TYPE_ALLOWED: &[(&str, &str)] = &[
    // The word, named by the error that refuses it and by the rule that frees it.
    (
        "docs/language/reference.md",
        "where a type is written. Hint: `write str` (§2.2)",
    ),
    (
        "docs/language/reference.md",
        "nor is `string`, which is free",
    ),
    ("docs/language/reference.md", "as in `proc(name: string)`"),
    ("docs/lang-design.md", "and `string` is a plain name"),
    (
        "docs/lang-design.md",
        "`string` where a type is written is an error",
    ),
    ("docs/lang-design.md", "keep `string`; take both"),
    // A manifest's refused types, and the message that refuses them.
    (
        "docs/language/reference.md",
        "A `string` type, `list[string]` and `map[str, string]` included",
    ),
    (
        "docs/language/reference.md",
        "with type `string`; a type is",
    ),
    (
        "docs/lang-design.md",
        "a field `string`, `list[string]` or `map[str, string]` is refused",
    ),
    ("docs/plugins.md", "A field typed `string`,"),
    (
        "docs/plugins.md",
        "`list[string]` or `map[str, string]` is refused",
    ),
    ("docs/plugins.md", "with type `string`; a type is"),
    // The 0.2.0 release entry, which records what that grammar shipped.
    (
        "tools/vscode-afkd/CHANGELOG.md",
        "`int`, `float`, `bool`, `string`, `duration`",
    ),
];

/// The shapes that write `string` as a type, each as the text that must stand before and
/// after the word.
const STRING_TYPE_SHAPES: &[(&str, &str, &str)] = &[
    ("`string`", "`", "`"),
    ("[string", "[", ""),
    ("string?", "", "?"),
    (": string", ": ", ""),
    ("-> string", "-> ", ""),
];

/// Every [`STRING_TYPE_SHAPES`] hit in `doc`, as `(1-based line, shape)`, fences included,
/// since no test validates an output fence. The word counts only whole: `strings` and a name
/// after a `.`, `row.string`, are not the type.
fn string_type_sites(doc: &str) -> Vec<(usize, &'static str)> {
    let ident = |c: char| c.is_alphanumeric() || c == '_';
    let mut hits = Vec::new();
    for (idx, line) in doc.lines().enumerate() {
        for (at, word) in line.match_indices("string") {
            let (before, after) = (&line[..at], &line[at + word.len()..]);
            if before.ends_with(|c: char| ident(c) || c == '.') || after.starts_with(ident) {
                continue;
            }
            hits.extend(
                STRING_TYPE_SHAPES
                    .iter()
                    .filter(|(_, pre, post)| before.ends_with(pre) && after.starts_with(post))
                    .map(|(shape, _, _)| (idx + 1, *shape)),
            );
        }
    }
    hits
}

/// Every swept doc as `(relative path, text)`: each `*.md` of the sweepable tree, and
/// `llms.txt`.
fn swept_docs() -> Vec<(String, String)> {
    let root = std::fs::canonicalize(REPO_ROOT).expect("the repo root resolves");
    sweepable_tree(&root)
        .into_iter()
        .filter_map(|path| {
            let rel = path
                .strip_prefix(&root)
                .ok()?
                .to_string_lossy()
                .replace('\\', "/");
            // Skip a `node_modules/` an editor-extension build leaves: its package READMEs
            // write TypeScript's `: string`.
            let kept = (path.extension().is_some_and(|ext| ext == "md") || rel == "llms.txt")
                && !rel.split('/').any(|seg| seg == "node_modules");
            if !kept {
                return None;
            }
            let text = std::fs::read_to_string(&path).ok()?;
            Some((rel, text))
        })
        .collect()
}

#[test]
fn no_doc_writes_string_as_a_type() {
    // The text type is `str` (lang-design 22.68), and `string` where a type is written is a load
    // error. A page that still writes `list[string]` or `` `string` `` teaches a reader, or a
    // model handed `llms.txt`, a config afkd refuses. English "a string" and JSON's
    // `"type": "string"` are not in these shapes.
    let docs = swept_docs();
    let mut offenders = Vec::new();
    let mut used = BTreeSet::new();
    for (path, text) in &docs {
        let lines: Vec<&str> = text.lines().collect();
        for (line, shape) in string_type_sites(text) {
            let allowed = STRING_TYPE_ALLOWED
                .iter()
                .position(|(at, fragment)| at == path && lines[line - 1].contains(fragment));
            match allowed {
                Some(entry) => {
                    used.insert(entry);
                }
                None => offenders.push(format!("{path}:{line}: {shape}")),
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "a doc still writes string as a type; the text type is str (lang-design 22.68):\n  {}",
        offenders.join("\n  ")
    );
    for (entry, (path, fragment)) in STRING_TYPE_ALLOWED.iter().enumerate() {
        assert!(
            used.contains(&entry),
            "allow-list entry {path} {fragment:?} matches no line"
        );
    }
    assert!(
        docs.iter().any(|(path, _)| path == "llms.txt")
            && docs.iter().any(|(path, _)| path == "docs/lang-design.md"),
        "the sweep must reach llms.txt and the docs"
    );

    // Non-vacuity: each shape is found, wide text before it included, and the English word,
    // its plural, a name after a dot and JSON Schema's type are left alone.
    let sample = "name: string\n\
                  日本 `string` and list[string]\n\
                  proc(dir: string) -> string?\n\
                  result[string, fs.Error]\n\
                  row.string and rows.strings(t)\n\
                  see [strings and interpolation](#x)\n\
                  a string, two strings, `strings`\n\
                  {\"type\": \"string\"}\n\
                  substring: stringly\n";
    assert_eq!(
        string_type_sites(sample),
        [
            (1, ": string"),
            (2, "`string`"),
            (2, "[string"),
            (3, ": string"),
            (3, "string?"),
            (3, "-> string"),
            (4, "[string"),
        ]
    );
}

#[test]
fn no_secrets_and_no_stray_home_paths() {
    // Every credential value in a snippet is the placeholder. Still
    // `llms.txt`-only — it is the file an LLM is handed wholesale — so the shape each
    // block declares is irrelevant here.
    let snippets = conf_snippets("llms.txt", LLMS_TXT).unwrap_or_else(|err| panic!("{err}"));
    for Snippet { line, body, .. } in snippets {
        for (offset, text) in body.lines().enumerate() {
            let Some(value) = credential_value(text) else {
                continue;
            };
            assert_eq!(
                value,
                PLACEHOLDER,
                "llms.txt:{}: credential value must be {PLACEHOLDER:?}, got {value:?}",
                line + offset + 1,
            );
        }
    }
    // The only `~`-anchored paths anywhere in the file are the two
    // sanctioned ones.
    for (line, text) in LLMS_TXT.lines().enumerate() {
        for path in home_paths(text) {
            assert!(
                ALLOWED_HOME_PATHS.contains(&path.as_str()),
                "llms.txt:{}: `~`-path {path:?} is not one of {ALLOWED_HOME_PATHS:?}",
                line + 1,
            );
        }
    }
}

/// The quoted value of an `api_key`/`token` setting on `line`, if it is one.
fn credential_value(line: &str) -> Option<&str> {
    let rest = ["api_key", "token"]
        .iter()
        .find_map(|key| line.trim_start().strip_prefix(*key))?;
    let rest = rest.trim_start();
    let quoted = rest.strip_prefix('"')?;
    quoted.split('"').next()
}

/// Every `~/`-anchored path in `line`, terminated by anything that cannot appear in
/// one (whitespace, a backtick, a comma, …).
fn home_paths(line: &str) -> Vec<String> {
    line.match_indices("~/")
        .map(|(at, _)| {
            line[at..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || "._/-".contains(*c) || *c == '~')
                .collect()
        })
        .collect()
}

/// The words that make an environment variable a secret: a name one of whose `_`-separated
/// words is one of these, such as `DEPLOY_HOOK_SECRET` or `LAB_PW`, holds a credential.
const SECRET_NAME_WORDS: &[&str] = &["SECRET", "TOKEN", "PASSWORD", "PASSWD", "KEY", "PW"];

/// The secret `line` reads from the environment with a literal fallback, if it reads one:
/// the `NAME` of an `env.get("NAME") ?? "…"` whose name is a secret's by
/// [`SECRET_NAME_WORDS`].
fn literal_secret_fallback(line: &str) -> Option<&str> {
    const READ: &str = "env.get(\"";
    line.match_indices(READ).find_map(|(at, _)| {
        let (name, rest) = line[at + READ.len()..].split_once("\")")?;
        let literal = rest
            .trim_start()
            .strip_prefix("??")?
            .trim_start()
            .starts_with('"');
        let secret = name
            .split('_')
            .any(|word| SECRET_NAME_WORDS.contains(&word));
        (literal && secret).then_some(name)
    })
}

/// Whether the secret sweep reads `rel`, a path under the repo root: a published page
/// (`docs/`, `README.md`, `llms.txt`), an example file or the seeded template.
fn shows_a_reader_config(rel: &str) -> bool {
    let extension = Path::new(rel).extension().and_then(|ext| ext.to_str());
    (rel.starts_with("docs/") && extension == Some("md"))
        || (rel.starts_with("examples/") && extension == Some("afk"))
        || [
            "README.md",
            "llms.txt",
            "crates/app/assets/default-config.afk",
        ]
        .contains(&rel)
}

#[test]
fn a_secret_fallback_is_found_by_its_name_and_its_literal() {
    let hits = [
        (
            "secret env.get(\"DEPLOY_HOOK_SECRET\") ?? \"3f7c\"",
            "DEPLOY_HOOK_SECRET",
        ),
        (
            "ACCOUNT :: x.Account{ token: env.get(\"DESK_TOKEN\") ?? \"\" }",
            "DESK_TOKEN",
        ),
        (
            "lab := afkd.connect(\"lab\", password=env.get(\"LAB_PW\") ?? \"s3cret — 秘密\")",
            "LAB_PW",
        ),
        (
            "`HOME ?? \"\"`, then `env.get(\"GH_TOKEN\")??\"x\"`",
            "GH_TOKEN",
        ),
    ];
    for (line, name) in hits {
        assert_eq!(literal_secret_fallback(line), Some(name), "{line}");
    }
    let misses = [
        "HOME :: env.get(\"HOME\") ?? \"/root\"",
        "token: env.get(\"DESK_TOKEN\") ?? fail(\"DESK_TOKEN is unset\")",
        "password env.get(\"AFKD_PASSWORD\") ?? nil",
        "secret env.get(\"DEPLOY_HOOK_SECRET\") ?? fail(\"DEPLOY_HOOK_SECRET is unset\")",
        "hook := env.get(\"HOOK_API\") ?? \"dev-hook\"",
        "layout := env.get(\"KEYBOARD\") ?? \"x\"",
        "TOKEN :: env.get(\"GH_TOKEN\")",
    ];
    for line in misses {
        assert_eq!(literal_secret_fallback(line), None, "{line}");
    }
}

/// Each file [`shows_a_reader_config`] names, by its path under the repo root, with its
/// text: what the secret sweeps read. Comments count: the seeded template's examples are
/// commented out, and a reader uncomments them.
fn reader_configs() -> Vec<(String, String)> {
    let root = std::fs::canonicalize(REPO_ROOT).expect("the repo root resolves");
    let mut files = Vec::new();
    for path in sweepable_tree(&root) {
        let rel = path
            .strip_prefix(&root)
            .expect("a swept path is under the root")
            .to_string_lossy()
            .replace('\\', "/");
        if !shows_a_reader_config(&rel) {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {rel}: {e}"));
        files.push((rel, text));
    }
    for must in [
        "llms.txt",
        "docs/lang-design.md",
        "crates/app/assets/default-config.afk",
    ] {
        assert!(
            files.iter().any(|(rel, _)| rel == must),
            "the sweep never read {must}"
        );
    }
    assert!(
        files
            .iter()
            .any(|(rel, _)| rel.starts_with("examples/gallery/")),
        "the sweep read no gallery lesson"
    );
    files
}

/// Each line of [`reader_configs`] that `offends`, as `path:line: text`, with what it says
/// of the line when it says anything.
fn reader_config_offenders(offends: impl Fn(&str) -> Option<String>) -> Vec<String> {
    let mut offenders = Vec::new();
    for (rel, text) in reader_configs() {
        for (idx, line) in text.lines().enumerate() {
            if let Some(what) = offends(line) {
                offenders.push(format!("{rel}:{}: {what}{}", idx + 1, line.trim()));
            }
        }
    }
    offenders
}

#[test]
fn no_page_or_example_gives_a_secret_a_literal_fallback() {
    // A webhook's secret is the hook's only credential, and a token, a key or a password is
    // one too. An example that falls back to a literal when the variable is unset teaches a
    // config that loads, and serves, with a secret anyone can read. So each reads it to fail
    // the load when it is unset, naming the variable.
    let offenders = reader_config_offenders(|line| {
        literal_secret_fallback(line).map(|name| format!("{name}: "))
    });
    assert!(
        offenders.is_empty(),
        "{} secret read(s) fall back to a literal; read each as \
         `env.get(\"NAME\") ?? fail(\"NAME is unset\")`, which fails the load:\n  {}",
        offenders.len(),
        offenders.join("\n  ")
    );
}

/// The literal a `secret` setting on `line` is written as, if it is written as one: the text of
/// a `secret "…"` that opens the line's code, after any `//` that comments the line out, unless
/// it is the docs' [`PLACEHOLDER`] or interpolates a value with `#{…}`.
fn secret_written_in_place(line: &str) -> Option<&str> {
    let code = line.trim_start();
    let code = code
        .strip_prefix("//")
        .map_or(code, |rest| rest.trim_start_matches('/').trim_start());
    let rest = code.strip_prefix("secret")?;
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let quoted = rest.trim_start().strip_prefix('"')?;
    let literal = quoted
        .split_once('"')
        .map_or(quoted, |(literal, _)| literal);
    (literal != PLACEHOLDER && !literal.contains("#{")).then_some(literal)
}

#[test]
fn a_secret_written_in_place_is_found() {
    let hits = [
        (
            "  secret \"3f8a1c9e2b7d4056a1f3e8c2d9b6740af2e5c81d3a9074b6e1c8f52d0a7b3e69\" // x",
            "3f8a1c9e2b7d4056a1f3e8c2d9b6740af2e5c81d3a9074b6e1c8f52d0a7b3e69",
        ),
        (
            "//   secret \"0123456789abcdef0123456789abcdef\"",
            "0123456789abcdef0123456789abcdef",
        ),
        ("\tsecret\t\"秘密 — ✓ 0123\"", "秘密 — ✓ 0123"),
        ("/// secret \"\"", ""),
    ];
    for (line, literal) in hits {
        assert_eq!(secret_written_in_place(line), Some(literal), "{line}");
    }
    let misses = [
        "  secret env.get(\"DEPLOY_HOOK_SECRET\") ?? fail(\"DEPLOY_HOOK_SECRET is unset\")",
        "  secret \"#{HOOK_SECRET}\"",
        "  secret HOOK_SECRET",
        "  secrets \"x\"",
        "  secret_file \"/run/hook\"",
        "page says the secret \"is the authentication, so make it long and random\".",
        "- `missing required setting \"secret\"`. Hint: `add secret \"…\"`.",
        "| `trigger webhook { id \"s\" }` | `service(webhook)` + `secret \"s\"` |  |",
        "HOOK :: \"0123456789abcdef0123456789abcdef\"",
    ];
    for line in misses {
        assert_eq!(secret_written_in_place(line), None, "{line}");
    }
    let placeholder = format!("  secret \"{PLACEHOLDER}\"");
    assert_eq!(secret_written_in_place(&placeholder), None, "{placeholder}");
}

#[test]
fn no_page_or_example_writes_a_secret_in_place() {
    // A webhook's `secret` is the hook's only credential. An example that writes it in place
    // teaches committing it, readable by anyone who reads the config, so each reads it from
    // the environment and fails the load when the variable is unset. Only the docs'
    // placeholder may stand in for one.
    let offenders =
        reader_config_offenders(|line| secret_written_in_place(line).map(|_| String::new()));
    assert!(
        offenders.is_empty(),
        "{} secret(s) are written in place; read each as \
         `secret env.get(\"NAME\") ?? fail(\"NAME is unset\")`, which fails the load, and add \
         NAME to `afkd_lang::fence::DOC_SECRETS`:\n  {}",
        offenders.len(),
        offenders.join("\n  ")
    );
}

/// Whether `line` wraps a required read of the environment in a proc of the config's own:
/// it names `required_env`, the name such a proc goes by, or reads
/// `env.get(name) ?? fail(…)` with `name` an identifier, a variable a caller passes in, as
/// the body of such a proc does.
fn wraps_a_required_read(line: &str) -> bool {
    const READ: &str = "env.get(";
    let passed_in = |word: &str| {
        word.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && word.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    };
    line.contains("required_env")
        || line.match_indices(READ).any(|(at, _)| {
            line[at + READ.len()..]
                .split_once(')')
                .and_then(|(arg, rest)| {
                    let rest = rest.trim_start().strip_prefix("??")?;
                    Some(passed_in(arg.trim()) && rest.trim_start().starts_with("fail("))
                })
                .unwrap_or(false)
        })
}

#[test]
fn a_wrapped_required_read_is_found() {
    for line in [
        "required_env :: proc(name: str) -> str {",
        "  env.get(name) ?? fail(\"#{name} is unset\")",
        "  secret required_env(\"X\")",
    ] {
        assert!(wraps_a_required_read(line), "{line}");
    }
    for line in [
        "  secret env.get(\"X\") ?? fail(\"X is unset\")",
        "HOME :: env.get(\"HOME\") ?? \"/root\"",
        "token := env.get(\"ACME_TOKEN\") ?? fail(\"ACME_TOKEN is unset — 日本\")",
        "  dir := env.get(name) ?? \"/srv\"",
    ] {
        assert!(!wraps_a_required_read(line), "{line}");
    }
}

#[test]
fn no_page_or_example_wraps_a_required_read_in_a_proc() {
    // A constant, a setting and a plugin's config file read a variable they cannot do
    // without as `env.get("NAME") ?? fail("NAME is unset")`, which fails the load where it
    // is written, so no example teaches a proc of the config's own around the read.
    let offenders = reader_config_offenders(|line| wraps_a_required_read(line).then(String::new));
    assert!(
        offenders.is_empty(),
        "{} line(s) wrap a required read in a proc; write the read where it is used, as \
         `env.get(\"NAME\") ?? fail(\"NAME is unset\")`:\n  {}",
        offenders.len(),
        offenders.join("\n  ")
    );
}

/// Every secret `body` reads at load the way the docs write one: the `NAME` of each
/// `env.get("NAME") ?? fail(…)` on a line that declares a constant, a struct literal's
/// field in its value included, or that is a setting whose value starts with the read, and
/// of a `password env.get("NAME")`, which the key itself refuses as nil when the variable
/// is unset. A read on a `:=` or `=` line is code's, which reads when it runs, not at
/// load.
fn secrets_read_at_load(body: &str) -> Vec<&str> {
    const READ: &str = "env.get(\"";
    let is_key = |word: &str| {
        !word.is_empty()
            && word
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    };
    let mut names = Vec::new();
    for line in body.lines() {
        let trimmed = line.trim_start();
        let (key, value) = trimmed
            .split_once(char::is_whitespace)
            .unwrap_or((trimmed, ""));
        let constant = line.contains("::") && !line.contains(":=");
        let setting = is_key(key) && value.trim_start().starts_with(READ);
        if constant || setting {
            names.extend(line.match_indices(READ).filter_map(|(at, _)| {
                let (name, rest) = line[at + READ.len()..].split_once("\")")?;
                let rest = rest.trim_start().strip_prefix("??")?;
                rest.trim_start().starts_with("fail(").then_some(name)
            }));
        }
        let password = trimmed
            .strip_prefix("password")
            .and_then(|rest| rest.trim_start().strip_prefix(READ))
            .and_then(|rest| rest.split_once('"'));
        names.extend(password.map(|(name, _)| name));
    }
    names
}

#[test]
fn the_doc_secrets_are_the_secrets_the_docs_read_at_load() {
    // Both oracles of the snippet gate set each of `DOC_SECRETS`, so a fence that reads a
    // secret at load loads in the check, and so do the checks of the examples, each a file
    // a reader copies whole. The list holds exactly the names the fences and the examples
    // read: a name they stop reading leaves it, and a name they start reading joins it.
    let mut read = BTreeSet::new();
    for (page, doc, _) in SNIPPET_PAGES {
        for snippet in conf_snippets(page, doc).unwrap_or_else(|err| panic!("{err}")) {
            read.extend(
                secrets_read_at_load(&snippet.body)
                    .into_iter()
                    .map(str::to_owned),
            );
        }
    }
    let mut by_examples = BTreeSet::new();
    for file in example_config_files() {
        let text = std::fs::read_to_string(&file)
            .unwrap_or_else(|e| panic!("read {}: {e}", file.display()));
        by_examples.extend(secrets_read_at_load(&text).into_iter().map(str::to_owned));
    }
    assert!(
        by_examples.contains("DEPLOY_HOOK_SECRET"),
        "the webhook lesson reads its secret at load, but the examples read {by_examples:?}"
    );
    read.extend(by_examples);
    let listed: BTreeSet<String> = DOC_SECRETS.iter().map(|name| (*name).to_owned()).collect();
    assert_eq!(
        read, listed,
        "DOC_SECRETS must name exactly the secrets the snippet pages and the examples read at \
         load"
    );
    assert_eq!(
        secrets_read_at_load(
            "  secret   env.get(\"A_SECRET\") ?? fail(\"A_SECRET is unset\")\n  \
             password  env.get(\"B_PW\")\n\
             password := env.get(\"C_PW\")\n  token: env.get(\"D_TOKEN\") ?? \"\"\n\
             E :: x.Account{ token: env.get(\"E_TOKEN\") ?? fail(\"E_TOKEN is unset\") }\n\
             key := env.get(\"F_KEY\") ?? fail(\"F_KEY is unset\")\n"
        ),
        ["A_SECRET", "B_PW", "E_TOKEN"]
    );
}

#[test]
fn neither_the_readme_nor_llms_txt_names_another_domain() {
    // The site is afkd.sh, so no reader-facing file may point at afkd.ai.
    assert!(
        !README.contains("afkd.ai"),
        "README.md must not name the afkd.ai domain"
    );
    assert!(
        !LLMS_TXT.contains("afkd.ai"),
        "llms.txt must not name the afkd.ai domain"
    );
}

#[test]
fn afkd_is_dual_licensed_mit_or_apache() {
    // Every member inherits `license` from `[workspace.package]`, so that one field is the
    // licence `cargo metadata` reports for each crate.
    let package = CARGO_TOML
        .split("\n[workspace.package]\n")
        .nth(1)
        .expect("Cargo.toml has a `[workspace.package]` table")
        .split("\n[")
        .next()
        .unwrap_or_default();
    assert!(
        package
            .lines()
            .any(|l| l.trim() == r#"license = "MIT OR Apache-2.0""#),
        "Cargo.toml's `[workspace.package]` must set license = \"MIT OR Apache-2.0\""
    );
    let (mut members, ..) = product_crates();
    members.push("xtask".to_owned());
    for member in &members {
        let manifest = format!("crates/{member}/Cargo.toml");
        let text = std::fs::read_to_string(PathBuf::from(REPO_ROOT).join(&manifest))
            .unwrap_or_else(|e| panic!("cannot read {manifest}: {e}"));
        assert!(
            text.lines().any(|l| l.trim() == "license.workspace = true"),
            "{manifest} must inherit the workspace licence with license.workspace = true"
        );
    }

    // The repo and the editor extension each carry the two texts, and no lone `LICENSE`.
    let read = |path: &str| {
        std::fs::read_to_string(PathBuf::from(REPO_ROOT).join(path))
            .unwrap_or_else(|e| panic!("cannot read {path}: {e}"))
    };
    let mit = read("LICENSE-MIT");
    let apache = read("LICENSE-APACHE");
    assert!(
        mit.starts_with("MIT License\n"),
        "LICENSE-MIT must hold the MIT licence text"
    );
    assert!(
        apache.contains("Apache License") && apache.contains("Version 2.0, January 2004"),
        "LICENSE-APACHE must hold the Apache License 2.0 text"
    );
    for dir in ["", "tools/vscode-afkd/"] {
        assert!(
            !PathBuf::from(REPO_ROOT).join(dir).join("LICENSE").exists(),
            "{dir}LICENSE must not exist beside LICENSE-MIT and LICENSE-APACHE"
        );
    }
    assert_eq!(
        read("tools/vscode-afkd/LICENSE-MIT"),
        mit,
        "tools/vscode-afkd/LICENSE-MIT must be a copy of LICENSE-MIT"
    );
    assert_eq!(
        read("tools/vscode-afkd/LICENSE-APACHE"),
        apache,
        "tools/vscode-afkd/LICENSE-APACHE must be a copy of LICENSE-APACHE"
    );
    assert!(
        read("tools/vscode-afkd/package.json").contains(r#""license": "(MIT OR Apache-2.0)""#),
        "tools/vscode-afkd/package.json must say \"license\": \"(MIT OR Apache-2.0)\""
    );

    // The README names both files and the terms a contribution comes in under.
    let licence = section(README, "License");
    for needle in [
        "(LICENSE-APACHE)",
        "(LICENSE-MIT)",
        "at your option",
        "as defined in the Apache-2.0 license",
    ] {
        assert!(
            licence.contains(needle),
            "README.md's `## License` must carry {needle:?}"
        );
    }
}

#[test]
fn the_editor_extension_is_for_the_afk_language() {
    // The VS Code extension highlights the afk language: one language, `afk`, claiming the
    // `.afk` files and a `#!…afk` first line, painted by one grammar under `source.afk`, whose
    // file is where the manifest says.
    let read = |path: &str| {
        std::fs::read_to_string(PathBuf::from(REPO_ROOT).join(path))
            .unwrap_or_else(|e| panic!("cannot read {path}: {e}"))
    };
    let manifest: serde_json::Value = serde_json::from_str(&read("tools/vscode-afkd/package.json"))
        .expect("tools/vscode-afkd/package.json is JSON");
    let languages = manifest["contributes"]["languages"]
        .as_array()
        .expect("package.json contributes a list of languages");
    assert_eq!(languages.len(), 1, "one language: {languages:?}");
    assert_eq!(languages[0]["id"], "afk", "the language's id");
    assert_eq!(
        languages[0]["extensions"],
        serde_json::json!([".afk"]),
        "the files it claims"
    );
    assert_eq!(
        languages[0]["firstLine"], r"^#!.*\bafk\b",
        "the first line it claims"
    );
    let grammars = manifest["contributes"]["grammars"]
        .as_array()
        .expect("package.json contributes a list of grammars");
    assert_eq!(grammars.len(), 1, "one grammar: {grammars:?}");
    assert_eq!(grammars[0]["language"], "afk", "the grammar's language");
    assert_eq!(
        grammars[0]["scopeName"], "source.afk",
        "the grammar's scope"
    );
    let path = grammars[0]["path"]
        .as_str()
        .expect("the grammar names its file");
    let grammar: serde_json::Value = serde_json::from_str(&read(&format!(
        "tools/vscode-afkd/{}",
        path.trim_start_matches("./")
    )))
    .expect("the grammar is JSON");
    assert_eq!(grammar["scopeName"], "source.afk", "{path}'s own scope");
    assert_eq!(grammar["name"], "afk", "{path}'s own name");
}

// --- the counted claims, re-derived from the checkout -----------------------------

/// The number words the README and the manual spell their counts with. Deliberately a
/// finite table rather than a speller: two counts need two words, and walking off the end
/// fails with what to write instead of inventing English.
const NUMBER_WORDS: &[(usize, &str)] = &[
    (12, "twelve"),
    (13, "thirteen"),
    (14, "fourteen"),
    (15, "fifteen"),
    (16, "sixteen"),
    (17, "seventeen"),
    (18, "eighteen"),
    (19, "nineteen"),
    (20, "twenty"),
    (21, "twenty-one"),
    (22, "twenty-two"),
    (23, "twenty-three"),
    (24, "twenty-four"),
    (25, "twenty-five"),
    (26, "twenty-six"),
    (27, "twenty-seven"),
    (28, "twenty-eight"),
    (29, "twenty-nine"),
    (30, "thirty"),
    (31, "thirty-one"),
    (32, "thirty-two"),
    (33, "thirty-three"),
    (34, "thirty-four"),
    (35, "thirty-five"),
    (36, "thirty-six"),
    (37, "thirty-seven"),
    (38, "thirty-eight"),
    (39, "thirty-nine"),
    (40, "forty"),
];

/// `n` spelled the way the prose spells it, lowercase.
fn number_word(n: usize) -> &'static str {
    NUMBER_WORDS.iter().find(|(k, _)| *k == n).map_or_else(
        || panic!("no word for {n} in NUMBER_WORDS — extend the table"),
        |(_, word)| *word,
    )
}

/// `word` with a capital first letter, for a claim that opens a sentence.
fn capitalized(word: &str) -> String {
    let mut chars = word.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// The gallery lessons: the `NN-slug` directories **directly** under `examples/gallery/`
/// that hold a `daemon.afk` — the same set the site publishes. A package directory inside a
/// lesson (`12-import/shared/`) is below the walk.
fn gallery_lessons() -> usize {
    gallery_lesson_slugs().len()
}

/// Whether `name`, an entry directly under `examples/gallery/`, is a lesson's directory
/// name: two digits, a dash, then a lowercase slug.
fn is_lesson_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.len() > 3
        && bytes[..2].iter().all(u8::is_ascii_digit)
        && bytes[2] == b'-'
        && name[3..]
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// Every entry directly under `examples/gallery/`, split into the lesson slugs (a lesson
/// name that is a directory holding a `daemon.afk`) and everything else, both sorted.
fn gallery_entries() -> (Vec<String>, Vec<String>) {
    let dir = PathBuf::from(REPO_ROOT).join("examples/gallery");
    let (mut lessons, mut others) = (Vec::new(), Vec::new());
    for entry in
        std::fs::read_dir(&dir).unwrap_or_else(|e| panic!("cannot read {}: {e}", dir.display()))
    {
        let entry = entry.expect("dir entry");
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_lesson_name(&name) && entry.path().join("daemon.afk").is_file() {
            lessons.push(name);
        } else {
            others.push(name);
        }
    }
    lessons.sort();
    others.sort();
    (lessons, others)
}

/// The slug of every gallery lesson, ascending: its directory name.
fn gallery_lesson_slugs() -> Vec<String> {
    gallery_entries().0
}

/// The `NN` prefix of every [`gallery_lessons`] entry, ascending. The numbering has gaps
/// where a lesson left the gallery rather than being renumbered, so the range a reader is
/// told is read off the first and last of these, never assumed to start at `01`.
fn gallery_lesson_numbers() -> Vec<u32> {
    gallery_lesson_slugs()
        .iter()
        .map(|slug| slug[..2].parse().expect("two digits"))
        .collect()
}

/// The product crates, plus the 1-based lines the `members` list opens and closes on, which
/// the failure messages name so a reader finds the list. CONTRIBUTING.md links `Cargo.toml`
/// without a line number, so nothing is retyped from this range. `crates/xtask` is dev
/// tooling, outside the product DAG, so it is not a product crate.
fn product_crates() -> (Vec<String>, usize, usize) {
    let (mut first, mut last) = (0, 0);
    let mut names = Vec::new();
    for (idx, line) in CARGO_TOML.lines().enumerate() {
        if line.trim() == "members = [" {
            first = idx + 1;
            continue;
        }
        if first == 0 {
            continue;
        }
        if line.trim() == "]" {
            last = idx + 1;
            break;
        }
        // The name is the first double-quoted span, so the trailing `# …` note is ignored.
        let Some(member) = line.split('"').nth(1) else {
            continue;
        };
        let Some(name) = member.strip_prefix("crates/") else {
            continue;
        };
        if name != "xtask" {
            names.push(name.to_owned());
        }
    }
    assert!(
        first > 0 && last > first,
        "Cargo.toml has no `members = [ … ]` list to count product crates from"
    );
    (names, first, last)
}

/// Every file under `dir` whose text carries `#[test]`, recursively — the walk the
/// CONTRIBUTING.md test-file claim is a floor for. It gets its own walker rather than reusing
/// [`sweepable_files`]: that one skips [`SWEEP_EXEMPT`], which carves out *this* file, and
/// this file carries tests, so it would undercount by one and drift with the exempt list.
fn test_files(dir: &Path) -> usize {
    let entries = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", dir.display()))
        .map(|entry| entry.expect("dir entry").path());
    let mut count = 0;
    for path in entries {
        if path.is_symlink() {
            continue;
        }
        if path.is_dir() {
            count += test_files(&path);
        } else if std::fs::read_to_string(&path).is_ok_and(|text| text.contains("#[test]")) {
            count += 1;
        }
    }
    count
}

#[test]
fn the_readme_and_the_manual_count_the_gallery_lessons_the_checkout_holds() {
    let n = gallery_lessons();
    let word = number_word(n);
    let lines: Vec<&str> = README.lines().collect();

    // One band says this: the `## A first config` paragraph that points a reader at the
    // gallery. A count, not a floor — the band dropped or a second one added is drift, not
    // a pass.
    let bands: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| line.contains("focused, single-feature"))
        .map(|(idx, _)| idx)
        .collect();
    assert_eq!(
        bands.len(),
        1,
        "README.md counts the gallery in one band — the `## A first config` paragraph that \
         points at `examples/gallery/` — but {} line(s) say \"focused, single-feature\"",
        bands.len()
    );

    for at in bands {
        // The clause wraps over at most four lines in either band.
        let band = lines[at..(at + 4).min(lines.len())].join(" ");
        assert!(
            band.contains(&format!("{n} focused, single-feature")),
            "README.md:{} claims a gallery size the checkout does not hold — \
             `examples/gallery/` holds {n} `NN-*` lessons, and the band reads {:?}",
            at + 1,
            lines[at]
        );
        let numbers = gallery_lesson_numbers();
        let (first, last) = (numbers[0], numbers[numbers.len() - 1]);
        let range = format!("`{first:02}`–`{last:02}`");
        assert!(
            band.contains(&range),
            "README.md:{} must spell the lesson range {range} — the checkout's lessons run \
             {first:02} to {last:02}",
            at + 1
        );
        // Nothing sits beside the lessons today, but whatever does must be named for
        // what it is, or a reader who counts the directory finds a lesson too many.
        for other in gallery_entries().1 {
            assert!(
                band.contains(&other),
                "README.md:{} must name `{other}` for what it is: it sits in \
                 `examples/gallery/` beside the {n} lessons without being one, and a reader \
                 who counts the directory finds it",
                at + 1
            );
        }
    }

    // The manuals are the count's other two surfaces — `docs/configuration.md` spells the
    // number out, `llms.txt` writes the digits — and each says it on exactly one line.
    for (label, doc, claim) in [
        (
            "docs/configuration.md",
            CONFIGURATION_MD,
            format!("{word} focused,"),
        ),
        ("llms.txt", LLMS_TXT, format!("{n} focused")),
    ] {
        let counted: Vec<&str> = doc
            .lines()
            .filter(|line| line.contains("focused"))
            .collect();
        assert_eq!(
            counted.len(),
            1,
            "{label} must count the gallery on exactly one line, found {}",
            counted.len()
        );
        assert!(
            counted[0].contains(&claim),
            "{label}'s gallery bullet reads {:?}; `examples/gallery/` holds {n} lessons, so \
             it must say \"{claim}\"",
            counted[0].trim()
        );
    }
}

#[test]
fn contributing_counts_the_product_crates_the_workspace_members_list_holds() {
    let (members, first, last) = product_crates();
    let n = members.len();
    let word = number_word(n);

    let claims: Vec<&str> = CONTRIBUTING
        .lines()
        .filter(|line| line.contains("product crates"))
        .collect();
    assert_eq!(
        claims.len(),
        2,
        "CONTRIBUTING.md claims the crate count twice — the `## The workspace` heading and \
         the paragraph under it — but {} line(s) say \"product crates\"",
        claims.len()
    );
    let heading = claims
        .iter()
        .find(|line| line.starts_with("## "))
        .expect("CONTRIBUTING.md must claim the crate count in a `## ` heading");
    assert!(
        heading.contains(&format!("{n} product crates")),
        "CONTRIBUTING.md's heading reads {heading:?}; Cargo.toml's members list (lines \
         {first}-{last}, minus `xtask`) holds {n} product crates"
    );
    let prose = claims
        .iter()
        .find(|line| !line.starts_with("## "))
        .expect("CONTRIBUTING.md must claim the crate count in prose too");
    assert!(
        prose.contains(&format!("{} product crates", capitalized(word))),
        "CONTRIBUTING.md's prose reads {prose:?}; Cargo.toml's members list (lines \
         {first}-{last}, minus `xtask`) holds {n} product crates, so it must open \"{} \
         product crates\"",
        capitalized(word)
    );

    // And the picture draws every one of them: this is what catches a crate added to the
    // workspace and never wired into the graph.
    let mut fences = CONTRIBUTING.split("```mermaid").skip(1);
    let fence = fences
        .next()
        .expect("CONTRIBUTING.md must draw the workspace as a ```mermaid graph");
    assert!(
        fences.next().is_none(),
        "CONTRIBUTING.md must hold exactly one ```mermaid fence — the workspace graph"
    );
    let graph = fence.split("\n```").next().unwrap_or_default();
    for name in &members {
        assert!(
            graph.contains(&format!("[{name}]")),
            "CONTRIBUTING.md's workspace graph draws no `[{name}]` node, but Cargo.toml's \
             members list holds `crates/{name}` — all {n} product crates belong in the picture"
        );
    }
}

#[test]
fn contributing_test_file_claim_is_a_floor_the_checkout_beats() {
    /// How far the checkout may run ahead of the claimed floor before the floor is stale.
    const SLACK: usize = 25;
    const CLAIM: &str = "+ test files across the workspace";

    let actual = test_files(&PathBuf::from(REPO_ROOT).join("crates"));
    let claims: Vec<&str> = CONTRIBUTING
        .lines()
        .filter(|line| line.contains(CLAIM))
        .collect();
    assert_eq!(
        claims.len(),
        1,
        "CONTRIBUTING.md must claim the test-file floor on exactly one line (`NNN{CLAIM}`), \
         found {}",
        claims.len()
    );
    let claim = claims[0];
    let at = claim.find(CLAIM).expect("the needle just matched");
    let head = &claim[..at];
    let digits = &head[head.trim_end_matches(|c: char| c.is_ascii_digit()).len()..];
    let claimed: usize = digits.parse().unwrap_or_else(|_| {
        panic!("CONTRIBUTING.md's test-file claim {claim:?} has no number before \"{CLAIM}\"")
    });

    assert!(
        claimed <= actual,
        "CONTRIBUTING.md claims {claimed}+ test files across the workspace, but `crates/` \
         holds {actual} — the claim has overtaken the checkout"
    );
    assert!(
        actual - claimed < SLACK,
        "CONTRIBUTING.md's floor of {claimed}+ test files has fallen {} behind the {actual} \
         `crates/` holds — raise it to {}+",
        actual - claimed,
        actual / 10 * 10
    );
    assert!(
        !CONTRIBUTING.contains("grep -rl"),
        "CONTRIBUTING.md must not print a hand-run count command beside the claim — a receipt \
         nobody re-runs is what rotted the old number; this test is the receipt, and it \
         derives {actual} from the checkout"
    );
}

// --- the CLI pages, kept true to the binary ---------------------------------------

/// The invocation the CLI's own `--help` calls "the trailing value" in these probes: a
/// harmless first positional for every flag, and the value `--log-format` needs.
const PROBE_VALUE: &str = "console";

/// The flag `docs/cli.md` shows being **refused**, quoted verbatim from a real refusal
/// line. It sits inside a fenced transcript rather than a prose span, so the option scrape
/// never sees it — but [`every_option_the_cli_pages_name_is_accepted`] still drives it, so
/// the page's example is proved to be a real refusal rather than an invented one.
const REFUSED_EXAMPLE_FLAG: &str = "--bogus";

/// Every `<binary> …` invocation a page writes **in code voice** — a fenced line whose first
/// word is exactly `binary` (`afk` or `afkd`), or an inline span that starts one. Prose is
/// deliberately out of scope: "afk runs it", "afkd supervises the rest" and "afkd is a
/// supervisor" are English sentences, not command claims, and a scrape that could not tell
/// them apart would have to allowlist half the dictionary.
fn invocations(doc: &str, binary: &str) -> Vec<(usize, String)> {
    let spaced = format!("{binary} ");
    let mut out = Vec::new();
    let mut in_fence = false;
    for (idx, line) in doc.lines().enumerate() {
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            let text = line.trim();
            if text == binary || text.starts_with(&spaced) {
                out.push((idx + 1, text.to_owned()));
            }
        } else {
            for span in inline_code_spans(line) {
                if span == binary || span.starts_with(&spaced) {
                    out.push((idx + 1, span.to_owned()));
                }
            }
        }
    }
    out
}

/// The command word of an `afk …` or `afkd …` invocation, or `None` when it names none.
///
/// `None` is the right answer for three real shapes: a bare `` `afkd` ``, the implicit
/// run's `afkd [PATH]` (whose second word is metasyntax, not a command), and a console
/// transcript's `afkd 0.2.0 · ● Running …` header. So the word is kept only when it is
/// wholly `[a-z][a-z-]*` — which also rejects the `./validate` escape hatch and a
/// positional such as `build_docs/260822-165218`.
fn command_word(invocation: &str) -> Option<&str> {
    let word = invocation.split_whitespace().nth(1)?;
    is_command_word(word).then_some(word)
}

/// Whether `word` is spelt as a command word: wholly `[a-z][a-z-]*`.
fn is_command_word(word: &str) -> bool {
    let mut chars = word.chars();
    let head_ok = matches!(chars.next(), Some(c) if c.is_ascii_lowercase());
    head_ok && chars.all(|c| c.is_ascii_lowercase() || c == '-')
}

/// The command words `llms.txt`'s command list names, read out of its `text` block.
///
/// An entry is a line that starts with `afk ` or `afkd ` at column 0; its continuation lines
/// are indented, so they drop out. A target word (`[@host[:port]]`, `[@host]`) is skipped, and
/// the word after it is split on `|`, so `start|stop|restart|run` is four commands. A piece
/// is kept only when it is spelt as a command word, which drops `[PATH]`, `FILE`,
/// `--install`, `--version` and `--help`.
fn llms_command_words(block: &str) -> BTreeSet<String> {
    block
        .lines()
        .filter_map(|line| {
            line.strip_prefix("afk ")
                .or_else(|| line.strip_prefix("afkd "))
        })
        .filter_map(|rest| {
            rest.split_whitespace()
                .find(|word| !word.starts_with("[@") && !word.starts_with('@'))
        })
        .flat_map(|word| word.split('|'))
        .filter(|piece| is_command_word(piece))
        .map(str::to_owned)
        .collect()
}

/// The `COMMANDS` section of a help screen, up to its `OPTIONS` header. Anchored on the
/// header *line*, since the `USAGE` block above points at the section by name.
fn help_commands_section(help: &str) -> &str {
    help.split("\nCOMMANDS\n")
        .nth(1)
        .and_then(|rest| rest.split("\nOPTIONS\n").next())
        .expect("the help screen has a COMMANDS section")
}

/// The command words the **binary's own** `--help` lists, read out of its `COMMANDS`
/// section — the same left-column-of-the-row idiom `render.rs`'s unit tests use.
fn help_command_words(help: &str) -> BTreeSet<String> {
    help_commands_section(help)
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .map(str::to_owned)
        .collect()
}

/// The label of each row of the `COMMANDS` section of a help screen: the row, indent
/// dropped, cut at its first two-space gutter, so `trace RUN` and `jail-net NETWORK --
/// PROGRAM…` come whole where [`help_command_words`] keeps only their first word.
fn help_command_labels(help: &str) -> Vec<String> {
    help_commands_section(help)
        .lines()
        .map(str::trim)
        .filter(|row| !row.is_empty())
        .map(|row| {
            row.split_once("  ")
                .map_or(row, |(label, _)| label)
                .to_owned()
        })
        .collect()
}

/// The command words of each binary's `--help`, as `(afk's, afkd's)`: afk's every command a
/// person types, and the helpers afkd's own screen lists. The pages write `afk <word>` for the
/// first and `afkd <word>` for the second, so each set holds one spelling to its own binary.
fn real_command_words(dir: &Path) -> (BTreeSet<String>, BTreeSet<String>) {
    let words = |binary: &str, help: std::process::Output| {
        assert_eq!(help.status.code(), Some(0), "`{binary} --help` exits 0");
        help_command_words(&String::from_utf8_lossy(&help.stdout))
    };
    (
        words("afk", run_subcommand_args(dir, &["--help"])),
        words("afkd", run_daemon_args(dir, &["--help"])),
    )
}

/// Every option spelling a page names in **prose** — a `-x` or `--flag` token inside a
/// backtick span. Fences are stripped first (the `prose_lines` device), which is what
/// keeps `cargo install --path …` out of the afkd option universe: it is a fenced shell
/// line belonging to another program, not a claim about afkd's flags.
fn option_tokens(doc: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for (_, line) in prose_lines(doc) {
        for span in inline_code_spans(line) {
            for word in span.split_whitespace() {
                let stem = word.split('=').next().unwrap_or(word);
                if is_option_token(stem) {
                    out.insert(stem.to_owned());
                }
            }
        }
    }
    out
}

/// A `-x` / `--flag` token: one or two leading dashes, then a letter, then letters,
/// digits and inner dashes (so `--log-format` and `self-uninstall` are told apart by the
/// leading dash alone).
fn is_option_token(word: &str) -> bool {
    let Some(rest) = word
        .strip_prefix("--")
        .or_else(|| word.strip_prefix('-'))
        .filter(|rest| !rest.starts_with('-'))
    else {
        return false;
    };
    let mut chars = rest.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// The body of a `## <heading>` section, up to the next `## ` heading.
fn section(doc: &str, heading: &str) -> String {
    doc.split(&format!("\n## {heading}\n"))
        .nth(1)
        .unwrap_or_else(|| panic!("no `## {heading}` section"))
        .split("\n## ")
        .next()
        .unwrap_or_default()
        .to_owned()
}

/// The first ```` ``` ````-fenced block of language `lang` on `doc` containing `needle`,
/// body only. The language is a parameter because three families of block are held to their
/// canonical copy this way: the `text` run-tree captures, the `sh` install lines, and the
/// `conf` first config.
fn fenced_block_containing(doc: &str, lang: &str, needle: &str) -> Option<String> {
    let fence = format!("```{lang}");
    let mut open: Option<Vec<&str>> = None;
    for line in doc.lines() {
        let trimmed = line.trim_end();
        match &mut open {
            None => {
                if trimmed == fence {
                    open = Some(Vec::new());
                }
            }
            Some(body) => {
                if trimmed == "```" {
                    let text = body.join("\n");
                    if text.contains(needle) {
                        return Some(text);
                    }
                    open = None;
                } else {
                    body.push(line);
                }
            }
        }
    }
    None
}

/// One step of a run [`afkd_trace_dump`] writes: a node, how it ended and why when it failed.
struct TraceStep<'a> {
    id: u64,
    parent: Option<u64>,
    kind: NodeKind,
    label: &'a str,
    status: NodeStatus,
    /// The lines of output its closing record carries.
    lines: Option<u64>,
    elapsed_ms: u64,
    /// The reason its `Failed` record gives, when it has one.
    error: Option<&'a str>,
}

impl<'a> TraceStep<'a> {
    /// A step that closed `Ok` with no output, instantly.
    fn new(id: u64, parent: Option<u64>, kind: NodeKind, label: &'a str) -> Self {
        Self {
            id,
            parent,
            kind,
            label,
            status: NodeStatus::Ok,
            lines: None,
            elapsed_ms: 0,
            error: None,
        }
    }

    /// The step with `lines` lines of output.
    fn lines(self, lines: u64) -> Self {
        Self {
            lines: Some(lines),
            ..self
        }
    }

    /// The step failed, with `error` as its reason, having run `elapsed_ms`.
    fn failed(self, status: NodeStatus, error: &'a str, elapsed_ms: u64) -> Self {
        Self {
            status,
            error: Some(error),
            elapsed_ms,
            ..self
        }
    }
}

/// What `afk trace` prints for a run rooted at `root` whose `steps` are written, in order,
/// through the real `JsonlTraceSink`, each as its `Opened`, its `Failed` when it has a reason
/// and its `Closed`, and read back by the real reader at the width off a terminal, 120:
/// the lines joined by newlines, as the docs' captures show them. The docs' trees are not
/// typed but taken from here.
fn afkd_trace_dump(root: &str, steps: &[TraceStep<'_>]) -> String {
    use afkd_engine::logclock::StampTime;
    use afkd_engine::trace::{OutSize, TraceEvent, TraceNode, TraceSink};

    let at = StampTime {
        year: 2026,
        month: 7,
        day: 14,
        hour: 9,
        minute: 30,
        second: 15,
        millis: 250,
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("trace.jsonl");
    let sink = afkd_engine::log::JsonlTraceSink::new();
    let target = path.clone();
    sink.install(Box::new(move || {
        std::fs::File::create(&target)
            .ok()
            .map(|f| Box::new(f) as Box<dyn std::io::Write + Send>)
    }));
    sink.run_began(root);
    for step in steps {
        sink.emit(TraceEvent::Opened {
            node: TraceNode {
                id: step.id,
                parent: step.parent,
                kind: step.kind,
                label: step.label.into(),
                detail: String::new(),
            },
            at,
        });
        if let Some(error) = step.error {
            sink.emit(TraceEvent::Failed {
                id: Some(step.id),
                error: error.into(),
            });
        }
        sink.emit(TraceEvent::Closed {
            id: step.id,
            status: step.status,
            elapsed_ms: step.elapsed_ms,
            out: step.lines.map(OutSize::Lines),
            cost: None,
            turns: None,
            tokens: None,
        });
    }
    sink.clear();
    afkd_wire::tracefile::render_run_tree(&path.display().to_string(), 120)
        .expect("the real writer's output reads back")
        .join("\n")
}

#[test]
fn both_pages_show_the_same_run_tree_and_it_is_afkd_trace_s_own_dump() {
    // `docs/concepts.md` ("a run is a tree") and `docs/cli.md` (`afk trace`'s output)
    // illustrate the *same* artifact, so the two must be one capture rather than two hand
    // copies that drift apart. Byte parity over the whole block, and equality with what
    // `afk trace` prints for the run the page describes, so a retyped or re-flowed copy
    // cannot survive.
    let of = |name: &str, doc: &str| {
        fenced_block_containing(doc, "text", "echo one > out/a.txt")
            .unwrap_or_else(|| panic!("{name} shows no `text` run tree"))
    };
    let cli = of("docs/cli.md", CLI_MD);
    let concepts = of("docs/concepts.md", CONCEPTS_MD);
    assert_eq!(
        cli, concepts,
        "the run tree on docs/cli.md and docs/concepts.md have drifted — they are one \
         `afk trace` capture, not two transcriptions"
    );
    let dump = afkd_trace_dump(
        "on_run",
        &[
            TraceStep::new(1, None, NodeKind::Cmd, "mkdir -p out").lines(0),
            TraceStep::new(2, None, NodeKind::Workflow, "fan_out()"),
            TraceStep::new(3, Some(2), NodeKind::Parallel, "parallel"),
            TraceStep::new(4, Some(3), NodeKind::Parallel, "branch 1"),
            TraceStep::new(5, Some(4), NodeKind::Cmd, "echo one > out/a.txt").lines(0),
            TraceStep::new(6, Some(3), NodeKind::Parallel, "branch 2"),
            TraceStep::new(7, Some(6), NodeKind::Cmd, "echo two > out/b.txt").lines(0),
            TraceStep::new(8, None, NodeKind::Cmd, "echo tick '1'").lines(1),
            TraceStep::new(9, None, NodeKind::Cmd, "echo tick '2'").lines(1),
            TraceStep::new(10, None, NodeKind::Cmd, "touch out/done.marker").lines(0),
        ],
    );
    assert_eq!(
        cli, dump,
        "the run tree on docs/cli.md and docs/concepts.md is not `afk trace`'s own dump"
    );
}

#[test]
fn the_reference_run_tree_is_the_renderer_s_own_dump_of_the_steps_it_labels() {
    // The reference's §17.7 tree is what `afk trace` prints for a run of one step of each
    // kind the table names: the nodes, whose labels are typed here as the config writes them,
    // are written through the real trace writer, read back and drawn by the renderer the dump
    // is a capture of. This pins the block's layout, not the labels: those are pinned where
    // the engine writes them, by the engine's own tests.
    let dump = afkd_trace_dump(
        "on_run",
        &[
            TraceStep::new(
                1,
                None,
                NodeKind::Cmd,
                r#"echo "inner scratch=$AFKD_SCRATCH_DIR greeting=$GREETING""#,
            )
            .lines(1),
            TraceStep::new(
                2,
                None,
                NodeKind::Fs,
                r#"fs.write_file("notes — メモ.md", "meeting notes\n")"#,
            ),
            TraceStep::new(3, None, NodeKind::Fs, r#"fs.remove_file("missing.txt")"#).failed(
                NodeStatus::Failed,
                "no such file",
                0,
            ),
            TraceStep::new(4, None, NodeKind::Sleep, "sleep 10ms"),
            TraceStep::new(5, None, NodeKind::Parallel, "parallel"),
            TraceStep::new(6, Some(5), NodeKind::Parallel, "branch 1"),
            TraceStep::new(7, Some(6), NodeKind::Cmd, "echo one").lines(1),
            TraceStep::new(8, Some(5), NodeKind::Parallel, "branch 2"),
            TraceStep::new(9, Some(8), NodeKind::Cmd, "echo two").lines(1),
            TraceStep::new(10, None, NodeKind::Cmd, "sleep 5")
                .lines(0)
                .failed(NodeStatus::Killed, "timed out after 1s", 1100),
            TraceStep::new(11, None, NodeKind::Workflow, "add(1, 2)"),
            TraceStep::new(12, Some(11), NodeKind::Cmd, "echo '3'").lines(1),
        ],
    );
    let shown = fenced_block_containing(REFERENCE_MD, "text", "echo one")
        .expect("the reference shows a `text` run tree");
    assert_eq!(
        shown, dump,
        "docs/language/reference.md §17.7's run tree is not `afk trace`'s own dump"
    );
}

#[test]
fn the_readme_reprints_the_install_lines_verbatim() {
    // The README is the repo's front door and has to show a stranger the install, but no
    // datum is *its* to own: the site slices the install out of `docs/getting-started.md`. So
    // the README holds copies, and this is the keeper that makes them copies rather than
    // paraphrases — a changed install block that lands on one page alone reddens here. The
    // first config is the README's own, small and checked by
    // `every_conf_snippet_passes_afkd_validate`.
    let canon = "docs/getting-started.md";
    let reprinted = |needle: &str| {
        let of = |name: &str, doc: &str| {
            fenced_block_containing(doc, "sh", needle)
                .unwrap_or_else(|| panic!("{name} holds no ```sh block containing {needle:?}"))
        };
        let readme = of("README.md", README);
        assert_eq!(
            readme,
            of(canon, GETTING_STARTED_MD),
            "README.md and {canon} have drifted on the ```sh block containing {needle:?}; \
             {canon} is canonical and the README reprints it byte for byte, so both move \
             together or neither does"
        );
        readme
    };
    // Non-vacuity: each curl block is one line, so it is held to that very line.
    for (needle, line) in [
        (
            "curl -fsSL https://afkd.sh/install.sh | sh",
            "curl -fsSL https://afkd.sh/install.sh | sh",
        ),
        (
            "AFKD_VERSION=nightly sh",
            "curl -fsSL https://afkd.sh/install.sh | AFKD_VERSION=nightly sh",
        ),
    ] {
        assert_eq!(reprinted(needle), line);
    }
    // An empty fence or a one-liner would satisfy the equality while proving nothing. The
    // floor is a constant rather than the canonical block's own length, which would make
    // it tautological — `docs/getting-started.md`'s source install is six lines (four
    // commands, each `cargo install` onward preceded by its own comment line), so the
    // block clears the floor with room; it is a floor and not the datum.
    let source = reprinted("cargo install");
    assert!(
        source.lines().count() >= 4,
        "the README's ```sh block containing \"cargo install\" folds to {} line(s) — it is \
         not the block {canon} owns:\n{source}",
        source.lines().count()
    );
}

#[test]
fn the_readme_is_the_front_door_in_order() {
    // The README says what afkd is, how to install it, a first config and where the docs
    // are, in that order and no further: everything else lives in CONTRIBUTING.md or under
    // `docs/`. A section added here, a picture put back or a page that grows past a screen
    // or two reddens.
    assert_eq!(
        README.lines().next(),
        Some("# afkd"),
        "README.md must open on `# afkd`"
    );
    let headings: Vec<&str> = README
        .lines()
        .filter_map(|line| line.strip_prefix("## "))
        .collect();
    assert_eq!(
        headings,
        [
            "Install",
            "A first config",
            "Documentation",
            "Contributing",
            "License"
        ],
        "README.md's `## ` sections are the front door's, in order"
    );
    let lines = README.lines().count();
    assert!(
        lines <= 120,
        "README.md runs {lines} lines; the front door stays at about a hundred, at most 120 — \
         the rest belongs in CONTRIBUTING.md or under docs/"
    );
    for needle in ["<img", "![", "mascot"] {
        assert!(
            !README.contains(needle),
            "README.md must carry no picture: it holds {needle:?}"
        );
    }
    assert!(
        !PathBuf::from(REPO_ROOT).join("docs/images").exists(),
        "docs/images/ held only the mascot, which is gone — the directory goes with it"
    );
}

#[test]
fn every_command_word_the_cli_pages_name_is_a_real_command() {
    // The binary is the oracle, exactly as `every_conf_snippet_passes_afkd_validate` uses
    // it for config: scrape what the pages tell an operator to type, and hold it against
    // the `COMMANDS` section the shipped `--help` prints.
    //
    // Two directions, both needed. Per page: no invented word, so `afk serve` cannot reach
    // the manual, and an `afk …` word is one of afk's while an `afkd …` word is one of
    // afkd's helpers. Across the pages: their **union** is both whole command sets, so a
    // reference that quietly drops `status`, `self-uninstall` or `tool-proxy` is red too.
    let dir = dir_with_config(NEUTRAL);
    let (client_words, daemon_words) = real_command_words(dir.path());
    assert!(
        client_words.len() >= 6 && !daemon_words.is_empty(),
        "the help screens list only {} and {} commands — the scrape is not reaching COMMANDS: \
         {client_words:?} {daemon_words:?}",
        client_words.len(),
        daemon_words.len()
    );

    let mut named_client: BTreeSet<String> = BTreeSet::new();
    let mut named_daemon: BTreeSet<String> = BTreeSet::new();
    for (name, doc) in CLI_PAGES {
        for (binary, real, seen) in [
            ("afk", &client_words, &mut named_client),
            ("afkd", &daemon_words, &mut named_daemon),
        ] {
            let found = invocations(doc, binary);
            if binary == "afk" {
                assert!(
                    !found.is_empty(),
                    "{name} writes no `afk …` invocation at all — the scrape cannot pass \
                     vacuously"
                );
            }
            for (line, invocation) in found {
                let Some(word) = command_word(&invocation) else {
                    continue;
                };
                assert!(
                    real.contains(word),
                    "{name}:{line}: `{invocation}` names `{word}`, which is not one of \
                     {binary}'s commands {real:?}"
                );
                seen.insert(word.to_owned());
            }
        }
    }
    assert_eq!(
        named_client,
        client_words,
        "the CLI pages do not name every command afk has (missing: {:?})",
        client_words.difference(&named_client).collect::<Vec<_>>()
    );
    assert_eq!(
        named_daemon,
        daemon_words,
        "the CLI pages do not name every helper afkd has (missing: {:?})",
        daemon_words.difference(&named_daemon).collect::<Vec<_>>()
    );
}

#[test]
fn no_place_says_what_self_uninstall_yes_removes_by_item_number() {
    // The survey lists only the items it finds, one per repository for run worktrees, so
    // the list's numbers move from machine to machine. A `--yes` described as "items 1-6"
    // can name the configuration on a machine with three items.
    fn names_an_item_number(text: &str) -> bool {
        ["item ", "items "].iter().any(|word| {
            text.match_indices(word)
                .any(|(at, _)| text[at + word.len()..].starts_with(|c: char| c.is_ascii_digit()))
        })
    }

    let dir = dir_with_config(NEUTRAL);
    let help = run_subcommand_args(dir.path(), &["--help"]);
    assert_eq!(help.status.code(), Some(0), "`afk --help` exits 0");
    let help = String::from_utf8_lossy(&help.stdout);
    let help_rows: Vec<&str> = help.lines().filter(|line| line.contains("--yes")).collect();
    let doc_rows: Vec<&str> = CLI_MD
        .lines()
        .filter(|line| line.starts_with('|') && line.contains("`--yes`"))
        .collect();
    let doc_paragraphs: Vec<&str> = CLI_MD
        .split("\n\n")
        .filter(|paragraph| !paragraph.starts_with('|') && paragraph.contains("`--yes`"))
        .collect();
    for (place, texts) in [
        ("`afk --help` row", help_rows),
        ("docs/cli.md table row", doc_rows),
        ("docs/cli.md paragraph", doc_paragraphs),
    ] {
        assert!(!texts.is_empty(), "no {place} says `--yes`");
        for text in texts {
            // A passage's wrap may fall between the word and its number.
            let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(
                !names_an_item_number(&joined),
                "a {place} names an item number, which varies per machine: {text:?}"
            );
        }
    }
}

#[test]
fn llms_txt_lists_every_command_the_help_screen_lists() {
    // An agent with no network works from `llms.txt` alone, so its command list has to
    // hold every command the binary has, and nothing else. The binary's `--help` is the
    // oracle, as it is for the CLI pages; the extra-word direction also keeps the scrape
    // honest, since a scrape that picked up metasyntax would be red here.
    let dir = dir_with_config(NEUTRAL);
    let (client_words, daemon_words) = real_command_words(dir.path());
    let real: BTreeSet<String> = client_words.union(&daemon_words).cloned().collect();
    assert!(
        real.len() >= 6,
        "the help screens list only {} commands — the scrape is not reaching COMMANDS: {real:?}",
        real.len()
    );

    let block = fenced_block_containing(LLMS_TXT, "text", "afk --install FILE")
        .expect("llms.txt's §2 `text` block holds the command list");
    let listed = llms_command_words(&block);
    assert!(
        listed.len() >= 6,
        "llms.txt's command list yields only {} commands — the scrape is not reading its \
         entries: {listed:?}",
        listed.len()
    );
    assert_eq!(
        listed,
        real,
        "llms.txt's command list does not match `afk --help` and `afkd --help` (missing from \
         llms.txt: {:?}; not a command either lists: {:?})",
        real.difference(&listed).collect::<Vec<_>>(),
        listed.difference(&real).collect::<Vec<_>>()
    );
}

#[test]
fn the_cli_page_tabulates_every_help_row_by_its_label() {
    // The commands table holds a row for each COMMANDS row of each help screen, spelt as the
    // screen spells it, placeholders and all: `trace RUN` against the page's `trace [PATH]`,
    // or `jail-net NETWORK -- PROGRAM…` against the screen's bare `PROGRAM`, is red here, so
    // the two cannot drift apart unseen. An alternation, `cloud [join|leave]`, is held to the
    // row of its bare word and to a row for each alternative.
    let dir = dir_with_config(NEUTRAL);
    let table: Vec<String> = section(CLI_MD, "The commands")
        .lines()
        .skip_while(|line| !line.starts_with('|'))
        .take_while(|line| line.starts_with('|'))
        .map(str::to_owned)
        .collect();
    let tabulated = |prefix: &str| table.iter().any(|row| row.starts_with(prefix));

    for (binary, help) in [
        ("afk", run_subcommand_args(dir.path(), &["--help"])),
        ("afkd", run_daemon_args(dir.path(), &["--help"])),
    ] {
        assert_eq!(help.status.code(), Some(0), "`{binary} --help` exits 0");
        let labels = help_command_labels(&String::from_utf8_lossy(&help.stdout));
        assert!(
            labels.len() >= 4,
            "`{binary} --help` yields only {labels:?} — the scrape is not reaching COMMANDS"
        );
        for label in labels {
            let wanted: Vec<String> = match label.split_once(" [").filter(|_| label.contains('|')) {
                Some((word, alternation)) => {
                    let mut wanted = vec![format!("| `{binary} {word}` |")];
                    wanted.extend(
                        alternation
                            .trim_end_matches(']')
                            .split('|')
                            .map(|alternative| format!("| `{binary} {word} {alternative}")),
                    );
                    wanted
                }
                None => vec![format!("| `{binary} {label}` |")],
            };
            for prefix in wanted {
                assert!(
                    tabulated(&prefix),
                    "`{binary} --help` lists `{label}`, but docs/cli.md's commands table has no \
                     row starting {prefix:?}"
                );
            }
        }
    }
}

#[test]
fn every_option_the_cli_pages_name_is_accepted() {
    // Each option spelling the pages print is handed to the real binary. `--help` routes
    // to the help screen (exit 0) **only** when nothing else was unrecognized, so a flag
    // the binary does not know refuses with exit 2 — which makes this one probe both a
    // green and a red. Every flag goes to `afk`. A flag that takes a value is given one and
    // no flag is given a stray positional, which `afk` would refuse as a path for `afkd`. A
    // flag scoped to one command is only accepted beside it, so the probe hands such a flag
    // its owning command words first: `self-uninstall` and `self-update` refuse any
    // positional at all, and `cloud join` any beyond its action word. A script's own option
    // comes before its path, so the probe runs it before a script, which must run.
    const SCRIPT_SCOPED_FLAGS: &[&str] = &["-v", "--verbose"];
    const COMMAND_SCOPED_FLAGS: &[(&str, &[&str], Option<&str>)] = &[
        ("--log-format", &["validate"], Some(PROBE_VALUE)),
        ("--abandon", &["stop"], None),
        ("--check", &["fmt"], None),
        ("--update", &["test"], None),
        ("--yes", &["self-uninstall"], None),
        ("--config", &["self-uninstall"], None),
        ("--dry-run", &["self-uninstall"], None),
        ("--nightly", &["self-update"], None),
        ("--stable", &["self-update"], None),
        ("--key", &["cloud", "join"], Some("afk_join_probe")),
    ];
    let dir = dir_with_config(NEUTRAL);
    let script = dir.path().join("probe.afk");
    std::fs::write(&script, "main :: proc() {\n}\n").expect("write the probe script");
    let script = script.to_str().expect("a UTF-8 script path");
    let probe = |flag: &str| {
        if SCRIPT_SCOPED_FLAGS.contains(&flag) {
            return run_subcommand_args(dir.path(), &[flag, script])
                .status
                .code();
        }
        let scoped = COMMAND_SCOPED_FLAGS
            .iter()
            .find(|(scoped, _, _)| *scoped == flag);
        let (owner, value) = match scoped {
            Some((_, owner, value)) => (*owner, *value),
            None if flag == "--install" => (&[][..], Some(PROBE_VALUE)),
            None => (&[][..], None),
        };
        let args: Vec<&str> = ["--help"]
            .into_iter()
            .chain(owner.iter().copied())
            .chain([flag])
            .chain(value)
            .collect();
        run_subcommand_args(dir.path(), &args).status.code()
    };

    // The probe is proved to deny before it is trusted to accept — including the very
    // refusal `docs/cli.md` shows in its transcript.
    assert_eq!(
        probe("--log-format"),
        Some(0),
        "a known flag routes to help"
    );
    for refused in [REFUSED_EXAMPLE_FLAG, "--serve", "-Z"] {
        assert_eq!(
            probe(refused),
            Some(2),
            "`{refused}` must refuse, or the probe below proves nothing"
        );
    }
    assert!(
        CLI_MD.contains(&format!(
            "refusing unrecognized input: {REFUSED_EXAMPLE_FLAG}"
        )),
        "docs/cli.md no longer shows the refusal `{REFUSED_EXAMPLE_FLAG}` is driven for"
    );
    // …and a scoped flag is really scoped: away from its command it refuses, so handing it
    // the command above is what the check rests on, not a flag accepted everywhere.
    for (scoped, _, value) in COMMAND_SCOPED_FLAGS {
        let args: Vec<&str> = ["--help", scoped].into_iter().chain(*value).collect();
        assert_eq!(
            run_subcommand_args(dir.path(), &args).status.code(),
            Some(2),
            "`{scoped}` without its command must refuse"
        );
    }
    for scoped in SCRIPT_SCOPED_FLAGS {
        assert_eq!(
            run_subcommand_args(dir.path(), &["--help", scoped])
                .status
                .code(),
            Some(2),
            "`{scoped}` without a script must refuse"
        );
    }
    let mut names = BTreeSet::new();
    for (name, doc) in CLI_PAGES {
        for flag in option_tokens(doc) {
            assert_eq!(
                probe(&flag),
                Some(0),
                "{name} names `{flag}`, which the binary refuses"
            );
            names.insert(flag);
        }
    }
    // …and the reference really does document the option surface, so the sweep above is
    // not a loop over an empty set.
    for expected in [
        "--log-format",
        "--abandon",
        "--verbose",
        "--help",
        "--version",
    ] {
        assert!(
            names.contains(expected),
            "the CLI pages name no `{expected}` — they are supposed to document the options"
        );
    }
}

#[test]
fn the_install_section_says_nothing_is_signed_or_verified() {
    // The security rule: the install path states plainly that it verifies nothing, rather
    // than letting a reader assume it does.
    let install = doc_section(CLI_MD, "### `afk install SOURCE`").to_lowercase();
    assert!(
        install.contains("no signing") && install.contains("no verification"),
        "the `afk install` section must say plainly that nothing is verified"
    );
}

/// The body of the `##`/`###` section `heading` opens, up to the next heading of the same
/// or a higher level — the section-scrape the CLI-page properties share.
fn doc_section<'a>(doc: &'a str, heading: &str) -> &'a str {
    let level = heading.chars().take_while(|c| *c == '#').count();
    let start = doc
        .find(heading)
        .unwrap_or_else(|| panic!("no `{heading}` section"));
    let body = &doc[start + heading.len()..];
    let end = body
        .match_indices('\n')
        .map(|(at, _)| at + 1)
        .find(|at| {
            let line = body[*at..].lines().next().unwrap_or_default();
            let opened = line.chars().take_while(|c| *c == '#').count();
            opened > 0 && opened <= level
        })
        .unwrap_or(body.len());
    &body[..end]
}

/// The fences of `section` in page order, each as its tag and its body, every line of the
/// body ended.
fn fences(section: &str) -> Vec<(&str, String)> {
    let mut closed = Vec::new();
    let mut open: Option<(&str, String)> = None;
    for line in section.lines() {
        match (line.strip_prefix("```"), &mut open) {
            (Some(tag), None) => open = Some((tag, String::new())),
            (Some(_), Some(_)) => closed.extend(open.take()),
            (None, Some((_, body))) => {
                body.push_str(line);
                body.push('\n');
            }
            (None, None) => {}
        }
    }
    closed
}

/// Polls the file at `path` until it contains `needle`, up to `budget`. Returns whether it
/// did.
fn wait_for_text(path: &Path, needle: &str, budget: Duration) -> bool {
    let deadline = Instant::now() + budget;
    loop {
        if std::fs::read_to_string(path).is_ok_and(|text| text.contains(needle)) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn the_getting_started_page_s_own_service_runs_as_it_shows() {
    // The page's own fences drive a real daemon on a home it seeds itself, so a command, an
    // output or a config that drifts from the binary reddens here. Only digits (the stamps,
    // the time and the count) and the home directory may differ.
    const BUDGET: Duration = Duration::from_secs(10);
    let fences = fences(doc_section(
        GETTING_STARTED_MD,
        "## Add a service of your own",
    ));
    let home = tempfile::TempDir::new().expect("tempdir");
    let home = home.path();
    let daemon = spawn_headless(home, &[]);
    let log = daemon_log(home);
    assert!(
        wait_for_text(&log, "service welcome: armed", BUDGET),
        "the seeded `welcome` service never armed"
    );

    let config = daemon_afk(home);
    let mut entry = std::fs::read_to_string(&config).expect("read the seeded daemon.afk");
    let (_, service) = fences
        .iter()
        .find(|(tag, _)| *tag == "afk")
        .expect("the section shows the service to add");
    entry.push('\n');
    entry.push_str(service);
    std::fs::write(&config, entry).expect("add the service to daemon.afk");

    let afk = afk_path();
    let afk_dir = afk.parent().expect("`afk` sits in a directory").to_owned();
    let inherited = std::env::var_os("PATH").unwrap_or_default();
    let path =
        std::env::join_paths(std::iter::once(afk_dir).chain(std::env::split_paths(&inherited)))
            .expect("join PATH");
    let home_str = home.to_str().expect("a UTF-8 home path");
    let masked = |text: &str| {
        text.replace(home_str, "/home/you")
            .replace(|c: char| c.is_ascii_digit(), "0")
    };

    let mut commands = Vec::new();
    let mut narration = Vec::new();
    let mut shown = fences.iter().filter(|(tag, _)| *tag != "afk");
    while let Some((tag, body)) = shown.next() {
        if *tag != "sh" {
            // Output no command answers with: what the daemon's terminal shows.
            narration.push(body);
            continue;
        }
        let command = body.trim_end();
        if command == "cat ~/clock.txt" {
            // `run started` comes before the run's command has written.
            assert!(
                wait_for_text(&home.join("clock.txt"), "\n", BUDGET),
                "the run never wrote clock.txt"
            );
        }
        let mut sh = Command::new("sh");
        clear_layout_env(&mut sh)
            .args(["-c", command])
            .current_dir(home)
            .envs(home_env(home))
            .env("PATH", &path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let out = wait_or_kill(Daemon::new(sh.spawn().expect("spawn sh")), BUDGET);
        assert_eq!(
            out.status.code(),
            Some(0),
            "`{command}` failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let (_, answer) = shown
            .next()
            .filter(|(tag, _)| *tag == "text")
            .unwrap_or_else(|| panic!("the page shows no output for `{command}`"));
        assert_eq!(
            masked(&String::from_utf8_lossy(&out.stdout)),
            masked(answer),
            "the page's output of `{command}` is not the binary's"
        );
        if command == "afk reload" {
            // The reload answers before the daemon starts the service it added.
            assert!(
                wait_for_text(&log, "service clock: armed", BUDGET),
                "the reload never armed `clock`"
            );
        }
        commands.push(command);
    }
    assert_eq!(
        commands,
        [
            "afk validate",
            "afk reload",
            "afk run clock",
            "cat ~/clock.txt"
        ],
        "the section's commands, in order"
    );

    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(out.status.code(), Some(0), "the daemon drains and exits 0");
    let ran: String = String::from_utf8_lossy(&out.stderr)
        .lines()
        .filter(|line| line.contains("[clock]"))
        .flat_map(|line| [line, "\n"])
        .collect();
    let [terminal] = narration[..] else {
        panic!("the section shows the daemon's terminal once, not {narration:?}");
    };
    assert_eq!(
        masked(&ran),
        masked(terminal),
        "the page's lines of the run are not the daemon's"
    );
}

#[test]
fn the_cli_pages_name_the_target_selector_and_no_retired_top_positional() {
    // ADR-0079 puts the daemon's address on the invocation's `@host[:port]` target, not on
    // `top`'s positional. `is_option_token` needs a leading dash, so the selector is
    // invisible to the option sweep above — this is the gate that holds the pages to it.
    //
    // Two directions, like every other page property here. **Backwards:** no page may write
    // `afk top <host>`, since the binary refuses it. **Forwards:** every `@…` a
    // page tells an operator to type is handed to the real binary and must survive the
    // grammar.
    //
    // The probe appends `--bogus` so the target is *parsed* and then the invocation refuses
    // on the flag — no dial is ever attempted (an accepted `afk @host top` would sit in a
    // TCP connect). An accepted target is therefore "refused, but not named"; a rejected one
    // names itself alongside the flag.
    let dir = dir_with_config(NEUTRAL);
    let probe = |target: &str| {
        let out = run_subcommand_args(dir.path(), &[target, "top", REFUSED_EXAMPLE_FLAG]);
        assert_eq!(
            out.status.code(),
            Some(2),
            "`afk {target} top {REFUSED_EXAMPLE_FLAG}` must refuse on the flag"
        );
        String::from_utf8_lossy(&out.stderr).into_owned()
    };

    // The probe is proved to deny before it is trusted to accept: a bare `@` names no host,
    // so the binary refuses it *by name* beside the flag. Without this the assertion below
    // would pass for a selector the parser had quietly dropped on the floor.
    let denied = probe("@");
    assert!(
        denied.contains("refusing unrecognized input:") && denied.contains('@'),
        "a bare `@` must be named in the refusal, or the probe proves nothing: {denied}"
    );

    let mut targets = BTreeSet::new();
    for (name, doc) in CLI_PAGES {
        for (line, invocation) in invocations(doc, "afk") {
            let words: Vec<&str> = invocation.split_whitespace().collect();
            // Backwards: with the (position-free) targets taken out, `afk top` must be the
            // whole invocation — the retired `<ip:port>` positional is a usage refusal now,
            // so a page naming one is telling an operator to type something that exits 2.
            // Stripping first is what makes `afk @orion top orion` fail too, rather than
            // only the shape where `top` happens to sit second.
            let bare: Vec<&str> = words
                .iter()
                .copied()
                .filter(|w| !w.starts_with('@'))
                .collect();
            if bare.get(1) == Some(&"top") {
                assert!(
                    bare.len() == 2,
                    "{name}:{line}: `{invocation}` gives `top` the positional `{}`, which \
                     ADR-0079 retired — write it as a target instead",
                    bare[2]
                );
            }
            // A `@scope/leaf` is a plugin's name, which reaches its verb; a target holds no `/`.
            targets.extend(
                words
                    .iter()
                    .filter(|w| w.starts_with('@') && !w.contains('/'))
                    .map(ToString::to_string),
            );
        }
    }

    // Forwards: every target the pages print survives the real binary's grammar.
    for target in &targets {
        let stderr = probe(target);
        assert!(
            !stderr.contains(target),
            "the CLI pages name the target `{target}`, which the binary refuses: {stderr}"
        );
    }
    // …and the pages really do document the selector, in **both** positions, so the sweep
    // above is not a loop over an empty set and the position-free claim is written down.
    assert!(
        targets.len() >= 2,
        "the CLI pages name {} target(s) — they are supposed to document the selector: \
         {targets:?}",
        targets.len()
    );
    let names_both_orders = CLI_PAGES.iter().any(|(_, doc)| {
        let found = invocations(doc, "afk");
        let leading = found.iter().any(|(_, i)| {
            i.split_whitespace()
                .nth(1)
                .is_some_and(|w| w.starts_with('@'))
        });
        let trailing = found.iter().any(|(_, i)| {
            i.split_whitespace()
                .nth(2)
                .is_some_and(|w| w.starts_with('@'))
        });
        leading && trailing
    });
    assert!(
        names_both_orders,
        "no CLI page shows the target both before and after the command word — the \
         selector is position-free and the pages have to say so: {targets:?}"
    );
}

#[test]
fn the_cli_page_lists_every_lint_rule() {
    // The `afk lint` section's rule table is `LINT_RULES`, row for row and in order, so a
    // documented rule that does not exist and a rule left undocumented are both red.
    let body = doc_section(CLI_MD, "### `afk lint [PATH]`");
    let documented: Vec<&str> = body
        .lines()
        .filter(|line| line.starts_with("| `"))
        .collect();
    let rules: Vec<String> = afkd_lang::lint::LINT_RULES
        .iter()
        .map(|rule| format!("| `{}` | {} |", rule.lint.name(), rule.description))
        .collect();
    assert_eq!(
        documented, rules,
        "the `afk lint` section of docs/cli.md does not tabulate exactly the rules lint runs"
    );
}

#[test]
fn the_cli_page_tabulates_exactly_the_exit_codes_the_binary_returns() {
    // Every code in `docs/cli.md`'s `## Exit codes` table is one a probe of the real binary
    // produced, and every code a probe produced is in the table. Both directions, so
    // neither an invented code nor a forgotten one survives.
    let mut produced: BTreeSet<u8> = BTreeSet::new();
    let mut record = |code: Option<i32>, what: &str| {
        let code = code.unwrap_or_else(|| panic!("{what} was killed by a signal"));
        produced.insert(u8::try_from(code).unwrap_or_else(|_| panic!("{what} exited {code}")));
    };

    // 0 — a valid config validates, and says so on stdout.
    let good = dir_with_config(
        "import \"afkd\"\nimport \"svc:interval\"\n\n\
         nightly :: service(interval) {\n  every    1h\n  work_dir \"/tmp\"\n\n  \
         on_run proc(run: afkd.Run) {\n    $ true\n  }\n}\n",
    );
    let out = run_subcommand(good.path(), "validate");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains(": valid"),
        "the clean config did not print the valid verdict"
    );
    record(out.status.code(), "validate on a clean config");
    record(
        run_subcommand(good.path(), "doctor").status.code(),
        "doctor on a clean config",
    );
    record(
        run_subcommand_args(good.path(), &["--version"])
            .status
            .code(),
        "--version",
    );

    // 1 — a config that does not construct, and a daemon that is not there.
    let bad = dir_with_config(
        "broken :: service(interval) {\n  every     1h\n  autostart mabye\n\n  \
         on_run proc(run: afkd.Run) {\n    $ true\n  }\n}\n",
    );
    record(
        run_subcommand(bad.path(), "validate").status.code(),
        "validate on a broken config",
    );
    record(
        run_subcommand(good.path(), "status").status.code(),
        "status with no daemon",
    );
    record(
        run_subcommand(good.path(), "top").status.code(),
        "top with no daemon",
    );

    // 2 — usage: nothing to trace, and a switch nobody knows.
    record(
        run_subcommand(good.path(), "trace").status.code(),
        "a bare trace",
    );
    record(
        run_subcommand_args(good.path(), &["--bogus"]).status.code(),
        "an unknown switch",
    );

    // 3 — the config is fine and the *host* is not: an empty `PATH` hides the worker CLI
    // the agent needs, so `doctor` reports the gap rather than a config fault.
    let needs_a_worker = dir_with_config(
        "import \"afkd\"\nimport \"svc:interval\"\nimport \"ai:claude\"\n\n\
         reviewer :: agent(claude) { model \"opus\" }\n\n\
         review :: service(interval) {\n  every    1h\n  work_dir \"/tmp\"\n  jail     unconfined\n\n  \
         on_run proc(run: afkd.Run) {\n    _ = ask reviewer(\"review\")\n  }\n}\n",
    );
    let empty_path = tempfile::TempDir::new().expect("tempdir");
    let out = run_subcommand_with_env(
        needs_a_worker.path(),
        "doctor",
        &[("PATH", &empty_path.path().display().to_string())],
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("not ready"),
        "doctor on an unprovisioned host did not report the gap:\n{}",
        String::from_utf8_lossy(&out.stdout)
    );
    record(out.status.code(), "doctor on an unprovisioned host");

    // 130 — the forced quit: a run wedged in a long `sleep` cannot drain, so the second
    // interrupt escalates, gated on the daemon's own drain notice so the two signals arrive
    // as distinct events. The marker and the sleep share one `$` line: a stop lands at a
    // statement boundary, so an interrupt sent on the marker must find the run already
    // inside its sleep.
    let wedged = dir_with_config(
        r#"import "afkd"
import "svc:interval"

worker :: service(interval) {
  every 100ms

  on_run proc(run: afkd.Run) {
    match sh("test ! -f started.marker") {
      Ok(_) => {
        $ touch started.marker; sleep 30
      }
      Err(_) => { }
    }
  }
}
"#,
    );
    let child = spawn_headless_streaming(wedged.path(), &[]);
    assert!(
        wait_for(
            &wedged.path().join("started.marker"),
            Duration::from_secs(10)
        ),
        "the wedged run started"
    );
    child.signal(libc::SIGINT);
    assert!(
        child.wait_for_stderr_line(DRAIN_NOTICE, Duration::from_secs(10)),
        "the first interrupt began the graceful drain"
    );
    child.signal(libc::SIGINT);
    record(
        child.reap(Duration::from_secs(10)).status.code(),
        "a forced quit",
    );

    // The table's own claim, read back as the codes it names in code voice.
    let exit_codes = section(CLI_MD, "Exit codes");
    let documented: BTreeSet<u8> = exit_codes
        .lines()
        .flat_map(inline_code_spans)
        .filter_map(|span| span.parse().ok())
        .collect();
    assert_eq!(
        documented, produced,
        "docs/cli.md's `## Exit codes` table and the binary disagree — the table names \
         {documented:?}, the probes produced {produced:?}"
    );
}

// --- ADR-0075: the layout sweep, kept swept ---------------------------------------

/// Every readable file under `dir`, recursively, minus the [`SWEEP_EXEMPT`] prefixes —
/// the walking idiom `dead_code_allows.rs` uses, widened from `crates/` to the repo and
/// from `.rs` to every text file (the stale literals live in prose as much as in code).
fn sweepable_files(root: &Path, dir: &Path, into: &mut Vec<PathBuf>) {
    let entries = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", dir.display()))
        .map(|entry| entry.expect("dir entry").path());
    for path in entries {
        let Ok(rel) = path.strip_prefix(root) else {
            continue;
        };
        let rel = rel.to_string_lossy().replace('\\', "/");
        if SWEEP_EXEMPT
            .iter()
            .any(|ex| rel == ex.trim_end_matches('/') || rel.starts_with(ex) || rel == *ex)
        {
            continue;
        }
        if path.is_symlink() {
            continue;
        }
        if path.is_dir() {
            sweepable_files(root, &path, into);
        } else {
            into.push(path);
        }
    }
}

/// Every home-anchored `.afkd` path token on `line`. Each `/.afkd` directory segment is
/// widened to the whole path token around it (delimiters are the characters a path cannot
/// contain in prose or code) and kept only if that token hangs off one of [`HOME_ANCHORS`]
/// — which is what separates a home-anchored path from ADR-0019's project-relative namespace.
fn home_anchored_afkd_paths(line: &str) -> Vec<String> {
    const OPENERS: &str = " \t`\"'(,=[{|";
    const CLOSERS: &str = " \t`\"')],}|;:";
    line.match_indices(".afkd")
        .filter(|(at, _)| line[..*at].ends_with('/'))
        .filter_map(|(at, _)| {
            let start = line[..at]
                .rfind(|c| OPENERS.contains(c))
                .map_or(0, |i| i + 1);
            let rest = &line[start..];
            let end = rest.find(|c| CLOSERS.contains(c)).unwrap_or(rest.len());
            let token = &rest[..end];
            HOME_ANCHORS
                .iter()
                .any(|anchor| token.starts_with(anchor))
                .then(|| token.to_owned())
        })
        .collect()
}

/// Every sweepable file, sorted, with the walk's own reach asserted so a broken traversal
/// cannot make a negative guard pass by finding nothing.
fn sweepable_tree(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    sweepable_files(root, root, &mut files);
    files.sort();
    assert!(
        files.len() > 100,
        "the sweep walked only {} files — it is not reaching the tree",
        files.len()
    );
    files
}

/// Each `(relative path, 1-based line, line text)` in the sweepable tree for which `flag`
/// runs, skipping any file whose relative path is in `exempt`.
fn sweep_hits(exempt: &[&str], flag: impl Fn(&str) -> bool) -> Vec<String> {
    let root = std::fs::canonicalize(REPO_ROOT).expect("the repo root resolves");
    let mut hits = Vec::new();
    for path in sweepable_tree(&root) {
        let rel = path
            .strip_prefix(&root)
            .unwrap_or(&path)
            .display()
            .to_string();
        if exempt.contains(&rel.as_str()) {
            continue;
        }
        // Binary files (fixtures, images) simply do not decode; nothing to sweep in them.
        let Ok(body) = std::fs::read_to_string(&path) else {
            continue;
        };
        for (i, line) in body.lines().enumerate() {
            if flag(line) {
                hits.push(format!("{rel}:{}: {}", i + 1, line.trim()));
            }
        }
    }
    hits
}

#[test]
fn no_home_anchored_dot_afkd_literal_survives_outside_the_record() {
    // ADR-0075: afkd's files live in the config and state families, so a `~/.afkd` literal
    // in any spelling is simply **wrong** — it points a reader (or an LLM handed `llms.txt`)
    // at a directory afkd never creates.
    //
    // A durable guard rather than a one-shot grep: the whole point of the layout is
    // that the paths are discoverable, and a doc line that drifts back would otherwise land
    // silently. The historical record keeps its literals — see `SWEEP_EXEMPT`, which states
    // that boundary in code so a future addition to a live doc cannot widen it by accident.
    let hits = sweep_hits(&[], |line| !home_anchored_afkd_paths(line).is_empty());
    assert!(
        hits.is_empty(),
        "a home-anchored `.afkd` literal survives outside the historical record \
         (ADR-0075 moved these files; ADR-0019's project-relative `.afkd/` is a different \
         namespace and is deliberately not matched):\n{}",
        hits.join("\n")
    );
}

#[test]
fn no_afk_file_is_spelled_conf() {
    // Reference §1.1: every file in the language ends in `.afk`, and the loader reads no
    // other. A fixture, example or asset left spelled `.conf` would be scanned by
    // nothing, so each `.conf` in the tree is of the language before 1: no line opens a
    // declaration.
    let root = std::fs::canonicalize(REPO_ROOT).expect("the repo root resolves");
    let mut hits = Vec::new();
    for path in sweepable_tree(&root) {
        if path.extension() != Some(std::ffi::OsStr::new("conf")) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let rel = path.strip_prefix(&root).unwrap_or(&path).display();
        for (n, line) in text.lines().enumerate() {
            if is_decl_line(line) {
                hits.push(format!("{rel}:{}: {line}", n + 1));
            }
        }
    }
    assert!(
        hits.is_empty(),
        "a file of the language is spelled `.conf`; rename it to `.afk`:\n{}",
        hits.join("\n")
    );
    assert!(is_package_line("  package main"));
    assert!(is_package_line("package 媒体"));
    assert!(!is_package_line("# package main is a comment"));
    assert!(!is_package_line("packages 3"));
    assert!(is_decl_line("REPO :: 1"));
    assert!(!is_decl_line("listen [::]:80;"));
    assert!(!is_decl_line("service a {"));
    assert!(!is_decl_line("service A::B {"));
    assert!(!is_decl_line("# x :: y"));
}

/// Whether `line` opens a declaration, `name ::`, which the language before 1 never wrote:
/// its `A::B` names sit inside `service A::B {`.
fn is_decl_line(line: &str) -> bool {
    let line = line.trim_start();
    if !line.starts_with(|c: char| c.is_alphabetic() || c == '_') {
        return false;
    }
    let name_end = line
        .find(|c: char| !(c.is_alphanumeric() || c == '_'))
        .unwrap_or(line.len());
    line[name_end..].trim_start().starts_with("::")
}

/// Whether `line` is a `package` declaration: the word `package`, then a name.
fn is_package_line(line: &str) -> bool {
    line.trim_start()
        .strip_prefix("package ")
        .and_then(|rest| rest.trim_start().chars().next())
        .is_some_and(|c| c.is_alphabetic() || c == '_')
}

#[test]
fn the_retired_socket_leaf_survives_only_in_the_record() {
    // ADR-0075: the control socket's leaf is `sock`. Nothing live may write, bind,
    // assert or document `afkd.sock` — while ADR-0060's own body, which decided the stem,
    // keeps every mention of it.
    let hits = sweep_hits(RETIRED_LEAF_DENIERS, |line| {
        line.contains(RETIRED_SOCKET_LEAF)
    });
    assert!(
        hits.is_empty(),
        "`afkd.sock` survives outside the historical record; the socket's leaf is `sock` \
         (ADR-0075):\n{}",
        hits.join("\n")
    );
}

#[test]
fn the_retired_data_family_survives_only_in_the_record() {
    // One durable guard: afkd owns two
    // directories, so neither `~/.local/share/afkd` nor `$XDG_DATA_HOME` may appear
    // anywhere live — not in a resolver, not in a test's `env_remove`, not in a doc table,
    // not in an inert `/home/u/.local/share/afkd/runs/…` fixture literal. A one-shot
    // tree-wide search at review time would not stop the next doc line from drifting back;
    // this does.
    //
    // The carve-out is the same historical record the two guards above use: ADR-0075's own
    // body has to keep the spellings to explain what it retired.
    let hits = sweep_hits(&[], |line| {
        RETIRED_DATA_FAMILY.iter().any(|n| line.contains(n))
    });
    assert!(
        hits.is_empty(),
        "the retired data family survives outside the historical record — the run corpus \
         lives under the state dir now, and $XDG_DATA_HOME is read nowhere (ADR-0075 \
         corrected):\n{}",
        hits.join("\n")
    );
}

#[test]
fn the_sweep_guards_are_not_vacuous() {
    // All three guards above are negatives over a tree that is currently clean, so they
    // would pass just as happily with a broken walk or a needle that can never match. Point
    // the same machinery at the carve-out — where the literals provably still live, by
    // design — and require it to find them.
    let root = std::fs::canonicalize(REPO_ROOT).expect("the repo root resolves");
    let adr =
        std::fs::read_to_string(root.join("docs/adr/0060-client-server-split-and-afkd-top.md"))
            .expect("ADR-0060 is readable");
    assert!(
        adr.contains(RETIRED_SOCKET_LEAF),
        "ADR-0060 must still spell the leaf it decided — the carve-out is real, not empty"
    );
    assert!(
        adr.lines().any(|l| !home_anchored_afkd_paths(l).is_empty()),
        "the historical record must still carry a home-anchored `.afkd` literal"
    );
    // The data-family guard's needles must both still exist somewhere in the carve-out, or
    // it is a negative over a needle nothing can ever match. ADR-0075's dated correction is
    // where they live: it explains the retirement, so it has to spell what was retired.
    let adr_0075 = std::fs::read_to_string(root.join("docs/adr/0075-xdg-base-directories.md"))
        .expect("ADR-0075 is readable");
    for needle in RETIRED_DATA_FAMILY {
        assert!(
            adr_0075.contains(needle),
            "ADR-0075 must still spell {needle:?} — the correction explains the move rather \
             than silently rewriting the record, and without it the guard is vacuous"
        );
    }
    // Each retired-leaf denier really denies: it names the leaf AND says it must not exist.
    for denier in RETIRED_LEAF_DENIERS {
        let body = std::fs::read_to_string(root.join(denier)).expect("a denier is readable");
        assert!(
            body.contains(RETIRED_SOCKET_LEAF),
            "{denier} no longer spells the retired leaf — drop it from RETIRED_LEAF_DENIERS"
        );
        assert!(
            body.contains("\"sock\"") || body.contains("`sock`"),
            "{denier} must assert the CURRENT leaf too, or its carve-out is unearned"
        );
    }
    // The token scanner separates the two namespaces, which is the whole boundary.
    assert_eq!(
        home_anchored_afkd_paths("seeds ~/.afkd/afkd.conf and /home/u/.afkd/runs/x"),
        vec!["~/.afkd/afkd.conf", "/home/u/.afkd/runs/x"]
    );
    assert_eq!(
        home_anchored_afkd_paths("looked in <service root>/.afkd/skills"),
        [] as [String; 0]
    );
    assert_eq!(
        home_anchored_afkd_paths("`work_dir/.afkd/runs` and `.afkd/worktrees/`"),
        [] as [String; 0]
    );
    assert_eq!(
        home_anchored_afkd_paths("~/.config/afkd/daemon.afk, not ~/.afkd/daemon.afk"),
        vec!["~/.afkd/daemon.afk"]
    );
    // …and the walk itself reaches the live tree, not just `crates/`.
    let rel: BTreeSet<String> = sweepable_tree(&root)
        .iter()
        .map(|p| p.strip_prefix(&root).unwrap_or(p).display().to_string())
        .collect();
    for reached in [
        "README.md",
        "llms.txt",
        "docs/configuration.md",
        "packaging/afkd.service",
        "crates/app/assets/default-config.afk",
        "examples/tour/daemon.afk",
        "tools/vscode-afkd/README.md",
    ] {
        assert!(rel.contains(reached), "the sweep never reached {reached}");
    }
    // …and skips the record, which is where the literals it hunts still live by design.
    let skipped = "docs/adr/0060-client-server-split-and-afkd-top.md";
    assert!(!rel.contains(skipped), "the sweep must skip {skipped}");
}

#[test]
fn the_packaged_unit_is_a_user_unit_with_these_settings() {
    let settings: Vec<&str> = AFKD_SERVICE
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .collect();
    for wanted in [
        // The control plane's accept loops survive an `EMFILE`; the raised limit keeps a
        // daemon from meeting one.
        "LimitNOFILE=8192",
        // ADR-0075: afkd's own directory, the service's `StateDirectory`.
        "Environment=AFKD_HOME=/var/lib/afkd",
        "EnvironmentFile=-/etc/afkd/afkd.env",
        // A user unit is wanted by `default.target`, not `multi-user.target`.
        "WantedBy=default.target",
    ] {
        assert!(
            settings.contains(&wanted),
            "packaging/afkd.service lacks `{wanted}`"
        );
    }
    for barred in [
        // It would stand in for `$HOME`, which is not afkd's anchor (ADR-0075).
        "Environment=HOME=",
        // afkd makes each run a scope of its own on the manager it runs under, so the unit
        // needs nothing of the cgroup tree, and it is the `afkd` user's own.
        "Delegate=",
        "OOMPolicy=",
        "User=",
        "Group=",
        // Each implies a user namespace in a user unit.
        "ProtectSystem=",
        "ReadWritePaths=",
        "PrivateTmp=",
        "PrivateUsers=",
    ] {
        assert!(
            !settings.iter().any(|l| l.starts_with(barred)),
            "a user unit of the afkd user sets no {barred} line"
        );
    }
    let exec = settings
        .iter()
        .find(|l| l.starts_with("ExecStart="))
        .expect("packaging/afkd.service has an ExecStart");
    assert!(!exec.contains("--managed"), "{exec}");
}

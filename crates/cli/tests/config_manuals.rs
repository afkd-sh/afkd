//! The config-manual contract: afkd's **two** full-length config manuals —
//! `llms.txt` at the repo root and `docs/configuration.md` — stay true to the parser
//! they document, and therefore to each other.
//!
//! Both are prose, so nothing but a test keeps them honest. Four properties are
//! machine-checked here, each over the page set its claim is about: the snippet gate (1)
//! over [`SNIPPET_PAGES`] — every published page whose `conf` fences are real config, so
//! `README.md`, `docs/concepts.md` and `docs/plugins.md` join the two manuals — the
//! key-inventory pair
//! (2, 3) over [`MANUALS`], and property 4 `llms.txt`-only for the reason given:
//!
//! 1. **Every ```` ```conf ```` block in [`SNIPPET_PAGES`] is a config that `afkd
//!    validate` accepts**, and each block declares its own shape in-band. A fence with
//!    no comment above it is a **complete** config, validated byte-for-byte. A partial
//!    one carries `<!-- validate: <shape> -->` on the line immediately above the fence —
//!    invisible in the rendered page, never part of the fence info string — and the
//!    harness [`wrapped`] names supplies the frame around it, so the manual's per-kind
//!    reference blocks keep reading as a reference instead of growing a
//!    `service … { … }` around every trigger. That frame also brings the
//!    [`frame_definitions`] the fragment references — a `run_agent`/`run_workflow`/
//!    `in_sandbox` name resolves at load, and a fragment is not the place its
//!    definition would live. A complete fence gets none. [`Shape::Sketch`] is the one shape that is
//!    skipped (grammar metasyntax, which no wrapper makes loadable), capped at
//!    [`MAX_SKETCH_BLOCKS`] so it cannot become where unvalidated snippets accumulate.
//!    An unknown directive, an orphaned one, and an unbalanced `each` alternative are
//!    all hard failures rather than silent skips. Blocks fenced as ```` ```text ```` are
//!    shell transcripts and wire samples, and are deliberately not validated. The *real
//!    binary* is the oracle rather than `afkd_app::validate`, because the two disagree:
//!    the in-process `load` accepts a service with no `run` block, which the CLI's
//!    collecting path rejects — and that is exactly the mistake a doc snippet could
//!    make.
//! 2. **Every key the parser accepts is documented** ([`KEY_INVENTORY`] → each
//!    manual). A key documented in one manual and missing from the other is red.
//! 3. **Every key a manual names exists in the parser** (each manual →
//!    [`KEY_INVENTORY`] ∪ [`NON_KEY_TOKENS`]). This closes the universe: an
//!    invented key cannot reach a *table* — where no snippet would catch it —
//!    without someone deliberately allowlisting it here.
//! 4. **No secrets, and no stray `~`-paths.** `llms.txt` only — it is the file an
//!    LLM is handed wholesale.
//!
//! A fifth property covers the **CLI** manuals — `docs/cli.md` and the
//! `docs/getting-started.md` / `docs/concepts.md` pages that invoke commands in passing
//! ([`CLI_PAGES`]): every command word and every option they name is one the **real
//! binary** accepts, and the exit codes `docs/cli.md` tabulates are exactly the ones a
//! probe of that binary produces. Same oracle as property 1 — the binary, not a
//! re-reading of `args.rs`.
//!
//! A sixth is house style rather than correctness: **every ```` ```conf ```` fence in
//! `llms.txt` defines a name above its first use**, the same define-before-use order
//! `examples/` is held to by `every_shipped_example_defines_a_name_before_it_uses_it`.
//! The DSL resolves agent/workflow/sandbox/service names after the whole include walk, so
//! either order loads; but `llms.txt` is served verbatim at <https://afkd.sh/llms.txt>, so
//! a fence that calls a name defined further down is what a reader — and a model — meets
//! first.
//!
//! [`KEY_INVENTORY`] is a hand-mirrored list, not a live one: the key sets are
//! private consts in five crates, and exporting them all for a docs test would be
//! an invasive cross-crate API change. Each row names the file and const it
//! mirrors — the convention `crates/app/tests/config_corpus.rs` already uses for
//! `REGISTERED_TRIGGER_KINDS`.

mod common;

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Duration;

use common::{
    config_dir, dir_with_config, doc_example, run_subcommand, run_subcommand_args,
    run_subcommand_with_env, spawn_headless_streaming, wait_for, DRAIN_NOTICE,
};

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

/// `README.md`, which must point a human at the manual.
const README: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../README.md"));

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

/// The plugin authoring guide, whose ```` ```conf ```` fences name kinds a **plugin**
/// provides rather than a compiled-in one — which is why its [`SNIPPET_PAGES`] row carries
/// a seed.
const PLUGINS_MD: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../docs/plugins.md"
));

/// The concepts page, which names commands in passing while explaining the pieces.
const CONCEPTS_MD: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../docs/concepts.md"
));

/// The published pages that put words in an operator's shell. Every command word and
/// option they name has to be one the binary accepts, and — taken together — they must
/// name **every** command it has: a CLI page that silently drops `status` or
/// `unpack-skills` re-creates the gap the pages exist to close.
const CLI_PAGES: &[(&str, &str)] = &[
    ("docs/cli.md", CLI_MD),
    ("docs/getting-started.md", GETTING_STARTED_MD),
    ("docs/concepts.md", CONCEPTS_MD),
];

/// The placeholder every credential value in the manual must use.
const PLACEHOLDER: &str = "REPLACE_ME";

/// The only `~`-anchored paths the manual may name — one per family it has to reach
/// (ADR-0075 as corrected). The main config and the operator's own second config are
/// **config**-family files, hand-edited and `include`-d beside each other; the codex
/// session map and the run corpus are afkd-rewritten **state**.
const ALLOWED_HOME_PATHS: &[&str] = &[
    // Config family: the main config, the operator's own second config `include`-d beside
    // it, the user skills tier, and the directory itself (the layout table names it).
    "~/.config/afkd",
    "~/.config/afkd/afkd.conf",
    "~/.config/afkd/daemon.afkd",
    "~/.config/afkd/selfdev.conf",
    "~/.config/afkd/skills",
    // State family: the directory — the run corpus's parent too, since the data family is
    // retired (ADR-0075 corrected) — and the three leaves the manual names by hand.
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
/// The first three are the deliberate carve-out (ADR-0075):
/// an ADR body records what was true when it was written, `docs/adr/README.md`'s rows are
/// one-line summaries *of those ADRs*, `docs/archive/` says so in its header, and
/// `docs/architecture-review.md` is a dated ledger that disclaims HEAD-accuracy. Rewriting
/// any of them would falsify the record they exist to keep. Everything else — production
/// code, tests, live docs, the seeded template, `examples/`, `packaging/`,
/// `tools/vscode-afkd/`, the tracked `web/` files — must reach zero.
const SWEEP_EXEMPT: &[&str] = &[
    "docs/adr/",
    "docs/archive/",
    "docs/architecture-review.md",
    // Generated, vendored, or scratch — never tracked, and huge.
    ".git/",
    ".afkd/",
    "target/",
    "web/node_modules/",
    "web/dist/",
    "web/src/content/",
    // This file: the consts above and the needles below quote the forbidden spellings
    // verbatim, so scanning it would report itself.
    "crates/cli/tests/config_manuals.rs",
];

/// The path prefixes that make a `.afkd` literal **home-anchored** — i.e. one of the files
/// ADR-0075 moved, so the literal is now simply wrong. `/home/` catches the rendered
/// fixture spellings (`/home/u/.afkd/runs/…`) the placeholder prefixes miss.
///
/// The bare `.afkd/` of ADR-0019's per-project namespace (`<service root>/.afkd/skills`,
/// `work_dir/.afkd/runs`, `.afkd/worktrees/`, the `.afkd` file extension in the editor
/// grammar) hangs off no such prefix, so it is deliberately **not** matched — it is a
/// different directory that did not move, and needs no allowlist.
const HOME_ANCHORS: &[&str] = &["~/", "$HOME/", "<home>/", "<afkd-home>/", "/home/"];

/// The socket's retired leaf (ADR-0060 §4 as amended by ADR-0075: the containing directory
/// is now literally named `afkd`, so the stem is redundant and `afkd.conf` is the rule's
/// last member).
const RETIRED_SOCKET_LEAF: &str = "afkd.sock";

/// The retired **data family**'s two spellings (ADR-0075 corrected 2026-08-19): the
/// directory that no longer exists, and the variable no code path reads any more. Both
/// needles in one guard, so "no `~/.local/share/afkd` survives" and "a tree-wide search
/// for `$XDG_DATA_HOME` finds nothing" are discharged together — they are the same drift.
///
/// Deliberately literal, like [`RETIRED_SOCKET_LEAF`]: a regex wide enough to catch a
/// novel spelling would start flagging the historical record's own prose about them.
const RETIRED_DATA_FAMILY: &[&str] = &[".local/share/afkd", "XDG_DATA_HOME"];

/// The test files that must still **spell** the retired socket leaf, because their whole
/// job is to assert its *absence*: the two inverted `e2e_headless` guards ("the daemon
/// creates no file named `afkd.sock`"), the `e2e_top` refusal's no-stale-spelling check,
/// and the `common` helper doc that says which leaf it returns and which it does
/// not. Named individually so the carve-out is a stated decision rather than a blanket
/// "tests are exempt" — [`the_sweep_guards_are_not_vacuous`] proves each one really denies.
const RETIRED_LEAF_DENIERS: &[&str] = &[
    "crates/cli/tests/common/mod.rs",
    "crates/cli/tests/e2e_headless.rs",
    "crates/cli/tests/e2e_top.rs",
];

const MIN_CONF_SNIPPETS: usize = 12;

/// Every published page whose ```` ```conf ```` fences are real config, with the floor each
/// must keep so a page that loses its examples reds instead of passing on an empty set, and
/// the [`Seed`] its fences need under the temp `$HOME` first.
const SNIPPET_PAGES: &[(&str, &str, usize, Option<Seed>)] = &[
    ("llms.txt", LLMS_TXT, MIN_CONF_SNIPPETS, None),
    // Its `plugin` fence names an installed companion and its `run_plugin` fences a
    // provider's command verbs, so — like the plugin guide's two rows — the page needs
    // both planted before the binary can read it.
    (
        "docs/configuration.md",
        CONFIGURATION_MD,
        43,
        Some(seed_configuration_plugins),
    ),
    // The front door keeps exactly two: the config example a stranger reads first, and the
    // `welcome` service the first run seeds. The worked examples it used to hold belong to
    // `docs/configuration.md` and `examples/gallery/`, which is where the README sends a
    // reader who wants more than a shape.
    ("README.md", README, 2, None),
    ("docs/concepts.md", CONCEPTS_MD, 3, None),
    // Four: the service that names the guide's trigger kind, the agent that names its
    // worker kind, the `plugin` block that names its companion, and the service whose
    // body invokes the guide's own `[[command]]` verbs. All but the third resolve against
    // the guide's **own** manifest examples; the third names the same `webui` the
    // configuration manual's fence uses — all planted first.
    (
        "docs/plugins.md",
        PLUGINS_MD,
        4,
        Some(seed_documented_plugins),
    ),
];

/// What a page's ```` ```conf ```` fences need in the temp `$HOME` before the binary can
/// read them, run once per snippet against the home `validate` is about to be pointed at.
/// `None` for a page whose config stands on the compiled-in vocabulary alone — which is
/// every page but the plugin guide.
type Seed = fn(&std::path::Path);

/// Plant the plugin guide's own manifest examples under `home`, so a fence naming
/// `trigger inbox` or `worker echoer` resolves exactly as it does for the reader who
/// installed those plugins.
///
/// The manifests are **lifted from the page**, not written here: that is what makes the
/// snippet gate check the guide's config fences against the guide's own manifests, so a
/// setting renamed in one and not the other reds. Nothing is executed — discovery reads a
/// manifest and never runs the plugin — so no executable is planted beside them.
fn seed_documented_plugins(home: &std::path::Path) {
    // …and the companion its own `plugin` fence configures, which is the *same* `webui` the
    // configuration manual's fence names, so one table serves both pages.
    seed_companion_plugin(home);
    for (name, example) in [
        ("inbox", "trigger-manifest"),
        ("echoer", "worker-manifest"),
        // …and the provider whose `[[command]]` verbs the guide's own `run_plugin` fence
        // invokes, which the configuration manual's fences name too.
        ("tracker", "command-manifest"),
    ] {
        let dir = config_dir(home).join("plugins").join(name);
        std::fs::create_dir_all(&dir).expect("mk the documented plugin's dir");
        std::fs::write(
            dir.join("afkd-plugin.toml"),
            doc_example(PLUGINS_MD, example),
        )
        .expect("write the documented manifest");
    }
    // …and the skill `inbox` ships, which the guide's own "Shipping a skill" fence names
    // as `skills inbox/triage` (ADR-0082 amendment). Planted so the documented example
    // validates with **no** note at all: without it the fence would earn the
    // unbundled-skill warning the page tells the reader it does not.
    let triage = config_dir(home).join("plugins/inbox/skills/triage");
    std::fs::create_dir_all(&triage).expect("mk the documented skill's dir");
    std::fs::write(
        triage.join("SKILL.md"),
        "---\nname: triage\ndescription: Sort an inbox item onto the right queue.\n---\n",
    )
    .expect("write the documented SKILL.md");
}

/// Plant what the configuration manual's own ```` ```conf ```` fences name: the `webui`
/// companion its `plugin` fence configures, the `tracker` provider whose command verbs
/// its two `run_plugin` fences invoke, and the `inbox` trigger whose `on_done` block its
/// `moment` fences are wrapped in.
///
/// Both manifests are **lifted from the plugin guide**, exactly as
/// [`seed_documented_plugins`] lifts them: the two pages then share one declaration,
/// so a verb renamed in the guide and not in the manual — or a bag key the manual writes
/// that the guide never declared — reds here rather than drifting.
fn seed_configuration_plugins(home: &std::path::Path) {
    seed_companion_plugin(home);
    for (name, example) in [
        ("tracker", "command-manifest"),
        ("inbox", "trigger-manifest"),
    ] {
        let dir = config_dir(home).join("plugins").join(name);
        std::fs::create_dir_all(&dir).expect("mk the documented provider's dir");
        std::fs::write(
            dir.join("afkd-plugin.toml"),
            doc_example(PLUGINS_MD, example),
        )
        .expect("write the documented provider's manifest");
    }
}

/// Plant the `webui` companion the configuration manual's `plugin` fence configures.
///
/// Written here rather than lifted off the page: `docs/plugins.md`'s manifest examples are
/// the marked ones, and its `[config]` example is deliberately unmarked (the guide's marker
/// list is pinned in `e2e_plugin_docs.rs`). The `[config]` vocabulary below is the manual's
/// own contract with itself — a key the fence writes and this table does not declare is the
/// unknown-setting fault, so the two cannot drift apart silently.
fn seed_companion_plugin(home: &std::path::Path) {
    let dir = config_dir(home).join("plugins").join("webui");
    std::fs::create_dir_all(&dir).expect("mk the companion's dir");
    std::fs::write(
        dir.join("afkd-plugin.toml"),
        "name = \"webui\"\n\
         version = \"0.1.0\"\n\
         proto = 1\n\
         shape = \"companion\"\n\
         source = \"https://github.com/example/afkd-webui\"\n\
         exec = \"webui\"\n\
         \n\
         [config]\n\
         settings = [\"port\", \"log_lines\", \"refresh\"]\n\
         required = [\"port\"]\n\
         durations = [\"refresh\"]\n",
    )
    .expect("write the companion's manifest");
}

/// The number of [`Shape::Sketch`] blocks the whole corpus may carry — the two grammar
/// productions in `docs/configuration.md` (`map NAME { <key> <atom>… }` and
/// `foreach k v… in NAME { <body> }`) and nothing else. A cap rather than a per-page
/// count, so adding a third unvalidated block anywhere is an explicit edit here.
const MAX_SKETCH_BLOCKS: usize = 2;

/// Every word the parser recognizes as a key, a step keyword, or a registered
/// kind, grouped by the source const each row mirrors. **Every** manual in
/// [`MANUALS`] must name every one of them in a backtick span.
///
/// Rows are a **union**, so a word that is a key in two places (`timeout`,
/// `sandbox`, `at`) needs only one entry to satisfy the doc, and a word that is
/// both a key and a value (`host`, `none`) is harmless.
const KEY_INVENTORY: &[(&str, &[&str])] = &[
    // `crates/config/src/grammar.rs` — the top-level dispatch in `parse_item`.
    (
        "grammar.rs: top-level items",
        &[
            "service", "agent", "workflow", "sandbox", "queue", "include", "const", "map",
            "foreach", "bind", "top", "keys", "runs_dir", "plugin",
        ],
    ),
    // `crates/config/src/grammar.rs` `QUEUE_KEYS` — the service `queue NAME { … }`
    // reference bag.
    ("grammar.rs: QUEUE_KEYS", &["priority"]),
    // `crates/config/src/grammar.rs` `QUEUE_DEF_KEYS` — the top-level `queue NAME { … }`
    // declaration bag.
    ("grammar.rs: QUEUE_DEF_KEYS", &["parallelism"]),
    // `crates/config/src/grammar.rs` `SERVICE_KEYS`.
    (
        "grammar.rs: SERVICE_KEYS",
        &[
            "work_dir",
            "trigger",
            "run",
            "init",
            "cleanup",
            "env",
            "autostart",
            "persist_runs",
            "stop_on_error",
            "sandbox",
            "queue",
            "instances",
            "icon",
            "description",
        ],
    ),
    // `crates/config/src/grammar.rs` `AGENT_KEYS`, and `skills`, which the grammar
    // lifts out of the `worker` block into a typed core field.
    ("grammar.rs: AGENT_KEYS", &["timeout", "worker", "skills"]),
    // `crates/config/src/grammar.rs` `AGENT_OVERRIDE_KEYS`.
    (
        "grammar.rs: AGENT_OVERRIDE_KEYS",
        &["prompt", "prompt_file", "timeout", "worker"],
    ),
    // `crates/config/src/grammar.rs` — the step dispatch in `parse_step` /
    // `parse_command_like`, plus the two words the guard grammar recognizes
    // positionally (`else`, `not`).
    (
        "grammar.rs: step keywords",
        &[
            "run_cmd",
            "run_plugin",
            "run_agent",
            "run_workflow",
            "create_dir",
            "delete_dir",
            "delete_file",
            "path_exists",
            "is_file",
            "is_dir",
            "if",
            "else",
            "not",
            "times",
            "break",
            "fail",
            "sleep",
            "in_worktree",
            "in_sandbox",
            "in_parallel",
            "in_env",
            "afkd_start",
            "afkd_stop",
            "afkd_restart",
            "afkd_trigger",
            "afkd_quit",
            "afkd_reload",
            "afkd_queue",
        ],
    ),
    // `crates/config/src/grammar.rs` `RUN_CMD_KEYS` / `LIFECYCLE_KEYS` and the
    // boolean prop-bag key sets of the filesystem verbs (`DELETE_FILE_KEYS`,
    // `DELETE_DIR_KEYS`, `CREATE_DIR_KEYS`). The `path_exists`/`is_file`/`is_dir`
    // predicates declare no props (`PREDICATE_KEYS`).
    (
        "grammar.rs: step prop bags",
        &[
            "timeout",
            "detached",
            "wait",
            "force",
            "recurse",
            "create_parents",
        ],
    ),
    // `crates/app/src/factories.rs` `ProviderRegistry::builtin` — all **fourteen**
    // registered trigger kinds. NOT `config_corpus.rs`'s `REGISTERED_TRIGGER_KINDS`,
    // which is a 7-element list scoped to that corpus's fixtures; the registry is
    // the source of truth here.
    (
        "factories.rs: registered trigger kinds",
        &[
            "interval", "daily", "hourly", "monthly", "fswatch", "webhook", "none",
        ],
    ),
    // `crates/config/src/triggers.rs` `WEBHOOK_KEYS` (ADR-0055).
    ("triggers.rs: WEBHOOK_KEYS", &["id", "listen"]),
    // `crates/app/src/factories.rs` `ProviderRegistry::builtin` — the registered
    // worker kinds (`afkd_claude::WORKER_KIND`, `afkd_codex::WORKER_KIND`).
    (
        "factories.rs: registered worker kinds",
        &["claude", "codex"],
    ),
    // `crates/config/src/triggers.rs` `DAILY_KEYS` / `HOURLY_KEYS` / `MONTHLY_KEYS`
    // / `FSWATCH_KEYS` / `INTERVAL_KEYS`. `NONE_KEYS` is empty. `catch_up` is the one
    // key all four *time* kinds share. `first`/`last` are also `monthly` `day` values
    // (`ORDINAL_TOKENS`), not only keymap action names.
    (
        "triggers.rs: core trigger keys",
        &[
            "at", "days", "timezone", "between", "day", "paths", "events", "glob", "ignore",
            "debounce", "every", "catch_up",
        ],
    ),
    // `crates/app/src/plugintrigger.rs` — the three settings afkd reads out of a plugin
    // trigger block itself (`POLL_INTERVAL_KEY`, `MAX_ATTEMPTS_KEY`,
    // `FOLLOW_COMMENTS_KEY`) rather than leaving to the plugin.
    (
        "plugintrigger.rs: the spine keys afkd reads from a plugin trigger block",
        &["poll_interval", "max_attempts", "follow_comments"],
    ),
    // `crates/claude/src/settings.rs` `ALLOWED_KEYS`.
    (
        "claude/settings.rs: ALLOWED_KEYS",
        &[
            "model",
            "effort",
            "permission_mode",
            "tools",
            "allowed_tools",
            "disallowed_tools",
            "session",
        ],
    ),
    // `crates/codex/src/settings.rs` `ALLOWED_KEYS`. A subset of claude's above, and
    // deliberately so: codex has no per-tool rule grammar and no permission-mode
    // concept, so naming one of those keys on a codex agent is an unknown setting.
    (
        "codex/settings.rs: ALLOWED_KEYS",
        &["model", "effort", "session"],
    ),
    // `crates/sandbox/src/lib.rs` `ALLOWED_KEYS`.
    (
        "sandbox/lib.rs: ALLOWED_KEYS",
        &["network", "read_only", "read_write"],
    ),
    // `crates/config/src/keymap.rs` — the scope block names a `keys { … }` body
    // resolves (`scope_from_dsl`) plus the two `output` sub-blocks
    // (`sub_scope_from_dsl`). An unrecognized one is `ConfigError::KeyUnknownScope`,
    // so these are a parser-enforced allowlist exactly like `SERVICE_KEYS` is.
    (
        "keymap.rs: keys-block scopes",
        &[
            "global", "overview", "queues", "output", "tree", "log", "info", "confirm",
        ],
    ),
    // `crates/config/src/keymap.rs` `DEFAULT_KEYS` — the legal action names, deduped
    // across scopes (`up`/`down`/`first`/`follow`/`back`/`top`/`bottom`/`toggle` and
    // friends repeat). An action not in the table for its scope is
    // `ConfigError::KeyUnknownAction`. The chord *values* (`esc`, `g`, `ctrl-u`) are
    // not keys and live in `NON_KEY_TOKENS`.
    (
        "keymap.rs: DEFAULT_KEYS action names",
        &[
            "quit",
            "reload",
            "help",
            "service_start",
            "service_stop",
            "service_run",
            "service_restart",
            "service_peek",
            "show_output",
            "show_info",
            "group_collapse",
            "group_expand",
            "group_collapse_all",
            "group_expand_all",
            "view",
            "up",
            "down",
            "first",
            "last",
            "filter",
            "filter_clear",
            "filter_busy",
            "queue_widen",
            "queue_narrow",
            "narrow",
            "widen",
            "focus_next",
            "scope",
            "back",
            "toggle",
            "collapse",
            "expand",
            "follow",
            "follow_frontier",
            "expand_all",
            "collapse_all",
            "half_up",
            "half_down",
            "page_up",
            "page_down",
            "top",
            "bottom",
            "accept",
            "cancel",
        ],
    ),
];

/// Every backticked lowercase-identifier token in either manual's prose that is
/// legitimately **not** a parser key. The list is shared, so an entry earned by one
/// manual is allowlisted in both; the doc→parser test is only as strong as this list
/// is small, so each entry is deliberate and names the line that justifies it.
///
/// Note `none` is absent: it is already in [`KEY_INVENTORY`] (a trigger kind), and
/// membership is tested against the union.
const NON_KEY_TOKENS: &[&str] = &[
    // Boolean literals (`crates/config/src/settings.rs` `parse_bool`).
    "yes",
    "true",
    "on",
    "no",
    "false",
    "off", // Sandbox `network` values (`crates/sandbox/src/lib.rs`); `none` above.
    "loopback",
    "host", // `effort` values (`crates/claude/src/settings.rs` and
    // `crates/codex/src/settings.rs`, whose `EFFORTS` add `minimal` and drop `max`).
    "minimal",
    "low",
    "medium",
    "high",
    // …and, for `low`/`high`, the `queue NAME { priority … }` levels too
    // (`crates/config/src/model.rs` `QueuePriority`), which is the whole reason
    // `normal` — a level and nothing else — is on this list.
    "normal",
    "xhigh",
    "max",
    // `permission_mode` values that lex as lowercase identifiers
    // (`PERMISSION_MODES`); `acceptEdits`/`bypassPermissions`/`dontAsk` carry
    // capitals and never match the token regex.
    "auto",
    "default",
    "manual",
    "plan", // `model` values (`crates/claude/src/settings.rs` `KNOWN_MODELS`).
    "opus",
    "sonnet",
    "haiku",
    "fable",
    "opusplan", // Reserved operands and enum-ish values.
    "self",     // `add_member` / `require_member` / a lifecycle verb's target
    "anyone",   // `discuss_with`'s reserved sole operand: any author but afkd
    "top",      // also a `move_to` `at` value, beside the top-level block
    // `watch` `events` values (`crates/config/src/triggers.rs` `EVENT_TOKENS`).
    "create",
    "modify",
    "delete",
    // `days` values (`crates/config/src/triggers.rs` `WEEKDAY_TOKENS`).
    "mon",
    "tue",
    "wed",
    "thu",
    "fri",
    "sat",
    "sun",
    // The `monthly`-only class word a `day` ordinal token's weekday half also accepts
    // (`crates/config/src/triggers.rs` `DAY_CLASS_TOKENS`) — a value, not a key, and
    // deliberately not part of `days`' vocabulary above.
    "weekday",
    // The ordinal half of a `monthly` `day` ordinal-weekday token
    // (`crates/config/src/triggers.rs` `ORDINAL_TOKENS`); `first` and `last` are in the
    // inventory as keymap action names.
    "second",
    "third",
    "fourth",
    "fifth",
    // Duration units (`crates/config/src/cursor.rs` `parse_duration`).
    "ms",
    "s",
    "m",
    "h", // The CLI surface.
    "afkd",
    "validate",
    "doctor",
    "status", // `afkd status` — a read-only diagnostic subcommand
    "trace",  // `afkd trace <svc>/<run>` — offline run-tree read-back (ADR-0068)
    // `afkd plugins` — the listing verb, and the `plugins` leaf under the config
    // directory it lists (ADR-0082). Neither is a parser key: the DSL never names the
    // directory, and a plugin-provided kind is spelled by its own word.
    "plugins",
    // The two plugin **shape** words a `plugin` block's prose has to name (ADR-0082 §1):
    // which shape the block configures, and which shape it may never name because that
    // one's settings go in the `trigger`/`worker` block instead. The DSL names a shape
    // nowhere — a shape is a manifest value, not a parser key. `conf-pack`, the third,
    // needs no row: `is_lower_ident` rejects its `-`.
    "companion",
    "provider",
    // `--log-format` values (`crates/cli/src/args.rs`); `json` never lexes as a
    // lowercase span in the prose, `console` does.
    "console",
    // `top`/`bind` block keys read by the daemon/client wiring, not config-core
    // parser keys (`crates/app/src/host.rs`, ADR-0060); `listen` is a real webhook
    // key and lives in the inventory instead. `color` is the client-side palette
    // depth (`crates/app/src/top.rs::parse_palette`), and `ansi`/`truecolor` are two
    // of its three **values** — `auto` is already above, as a `permission_mode` one.
    "endpoint",
    "password",
    "color",
    "ansi",
    "truecolor",
    // Binding **values**, not keys: the named-key vocabulary a `keys { … }` chord may
    // use (`crates/config/src/keymap.rs` `NamedKey::from_token`) plus the stock chord
    // letters the keybinding tables print. `up`/`down` are absent — they are also
    // action names, so the inventory carries them. A `ctrl-u`/`--log-format` spelling
    // never reaches the token scan: `is_lower_ident` rejects a `-`.
    "enter",
    "space",
    "esc",
    "tab",
    "pageup",
    "pagedown",
    "backspace",
    "left",
    "right",
    // Stock chord letters. `s`/`m`/`h` are above as duration units, `n`/`k` below as
    // metasyntax.
    "t",
    "r",
    "x",
    "o",
    "q",
    "i",
    "j",
    "l",
    "g",
    "z",
    "f",
    "v",
    "y",
    // The clarification gate's scratch marker FILE (`afkd_forge::PARK_FILE`), named
    // in both manuals beside the `on_park` key it is not.
    "park",
    // A tracker plugin's lifecycle moments and the one action both manuals name, declared
    // by the plugin's manifest rather than by afkd's parser.
    "on_claim",
    "on_done",
    "on_fail",
    "comment",
    // The one bundled skill (`skills/telegram`), named where the manuals explain skill
    // resolution.
    "telegram",
    "empty", // the placeholder a peeked service with no captured activity shows
    // Markdown fence info strings the doc talks about.
    "conf",
    "text", // Metasyntax: `times <n>` and a `foreach k v…` loop variable.
    "n",
    "k", // External vocabulary the prose quotes.
    "mkdir",
    "rmdir",
    "bwrap",
    "exec",
    "setsid", // the escape a sandbox's pid namespace closes, named in both manuals
    "ps",     // ditto — "sees only its own processes in `ps`/`/proc`"
    // Deliberately-named **non**-keys: written in code voice precisely to say they
    // do not exist. `docs/configuration.md` uses the same device for `recursive`.
    "recursive",  // `watch` has no such key — depth is the `glob`'s job
    "steps",      // removed service key (ADR-0012 §3)
    "root",       // removed service-key alias of `work_dir` (ADR-0069)
    "on_trigger", // removed service-key alias of `run` (ADR-0069)
    "from",       // `in_worktree` takes a bare revision, not `from <rev>`
    // --- Earned by `docs/configuration.md`: its example names and code-voice
    // non-keys. Grouped as above, each with the line that justifies it.
    //
    // Example names in its snippets and prose — namespaces, services, queues.
    "foo",       // `:140`
    "ns",        // `:141`
    "blog_pr",   // `:319`
    "ops",       // `:348`, `:1325`, `:1367`
    "a",         // `:351`
    "b",         // `:351`
    "workerbot", // `:704`
    "vite",      // `:1142`
    // The `@{run:…}` interpolation fields — the four valid ones (`:307-308`), read
    // by the vendor layer, not names the config parser accepts.
    "duration",
    "cost",
    "turns",
    "name",
    // Grammar metasyntax written in code voice: `foreach k v… in NAME { body }`
    // (`:202-203`) — positional words, not keys.
    "body",
    "in",
    // Service state words `afkd top` / `afkd status` print.
    "stopped",  // `:597`
    "stop",     // `:1348` — the operator verb, spelled as the daemon narrates it
    "queued",   // `:1355`
    "checking", // `:1406` — the poller's pre-run board check
    // More deliberately-named **non**-keys, same device as `recursive` above.
    "group",      // `:872` — "there is no `group`/org key" (retired by ADR-0072)
    "worktree",   // `:1037` — there is no bare `worktree` step, only `in_worktree`
    "first_mon",  // `:482` — a rejected `monthly` `day` spelling
    "commenting", // `:1478` — a skill sub-name that does not exist
];

/// Strip fenced code blocks, returning the surviving prose lines as
/// `(1-based line number, text)`.
///
/// The doc→parser claim is about **prose and tables** — that is where an
/// unvalidated key hides, since `every_conf_snippet_passes_afkd_validate` already
/// proves every identifier *inside* a snippet. Stripping first also keeps the fence
/// info strings and every quoted shell word in a `run_cmd` out of the token scan.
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

/// What a doc ```` ```conf ```` fence holds, declared in-band by the
/// `<!-- validate: … -->` line immediately above it. A fence with no such line is
/// [`Shape::Complete`] — the default is "this is a config a reader can copy".
///
/// [`Shape::Run`] and [`Shape::Lifecycle`] are two names rather than one conditional
/// harness on purpose: a service that already brings its own `run` must not be handed a
/// second, and a directive saying which half the block brings is legible in the diff
/// where a "does the block contain `run {`?" sniff would not be.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Shape {
    /// A whole config, validated exactly as written.
    Complete,
    /// One `trigger <kind> { … }`.
    Trigger,
    /// A `run { … }` block.
    Run,
    /// The steps of a run body, without the `run { … }` around them.
    Steps,
    /// `init` / `cleanup` / `env` members of a service that brings no `run`.
    Lifecycle,
    /// Agent members (`worker { … }`, `skills`, …).
    Agent,
    /// An `on_done`-style lifecycle moment, which needs a plugin trigger that declares
    /// it under it.
    Moment,
    /// Grammar metasyntax (`<key>`, `…`) — no wrapper makes it a config, so it is
    /// skipped. Capped by [`MAX_SKETCH_BLOCKS`].
    Sketch,
}

/// Every [`Shape`], including the unspellable [`Shape::Complete`] — the list
/// [`every_snippet_harness_denies_an_unknown_step`] walks, so a new harness cannot ship
/// without its denial proof. [`the_shape_vocabulary_is_complete`] keeps it in step with
/// [`NAMED_SHAPES`].
const ALL_SHAPES: &[Shape] = &[
    Shape::Complete,
    Shape::Trigger,
    Shape::Run,
    Shape::Steps,
    Shape::Lifecycle,
    Shape::Agent,
    Shape::Moment,
    Shape::Sketch,
];

/// Every [`Shape`] a directive can name, in the order the doc table lists them. The
/// spellings double as the "known:" list in the unknown-directive message.
const NAMED_SHAPES: &[(&str, Shape)] = &[
    ("trigger", Shape::Trigger),
    ("run", Shape::Run),
    ("steps", Shape::Steps),
    ("lifecycle", Shape::Lifecycle),
    ("agent", Shape::Agent),
    ("moment", Shape::Moment),
    ("sketch", Shape::Sketch),
];

impl Shape {
    /// The shape a directive word names, or `None` for a word that is not one — which
    /// every caller turns into a hard failure, so the vocabulary cannot be extended by
    /// typo.
    fn parse(word: &str) -> Option<Shape> {
        NAMED_SHAPES
            .iter()
            .find(|(name, _)| *name == word)
            .map(|(_, shape)| *shape)
    }

    /// A body for this shape carrying an **unknown step**, shaped to land in the slot the
    /// harness opens — the denial probe [`every_snippet_harness_denies_an_unknown_step`]
    /// feeds it. `None` for [`Shape::Sketch`], which is never validated.
    ///
    /// Slot-shaped rather than a bare `frobnicate`: a bare word makes the `trigger` and
    /// `lifecycle` wrappers fail on *juxtaposition* ("Two statements share a line"), which
    /// would prove the wrapper trips over itself rather than that the block reached the
    /// parser.
    fn denial_body(self) -> Option<&'static str> {
        match self {
            Shape::Complete => Some("service doc { trigger none run { frobnicate } }"),
            Shape::Trigger => Some("trigger frobnicate { }"),
            Shape::Run => Some("run { frobnicate }"),
            Shape::Steps => Some("frobnicate"),
            Shape::Lifecycle => Some("init { frobnicate }"),
            Shape::Agent => Some("worker claude { frobnicate yes }"),
            Shape::Moment => Some("on_done { frobnicate }"),
            Shape::Sketch => None,
        }
    }
}

/// One extracted ```` ```conf ```` block: where it sits, what it holds, and whether its
/// lines are mutually-exclusive alternatives.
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
}

/// The opening of a validate directive; the rest of the line is parsed by
/// [`parse_directive`], so a line that opens one and then malforms is a failure rather
/// than prose.
const DIRECTIVE_OPEN: &str = "<!-- validate:";

/// Extract every ```` ```conf ```` block from `page`, with the shape declared above it.
/// The info string must be exactly `conf`, so ```` ```text ```` sketches are skipped.
///
/// Fallible rather than panicking: the three structural rejections (an unknown directive,
/// an orphaned one, an unclosed fence) are then *provable* in a unit test instead of
/// needing `catch_unwind`.
fn conf_snippets(page: &str, doc: &str) -> Result<Vec<Snippet>, String> {
    let mut out = Vec::new();
    let mut open: Option<(usize, Shape, bool, Vec<&str>)> = None;
    // A directive line waiting for the fence it describes, as `(line, shape, each)`.
    let mut pending: Option<(usize, Shape, bool)> = None;
    for (idx, line) in doc.lines().enumerate() {
        let trimmed = line.trim_end();
        match &mut open {
            None => {
                if trimmed == "```conf" {
                    let (shape, each) = pending
                        .take()
                        .map_or((Shape::Complete, false), |(_, s, e)| (s, e));
                    open = Some((idx + 1, shape, each, Vec::new()));
                } else if let Some((at, _, _)) = pending {
                    return Err(orphan_directive(page, at));
                } else if trimmed.trim_start().starts_with(DIRECTIVE_OPEN) {
                    let (shape, each) = parse_directive(page, idx + 1, trimmed.trim_start())?;
                    pending = Some((idx + 1, shape, each));
                }
            }
            Some((start, shape, each, body)) => {
                if trimmed == "```" {
                    let mut text = body.join("\n");
                    text.push('\n');
                    out.push(Snippet {
                        line: *start,
                        body: text,
                        shape: *shape,
                        each: *each,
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
            "{page} has an unclosed ```conf fence opened at :{start}"
        ));
    }
    if let Some((at, _, _)) = pending {
        return Err(orphan_directive(page, at));
    }
    Ok(out)
}

/// The failure for a `<!-- validate: … -->` line that is not immediately above a
/// ```` ```conf ```` fence — a mistyped fence must not leave a directive silently doing
/// nothing.
fn orphan_directive(page: &str, at: usize) -> String {
    format!(
        "{page}:{at}: a `{DIRECTIVE_OPEN} … -->` line must sit immediately above a \
         ```conf fence — this one does not, so it silently governs nothing"
    )
}

/// Parse one directive line (already trimmed of leading whitespace) into
/// `(shape, each)`. The grammar is `<!-- validate: SHAPE -->`, `<!-- validate: SHAPE each
/// -->`, or `<!-- validate: each -->` (a complete config written as alternatives).
fn parse_directive(page: &str, at: usize, line: &str) -> Result<(Shape, bool), String> {
    let malformed = |detail: &str| {
        format!(
            "{page}:{at}: malformed validate directive ({detail}) — write `{DIRECTIVE_OPEN} \
             <shape> [each] -->`, where <shape> is one of {}, or `{DIRECTIVE_OPEN} each -->` \
             for alternatives of a complete config:\n{line}",
            known_shapes()
        )
    };
    let body = line
        .strip_prefix(DIRECTIVE_OPEN)
        .and_then(|rest| rest.strip_suffix("-->"))
        .ok_or_else(|| malformed("the line does not close with `-->`"))?;
    let mut words: Vec<&str> = body.split_whitespace().collect();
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
    if shape == Shape::Sketch && each {
        return Err(format!(
            "{page}:{at}: `sketch` is skipped, so `each` would split nothing — drop one of them"
        ));
    }
    Ok((shape, each))
}

/// The directive vocabulary, for an error message.
fn known_shapes() -> String {
    NAMED_SHAPES
        .iter()
        .map(|(name, _)| format!("`{name}`"))
        .collect::<Vec<_>>()
        .join(", ")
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
        out.push((offset, line.to_string()));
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

/// The top-level definitions a **partial** block's frame must bring: one minimal
/// `agent`/`workflow`/`sandbox` per name the block references by a step that resolves
/// at load (`validate::resolve_step_refs`), deduplicated in first-seen order.
///
/// A partial fence is explicitly a fragment — the harness already synthesizes the
/// `service doc { … }` around it — so the definitions that frame would have to carry
/// come with it.
///
/// The other [`RefShape`]s are deliberately excluded: the service `sandbox` property,
/// `queue`, and the `afkd_*` verbs already faulted at load *before* this, so any fence
/// carrying one already defines what it names.
///
/// Names come from [`references`], which reads whitespace-delimited tokens — so a
/// quoted name carrying a space is out of its reach, exactly as it is for the
/// define-before-use guard that helper was written for. No fence writes one; if one
/// ever does, the frame's mismatched definition surfaces as an unknown-name failure
/// printing the validated text, not as a silent pass.
fn frame_definitions(block: &str) -> String {
    let mut seen: Vec<&str> = Vec::new();
    let mut out = String::new();
    for (_, code) in config_code_lines(block) {
        for (shape, name) in references(code) {
            let definition = match shape {
                RefShape::RunAgent => format!("agent {name:?} {{ worker claude {{ }} }}\n"),
                RefShape::RunWorkflow => format!("workflow {name:?} {{ run_cmd \"true\" }}\n"),
                RefShape::InSandbox => format!("sandbox {name:?} {{ network none }}\n"),
                RefShape::SandboxProperty | RefShape::ServiceControl | RefShape::QueueProperty => {
                    continue
                }
            };
            if !seen.contains(&name) {
                seen.push(name);
                out.push_str(&definition);
            }
        }
    }
    out
}

/// The exact text handed to `afkd validate` for a block of this `shape`: the block
/// itself when it is complete, otherwise the minimal frame that makes it loadable —
/// the wrapper construct plus the [`frame_definitions`] the fragment references.
///
/// Every wrapper statement sits on its own line, so a one-line block never ends up
/// sharing a line with one — which the parser would reject as juxtaposition, a failure
/// about the harness rather than about the snippet.
fn wrapped(shape: Shape, block: &str) -> String {
    let body = block.trim_end_matches('\n');
    let defs = frame_definitions(block);
    match shape {
        Shape::Complete => {
            let mut text = block.to_string();
            if !text.ends_with('\n') {
                text.push('\n');
            }
            text
        }
        Shape::Trigger => {
            format!("{defs}service doc {{\n{body}\n  run {{ run_cmd \"true\" }}\n}}\n")
        }
        Shape::Run => format!("{defs}service doc {{\n  trigger none\n{body}\n}}\n"),
        Shape::Steps => {
            format!("{defs}service doc {{\n  trigger none\n  run {{\n{body}\n  }}\n}}\n")
        }
        Shape::Lifecycle => {
            format!(
                "{defs}service doc {{\n  trigger none\n{body}\n  run {{ run_cmd \"true\" }}\n}}\n"
            )
        }
        Shape::Agent => format!("{defs}agent doc {{\n{body}\n}}\n"),
        // A moment needs a trigger that declares it behind it, so the block goes *inside*
        // a minimal block of the plugin guide's `inbox` kind (whose manifest declares an
        // `on_done` block; the page's seed plants it), which in turn sits in the `Trigger`
        // frame.
        Shape::Moment => format!(
            "{defs}service doc {{\n  trigger inbox {{\n    dir \"/tmp/inbox\"\n{body}\n  }}\n  \
             run {{ run_cmd \"true\" }}\n}}\n"
        ),
        Shape::Sketch => unreachable!("a sketch is skipped, never wrapped"),
    }
}

/// The failure message for a snippet the binary rejected. `at` names the page and the
/// line of the block's **own** opening fence — never a wrapped line number, which the
/// harness shifts — and the body shows both the raw block and the exact text validated,
/// so a reader can tell a broken snippet from a broken wrapper.
fn snippet_failure(at: &str, shape: Shape, block: &str, text: &str, output: &str) -> String {
    format!(
        "{at}: this `conf` snippet does not validate (shape: {shape:?}).\n\
         --- the block as written ---\n{block}\
         --- the text handed to the binary ---\n{text}\
         --- afkd validate ---\n{output}"
    )
}

/// Seed `text` as a controlled `$HOME`'s default config and require `afkd validate` to
/// exit 0. Warnings are tolerated — exit 0 is the criterion, the same rule `llms.txt`
/// already ran under.
///
/// An empty `conf.d/` is created beside the seeded config because `include` resolves
/// relative to the including file's directory: without it `include "conf.d/*.conf"` is a
/// hard "Included file not found", with it a clean exit 0 plus a "No file matches"
/// warning. Uniform across every snippet rather than special-cased for the one that needs
/// it.
fn validate_snippet(at: &str, shape: Shape, block: &str, text: &str, seed: Option<Seed>) {
    let dir = dir_with_config(text);
    std::fs::create_dir_all(config_dir(dir.path()).join("conf.d")).expect("mk the conf.d dir");
    if let Some(seed) = seed {
        seed(dir.path());
    }
    let out = run_subcommand(dir.path(), "validate");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        snippet_failure(at, shape, block, text, &combined)
    );
}

/// Every single-backtick span interior on `line`, e.g. `` `run_cmd "<cmd>"` `` → `run_cmd
/// "<cmd>"`. Splitting on backticks makes the odd-indexed pieces the span interiors; a
/// line with an unbalanced backtick yields a trailing piece that is not a span, which
/// every caller's own shape test rejects anyway.
fn inline_code_spans(line: &str) -> Vec<&str> {
    line.split('`')
        .enumerate()
        .filter_map(|(i, piece)| (i % 2 == 1).then_some(piece))
        .collect()
}

/// Every single-backtick span in `line` whose whole content is a lowercase
/// identifier, e.g. `` `work_dir` `` — the shape a parser key is written in.
/// A span with a space, a quote, or a placeholder (`` `run_cmd "<cmd>"` ``) is not
/// a key claim and is skipped.
fn inline_code_tokens(line: &str) -> Vec<String> {
    inline_code_spans(line)
        .into_iter()
        .filter(|piece| is_lower_ident(piece))
        .map(str::to_string)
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

/// The union of every [`KEY_INVENTORY`] row.
fn inventory() -> BTreeSet<&'static str> {
    KEY_INVENTORY
        .iter()
        .flat_map(|(_, keys)| keys.iter().copied())
        .collect()
}

#[test]
fn llms_txt_exists_at_the_repo_root() {
    // `include_str!` already proves the path resolves at compile time; assert
    // it is a manual rather than a stub.
    assert!(
        LLMS_TXT.len() > 4096,
        "llms.txt is {} bytes — too short to be the manual",
        LLMS_TXT.len()
    );
    assert!(LLMS_TXT.starts_with("# afkd"), "llms.txt needs a title");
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

/// The address runs to whitespace, a backtick, `)`, `]` or `>`; a `#fragment` or `?query`
/// is dropped, the bare host is `/`, and one trailing `/` is ignored. A tail that is not a
/// path at all (`https://afkd.sh.example`) comes back as-is, so it fails the route check
/// rather than slipping past it.
fn afkd_sh_paths(line: &str) -> Vec<String> {
    const HOST: &str = "https://afkd.sh";
    line.match_indices(HOST)
        .map(|(at, _)| {
            let rest = &line[at + HOST.len()..];
            let end = rest
                .find(|c: char| c.is_whitespace() || matches!(c, '`' | ')' | ']' | '>'))
                .unwrap_or(rest.len());
            let address = &rest[..end];
            let path = address.split(['#', '?']).next().unwrap_or_default();
            match path {
                "" | "/" => "/".to_string(),
                _ => path.strip_suffix('/').unwrap_or(path).to_string(),
            }
        })
        .collect()
}

fn published_routes() -> BTreeSet<String> {
    let root = PathBuf::from(REPO_ROOT);
    let mut routes = BTreeSet::new();
    for (route, source) in [
        ("/", "web/src/pages/index.astro"),
        ("/llms.txt", "web/src/pages/llms.txt.ts"),
        ("/license", "web/src/pages/license.astro"),
        ("/plugins.json", "web/public/plugins.json"),
    ] {
        assert!(
            root.join(source).is_file(),
            "{source} is gone, so {route} is no longer a route the site publishes — drop it here"
        );
        routes.insert(route.to_string());
    }

    routes.insert("/docs".to_string());
    let sync_docs = std::fs::read_to_string(root.join("web/scripts/sync-docs.mjs"))
        .expect("read web/scripts/sync-docs.mjs");
    let slugs: Vec<&str> = sync_docs
        .split("slug: \"")
        .skip(1)
        .filter_map(|tail| tail.split_once('"').map(|(slug, _)| slug))
        .collect();
    assert!(
        slugs.len() >= 5,
        "only {} `slug: \"…\"` entries scraped out of sync-docs.mjs — has PAGES changed shape?",
        slugs.len()
    );
    routes.extend(
        slugs
            .into_iter()
            .filter(|slug| *slug != "index")
            .map(|slug| format!("/docs/{slug}")),
    );

    routes.insert("/docs/gallery".to_string());
    let gallery = std::fs::read_dir(root.join("examples/gallery")).expect("read examples/gallery");
    for entry in gallery {
        let path = entry.expect("gallery entry").path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("conf") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        let lesson = stem.len() > 3
            && stem.as_bytes()[..2].iter().all(u8::is_ascii_digit)
            && stem.as_bytes()[2] == b'-'
            && stem[3..]
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
        if lesson {
            routes.insert(format!("/docs/gallery/{stem}"));
        }
    }
    routes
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
fn every_afkd_sh_address_in_llms_txt_is_a_published_route() {
    let routes = published_routes();
    let mut seen = 0;
    let mut offenders = Vec::new();
    for (idx, line) in LLMS_TXT.lines().enumerate() {
        for path in afkd_sh_paths(line) {
            seen += 1;
            if !routes.contains(&path) {
                offenders.push(format!(
                    "llms.txt:{}: https://afkd.sh{path} is not a route the site publishes",
                    idx + 1
                ));
            }
        }
    }
    assert!(
        seen > 0,
        "no https://afkd.sh address found in llms.txt — the scan is reading nothing"
    );
    assert!(
        offenders.is_empty(),
        "{}\nthe site publishes: {}",
        offenders.join("\n"),
        routes.into_iter().collect::<Vec<_>>().join(", ")
    );
}

#[test]
fn every_conf_snippet_passes_afkd_validate() {
    // The real binary is the oracle, over every published page rather than
    // `llms.txt` alone: each snippet is seeded as a controlled `$HOME`'s default config —
    // bare when it carries no directive, inside the named harness when it does — and
    // validated on its own.
    let mut sketches: Vec<String> = Vec::new();
    for (page, doc, floor, seed) in SNIPPET_PAGES {
        let snippets = conf_snippets(page, doc).unwrap_or_else(|err| panic!("{err}"));
        assert!(
            snippets.len() >= *floor,
            "{page} has only {} `conf` snippets; it is supposed to carry at least {floor}, so \
             this test cannot pass vacuously against a page that lost its examples",
            snippets.len()
        );
        for snippet in snippets {
            if snippet.shape == Shape::Sketch {
                sketches.push(format!("{page}:{}", snippet.line));
                continue;
            }
            if snippet.each {
                let alternatives = each_alternatives(&snippet.body)
                    .unwrap_or_else(|err| panic!("{page}:{}: {err}", snippet.line));
                for (offset, alternative) in alternatives {
                    let at = format!(
                        "{page}:{} (one alternative of the `each` fence at :{})",
                        snippet.line + offset + 1,
                        snippet.line
                    );
                    let text = wrapped(snippet.shape, &alternative);
                    validate_snippet(&at, snippet.shape, &alternative, &text, *seed);
                }
            } else {
                let at = format!("{page}:{}", snippet.line);
                let text = wrapped(snippet.shape, &snippet.body);
                validate_snippet(&at, snippet.shape, &snippet.body, &text, *seed);
            }
        }
    }
    // …and `sketch` stays the two grammar productions it was granted for, corpus-wide.
    assert!(
        sketches.len() <= MAX_SKETCH_BLOCKS,
        "{} blocks are marked `sketch`, over the cap of {MAX_SKETCH_BLOCKS} — an unvalidated \
         doc snippet is an explicit decision, so raise the cap on purpose or give the block a \
         harness:\n  {}",
        sketches.len(),
        sketches.join("\n  ")
    );
}

/// The six reference shapes the define-before-use guard recognizes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RefShape {
    RunAgent,
    RunWorkflow,
    InSandbox,
    /// The whole-service `sandbox NAME` **property** — an indented two-token line, as
    /// opposed to the flush-left `sandbox NAME { … }` definition.
    SandboxProperty,
    /// `afkd_stop`/`afkd_start`/`afkd_restart`/`afkd_trigger NAME`.
    ServiceControl,
    /// The whole-service `queue NAME { priority … }?` **property** — indented, as opposed
    /// to the flush-left bodyless `queue NAME` declaration.
    QueueProperty,
}

impl RefShape {
    const ALL: &'static [RefShape] = &[
        RefShape::RunAgent,
        RefShape::RunWorkflow,
        RefShape::InSandbox,
        RefShape::SandboxProperty,
        RefShape::ServiceControl,
        RefShape::QueueProperty,
    ];
}

/// Cut `line` at the first `#` that is not inside a `"…"` string, so a trailing comment
/// never reads as config — a fence that *explains* `in_sandbox` in a comment must not
/// register a reference to it.
fn strip_comment(line: &str) -> &str {
    let mut in_string = false;
    for (index, ch) in line.char_indices() {
        match ch {
            '"' => in_string = !in_string,
            '#' if !in_string => return &line[..index],
            _ => {}
        }
    }
    line
}

/// The config text of `source` as `(1-based line number, code)` pairs: comments stripped,
/// and every line of a `"""…"""` block string dropped entirely — an agent prompt is prose
/// and must never be mistaken for config. A line whose `"""` count is **odd** opens or
/// closes such a block and contributes nothing; a single-line `prompt """…"""` has an even
/// count and is scanned, which is harmless and far cheaper than a character-level
/// block-string scanner.
fn config_code_lines(source: &str) -> Vec<(usize, &str)> {
    let mut inside_block_string = false;
    let mut code = Vec::new();
    for (index, line) in source.lines().enumerate() {
        if line.matches("\"\"\"").count() % 2 == 1 {
            inside_block_string = !inside_block_string;
            continue;
        }
        if !inside_block_string {
            code.push((index + 1, strip_comment(line)));
        }
    }
    code
}

/// The name a flush-left `agent|workflow|sandbox|service NAME {` — or
/// `queue NAME [{ … }]` — line defines, if the line is one. Flush-left is exactly what
/// separates the `sandbox repo-only { … }` **definition** from the indented whole-service
/// `sandbox repo-only` **property**, and the same for `queue`.
fn definition(code: &str) -> Option<&str> {
    if code.starts_with(char::is_whitespace) {
        return None;
    }
    let mut tokens = code.split_whitespace();
    let kind = tokens.next()?;
    // The one definition kind whose block is **optional**: `queue NAME` on its own line,
    // or `queue NAME { parallelism N }`. The brace-requiring path below would return
    // `None` for the bodyless spelling.
    if kind == "queue" {
        let name = tokens.next()?;
        let (name, glued) = match name.split_once('{') {
            Some((name, _)) => (name, true),
            None => (name, false),
        };
        if name.is_empty() {
            return None;
        }
        return (glued || matches!(tokens.next(), None | Some("{"))).then_some(name);
    }
    if !matches!(kind, "agent" | "workflow" | "sandbox" | "service") {
        return None;
    }
    let name = tokens.next()?;
    match name.strip_suffix('{') {
        // `agent coder{` — the brace glued to the name.
        Some(name) => (!name.is_empty()).then_some(name),
        None => (tokens.next() == Some("{")).then_some(name),
    }
}

/// Every name `code` references, with the shape it was written in.
fn references(code: &str) -> Vec<(RefShape, &str)> {
    let tokens: Vec<&str> = code.split_whitespace().collect();
    // The whole-service property: an indented line whose only tokens are `sandbox` and the
    // policy name. `split_whitespace` absorbs a run of spaces between the two.
    if code.starts_with(char::is_whitespace) && tokens.len() == 2 && tokens[0] == "sandbox" {
        return vec![(RefShape::SandboxProperty, tokens[1])];
    }
    // The whole-service `queue NAME` property: an indented line whose FIRST token is
    // `queue`, with the lane name second. Unlike `sandbox`, the line may carry an
    // optional same-line `{ priority … }` bag, so the token count is not pinned — the
    // name is simply the second token, brace-trimmed.
    if code.starts_with(char::is_whitespace) && tokens.first() == Some(&"queue") {
        if let Some(name) = tokens.get(1).map(|t| t.trim_matches(['{', '}'])) {
            if !name.is_empty() {
                return vec![(RefShape::QueueProperty, name)];
            }
        }
    }
    let mut found = Vec::new();
    for pair in tokens.windows(2) {
        let shape = match pair[0] {
            "run_agent" => RefShape::RunAgent,
            "run_workflow" => RefShape::RunWorkflow,
            "in_sandbox" => RefShape::InSandbox,
            "afkd_stop" | "afkd_start" | "afkd_restart" | "afkd_trigger" => {
                RefShape::ServiceControl
            }
            _ => continue,
        };
        // `run_agent coder {` and `run { run_workflow ship_task }` both put the brace in
        // its own token, but trim either side defensively — a name can carry neither.
        let name = pair[1].trim_matches(['{', '}']);
        // `afkd_stop self` names the running service, not a declaration.
        if !name.is_empty() && name != "self" {
            found.push((shape, name));
        }
    }
    found
}

/// What [`scan_define_before_use`] found in one fence body.
#[derive(Default)]
struct DefineBeforeUse {
    /// One `(reference line, name, definition line)` per reference that names something
    /// declared *lower* in the same body.
    violations: Vec<(usize, String, usize)>,
    /// How many references of each shape resolved to a name this body defines, in
    /// [`RefShape::ALL`] order.
    resolved: Vec<(RefShape, usize)>,
}

/// Scan one fence body for references that precede their definition. Lines are 1-based
/// **within the body**, so the caller adds the fence's own line to report a file line (a
/// body's first line is the opening fence + 1).
///
/// A reference to a name the body does not define is ignored: a fence is read on its own,
/// and a name it never shows is illustrative rather than out of order.
fn scan_define_before_use(source: &str) -> DefineBeforeUse {
    let code = config_code_lines(source);

    // Keep the FIRST line a name is defined at; a definition line can never also match a
    // reference shape, so the two passes need no interlock.
    let mut defined: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
    for &(line, text) in &code {
        if let Some(name) = definition(text) {
            defined.entry(name).or_insert(line);
        }
    }

    let mut found = DefineBeforeUse {
        resolved: RefShape::ALL.iter().map(|&shape| (shape, 0)).collect(),
        ..Default::default()
    };
    for &(line, text) in &code {
        for (shape, name) in references(text) {
            let Some(&declared) = defined.get(name) else {
                continue;
            };
            let tally = found
                .resolved
                .iter_mut()
                .find(|(s, _)| *s == shape)
                .expect("every shape is tallied");
            tally.1 += 1;
            if declared > line {
                found.violations.push((line, name.to_string(), declared));
            }
        }
    }
    found
}

/// How many same-fence references `llms.txt` must resolve for this guard to mean anything.
/// Ten today; the floor sits below that rather than at one-of-each shape because several
/// shapes appear exactly once in the fences, and a routine doc edit should not red the
/// guard — the corpus guard in `crates/app/src/lib.rs` carries the per-shape floor.
const MIN_RESOLVED_SNIPPET_REFS: usize = 8;

#[test]
fn every_conf_snippet_defines_a_name_before_it_uses_it() {
    // The sibling of `every_shipped_example_defines_a_name_before_it_uses_it`: `llms.txt`
    // is served verbatim at afkd.sh/llms.txt, so a fence that calls a name defined further
    // down is what a model ingests. Scoped per fence — a name defined in one is invisible
    // to another — and on source text, because the whole point is what a reader meets
    // first.
    let snippets = conf_snippets("llms.txt", LLMS_TXT).unwrap_or_else(|err| panic!("{err}"));
    let mut violations = Vec::new();
    let mut resolved = 0;
    for snippet in &snippets {
        let found = scan_define_before_use(&snippet.body);
        for (line, name, declared) in found.violations {
            violations.push(format!(
                "  llms.txt:{} uses `{name}`, defined below at :{} (the `conf` fence at :{})",
                snippet.line + line,
                snippet.line + declared,
                snippet.line
            ));
        }
        resolved += found.resolved.iter().map(|(_, count)| count).sum::<usize>();
    }

    assert!(
        violations.is_empty(),
        "every `conf` fence must define a name above its first use; move the definition \
         up:\n{}",
        violations.join("\n")
    );
    assert!(
        resolved >= MIN_RESOLVED_SNIPPET_REFS,
        "the scan resolved only {resolved} same-fence references across {} fences, under the \
         floor of {MIN_RESOLVED_SNIPPET_REFS} — the matcher has gone blind, so this test is \
         passing over nothing",
        snippets.len()
    );
}

/// A config written to break the define-before-use scanner: a comment that *names* two
/// reference shapes, a multi-line `"""` prompt that does the same, a unicode path carrying
/// a `#` inside its string, the two-space `sandbox  NAME` property the sandbox gallery
/// really writes, a `queue NAME { … }` reference whose same-line bag must not read as the
/// name, an `afkd_stop self` (which names no declaration), a `run_agent` borrowed from an
/// `include`, and exactly one genuine violation. Every one of the six shapes appears
/// exactly once, so the fixture also pins the tally.
///
/// The same text, byte-for-byte, is the fixture of
/// `crates/app/src/lib.rs`'s `DEFINE_BEFORE_USE_FIXTURE`. The two scanners are deliberate
/// copies (no shared test util, and neither crate should depend on the other's test tree),
/// so this fixture is what keeps them honest: both must report the same single violation
/// at the same lines and the same one-of-each tally, and a copy that drifts reds on its
/// own side.
const DEFINE_BEFORE_USE_FIXTURE: &str = r#"# Adversarial fixture for the define-before-use scan.

agent scribe {
  worker claude { model opus }
}

sandbox repo-only {
  network    none
  read_write "/srv/données/#cache"   # a `#` inside the string, then a real comment
}

workflow ship_task {
  in_sandbox repo-only {
    run_agent scribe {
      prompt """
        Prose, never config: do not run_agent nightwatch or in_sandbox scratch-only here,
        even though both are declared further down. Wide, and unicode — 世界 ✓.
      """
    }
    # `planner` comes from an include, so the scan has nothing to order it against.
    run_agent planner { prompt """Plan the work; write no code yet.""" }
  }
}

service watchdog {
  work_dir "/srv/web"
  sandbox  repo-only   # sugar: wraps each body in in_sandbox repo-only, not in_sandbox scratch-only
  trigger interval { every 10m }
  run {
    run_workflow ship_task
    afkd_stop    self               # `self` is the running service, not a declaration
    afkd_restart api_server         # …but this one is declared BELOW: the violation
  }
}

service api_server {
  trigger interval { every 30s }
  run { run_cmd "curl -fsS http://localhost:8080/health" }
}

agent nightwatch {
  worker claude { model sonnet }
}

sandbox scratch-only {
  network    none
  read_write "/tmp/scratch"
}

queue 媒体-heavy

service ingest {
  work_dir "/srv/média"
  queue    媒体-heavy { priority high }   # a run of spaces, then the same-line bag
  trigger interval { every 5m }
  run { run_cmd "./ingest.sh" }
}
"#;

#[test]
fn the_define_before_use_scan_reports_the_one_violation_in_an_adversarial_fence() {
    // The guard above is a positive over fences that are now clean, so on its own it
    // cannot show the scan still REPORTS anything. This drives the negative — and every
    // trap that would make a lazier matcher either miss the real violation or invent a
    // fake one. Line numbers are body-relative, exactly as the guard consumes them.
    let found = scan_define_before_use(DEFINE_BEFORE_USE_FIXTURE);

    assert_eq!(
        found.violations,
        [(32, "api_server".to_string(), 36)],
        "exactly one violation, named with both line numbers: `afkd_restart api_server` at \
         :32 against `service api_server` at :36. Anything else means the comment on :27 or \
         the `\"\"\"` prompt on :15-18 leaked into the scan, or the include-borrowed \
         `run_agent planner` on :21 resolved."
    );

    // One of each shape, so no arm is silently dead — and `planner` (line 21,
    // include-borrowed) and `self` are both absent from the tally.
    assert_eq!(
        found.resolved,
        [
            (RefShape::RunAgent, 1),
            (RefShape::RunWorkflow, 1),
            (RefShape::InSandbox, 1),
            (RefShape::SandboxProperty, 1),
            (RefShape::ServiceControl, 1),
            (RefShape::QueueProperty, 1),
        ]
    );

    // The fixture is a real config, not a lookalike: the same binary that validates every
    // fence accepts it, so the scan reads what afkd would load.
    let text = DEFINE_BEFORE_USE_FIXTURE.replace("run_agent planner", "run_agent scribe");
    let dir = dir_with_config(&text);
    let out = run_subcommand(dir.path(), "validate");
    assert_eq!(
        out.status.code(),
        Some(0),
        "the fixture must be a config afkd validates:\n{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn every_snippet_harness_denies_an_unknown_step() {
    // Feed each one a body carrying an unknown step and require a non-zero exit that
    // **names** the step — so the denial is about the block's own content, not the
    // wrapper tripping over itself.
    for shape in ALL_SHAPES {
        let Some(block) = shape.denial_body() else {
            continue; // `sketch` is never validated
        };
        let text = wrapped(*shape, block);
        let dir = dir_with_config(&text);
        std::fs::create_dir_all(config_dir(dir.path()).join("conf.d")).expect("mk the conf.d dir");
        // A moment's wrapper names the plugin kind its page seeds, so the probe plants it too.
        if matches!(shape, Shape::Moment) {
            seed_configuration_plugins(dir.path());
        }
        let out = run_subcommand(dir.path(), "validate");
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_ne!(
            out.status.code(),
            Some(0),
            "the {shape:?} harness accepted an unknown step — it is not reaching the \
             parser:\n--- validated ---\n{text}--- afkd validate ---\n{combined}"
        );
        assert!(
            combined.contains("frobnicate"),
            "the {shape:?} harness denied for its own reasons, not the block's:\n{combined}"
        );
    }
}

#[test]
fn a_partial_fence_gets_frame_definitions_but_a_complete_one_does_not() {
    // A step reference resolves at load, so a **partial** fence's frame brings the
    // definitions the fragment names — otherwise every reference-carrying reference
    // block would have to grow a definition it is not about. Both halves in one test,
    // so the synthesis cannot silently widen to the fences meant to stand alone.
    // Realistic body: multi-line, one reference of each resolving kind, a multi-line
    // block prompt (which the scanner must not read as config), a non-ASCII name, a
    // name that is also a *word* in a comment, and a repeat of a name already framed.
    let partial = "run_agent reviewer {\n  prompt \"\"\"Review the diff.\n  \
                   Then in_sandbox nothing — this is prose.\n  \"\"\"\n  \
                   worker { effort max }\n}\n\
                   run_workflow 後処理            # the cleanup pass\n\
                   in_sandbox repo_only { run_cmd \"cargo test\" }\n\
                   run_agent reviewer { prompt \"again\" }\n";
    let text = wrapped(Shape::Steps, partial);
    // One definition per distinct name, no duplicate for the repeated agent — and the
    // prompt's prose never became a `sandbox nothing`.
    let defined: Vec<&str> = text
        .lines()
        .filter(|l| definition(l).is_some())
        .map(|l| l.trim())
        .collect();
    assert_eq!(
        defined,
        [
            "agent \"reviewer\" { worker claude { } }",
            "workflow \"後処理\" { run_cmd \"true\" }",
            "sandbox \"repo_only\" { network none }",
            // …then the wrapper the frame already synthesized.
            "service doc {",
        ],
    );
    let dir = dir_with_config(&text);
    std::fs::create_dir_all(config_dir(dir.path()).join("conf.d")).expect("mk the conf.d dir");
    let out = run_subcommand(dir.path(), "validate");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "the partial frame must define what the fragment references:\n--- validated \
         ---\n{text}--- afkd validate ---\n{combined}"
    );

    // The same references inside a complete fence get nothing — the fence stands alone.
    let complete = "service doc {\n  trigger none\n  run { run_agent ghost { prompt \"p\" } }\n}\n";
    let text = wrapped(Shape::Complete, complete);
    assert_eq!(
        text, complete,
        "a complete fence is validated byte-for-byte"
    );
    let dir = dir_with_config(&text);
    std::fs::create_dir_all(config_dir(dir.path()).join("conf.d")).expect("mk the conf.d dir");
    let out = run_subcommand(dir.path(), "validate");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_ne!(out.status.code(), Some(0), "{combined}");
    assert!(combined.contains("ghost"), "{combined}");
}

/// A page whose fences exercise what a real manual throws at the scanner: a complete
/// config that is multi-line, unicode-bearing, over-wide and blank-line-carrying; an
/// `each` fence of mutually-exclusive alternatives; a `sketch` of grammar metasyntax; and
/// an empty fence. Deliberately not `foo`/`bar` one-liners — those only re-encode the
/// blind spot the scanner already has.
const SYNTHETIC_PAGE: &str = r#"# A synthetic manual

Prose above the fence, mentioning `trigger` so a token scan has something to chew.

```conf
# a complete config — unicode, a wide line, and a blank line in the middle
const GREETING "héllo — 世界 ✓"
service ingest_from_a_very_long_service_name_that_runs_well_past_eighty_columns {
  trigger interval { every 1h }

  run { run_cmd "echo @{GREETING}" }
}
```

More prose.

<!-- validate: trigger each -->
```conf
trigger interval { every 24h; catch_up yes }
trigger daily    { at "02:00"; catch_up yes }
```

<!-- validate: sketch -->
```conf
map NAME { <key> <atom>… }
```

```conf
```
"#;

/// A one-fence page carrying `directive` immediately above the fence — the fixture the
/// directive-grammar cases vary.
fn page_with_directive(directive: &str) -> String {
    format!("Prose.\n\n{directive}\n```conf\ntrigger interval {{ every 1h }}\n```\n")
}

#[test]
fn the_shape_vocabulary_is_complete() {
    // `ALL_SHAPES` is hand-listed, so it has to stay in step with the enum it mirrors:
    // every spellable shape is in it, `Complete` (which no directive names) is too, and
    // nothing is listed twice. Without this the denial proof could silently stop covering
    // a harness.
    for (name, shape) in NAMED_SHAPES {
        assert!(
            ALL_SHAPES.contains(shape),
            "`{name}` parses to {shape:?}, which ALL_SHAPES omits — its harness would never \
             be proved to deny"
        );
    }
    assert!(ALL_SHAPES.contains(&Shape::Complete));
    let distinct: BTreeSet<String> = ALL_SHAPES.iter().map(|s| format!("{s:?}")).collect();
    assert_eq!(
        distinct.len(),
        ALL_SHAPES.len(),
        "ALL_SHAPES repeats a shape"
    );
}

#[test]
fn a_conf_fence_with_no_directive_is_validated_as_written() {
    // Absence of a directive means "complete config", and the harness
    // hands such a block to the binary byte-for-byte — no reindent, no frame, nothing
    // that could make a broken snippet pass or a working one fail.
    let snippets = conf_snippets("synthetic.md", SYNTHETIC_PAGE).expect("the page scans");
    assert_eq!(
        snippets.len(),
        4,
        "four fences: complete, each, sketch, empty"
    );

    let complete = &snippets[0];
    assert_eq!((complete.shape, complete.each), (Shape::Complete, false));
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

    // The directives above the other fences are read, and never leak into a body.
    assert_eq!(
        (snippets[1].shape, snippets[1].each),
        (Shape::Trigger, true)
    );
    assert_eq!(
        (snippets[2].shape, snippets[2].each),
        (Shape::Sketch, false)
    );
    assert!(
        !snippets[1].body.contains(DIRECTIVE_OPEN) && snippets[1].body.starts_with("trigger "),
        "{:?}",
        snippets[1].body
    );
    // An empty fence is still a block, and still `Complete` — it is validated, not
    // skipped, so a fence that lost its contents cannot hide.
    assert_eq!(
        (snippets[3].shape, snippets[3].body.as_str()),
        (Shape::Complete, "\n")
    );
}

#[test]
fn an_unknown_validate_directive_is_a_hard_failure() {
    // The vocabulary cannot be extended by typo. Each malformed
    // spelling is rejected with a message that says which line and why, rather than being
    // treated as prose and leaving the block silently undirected.
    for (directive, needle) in [
        (
            "<!-- validate: frobnicate -->",
            "unknown validate directive",
        ),
        ("<!-- validate: sketch each -->", "`sketch` is skipped"),
        ("<!-- validate: -->", "no shape and no `each`"),
        ("<!-- validate: trigger", "does not close with `-->`"),
        ("<!-- validate: each trigger -->", "more words than"),
        ("<!-- validate: trigger run each -->", "more words than"),
    ] {
        let Err(err) = conf_snippets("synthetic.md", &page_with_directive(directive)) else {
            panic!("{directive} must be rejected, not read as prose");
        };
        assert!(
            err.contains("synthetic.md:3") && err.contains(needle),
            "{directive} was rejected with the wrong message: {err}"
        );
    }
    // …and the three legal spellings are accepted, so the rejection is not blanket.
    for (directive, want) in [
        ("<!-- validate: trigger -->", (Shape::Trigger, false)),
        ("<!-- validate: trigger each -->", (Shape::Trigger, true)),
        ("<!-- validate: each -->", (Shape::Complete, true)),
    ] {
        let snippets =
            conf_snippets("synthetic.md", &page_with_directive(directive)).expect("legal");
        assert_eq!((snippets[0].shape, snippets[0].each), want, "{directive}");
    }
}

#[test]
fn a_validate_directive_not_above_a_conf_fence_is_a_hard_failure() {
    // A mistyped fence must not leave a directive silently governing
    // nothing. Anything but a ```conf fence on the very next line is an orphan — prose, a
    // blank line, a differently-fenced block, a second directive, or end of file.
    let fence = "```conf\ntrigger interval { every 1h }\n```\n";
    for (tail, case) in [
        ("Prose in between.\n<FENCE>", "prose"),
        ("\n<FENCE>", "a blank line"),
        (
            "```text\ntrigger <kind> { … }\n```\n<FENCE>",
            "a text fence",
        ),
        ("<!-- validate: run -->\n<FENCE>", "a second directive"),
        ("", "end of file"),
    ] {
        let page = format!(
            "Prose.\n\n<!-- validate: trigger -->\n{}",
            tail.replace("<FENCE>", fence)
        );
        let Err(err) = conf_snippets("synthetic.md", &page) else {
            panic!("a directive followed by {case} must be rejected");
        };
        assert!(
            err.contains("synthetic.md:3") && err.contains("must sit immediately above"),
            "followed by {case}: {err}"
        );
    }
}

#[test]
fn an_each_fence_with_an_unbalanced_line_is_a_hard_failure() {
    // `each` splits on lines, which is sound only while every alternative is one
    // line — so a fence whose lines are halves of a multi-line alternative fails rather
    // than being split into fragments the binary would reject for the wrong reason.
    let split = "service a {\n  trigger none run { run_cmd \"true\" }\n}\n";
    let Err(err) = each_alternatives(split) else {
        panic!("a multi-line alternative must be rejected, not split into fragments");
    };
    assert!(
        err.contains("not brace-balanced") && err.contains("line 1"),
        "{err}"
    );

    // …and the real corpus's `each` fences do split, into the alternatives they mean:
    // the four `catch_up` spellings and the two ways to write `trigger none`.
    let counts: Vec<usize> = conf_snippets("docs/configuration.md", CONFIGURATION_MD)
        .expect("the manual scans")
        .iter()
        .filter(|s| s.each)
        .map(|s| {
            each_alternatives(&s.body)
                .unwrap_or_else(|err| panic!("docs/configuration.md:{}: {err}", s.line))
                .len()
        })
        .collect();
    assert_eq!(
        counts,
        vec![4, 2],
        "the manual's `each` fences are the four `catch_up` one-liners and the two \
         `trigger none` spellings"
    );
}

#[test]
fn a_failing_snippet_names_its_page_line_and_the_wrapped_text() {
    // The failure message is the only place a reader learns *which* block broke and
    // *what* the binary actually saw — and it appears only when something is already
    // failing, so it is built as a pure formatter and asserted here rather than hoped for.
    let block = "trigger interval { every 24h; catch_up yes }\n";
    let text = wrapped(Shape::Trigger, block);
    let message = snippet_failure(
        "docs/configuration.md:649",
        Shape::Trigger,
        block,
        &text,
        "✗ afkd.conf:1  something went wrong\n",
    );
    assert!(
        message.contains("docs/configuration.md:649"),
        "the message names the block's own fence line: {message}"
    );
    assert!(
        !message.contains("afkd.conf:649"),
        "and never the wrapped line the harness shifts: {message}"
    );
    assert!(message.contains("Trigger"), "{message}");
    assert!(message.contains(block), "the raw block is shown: {message}");
    assert!(
        message.contains(&text) && text.contains("service doc {"),
        "the exact text handed to the binary is shown: {message}"
    );
    assert!(message.contains("something went wrong"), "{message}");
}

#[test]
fn every_parser_key_is_documented() {
    // A backtick span, not a bare substring: weak names (`run`, `env`, `at`) would
    // otherwise be satisfied by prose accident, and the point is to force the author
    // to actually list the key. Both manuals accumulate into one `missing`, so a
    // single run reports every gap in both.
    let mut missing: Vec<String> = Vec::new();
    for (name, text) in MANUALS {
        let documented: BTreeSet<String> = prose_lines(text)
            .into_iter()
            .flat_map(|(_, line)| inline_code_tokens(line))
            .collect();
        for (source, keys) in KEY_INVENTORY {
            for key in *keys {
                if !documented.contains(*key) {
                    missing.push(format!("{name}: `{key}` ({source})"));
                }
            }
        }
    }
    assert!(
        missing.is_empty(),
        "a manual documents no such key — add each as a `backticked` span in prose \
         or a table, in the file named:\n  {}",
        missing.join("\n  ")
    );
}

#[test]
fn every_documented_key_exists_in_the_parser() {
    // Closes the universe over each doc: this is the test that catches a key living
    // only in a table (`auto_start` for `autostart`, forge `remove_label` for
    // `label_remove`), which no snippet contains and the inventory cannot see.
    let known = inventory();
    let mut strays: Vec<String> = Vec::new();
    for (name, doc) in MANUALS {
        for (line, text) in prose_lines(doc) {
            for tok in inline_code_tokens(text) {
                if !known.contains(tok.as_str()) && !NON_KEY_TOKENS.contains(&tok.as_str()) {
                    strays.push(format!("{name}:{line}: `{tok}`"));
                }
            }
        }
    }
    assert!(
        strays.is_empty(),
        "a manual backticks a lowercase token that is neither a parser key nor an \
         allowlisted non-key. Either it is a typo, or add it to NON_KEY_TOKENS on \
         purpose:\n  {}",
        strays.join("\n  ")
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

#[test]
fn readme_points_at_llms_txt() {
    // A human finds the file from the front door, and the pointer is one line.
    let hits = README.lines().filter(|l| l.contains("llms.txt")).count();
    assert_eq!(hits, 1, "README.md must name llms.txt on exactly one line");
}

#[test]
fn readme_names_the_official_site() {
    // A lower bound rather than a count: the placement is prose, and a second
    // mention later is not drift. The site is afkd.sh, so no reader-facing file may
    // point at afkd.ai.
    let hits = README
        .lines()
        .filter(|l| l.contains("https://afkd.sh"))
        .count();
    assert!(
        hits >= 1,
        "README.md must name https://afkd.sh — the `## The site` section"
    );
    assert!(
        !README.contains("afkd.ai"),
        "README.md must not name the afkd.ai domain"
    );
    assert!(
        !LLMS_TXT.contains("afkd.ai"),
        "llms.txt must not name the afkd.ai domain"
    );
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
    NUMBER_WORDS
        .iter()
        .find(|(k, _)| *k == n)
        .map(|(_, word)| *word)
        .unwrap_or_else(|| panic!("no word for {n} in NUMBER_WORDS — extend the table"))
}

/// `word` with a capital first letter, for a claim that opens a sentence.
fn capitalized(word: &str) -> String {
    let mut chars = word.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// The gallery lessons: `NN-*.conf` entries **directly** under `examples/gallery/`.
/// `shared-agents.conf` fails the digit test.
fn gallery_lessons() -> usize {
    gallery_lesson_numbers().len()
}

/// The `NN` prefix of every [`gallery_lessons`] entry, ascending. The numbering has gaps
/// where a lesson left the gallery rather than being renumbered, so the range a reader is
/// told is read off the first and last of these, never assumed to start at `01`.
fn gallery_lesson_numbers() -> Vec<u32> {
    let dir = PathBuf::from(REPO_ROOT).join("examples/gallery");
    let mut numbers: Vec<u32> = std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", dir.display()))
        .map(|entry| entry.expect("dir entry"))
        .filter(|entry| entry.path().is_file())
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let bytes = name.as_bytes();
            let lesson = name.ends_with(".conf")
                && bytes.len() > 3
                && bytes[0].is_ascii_digit()
                && bytes[1].is_ascii_digit()
                && bytes[2] == b'-';
            lesson.then(|| name[..2].parse().expect("two digits"))
        })
        .collect();
    numbers.sort_unstable();
    numbers
}

/// The product crates, plus the 1-based lines the `members` list opens and closes on — the
/// range the README cites, derived rather than retyped. `crates/xtask` is dev tooling,
/// outside the product DAG, so it is not a product crate.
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
            names.push(name.to_string());
        }
    }
    assert!(
        first > 0 && last > first,
        "Cargo.toml has no `members = [ … ]` list to count product crates from"
    );
    (names, first, last)
}

/// Every file under `dir` whose text carries `#[test]`, recursively — the walk the README's
/// test-file claim is a floor for. It gets its own walker rather than reusing
/// [`sweepable_files`]: that one skips [`SWEEP_EXEMPT`], which carves out *this* file, and
/// this file carries tests, so it would undercount by one and drift with the exempt list.
fn test_files(dir: &std::path::Path) -> usize {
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

    // One band says this: the `## What afkd is` paragraph that points a reader at the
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
        "README.md counts the gallery in one band — the `## What afkd is` paragraph that \
         points at `examples/gallery/` — but {} line(s) say \"focused, single-feature\"",
        bands.len()
    );

    for at in bands {
        // The clause wraps over at most four lines in either band.
        let band = lines[at..(at + 4).min(lines.len())].join(" ");
        assert!(
            band.contains(&format!("{n} focused, single-feature")),
            "README.md:{} claims a gallery size the checkout does not hold — \
             `examples/gallery/` holds {n} `NN-*.conf` lessons, and the band reads {:?}",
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
        for fragment in ["shared-agents.conf", "conf.d/"] {
            assert!(
                band.contains(fragment),
                "README.md:{} must name `{fragment}` for what it is: it sits in \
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
fn the_readme_counts_the_product_crates_the_workspace_members_list_holds() {
    let (members, first, last) = product_crates();
    let n = members.len();
    let word = number_word(n);

    let claims: Vec<&str> = README
        .lines()
        .filter(|line| line.contains("product crates"))
        .collect();
    assert_eq!(
        claims.len(),
        2,
        "README.md claims the crate count twice — the `## The workspace` heading and the \
         paragraph under it — but {} line(s) say \"product crates\"",
        claims.len()
    );
    let heading = claims
        .iter()
        .find(|line| line.starts_with("## "))
        .expect("README.md must claim the crate count in a `## ` heading");
    assert!(
        heading.contains(&format!("{n} product crates")),
        "README.md's heading reads {heading:?}; Cargo.toml's members list (lines \
         {first}-{last}, minus `xtask`) holds {n} product crates"
    );
    let prose = claims
        .iter()
        .find(|line| !line.starts_with("## "))
        .expect("README.md must claim the crate count in prose too");
    assert!(
        prose.contains(&format!("{} product crates", capitalized(word))),
        "README.md's prose reads {prose:?}; Cargo.toml's members list (lines {first}-{last}, \
         minus `xtask`) holds {n} product crates, so it must open \"{} product crates\"",
        capitalized(word)
    );

    // Every citation of the members list, label and link target both, derived from the
    // manifest — the README cites it twice, from two sections, and they cannot disagree.
    let citation = format!("`Cargo.toml:{first}-{last}`");
    let cited: Vec<&str> = README
        .lines()
        .filter(|line| line.contains("`Cargo.toml:"))
        .collect();
    assert!(
        !cited.is_empty(),
        "README.md must cite the members list as {citation} — that is where `members = [` \
         opens and `]` closes in Cargo.toml"
    );
    for line in cited {
        assert!(
            line.contains(&citation),
            "README.md cites the members list as {:?}, but `members = [` opens at line \
             {first} and `]` closes at line {last} — every citation must read {citation}",
            line.trim()
        );
        assert!(
            line.contains(&format!("(Cargo.toml#L{first})")),
            "README.md's members-list link must target Cargo.toml#L{first}, the \
             `members = [` line; the citation reads {:?}",
            line.trim()
        );
    }

    // And the picture draws every one of them: this is what catches a crate added to the
    // workspace and never wired into the graph.
    let mut fences = README.split("```mermaid").skip(1);
    let fence = fences
        .next()
        .expect("README.md must draw the workspace as a ```mermaid graph");
    assert!(
        fences.next().is_none(),
        "README.md must hold exactly one ```mermaid fence — the workspace graph"
    );
    let graph = fence.split("\n```").next().unwrap_or_default();
    for name in &members {
        assert!(
            graph.contains(&format!("[{name}]")),
            "README.md's workspace graph draws no `[{name}]` node, but Cargo.toml's members \
             list holds `crates/{name}` — all {n} product crates belong in the picture"
        );
    }
}

#[test]
fn the_readme_test_file_claim_is_a_floor_the_checkout_beats() {
    /// How far the checkout may run ahead of the claimed floor before the floor is stale.
    const SLACK: usize = 25;
    const CLAIM: &str = "+ test files across the workspace";

    let actual = test_files(&PathBuf::from(REPO_ROOT).join("crates"));
    let claims: Vec<&str> = README.lines().filter(|line| line.contains(CLAIM)).collect();
    assert_eq!(
        claims.len(),
        1,
        "README.md must claim the test-file floor on exactly one line (`NNN{CLAIM}`), found {}",
        claims.len()
    );
    let claim = claims[0];
    let at = claim.find(CLAIM).expect("the needle just matched");
    let head = &claim[..at];
    let digits = &head[head.trim_end_matches(|c: char| c.is_ascii_digit()).len()..];
    let claimed: usize = digits.parse().unwrap_or_else(|_| {
        panic!("README.md's test-file claim {claim:?} has no number before \"{CLAIM}\"")
    });

    assert!(
        claimed <= actual,
        "README.md claims {claimed}+ test files across the workspace, but `crates/` holds \
         {actual} — the claim has overtaken the checkout"
    );
    assert!(
        actual - claimed < SLACK,
        "README.md's floor of {claimed}+ test files has fallen {} behind the {actual} \
         `crates/` holds — raise it to {}+",
        actual - claimed,
        actual / 10 * 10
    );
    assert!(
        !README.contains("grep -rl"),
        "README.md must not print a hand-run count command beside the claim — a receipt \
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

/// Every `afkd …` invocation a page writes **in code voice** — a fenced line whose first
/// word is exactly `afkd`, or an inline span that starts one. Prose is deliberately out of
/// scope: "afkd runs it", "afkd supervises the rest" and "afkd is a supervisor" are English
/// sentences, not command claims, and a scrape that could not tell them apart would have to
/// allowlist half the dictionary.
fn afkd_invocations(doc: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let mut in_fence = false;
    for (idx, line) in doc.lines().enumerate() {
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            let text = line.trim();
            if text == "afkd" || text.starts_with("afkd ") {
                out.push((idx + 1, text.to_string()));
            }
        } else {
            for span in inline_code_spans(line) {
                if span == "afkd" || span.starts_with("afkd ") {
                    out.push((idx + 1, span.to_string()));
                }
            }
        }
    }
    out
}

/// The command word of an `afkd …` invocation, or `None` when it names none.
///
/// `None` is the right answer for three real shapes: a bare `` `afkd` ``, the implicit
/// run's `afkd [PATH]` (whose second word is metasyntax, not a command), and a console
/// transcript's `afkd 0.2.0 · ● Running …` header. So the word is kept only when it is
/// wholly `[a-z][a-z-]*` — which also rejects the `./validate` escape hatch and a
/// positional such as `build_docs/260822-165218`.
fn command_word(invocation: &str) -> Option<&str> {
    let word = invocation.split_whitespace().nth(1)?;
    let mut chars = word.chars();
    let head_ok = matches!(chars.next(), Some(c) if c.is_ascii_lowercase());
    (head_ok && chars.all(|c| c.is_ascii_lowercase() || c == '-')).then_some(word)
}

/// The command words the **binary's own** `--help` lists, read out of its `COMMANDS`
/// section — the same left-column-of-the-row idiom `render.rs`'s unit tests use. Anchored
/// on the header *line*, since the `USAGE` block above points at the section by name.
fn help_command_words(help: &str) -> BTreeSet<String> {
    let section = help
        .split("\nCOMMANDS\n")
        .nth(1)
        .and_then(|s| s.split("\nOPTIONS\n").next())
        .expect("the help screen has a COMMANDS section");
    section
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .map(str::to_string)
        .collect()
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
                    out.insert(stem.to_string());
                }
            }
        }
    }
    out
}

/// A `-x` / `--flag` token: one or two leading dashes, then a letter, then letters,
/// digits and inner dashes (so `--log-format` and `unpack-skills` are told apart by the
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
        .to_string()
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

#[test]
fn both_pages_show_the_same_run_tree_and_it_is_the_renderer_s_own_width() {
    // `docs/concepts.md` ("a run is a tree") and `docs/cli.md` (`afkd trace`'s output)
    // illustrate the *same* artifact, so the two must be one capture rather than two hand
    // copies that drift apart. Byte parity over the whole block, plus the property that
    // makes it a real dump: `render_run_tree` lays out to a fixed width, so every rail
    // lands on the same column and a retyped or re-flowed copy cannot survive.
    let of = |name: &str, doc: &str| {
        fenced_block_containing(doc, "text", "in_parallel")
            .unwrap_or_else(|| panic!("{name} shows no `text` run tree"))
    };
    let cli = of("docs/cli.md", CLI_MD);
    let concepts = of("docs/concepts.md", CONCEPTS_MD);
    assert_eq!(
        cli, concepts,
        "the run tree on docs/cli.md and docs/concepts.md have drifted — they are one \
         `afkd trace` capture, not two transcriptions"
    );
    let width = afkd_app::TRACE_RENDER_WIDTH;
    for line in cli.lines() {
        // Terminal columns, not chars: the tree's glyphs carry a zero-width VS15 and one
        // of them (`🌀`) is double-width, so a `chars().count()` would call this ragged.
        let columns = unicode_width::UnicodeWidthStr::width(line);
        assert_eq!(
            columns, width,
            "a run-tree line lays out to {columns} columns, not the renderer's {width} — \
             the block was re-flowed by hand:\n{line}"
        );
    }
}

#[test]
fn the_readme_reprints_the_install_lines_the_first_config_and_the_dashboard_frame_verbatim() {
    // So the README holds a copy, and this is the keeper that makes it a copy rather than a
    // paraphrase — a refreshed capture that lands on one page alone reddens here.
    for (lang, needle, canon, canon_doc) in [
        (
            "sh",
            "cargo install",
            "docs/getting-started.md",
            GETTING_STARTED_MD,
        ),
        (
            "conf",
            "service weekly_bump",
            "docs/concepts.md",
            CONCEPTS_MD,
        ),
        ("text", "Next Run", "docs/cli.md", CLI_MD),
    ] {
        let of = |name: &str, doc: &str| {
            fenced_block_containing(doc, lang, needle)
                .unwrap_or_else(|| panic!("{name} holds no ```{lang} block containing {needle:?}"))
        };
        let readme = of("README.md", README);
        let canonical = of(canon, canon_doc);
        // Non-vacuity: an empty fence or a one-liner would satisfy the equality below while
        // proving nothing. The floor is a constant rather than the canonical block's own
        // length, which would make it tautological — `docs/getting-started.md`'s install is
        // six lines (four commands, each `cargo install` onward preceded by its own comment
        // line), so every row clears the floor with room; it is a floor and not the datum,
        // and raising it to whatever the blocks happen to measure is what would make it
        // tautological.
        assert!(
            readme.lines().count() >= 4,
            "the README's ```{lang} block containing {needle:?} folds to {} line(s) — it is \
             not the block {canon} owns:\n{readme}",
            readme.lines().count()
        );
        assert_eq!(
            readme, canonical,
            "README.md and {canon} have drifted on the ```{lang} block containing {needle:?}; \
             {canon} is canonical and the README reprints it byte for byte, so both move \
             together or neither does"
        );
    }
}

#[test]
fn every_command_word_the_cli_pages_name_is_a_real_command() {
    // The binary is the oracle, exactly as `every_conf_snippet_passes_afkd_validate` uses
    // it for config: scrape what the pages tell an operator to type, and hold it against
    // the `COMMANDS` section the shipped `--help` prints.
    //
    // Two directions, both needed. Per page: no invented word, so `afkd serve` cannot
    // reach the manual. Across the pages: their **union** is the whole command set, so a
    // reference that quietly drops `status` or `unpack-skills` is red too.
    let dir = dir_with_config("service noop { trigger none {}; run { run_cmd \"true\" } }\n");
    let help = run_subcommand_args(dir.path(), &["--help"]);
    assert_eq!(help.status.code(), Some(0), "`afkd --help` exits 0");
    let real = help_command_words(&String::from_utf8_lossy(&help.stdout));
    assert!(
        real.len() >= 6,
        "the help screen lists only {} commands — the scrape is not reaching COMMANDS: {real:?}",
        real.len()
    );

    let mut named: BTreeSet<String> = BTreeSet::new();
    for (name, doc) in CLI_PAGES {
        let invocations = afkd_invocations(doc);
        assert!(
            !invocations.is_empty(),
            "{name} writes no `afkd …` invocation at all — the scrape cannot pass vacuously"
        );
        for (line, invocation) in invocations {
            let Some(word) = command_word(&invocation) else {
                continue;
            };
            assert!(
                real.contains(word),
                "{name}:{line}: `{invocation}` names `{word}`, which is not one of the \
                 binary's commands {real:?}"
            );
            named.insert(word.to_string());
        }
    }
    assert_eq!(
        named,
        real,
        "the CLI pages do not name every command the binary has (missing: {:?})",
        real.difference(&named).collect::<Vec<_>>()
    );
}

#[test]
fn every_option_the_cli_pages_name_is_accepted() {
    // Each option spelling the pages print is handed to the real binary. `--help` routes
    // to the help screen (exit 0) **only** when nothing else was unrecognized, so a flag
    // afkd does not know refuses with exit 2 — which makes this one probe both a green
    // and a red. The trailing `console` feeds `--log-format` its value and is a harmless
    // first positional for everything else. A flag scoped to one command is only accepted
    // beside it, so the probe hands such a flag its owning command word first.
    const COMMAND_SCOPED_FLAGS: &[(&str, &str)] = &[("--abandon", "stop")];
    let dir = dir_with_config("service noop { trigger none {}; run { run_cmd \"true\" } }\n");
    let probe = |flag: &str| {
        let owner = COMMAND_SCOPED_FLAGS
            .iter()
            .find_map(|(scoped, command)| (*scoped == flag).then_some(*command));
        let args: Vec<&str> = ["--help"]
            .into_iter()
            .chain(owner)
            .chain([flag, PROBE_VALUE])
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
    // the command above is what the acceptance rests on, not a flag accepted everywhere.
    for (scoped, _) in COMMAND_SCOPED_FLAGS {
        assert_eq!(
            run_subcommand_args(dir.path(), &["--help", scoped, PROBE_VALUE])
                .status
                .code(),
            Some(2),
            "`{scoped}` without its command must refuse"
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
        "--managed",
        "--abandon",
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
fn the_update_section_resolves_the_two_things_a_bare_update_leaves_open() {
    // `afkd update` has one naming hazard and one behavioural one, and neither is visible
    // to any other property here: the command-word probe sees the *word*, the option probe
    // sees flags, and the exit-code probe sees codes. Both hazards are resolved in prose or
    // nowhere.
    //
    // 1. **A bare `afkd update` updates your plugins, not afkd.** Every reader assumes
    //    otherwise, and afkd's own update is a different thing entirely (a pull and a
    //    rebuild, ADR-0049) — so the section has to say both halves in one place.
    // 2. **What the sweep does with a plugin it must refuse.**
    let section = doc_section(CLI_MD, "### `afkd update [NAME]`");
    assert!(
        section.lines().count() >= 10,
        "the `afkd update` section folds to {} line(s) — the scrape is not reaching it",
        section.lines().count()
    );

    let lower = section.to_lowercase();
    assert!(
        lower.contains("not afkd itself") || lower.contains("not afkd "),
        "the `afkd update` section must say the verb does not update afkd itself:\n{section}"
    );
    assert!(
        lower.contains("plugins"),
        "…and must say what it does update:\n{section}"
    );
    for needle in ["refused", "skipped and named", "still advances", "`1`"] {
        assert!(
            section.contains(needle) || lower.contains(&needle.to_lowercase()),
            "the `afkd update` section does not say what the sweep does with a held \
             plugin — {needle:?} is missing:\n{section}"
        );
    }

    // The two sibling verbs are documented as sections too, so the union the command-word
    // property checks is not being satisfied by a table row alone.
    for heading in ["### `afkd install SOURCE`", "### `afkd uninstall NAME`"] {
        let body = doc_section(CLI_MD, heading);
        assert!(body.lines().count() >= 6, "{heading} has no body:\n{body}");
    }

    // The install path states plainly that it verifies nothing,
    // rather than letting a reader assume it does.
    let install = doc_section(CLI_MD, "### `afkd install SOURCE`").to_lowercase();
    assert!(
        install.contains("no signing") && install.contains("no verification"),
        "the `afkd install` section must say plainly that nothing is verified"
    );
    // …and the two child bounds, so a timeout reads as a stated limit rather than a mystery.
    for needle in ["120 seconds", "600 seconds", "64 mib"] {
        assert!(
            install.contains(needle),
            "the `afkd install` section does not state its {needle} bound"
        );
    }

    // The name index (ADR-0082 §11): where it is, what it resolves, what it is not, and
    // the four faults it can produce. A manual that described the lookup without the
    // no-review sentence would leave a reader assuming a listed plugin had been vetted.
    //
    // Matched against a **whitespace-collapsed** copy: these are sentences, and a claim
    // that survives only until somebody re-wraps the paragraph is not a gate.
    let flat = install.split_whitespace().collect::<Vec<_>>().join(" ");
    for needle in [
        "https://afkd.sh/plugins.json",
        "afkd install linear",
        "names, not code",
        "not a review",
        "not an endorsement",
        "phone book",
        "never asked",
        "exit `1`",
    ] {
        assert!(
            flat.contains(&needle.to_lowercase()),
            "the `afkd install` section does not describe the name index — {needle:?} is \
             missing"
        );
    }
    // …and `update`'s decided behaviour, stated in both sections a reader might land in.
    assert!(
        flat.contains("never comes back to the index"),
        "the `afkd install` section must say `update` does not re-resolve through the index"
    );
    let flat_update = section.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        flat_update.to_lowercase().contains("never from the index"),
        "the `afkd update` section must say a plugin advances from its recorded source, \
         not the index:\n{section}"
    );
}

/// The body of the `##`/`###` section `heading` opens, up to the next heading of the same
/// or a higher level — the section-scrape the CLI-page properties above share.
fn doc_section<'a>(doc: &'a str, heading: &str) -> &'a str {
    let level = heading.chars().take_while(|c| *c == '#').count();
    let start = doc
        .find(heading)
        .unwrap_or_else(|| panic!("docs/cli.md has no `{heading}` section"));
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

#[test]
fn the_cli_pages_name_the_target_selector_and_no_retired_top_positional() {
    // ADR-0079 moved the daemon's address off `top`'s positional and onto the invocation's
    // `@host[:port]` target. `is_option_token` needs a leading dash, so the selector is
    // invisible to the option sweep above — this is the gate that holds the pages to it.
    //
    // Two directions, like every other page property here. **Backwards:** no page may write
    // `afkd top <host>` again, since the binary now refuses it. **Forwards:** every `@…` a
    // page tells an operator to type is handed to the real binary and must survive the
    // grammar.
    //
    // The probe appends `--bogus` so the target is *parsed* and then the invocation refuses
    // on the flag — no dial is ever attempted (an accepted `afkd @host top` would sit in a
    // TCP connect). An accepted target is therefore "refused, but not named"; a rejected one
    // names itself alongside the flag.
    let dir = dir_with_config("service noop { trigger none {}; run { run_cmd \"true\" } }\n");
    let probe = |target: &str| {
        let out = run_subcommand_args(dir.path(), &[target, "top", REFUSED_EXAMPLE_FLAG]);
        assert_eq!(
            out.status.code(),
            Some(2),
            "`afkd {target} top {REFUSED_EXAMPLE_FLAG}` must refuse on the flag"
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
        for (line, invocation) in afkd_invocations(doc) {
            let words: Vec<&str> = invocation.split_whitespace().collect();
            // Backwards: with the (position-free) targets taken out, `afkd top` must be the
            // whole invocation — the retired `<ip:port>` positional is a usage refusal now,
            // so a page naming one is telling an operator to type something that exits 2.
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
            targets.extend(
                words
                    .iter()
                    .filter(|w| w.starts_with('@'))
                    .map(|w| w.to_string()),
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
        let invocations = afkd_invocations(doc);
        let leading = invocations.iter().any(|(_, i)| {
            i.split_whitespace()
                .nth(1)
                .is_some_and(|w| w.starts_with('@'))
        });
        let trailing = invocations.iter().any(|(_, i)| {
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
        "service nightly { work_dir \"/tmp\"; trigger interval { every 1h }\n\
         run { run_cmd \"true\" } }\n",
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
    let bad =
        dir_with_config("service broken { trigger interval { every 1h }; autostart mabye }\n");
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
        "agent reviewer { worker claude { model opus } }\n\
         service review { work_dir \"/tmp\"; trigger interval { every 1h }\n\
         run { run_agent reviewer { prompt \"review\" } } }\n",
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
    // interrupt escalates (the `e2e_lifecycle` idiom, gated on the daemon's own notice so
    // the two signals arrive as distinct events).
    let wedged = dir_with_config(
        r#"
        service worker {
          trigger interval { every 100ms }
          run {
            if run_cmd "test ! -f started.marker" {
              run_cmd "touch started.marker"
              run_cmd "sleep 30"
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
fn sweepable_files(root: &std::path::Path, dir: &std::path::Path, into: &mut Vec<PathBuf>) {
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
/// — which is what separates the moved files from ADR-0019's project-relative namespace.
/// A `.afkd` that ends a file name (`~/.config/afkd/daemon.afkd`) is the v2 extension, not
/// the retired directory, so it is not a hit.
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
                .then(|| token.to_string())
        })
        .collect()
}

/// Every sweepable file, sorted, with the walk's own reach asserted so a broken traversal
/// cannot make a negative guard pass by finding nothing.
fn sweepable_tree(root: &std::path::Path) -> Vec<PathBuf> {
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
    // ADR-0075: `~/.afkd` and its spellings named afkd's old single dotfolder. The
    // split moved every one of those files, so a surviving literal is now simply **wrong**
    // — it points a reader (or an LLM handed `llms.txt`) at a directory afkd never creates.
    //
    // A durable guard rather than a one-shot grep: the whole point of the new layout is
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
fn no_v2_file_is_spelled_conf() {
    // lang-v2 §2.1: every file in the v2 language ends in `.afkd`, and the loader reads no
    // other. A v2 fixture, example or asset left spelled `.conf` would be scanned by
    // nothing, so each `.conf` in the tree is v1: no line opens a `package` declaration.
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
            if is_package_line(line) {
                hits.push(format!("{rel}:{}: {line}", n + 1));
            }
        }
    }
    assert!(
        hits.is_empty(),
        "a v2 file is spelled `.conf`; rename it to `.afkd`:\n{}",
        hits.join("\n")
    );
    assert!(is_package_line("  package main"));
    assert!(is_package_line("package 媒体"));
    assert!(!is_package_line("# package main is a comment"));
    assert!(!is_package_line("packages 3"));
}

/// Whether `line` is a v2 `package` declaration: the word `package`, then a name.
fn is_package_line(line: &str) -> bool {
    line.trim_start()
        .strip_prefix("package ")
        .and_then(|rest| rest.trim_start().chars().next())
        .is_some_and(|c| c.is_alphabetic() || c == '_')
}

#[test]
fn the_retired_socket_leaf_survives_only_in_the_record() {
    // ADR-0075: the control socket's leaf is `sock`. Nothing live may write, bind,
    // assert or document `afkd.sock` any more — while ADR-0060's own body, which decided
    // the stem in the first place, keeps every mention it always had (it gets an amendment
    // blockquote, never a rewrite).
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
    // A one-shot tree-wide search at review time would not stop the next doc line from
    // drifting back; this does.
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
    assert!(home_anchored_afkd_paths("looked in <service root>/.afkd/skills").is_empty());
    assert!(home_anchored_afkd_paths("`work_dir/.afkd/runs` and `.afkd/worktrees/`").is_empty());
    // The v2 extension is not the retired directory.
    assert!(home_anchored_afkd_paths("seeds `~/.config/afkd/daemon.afkd`").is_empty());
    assert!(home_anchored_afkd_paths("/home/u/.config/afkd/plugins/@a/b.afkd").is_empty());
    assert_eq!(
        home_anchored_afkd_paths("~/.config/afkd/daemon.afkd, not ~/.afkd/daemon.afkd"),
        vec!["~/.afkd/daemon.afkd"]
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
        "crates/app/assets/default-config.afkd",
        "examples/afkd.conf",
        "tools/vscode-afkd/README.md",
    ] {
        assert!(rel.contains(reached), "the sweep never reached {reached}");
    }
    // …and skips the record, which is where the literals it hunts still live by design.
    let skipped = "docs/adr/0060-client-server-split-and-afkd-top.md";
    assert!(!rel.contains(skipped), "the sweep must skip {skipped}");
}

#[test]
fn the_packaged_unit_raises_the_fd_ceiling() {
    // The control plane's accept loops now survive an `EMFILE`, but the
    // shipped unit is what keeps a daemon from meeting one. A stock 1024 soft limit is
    // reachable by an unauthenticated burst, because each pre-auth connection holds a
    // thread and two fds until the handshake timeout evicts it.
    assert!(
        AFKD_SERVICE.contains("LimitNOFILE=8192"),
        "packaging/afkd.service must raise the fd ceiling off the service manager's default"
    );
    // …and the number has to be justified in the file, not left as a bare magic value.
    let commentary: String = AFKD_SERVICE
        .lines()
        .filter(|l| l.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        commentary.contains("pre-auth") && commentary.contains("1024"),
        "the comment must say what spends the fds and what the stock limit is:\n{commentary}"
    );
}

#[test]
fn the_packaged_unit_names_afkd_home_and_still_needs_home_for_codex() {
    // ADR-0075: the unit sets `AFKD_HOME=/var/lib/afkd`, which names afkd's OWN
    // directory — so config, state and runs sit directly in the service's `StateDirectory`
    // rather than in a hidden `.afkd/` nested inside it. The old `Environment=HOME=` is
    // gone: it stood in for `$HOME`, which is a different claim.
    assert!(
        AFKD_SERVICE.contains("Environment=AFKD_HOME=/var/lib/afkd"),
        "packaging/afkd.service must set AFKD_HOME to the service's own directory"
    );
    assert!(
        !AFKD_SERVICE.contains("Environment=HOME="),
        "the unit no longer pins HOME as afkd's anchor (ADR-0075)"
    );
    // …and the comment has to say what that costs: the codex provider reads the REAL
    // `$HOME` for `~/.codex`, so a deployment whose worker is codex still sets `HOME=`.
    let commentary: String = AFKD_SERVICE
        .lines()
        .filter(|l| l.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        commentary.contains("afkd's home") || commentary.contains("afkd's own"),
        "the comment must state that the directory IS afkd's home:\n{commentary}"
    );
    assert!(
        commentary.contains("HOME=") && commentary.contains("codex"),
        "the comment must say a codex worker still needs HOME=:\n{commentary}"
    );
}

#[test]
fn the_conf_pack_shape_is_documented_in_the_config_and_cli_manuals() {
    // The third plugin shape is the one an operator cannot discover by running anything:
    // installing a pack places fragments and stops, and the `include` that makes them do
    // something is theirs to write. So the two pages that have to carry it are held here.
    //
    // `docs/configuration.md` owns the include path — in a `text` fence, deliberately not
    // a `conf` one, since property 1 validates every `conf` fence under a controlled $HOME
    // where no such plugin exists.
    let include_fence = fenced_block_containing(CONFIGURATION_MD, "text", "plugins/")
        .expect("docs/configuration.md shows no `text` fence naming a plugins path");
    assert!(
        include_fence.contains("include \"plugins/"),
        "the include an operator has to write is not spelled out: {include_fence}"
    );
    assert!(
        include_fence.contains("*.conf"),
        "the documented target is the `*.conf` pattern: {include_fence}"
    );
    for claim in [
        "conf pack",
        // Relative, which is what makes it read the same under either anchor.
        "$AFKD_HOME",
        // And the refusal to edit the operator's own file.
        "afkd never writes that line for you",
    ] {
        assert!(
            CONFIGURATION_MD.contains(claim),
            "docs/configuration.md drops {claim:?}"
        );
    }

    // `docs/cli.md` names the shape where it describes the verbs: in the listing, in
    // `install`, and — for the include refusal — in `uninstall`.
    let section = |heading: &str| -> String {
        let at = CLI_MD
            .find(heading)
            .unwrap_or_else(|| panic!("docs/cli.md has no {heading:?} section"));
        let rest = &CLI_MD[at + heading.len()..];
        let end = rest.find("\n### ").unwrap_or(rest.len());
        rest[..end].to_string()
    };
    let listing = section("### `afkd plugins`");
    assert!(
        listing.contains("conf-pack") && listing.contains("companion"),
        "the sample listing must show a conf pack beside the other shapes: {listing}"
    );
    let install = section("### `afkd install SOURCE`");
    for claim in ["conf pack", "no executable", "does not touch your config"] {
        assert!(install.contains(claim), "`afkd install` drops {claim:?}");
    }
    let uninstall = section("### `afkd uninstall NAME`");
    assert!(
        uninstall.contains("include") && uninstall.contains("conf pack"),
        "`afkd uninstall` must say it refuses while the config includes the pack's \
         fragments: {uninstall}"
    );
}

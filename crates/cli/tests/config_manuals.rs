//! The config-manual contract: afkd's **two** full-length config manuals —
//! `llms.txt` at the repo root and `docs/configuration.md` — stay true to the parser
//! they document, and therefore to each other.
//!
//! Both are prose, so nothing but a test keeps them honest. Four properties are
//! machine-checked here; the key-inventory pair (2, 3) runs over [`MANUALS`], the
//! other two are `llms.txt`-only for the reasons given:
//!
//! 1. **Every ```` ```conf ```` block is a complete config that `afkd validate`
//!    accepts.** `llms.txt` only: `docs/configuration.md`'s `conf` blocks are
//!    deliberate fragments (a bare `const NAME value` line), not loadable configs.
//!    Blocks fenced as ```` ```text ```` are grammar sketches and shell
//!    transcripts, and are deliberately not validated. The *real binary* is the
//!    oracle rather than `afkd_app::validate`, because the two disagree: the
//!    in-process `load` accepts a service with no `run` block, which the CLI's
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
//! [`KEY_INVENTORY`] is a hand-mirrored list, not a live one: the key sets are
//! private consts in five crates, and exporting them all for a docs test would be
//! an invasive cross-crate API change. Each row names the file and const it
//! mirrors — the convention `crates/app/tests/config_corpus.rs` already uses for
//! `REGISTERED_TRIGGER_KINDS`.

mod common;

use std::collections::BTreeSet;

use common::{dir_with_config, run_subcommand};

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

/// The placeholder every credential value in the manual must use.
const PLACEHOLDER: &str = "REPLACE_ME";

/// The only `~`-anchored paths the manual may name.
const ALLOWED_HOME_PATHS: &[&str] = &[
    "~/.afkd/afkd.conf",
    "~/.afkd/selfdev.conf",
    // The codex worker's per-home session map, and the operator's own codex config
    // home the per-fire `CODEX_HOME` deliberately replaces (§9). Both are afkd- or
    // vendor-owned locations the manual has to name, not a leaked personal path.
    "~/.afkd/codex-sessions.json",
    "~/.codex",
];

const MIN_CONF_SNIPPETS: usize = 12;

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
            "foreach", "bind", "top", "keys", "runs_dir",
        ],
    ),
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
            "interval",
            "daily",
            "hourly",
            "monthly",
            "fswatch",
            "webhook",
            "none",
            "trello",
            "gitea",
            "gitea_pr_review",
            "github",
            "github_pr_review",
            "gitlab",
            "gitlab_mr_review",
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
    // / `FSWATCH_KEYS`. `NONE_KEYS` is empty. `interval` reads `every` with no
    // whitelist at all (see the doc's note). `first`/`last` are also `monthly` `day`
    // values (`ORDINAL_TOKENS`), not only keymap action names.
    (
        "triggers.rs: core trigger keys",
        &[
            "at", "days", "timezone", "between", "day", "paths", "events", "glob", "ignore",
            "debounce", "every",
        ],
    ),
    // `crates/trello/src/settings.rs` `ALLOWED_KEYS` and `LIFECYCLE_KEYS`, plus the
    // `at` position key nested in a `move_to` block (already listed above); that key's
    // two values, `top` and `bottom`, are words the inventory already carries. Trello is
    // the one vendor with a `remove_label` lifecycle action — the forges spell theirs
    // `label_remove`.
    (
        "trello/settings.rs: ALLOWED_KEYS + LIFECYCLE_KEYS",
        &[
            "board",
            "base_url",
            "api_key",
            "token",
            "pick_from",
            "require_member",
            "require_label",
            "without_label",
            "discuss_with",
            "min_age",
            "max_attempts",
            "poll_interval",
            "on_claim",
            "on_done",
            "on_fail",
            "mark_complete",
            "archive",
            "move_to",
            "add_label",
            "remove_label",
            "add_member",
            "remove_member",
            "comment",
        ],
    ),
    // `crates/gitea/src/settings.rs`, `crates/github/src/settings.rs`, and
    // `crates/gitlab/src/settings.rs`: the union of `ALLOWED_ISSUE_KEYS`,
    // `ALLOWED_PR_KEYS`/`ALLOWED_MR_KEYS`, and the (identical) `LIFECYCLE_KEYS`.
    // The three vendors' target keys differ — `base_url`+`repo`|`org` (gitea),
    // `host`+`repo` (github), `base_url`+`project` (gitlab) — and `source_label`
    // is issue-only while `author_me` is review-only; `on_needs_input` and
    // `discuss_with` are gitea's alone (and `discuss_with` is issue-only even there —
    // `gitea_pr_review` rejects it). The doc must make all four asymmetries explicit.
    (
        "gitea|github|gitlab/settings.rs: trigger + lifecycle keys",
        &[
            "base_url",
            "repo",
            "org",
            "host",
            "project",
            "token",
            "source_label",
            "discuss_with",
            "author_me",
            "max_attempts",
            "poll_interval",
            "on_claim",
            "on_done",
            "on_fail",
            "on_needs_input",
            "assign_me",
            "unassign",
            "label_add",
            "label_remove",
            "close",
            "comment",
        ],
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
            "global", "overview", "output", "tree", "log", "info", "confirm",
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
            "service_fire",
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
            "focus_next",
            "zoom",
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
/// Note `none` and `host` are absent: both are already in [`KEY_INVENTORY`] (a
/// trigger kind and a github key), and membership is tested against the union.
const NON_KEY_TOKENS: &[&str] = &[
    // Boolean literals (`crates/config/src/settings.rs` `parse_bool`).
    "yes",
    "true",
    "on",
    "no",
    "false",
    "off",      // Sandbox `network` values (`crates/sandbox/src/lib.rs`); `none`/`host` above.
    "loopback", // `effort` values (`crates/claude/src/settings.rs` and
    // `crates/codex/src/settings.rs`, whose `EFFORTS` add `minimal` and drop `max`).
    "minimal",
    "low",
    "medium",
    "high",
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
    // `--log-format` values (`crates/cli/src/args.rs`); `json` never lexes as a
    // lowercase span in the prose, `console` does.
    "console",
    // `top`/`bind` block keys read by the daemon/client wiring, not config-core
    // parser keys (`crates/app/src/host.rs`, ADR-0060); `listen` is a real webhook
    // key and lives in the inventory instead.
    "endpoint",
    "password",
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
    // Deliberately-named **non**-keys: written in code voice precisely to say they
    // do not exist. `docs/configuration.md` uses the same device for `recursive`.
    "recursive",     // `watch` has no such key — depth is the `glob`'s job
    "steps",         // removed service key (ADR-0012 §3)
    "root",          // removed service-key alias of `work_dir` (ADR-0069)
    "on_trigger",    // removed service-key alias of `run` (ADR-0069)
    "from",          // `in_worktree` takes a bare revision, not `from <rev>`
    "add_labels",    // a GitLab REST field name, not a config key
    "remove_labels", // a GitLab REST field name, not a config key
    "assignee_ids",  // a GitLab REST field name, not a config key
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
    "checking", // `:1406` — the poller's pre-fire board check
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

/// Extract every ```` ```conf ```` block as `(1-based line of the opening fence,
/// body)`. The info string must be exactly `conf`, so ```` ```text ```` sketches
/// are skipped.
fn conf_snippets(doc: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let mut open: Option<(usize, Vec<&str>)> = None;
    for (idx, line) in doc.lines().enumerate() {
        let trimmed = line.trim_end();
        match &mut open {
            None => {
                if trimmed == "```conf" {
                    open = Some((idx + 1, Vec::new()));
                }
            }
            Some((start, body)) => {
                if trimmed == "```" {
                    let mut text = body.join("\n");
                    text.push('\n');
                    out.push((*start, text));
                    open = None;
                } else {
                    body.push(line);
                }
            }
        }
    }
    assert!(open.is_none(), "llms.txt has an unclosed ```conf fence");
    out
}

/// Every single-backtick span in `line` whose whole content is a lowercase
/// identifier, e.g. `` `work_dir` `` — the shape a parser key is written in.
/// A span with a space, a quote, or a placeholder (`` `run_cmd "<cmd>"` ``) is not
/// a key claim and is skipped.
fn inline_code_tokens(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    // Split on backticks: odd-indexed pieces are span interiors. A line with an
    // unbalanced backtick yields a trailing piece that is not a span, which the
    // identifier test rejects anyway.
    for (i, piece) in line.split('`').enumerate() {
        if i % 2 == 1 && is_lower_ident(piece) {
            out.push(piece.to_string());
        }
    }
    out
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

#[test]
fn every_conf_snippet_passes_afkd_validate() {
    // The real binary is the oracle: each snippet is seeded as a controlled
    // `$HOME`'s default config and validated on its own.
    let snippets = conf_snippets(LLMS_TXT);
    assert!(
        snippets.len() >= MIN_CONF_SNIPPETS,
        "llms.txt has only {} `conf` snippets; the manual is supposed to carry at \
         least {MIN_CONF_SNIPPETS} (one per construct plus the worked examples)",
        snippets.len()
    );
    for (line, body) in snippets {
        let dir = dir_with_config(&body);
        let out = run_subcommand(dir.path(), "validate");
        assert_eq!(
            out.status.code(),
            Some(0),
            "llms.txt:{line}: this `conf` snippet does not validate.\n\
             --- snippet ---\n{body}--- validate ---\n{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
    }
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
    // Every credential value in a snippet is the placeholder.
    for (line, body) in conf_snippets(LLMS_TXT) {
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

//! Turning a plugin **name** into the source its author publishes (ADR-0082 §11).
//!
//! **afkd hosts names, not code.** afkd stores no binaries and serves no uploads; a name
//! resolves to a source and [`crate::fetch`] fetches that source from its author's host.
//! Publishing is therefore a pull request against this repository, and moderation is code
//! review.
//!
//! **The index is a phone book, not a gatekeeper.** Being listed is not review and not
//! endorsement, and there is still no signature, no checksum and no publisher identity
//! (ADR-0082 §12). Nothing here is reachable from a running daemon: only `afkd install`
//! calls it, and only for a word that is a bare name — `update` advances the source
//! recorded in the installed manifest and never comes back here, so a third party's edit
//! to an entry cannot re-point a live service's trigger provider.
//!
//! **Four failure shapes, four sentences.** "Not listed", "the index did not answer", "the
//! index did not parse" and "the source the index named did not fetch" are different facts
//! about different machines, and an operator who is told the wrong one looks in the wrong
//! place. The first three are [`IndexFault`]'s variants; the fourth belongs to the caller
//! that did the fetching ([`crate::install::PluginVerbError::IndexedSource`]).

use std::collections::BTreeMap;

use serde::Deserialize;

use afkd_lang::nearest_keyword;

use crate::fetch::{PluginSource, CONNECT_TIMEOUT, FETCH_TIMEOUT};

/// The published index.
pub(crate) const INDEX_URL: &str = "https://afkd.sh/plugins.json";

/// Test-only override of [`INDEX_URL`], so the e2e suite can serve an index on loopback.
/// Not an operator knob: it is in no manual and no config key, because an operator who can
/// point afkd at a different index can equally type the source it would have resolved to.
const INDEX_URL_ENV: &str = "AFKD_PLUGIN_INDEX_URL";

/// The index format this build reads, carried in the file's own `index` member — the
/// manifest's `proto` idiom. A file from the future is refused saying so rather than
/// half-read.
const INDEX_FORMAT: u32 = 1;

/// The most an index may weigh, enforced on the streamed body. A names-only phone book is
/// kilobytes; anything near this is not one.
const MAX_INDEX_BYTES: u64 = 1024 * 1024;

/// The whole file: a format version and the names.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Index {
    /// The format version, which must be [`INDEX_FORMAT`].
    index: u32,
    /// Name → where its author publishes it. A `BTreeMap` so the listed spellings a
    /// "did you mean" offers are in a stable order whatever the file's own is.
    plugins: BTreeMap<String, Entry>,
}

/// One listed plugin. Deliberately one field: an entry that carried a description, a
/// homepage or a maintainer would be afkd making a claim about somebody else's code.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    /// The git or tarball URL `install` is handed. Never a path — a local path in a
    /// published index is nonsense on every host but its author's.
    source: String,
}

/// Why a name did not resolve.
#[derive(Debug, thiserror::Error)]
pub enum IndexFault {
    /// No usable response: a status that is not a success, a timeout, or no connection at
    /// all. The index is a static file on a site, so this is nearly always the network.
    #[error("the plugin index at {url} could not be reached: {reason}")]
    Unreachable {
        /// The URL that was requested.
        url: String,
        /// Why, worded by the transport or by the status it answered.
        reason: String,
    },
    /// The request succeeded and the **bytes** are the problem: not UTF-8, over
    /// [`MAX_INDEX_BYTES`], not JSON, a member afkd does not know, a format version this
    /// build does not read, or an entry whose `source` is not a URL.
    #[error("the plugin index at {url} could not be read: {problem}")]
    Unreadable {
        /// The URL that was requested.
        url: String,
        /// The one-line problem, naming the offending entry where there is one.
        problem: String,
    },
    /// The index parsed and lists no such name. **Never** produced for a name that is
    /// listed, whatever its source then does.
    #[error("no plugin named `{name}` is listed in the index at {url}{}", match hint {
        Some(nearest) => format!(" (did you mean `{nearest}`?)"),
        None => String::new(),
    })]
    NoSuchPlugin {
        /// The index that was read.
        url: String,
        /// The name as the operator typed it.
        name: String,
        /// The nearest listed name, when one is close enough to suggest.
        hint: Option<String>,
    },
}

/// Whether `word` is a plugin **name** — bare, or scoped as `@scope/leaf` — which is the
/// only shape that is ever looked up.
///
/// Decided from the string alone, never from the network and never from a probe: a URL and
/// an existing path have already been used as-is by the time this is asked, so what is left
/// is either a name or a path that is not there. A word opening with a `.` or a `~`, or
/// carrying a `/` that is not a scope's, was an attempt at a path and keeps the path fault —
/// which is what makes `afkd install ./nope` still read as a mistyped path rather than as an
/// unlisted plugin.
///
/// Deliberately **looser** than [`is_plugin_name`](crate::plugins::is_plugin_name), and
/// not narrowed to `[a-z0-9-]`: `Linear` and `linéar` reach the index and earn the nearest
/// listed spelling, which is more use than "not a directory on this host". What is looked
/// up still has to be placeable, but that is the *index's* rule ([`parse`] holds every key
/// to the placement grammar), not the typed word's.
pub(crate) fn is_name(word: &str) -> bool {
    let bare = |w: &str| {
        !w.is_empty()
            && !w.contains('/')
            && !w.starts_with('.')
            && !w.starts_with('~')
            && !w.contains(char::is_whitespace)
    };
    match word.split_once('/') {
        None => bare(word),
        // `@scope/leaf` and nothing else (ADR-0082 §9): a slash with no scope in front of
        // it is still a path attempt, which is what keeps `afkd install ./nope` — and
        // `sources/linear` — a mistyped path rather than an unlisted name.
        Some((scope, leaf)) => {
            scope.starts_with('@')
                && scope.len() > 1
                && bare(scope)
                && bare(leaf)
                && !leaf.starts_with('@')
        }
    }
}

/// Resolve `name` through the index at `url` to the source its entry points at.
///
/// The URL is the caller's, read once from [`index_url`], so the `Resolving` progress event
/// and the request provably name the same index.
pub(crate) fn resolve(url: &str, name: &str) -> Result<String, IndexFault> {
    let body = fetch_index(url)?;
    let index = parse(url, &body)?;
    lookup(url, &index, name)
}

/// [`INDEX_URL`], or the test-only override when one is set.
pub(crate) fn index_url() -> String {
    std::env::var(INDEX_URL_ENV)
        .ok()
        .filter(|url| !url.is_empty())
        .unwrap_or_else(|| INDEX_URL.to_string())
}

/// GET the index, capped while it streams.
///
/// The same connect and whole-call budgets the tarball leg spends, rather than a second
/// pair to keep in step: both are one anonymous GET at a static file, and an operator who
/// waits differently for the two learns nothing from the difference.
fn fetch_index(url: &str) -> Result<String, IndexFault> {
    let agent = ureq::Agent::config_builder()
        .timeout_connect(Some(CONNECT_TIMEOUT))
        .timeout_global(Some(FETCH_TIMEOUT))
        .build()
        .new_agent();
    let response = agent.get(url).call().map_err(|err| match err {
        ureq::Error::StatusCode(status) => IndexFault::Unreachable {
            url: url.to_string(),
            reason: format!("HTTP {status}"),
        },
        other => IndexFault::Unreachable {
            url: url.to_string(),
            reason: other.to_string(),
        },
    })?;
    // A body that is over the cap or is not UTF-8 both surface here: the request worked and
    // the bytes are the problem, which is the `Unreadable` half of the split.
    response
        .into_body()
        .into_with_config()
        .limit(MAX_INDEX_BYTES)
        .read_to_string()
        .map_err(|err| IndexFault::Unreadable {
            url: url.to_string(),
            problem: format!(
                "its body could not be read as text within {MAX_INDEX_BYTES} bytes ({err})"
            ),
        })
}

/// Parse and validate `body` in one pass, so every shape fault reads the same way.
///
/// Split from the fetch for the reason [`crate::fetch`]'s own grammar is: the whole
/// judgement is pure over a string, so an adversarial index is a unit test rather than a
/// server.
fn parse(url: &str, body: &str) -> Result<Index, IndexFault> {
    let unreadable = |problem: String| IndexFault::Unreadable {
        url: url.to_string(),
        problem,
    };
    let index: Index = serde_json::from_str(body)
        .map_err(|err| unreadable(format!("it is not the index format afkd reads ({err})")))?;
    if index.index != INDEX_FORMAT {
        return Err(unreadable(format!(
            "it declares index format {}; this afkd reads {INDEX_FORMAT}",
            index.index
        )));
    }
    for (name, entry) in &index.plugins {
        // The key is the name an operator types **and** the directory the plugin is
        // placed at, so it is held to the placement grammar, exactly as a manifest's own
        // `name` is. Checked before the source because a key that can never be looked up
        // is the more fundamental of the two faults — and `BTreeMap`'s sorted iteration
        // makes which entry is named deterministic.
        if !crate::plugins::is_plugin_name(name) {
            return Err(unreadable(format!(
                "it lists `{name}`, which is not a plugin name: a key is one directory \
                 segment, or an `@scope/leaf` pair of them"
            )));
        }
        if let PluginSource::Path(_) = PluginSource::classify(&entry.source) {
            return Err(unreadable(format!(
                "`{name}` is listed with source `{}`, which is not a git or tarball URL",
                entry.source
            )));
        }
    }
    Ok(index)
}

/// The lookup itself, with the nearest listed spelling when the name is a near miss.
fn lookup(url: &str, index: &Index, name: &str) -> Result<String, IndexFault> {
    if let Some(entry) = index.plugins.get(name) {
        return Ok(entry.source.clone());
    }
    let listed: Vec<&str> = index.plugins.keys().map(String::as_str).collect();
    Err(IndexFault::NoSuchPlugin {
        url: url.to_string(),
        name: name.to_string(),
        hint: nearest_keyword(name, &listed).map(str::to_owned),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHIPPED: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../web/public/plugins.json"
    ));

    /// A realistic index: two live entries, one of each source shape, and a name whose
    /// spelling is not ASCII — the file is a phone book of other people's names.
    const REALISTIC: &str = r#"{
      "index": 1,
      "plugins": {
        "linear": { "source": "https://github.com/example/afkd-linear" },
        "notify": { "source": "https://example.com/afkd-notify-1.2.0.tar.gz" },
        "デプロイ": { "source": "git@forge.example:team/afkd-deploy.git" },
        "@testplugs/webui": { "source": "https://github.com/example/afkd-webui" }
      }
    }"#;

    #[test]
    fn a_name_is_told_from_a_path_or_a_url() {
        // The grammar the resolution order turns on, decided from the string alone. The
        // e2e counter leg is what proves the *order* spends it; this is its table.
        for word in [
            "linear",
            "Linear",
            "afkd-linear",
            "デプロイ",
            "linéar",
            "a",
            "UPPER_CASE_2",
            // …and the scoped half of the grammar (ADR-0082 §9), on the same loose terms:
            // a scope spelled with capitals or outside ASCII reaches the index too.
            "@a/b",
            "@testplugs/webui",
            "@テスト/媒体",
            "@Linear/Bot",
        ] {
            assert!(is_name(word), "`{word}` should resolve through the index");
        }
        for word in [
            "./linear",
            "../linear",
            "/srv/plugins/linear",
            "~/plugins/linear",
            ".",
            "..",
            "",
            "sources/linear",
            "my plugin",
            "https://github.com/example/afkd-linear",
            "https://example.com/afkd-linear-0.3.1.tar.gz",
            "git@forge.example:team/afkd-linear.git",
            "file:///srv/afkd-linear",
            // A `/` only earns a lookup when a scope is in front of it: everything else
            // holding one stays an attempt at a path, and keeps the path fault.
            "a/b",
            "./@a/b",
            "~/@a/b",
            "@a/b/c",
            "@/b",
            "@a/",
            "@a/@b",
            "@a/ b",
        ] {
            assert!(
                !is_name(word),
                "`{word}` is a path or a URL and must never be looked up"
            );
        }
        // The one word the widening deliberately leaves alone: a `@…` holding no `/` is
        // classed exactly as it was before scopes existed, because it never gets here —
        // `args.rs` claims it as the invocation's target (ADR-0079 §2) and refuses it as
        // unrecognized input long before any verb runs. Narrowing it would be a rule with
        // no reader.
        assert!(is_name("@"), "a bare sigil keeps its class");
        assert!(is_name("@orion"), "…and so does a target-shaped word");
    }

    #[test]
    fn a_listed_name_resolves_to_the_source_its_entry_names() {
        let index = parse(INDEX_URL, REALISTIC).expect("a realistic index parses");
        for (name, want) in [
            ("linear", "https://github.com/example/afkd-linear"),
            ("notify", "https://example.com/afkd-notify-1.2.0.tar.gz"),
            ("デプロイ", "git@forge.example:team/afkd-deploy.git"),
            ("@testplugs/webui", "https://github.com/example/afkd-webui"),
        ] {
            assert_eq!(
                lookup(INDEX_URL, &index, name).expect("listed"),
                want,
                "`{name}` resolved to the wrong source"
            );
        }
    }

    #[test]
    fn an_absent_name_names_the_nearest_listed_spelling() {
        let index = parse(INDEX_URL, REALISTIC).expect("parses");
        let fault = lookup(INDEX_URL, &index, "linera").expect_err("not listed");
        let sentence = fault.to_string();
        assert!(
            sentence.contains("no plugin named `linera` is listed"),
            "{sentence}"
        );
        assert!(
            sentence.contains("did you mean `linear`?"),
            "a near miss earns the nearest listed spelling: {sentence}"
        );
        assert!(sentence.contains(INDEX_URL), "…and names the index it read");

        // A wild miss earns no guess, rather than a confident wrong one.
        let wild = lookup(INDEX_URL, &index, "zzzzzzzz")
            .expect_err("not listed")
            .to_string();
        assert!(wild.contains("no plugin named `zzzzzzzz`"), "{wild}");
        assert!(!wild.contains("did you mean"), "{wild}");

        // An empty index — the literal below, not the shipped file, which lists a
        // plugin — earns no hint and no panic.
        let empty = parse(INDEX_URL, r#"{"index": 1, "plugins": {}}"#).expect("parses");
        let none = lookup(INDEX_URL, &empty, "linear")
            .expect_err("nothing is listed")
            .to_string();
        assert!(none.contains("no plugin named `linear`"), "{none}");
        assert!(!none.contains("did you mean"), "{none}");
    }

    #[test]
    fn a_malformed_index_is_refused_by_shape() {
        // Every way a pull request or a mangled deploy can produce a file afkd must not
        // half-read. Each names the problem, and **none** of them may read as "no such
        // plugin".
        for (body, needle) in [
            ("", "not the index format"),
            ("   \n", "not the index format"),
            ("[]", "not the index format"),
            (r#"{"index": 1, "plugins":"#, "not the index format"),
            (r#"{"plugins": {}}"#, "not the index format"),
            (r#"{"index": 1}"#, "not the index format"),
            (
                r#"{"index": 1, "plugins": {}, "mirror": "x"}"#,
                "not the index format",
            ),
            (
                r#"{"index": 1, "plugins": {"linear": {}}}"#,
                "not the index format",
            ),
            (
                r#"{"index": 1, "plugins": {"linear": {"source": "u", "trust": true}}}"#,
                "not the index format",
            ),
            (
                r#"{"index": 99, "plugins": {}}"#,
                "it declares index format 99",
            ),
            (
                r#"{"index": 1, "plugins": {"linear": {"source": "./linear"}}}"#,
                "`linear` is listed with source `./linear`",
            ),
            (
                r#"{"index": 1, "plugins": {"デプロイ": {"source": "/srv/plugins/deploy"}}}"#,
                "`デプロイ` is listed with source `/srv/plugins/deploy`",
            ),
            // A key that is not a plugin name can never be looked up and can never be
            // placed, so it is the file's fault and not the operator's — it must not read
            // as an unlisted name, which the loop below asserts for every row.
            (
                r#"{"index": 1, "plugins": {"@testplugs/": {"source": "https://e.example/p.tar.gz"}}}"#,
                "it lists `@testplugs/`, which is not a plugin name",
            ),
            (
                r#"{"index": 1, "plugins": {"@": {"source": "https://e.example/p.tar.gz"}}}"#,
                "it lists `@`, which is not a plugin name",
            ),
            (
                r#"{"index": 1, "plugins": {"a/b": {"source": "https://e.example/p.tar.gz"}}}"#,
                "it lists `a/b`, which is not a plugin name",
            ),
            (
                r#"{"index": 1, "plugins": {"./linear": {"source": "https://e.example/p.tar.gz"}}}"#,
                "it lists `./linear`, which is not a plugin name",
            ),
            (
                r#"{"index": 1, "plugins": {"@a/b/c": {"source": "https://e.example/p.tar.gz"}}}"#,
                "it lists `@a/b/c`, which is not a plugin name",
            ),
            (
                r#"{"index": 1, "plugins": {".hidden": {"source": "https://e.example/p.tar.gz"}}}"#,
                "it lists `.hidden`, which is not a plugin name",
            ),
            (
                r#"{"index": 1, "plugins": {"": {"source": "https://e.example/p.tar.gz"}}}"#,
                "it lists ``, which is not a plugin name",
            ),
            // Wrong twice — an unplaceable key *and* a path source. The key is named,
            // because a key that can never be looked up is the more fundamental fault.
            (
                r#"{"index": 1, "plugins": {"@a/b/c": {"source": "./linear"}}}"#,
                "it lists `@a/b/c`, which is not a plugin name",
            ),
            // …and the ordering is a real choice, not iteration luck: a sorted `BTreeMap`
            // puts the good key first and the bad one is still what is named.
            (
                r#"{"index": 1, "plugins": {
                    "aardvark": {"source": "https://e.example/p.tar.gz"},
                    "zebra/stripes": {"source": "https://e.example/q.tar.gz"}
                }}"#,
                "it lists `zebra/stripes`, which is not a plugin name",
            ),
        ] {
            let fault = parse(INDEX_URL, body).expect_err("refused");
            let sentence = fault.to_string();
            assert!(
                matches!(fault, IndexFault::Unreadable { .. }),
                "a malformed index is unreadable, not unlisted: {sentence}"
            );
            assert!(
                sentence.contains("could not be read"),
                "{sentence:?} does not read as a malformed index"
            );
            assert!(
                sentence.contains(needle),
                "{sentence:?} does not name the problem ({needle:?})"
            );
            assert!(
                !sentence.contains("no plugin named"),
                "a malformed index must never read as an unlisted name: {sentence}"
            );
        }
    }

    #[test]
    fn the_shipped_index_parses() {
        // The file this repository serves, through the real parser — so adding an entry is
        // a repo change that `cargo test` judges, rather than one a stranger's install
        // discovers. `parse` already refuses a path source, an unknown member and a format
        // version this build does not read.
        let index = parse(INDEX_URL, SHIPPED).expect("web/public/plugins.json must parse");
        assert_eq!(index.index, INDEX_FORMAT);
        for (name, entry) in &index.plugins {
            assert!(
                matches!(
                    PluginSource::classify(&entry.source),
                    PluginSource::Git(_) | PluginSource::Tarball(_)
                ),
                "`{name}` is listed with `{}`, which afkd cannot fetch",
                entry.source
            );
        }
    }

    #[test]
    fn the_index_url_is_the_site_this_repo_deploys() {
        assert_eq!(INDEX_URL, "https://afkd.sh/plugins.json");
        assert!(
            std::path::Path::new(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../web/public/plugins.json"
            ))
            .is_file(),
            "the index constant points at a path the site deploys nothing to"
        );
    }
}

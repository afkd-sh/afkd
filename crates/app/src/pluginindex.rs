//! Turning a plugin name into the source its author publishes. The index is one static file
//! on afkd.sh mapping names to git or tarball URLs elsewhere: afkd hosts names, not code, and
//! listing is neither review nor endorsement. Only `afkd install` calls it, for a bare name;
//! `update` advances the recorded source, so an edit to an entry cannot re-point a live
//! service's provider. "Not listed", "did not answer" and "did not parse" are
//! [`IndexFault`]'s three variants, each pointing the operator at a different machine.

use std::collections::BTreeMap;

use serde::Deserialize;

use afkd_lang::nearest_keyword;

use crate::fetch::{PluginSource, CONNECT_TIMEOUT, FETCH_TIMEOUT};

/// The published index.
pub(crate) const INDEX_URL: &str = "https://afkd.sh/plugins.json";

/// Test-only override of [`INDEX_URL`] for the e2e suite. Not an operator knob: an operator
/// who could repoint the index could as well type the source.
const INDEX_URL_ENV: &str = "AFKD_PLUGIN_INDEX_URL";

/// The index format this build reads; a file from the future is refused, not half-read.
const INDEX_FORMAT: u32 = 1;

/// The most an index may weigh, enforced while it streams.
const MAX_INDEX_BYTES: u64 = 1024 * 1024;

/// The whole file: a format version and the names.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Index {
    /// The format version.
    index: u32,
    /// Name → source; sorted, so a "did you mean" is stable.
    plugins: BTreeMap<String, Entry>,
}

/// One listed plugin, deliberately one field: a description or a maintainer would be afkd
/// making a claim about somebody else's code.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    /// The git or tarball URL, never a path, which would mean nothing off its author's host.
    source: String,
}

/// Why a name did not resolve. A listed name whose source then fails to fetch is the
/// caller's fault to report, not the index's.
#[derive(Debug, thiserror::Error)]
pub enum IndexFault {
    /// No usable response, nearly always the network.
    #[error("the plugin index at {url} could not be reached: {reason}")]
    Unreachable {
        /// The URL that was requested.
        url: String,
        /// Why, from the transport or the status.
        reason: String,
    },
    /// The response arrived and its bytes are the problem.
    #[error("the plugin index at {url} could not be read: {problem}")]
    Unreadable {
        /// The URL that was requested.
        url: String,
        /// The one-line problem, naming the offending entry where there is one.
        problem: String,
    },
    /// The index parsed and lists no such name; never for a listed name.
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

/// Whether `word` is a plugin name, bare or `@scope/leaf`, decided from the string alone.
/// A word opening with `.` or `~`, or holding a non-scope `/`, keeps the path fault, so
/// `afkd install ./nope` reads as a mistyped path. Looser than
/// [`is_plugin_name`](crate::plugins::is_plugin_name), so `Linear` still earns a suggestion.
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
        // `@scope/leaf` and nothing else; a slash with no scope is a path attempt.
        Some((scope, leaf)) => {
            scope.starts_with('@')
                && scope.len() > 1
                && bare(scope)
                && bare(leaf)
                && !leaf.starts_with('@')
        }
    }
}

/// Resolves `name` through the index at `url`, which the caller read once so its progress
/// event and the request name the same index.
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

/// GET the index, capped while it streams, on the tarball leg's budgets.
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
    // Over the cap or not UTF-8: the bytes are the problem.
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

/// Parses and validates `body` in one pure pass, so an adversarial index is a unit test.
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
        // The key is both the typed name and the placement directory, so it is held to the
        // placement grammar, before the source.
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
    fn a_name_resolves_to_its_listed_source_or_names_the_nearest() {
        // A listed name — bare, non-ASCII or scoped — resolves to the source its entry names,
        // whatever the source's shape.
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
        let empty = parse(INDEX_URL, r#"{"index": 1, "plugins": {}}"#).expect("parses");
        for (index, name, hint) in [
            (&index, "linera", Some("did you mean `linear`?")),
            (&index, "zzzzzzzz", None),
            (&empty, "linear", None),
        ] {
            let sentence = lookup(INDEX_URL, index, name)
                .expect_err("not listed")
                .to_string();
            assert!(
                sentence.contains(&format!("no plugin named `{name}` is listed")),
                "{sentence}"
            );
            assert!(sentence.contains(INDEX_URL), "{sentence}");
            match hint {
                Some(hint) => assert!(sentence.contains(hint), "{sentence}"),
                None => assert!(!sentence.contains("did you mean"), "{sentence}"),
            }
        }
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
            // Only the tarball leg fills the platform: in a clone URL it would be a literal.
            if entry.source.contains(crate::fetch::PLATFORM_PLACEHOLDER) {
                assert!(
                    matches!(
                        PluginSource::classify(&entry.source),
                        PluginSource::Tarball(_)
                    ),
                    "`{name}` names a platform in `{}`, which is no tarball URL",
                    entry.source
                );
            }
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

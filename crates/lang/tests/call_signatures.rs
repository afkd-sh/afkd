//! The signature a load error about a call writes is the entry `afk doc` shows for the
//! callee: one tree loaded for its errors and for its docs, and the `note:` of each error equal
//! to the matching entry's signature, so the two print one datum.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use afkd_lang::{
    load_config_from, load_docs_from, plugin_packages, AgentDecl, ConfigError, ConfigOptions,
    InstalledPlugin, LoadOutcome, PackageDoc, PluginSchema, PluginShape, Schemas, Tests, Tree,
};

use crate::support;

/// The installed plugins' schemas by install name; every skill resolves.
struct Plugins(BTreeMap<String, PluginSchema>);

impl Schemas for Plugins {
    fn plugin(&self, install: &str) -> Option<&PluginSchema> {
        self.0.get(install)
    }

    fn has_skill(&self, _: &str) -> bool {
        true
    }

    fn agents(&self) -> &'static [AgentDecl] {
        support::agents()
    }
}

/// `@test/locker`, installed: one action `release` and one withable `lock`.
fn locker() -> (Plugins, Vec<InstalledPlugin>) {
    let schema = afkd_lang::manifest::read(
        include_str!("conformance_plugins/@test/locker/afkd-plugin.toml"),
        "@test/locker",
        PluginShape::Provider,
    )
    .expect("the @test/locker stand-in reads")
    .schema;
    let installed = vec![InstalledPlugin {
        name: "@test/locker".to_owned(),
        dir: PathBuf::from("plugins/@test/locker"),
        shape: PluginShape::Provider,
    }];
    (
        Plugins(BTreeMap::from([("@test/locker".to_owned(), schema)])),
        installed,
    )
}

/// `files`, held in memory, loaded from `daemon.afk` for its errors, and for its docs, the
/// config's packages then the plugins'.
fn load_both(
    files: &[(&str, &str)],
    schemas: &Plugins,
    installed: &[InstalledPlugin],
    tests: Tests<'_>,
) -> (LoadOutcome, Vec<PackageDoc>) {
    let files: BTreeMap<String, String> = files
        .iter()
        .map(|(path, text)| ((*path).to_owned(), (*text).to_owned()))
        .collect();
    let env = |_: &str| None;
    let opts = ConfigOptions {
        installed,
        schemas,
        env: &env,
        hostname: &|| "build-01".to_owned(),
        zone: None,
        by_hand: false,
        tests,
    };
    let entry = Path::new("daemon.afk");
    let outcome = load_config_from(Tree::Memory(&files), entry, &opts);
    let mut docs = load_docs_from(Tree::Memory(&files), entry, &opts).expect("a .afk entry");
    docs.extend(plugin_packages(&schemas.0));
    (outcome, docs)
}

/// The signature `afk doc` shows of `name` in package `path`.
#[track_caller]
fn documented(docs: &[PackageDoc], path: &str, name: &str) -> String {
    docs.iter()
        .find(|package| package.path == path)
        .and_then(|package| package.entries.iter().find(|entry| entry.name == name))
        .unwrap_or_else(|| panic!("`afk doc` has no {path} {name}"))
        .signature
        .clone()
}

/// The rendered error of `outcome` whose message is `message`.
#[track_caller]
fn rendered(outcome: &LoadOutcome, message: &str) -> String {
    let found: Vec<&str> = outcome
        .errors
        .iter()
        .filter_map(|finding| match &finding.error {
            ConfigError::Lang {
                rendered,
                message: text,
                ..
            } if text == message => Some(rendered.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        found.len(),
        1,
        "one error `{message}`: {:?}",
        outcome.errors
    );
    found[0].to_owned()
}

const DAEMON: &str = r#"import "afkd"; import "svc:manual"
import "std:list"
import "apps"

ship :: proc(tag: str, mut seen: list[str], ~dry := false) -> str {
  list.push(mut seen, tag)
  tag
}

site :: service(manual) {
  on_run proc(_run: afkd.Run) {
    mut log := [ "start" ]
    _ = ship("v1")
    _ = apps.deploy("web")
    _ = apps.pair(1)
    _ = apps.deploy("web", mut log, versoin="2")
  }
}
"#;

const APPS: &str = r##"import "std:list"

deploy :: proc(target: str, mut log: list[str], ~version := "1") -> bool {
  list.push(mut log, "#{target} #{version}")
  true
}

pair[T] :: proc(first: T, second: T) -> list[T] {
  [ first, second ]
}
"##;

#[test]
fn a_proc_s_errors_note_the_signature_afkd_doc_shows() {
    let (schemas, installed) = (Plugins(BTreeMap::new()), Vec::new());
    let (outcome, docs) = load_both(
        &[("daemon.afk", DAEMON), ("apps/deploy.afk", APPS)],
        &schemas,
        &installed,
        Tests::Skip,
    );
    let ship = documented(&docs, "main", "ship");
    assert_eq!(
        ship,
        "ship(tag: str, mut seen: list[str], ~dry := false) -> str"
    );
    let deploy = documented(&docs, "apps", "deploy");
    assert_eq!(
        deploy,
        "apps.deploy(target: str, mut log: list[str], ~version := \"1\") -> bool"
    );
    let pair = documented(&docs, "apps", "pair");
    assert_eq!(pair, "apps.pair[T](first: T, second: T) -> list[T]");
    for (message, signature) in [
        ("missing argument seen of ship", &ship),
        ("missing argument log of apps.deploy", &deploy),
        ("missing argument second of apps.pair", &pair),
        ("apps.deploy has no parameter \"versoin\"", &deploy),
    ] {
        let error = rendered(&outcome, message);
        assert!(
            error.contains(&format!("note: {signature}")),
            "`{message}` notes `{signature}`:\n{error}"
        );
    }
}

#[test]
fn a_plugin_s_errors_note_the_signature_afkd_doc_shows() {
    let (schemas, installed) = locker();
    let daemon = r#"import "afkd"; import "svc:manual"
import "@test/locker"

deploy :: service(manual) {
  on_run proc(_run: afkd.Run) {
    _ = locker.release()
    with locker.lock("deploy", wat=1m) {
      $ ./deploy.sh
    }
  }
}
"#;
    let (outcome, docs) = load_both(&[("daemon.afk", daemon)], &schemas, &installed, Tests::Skip);
    for (message, name) in [
        ("missing argument name of locker.release", "release"),
        ("locker.lock has no parameter \"wat\"", "lock"),
    ] {
        let signature = documented(&docs, "@test/locker", name);
        let error = rendered(&outcome, message);
        assert!(
            error.contains(&format!("note: {signature}")),
            "`{message}` notes `{signature}`:\n{error}"
        );
    }
}

#[test]
fn a_proc_of_a_test_file_has_no_signature_to_note() {
    let (schemas, installed) = (Plugins(BTreeMap::new()), Vec::new());
    let helper = r#"check_deploy :: proc(target: str, ~dry := false) -> bool {
  target != ""
}

test "deploys" {
  _ = check_deploy()
}
"#;
    let (outcome, docs) = load_both(
        &[
            ("daemon.afk", DAEMON),
            ("apps/deploy.afk", APPS),
            ("apps/deploy_test.afk", helper),
        ],
        &schemas,
        &installed,
        Tests::Check,
    );
    assert!(
        docs.iter()
            .flat_map(|package| &package.entries)
            .all(|entry| entry.name != "check_deploy"),
        "`afk doc` has no entry for a test file's proc"
    );
    let error = rendered(&outcome, "missing argument target of check_deploy");
    assert!(
        !error.contains("note: check_deploy("),
        "no signature to note:\n{error}"
    );
}

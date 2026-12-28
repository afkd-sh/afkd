//! The real-world config **contract corpus**, in the afk language.
//!
//! A directory of hand-written cases under `tests/fixtures/`, each a self-contained,
//! realistic package tree whose entry is `<case>/daemon.afk`, walked by two
//! table-driven tests: `valid/` cases must load **and** validate and match an in-band
//! expectation, and also round-trip each lowered program through `serde_json` equal (its
//! procs, agents, lanes, secrets, script `main`, every service's bodies and the jail
//! registry), and `invalid/` cases must be rejected with exactly one §18.1 diagnostic,
//! whose message and span the case pins.
//!
//! The expectation for each case is baked into its `daemon.afk` as a small block of
//! `//@ key: value` comment lines at the top — `//` comments the lexer ignores, so
//! every case is a real config reusable verbatim. **Adding a case is just adding a
//! directory**: the header is the case, no new Rust is needed.
//!
//! This binds only to the public surface — `afkd_app::{load, validate_report,
//! service_plan}` and the re-exported config types — so the corpus
//! stays an independent integration test, but for one test, which also loads a config it
//! writes to a temp dir and composes its lowered sandboxes through
//! `afkd_sandbox::compose`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Debug;
use std::path::{Path, PathBuf};

use afkd_app::afkd_lang::ir::Code;
use afkd_app::afkd_lang::{Config, ConfigError, Sandbox, Service, SettingsValue, SCRATCH_BIND};
use afkd_app::{load, service_plan, validate_report, ProviderRegistry};
use afkd_engine::sandbox::{SandboxPolicy, SandboxStack, SpawnDirs};
use afkd_sandbox::{compose, FsMode, ResolvedPolicy};
use serde::de::DeserializeOwned;
use serde::Serialize;

/// The three breadth families every positive case is tagged with.
const FAMILIES: [&str; 3] = ["clock", "structural", "watch"];

/// The registered trigger kinds the positive corpus must cover as a union: every
/// kind `ProviderRegistry::builtin` (`crates/app/src/factories.rs`) inserts but
/// `monthly`, which the shipped gallery's `19-monthly-report` exercises instead. If a kind
/// is added or removed there, this set — and a case exercising it — moves with it.
const REGISTERED_TRIGGER_KINDS: [&str; 6] = [
    "interval", "daily", "hourly", "fswatch", "webhook", "manual",
];

/// The file a case's header lives in, and the entry its load starts from.
const ENTRY: &str = "daemon.afk";

// --- The in-band header ------------------------------------------------------

/// A case's declared outcome: load+validate Ok, or rejected.
enum Expect {
    Ok,
    Err,
}

/// One case's parsed `//@` header — its in-band contract. The mandatory keys
/// (`family`/`expect`/`services`/`triggers` on a positive; `expect`/`message`/`span`
/// on a negative) are validated by the per-case runner; the rest are asserted only when
/// present.
struct Header {
    family: Option<String>,
    expect: Expect,
    services: Option<usize>,
    triggers: Vec<String>,
    agents: Vec<String>,
    sandboxes: Vec<String>,
    procs: Vec<String>,
    sandbox_net: Vec<(String, Vec<String>)>,
    sandbox_read_write: Vec<(String, Vec<String>)>,
    sandbox_read_only: Vec<(String, Vec<String>)>,
    agent_allow: Vec<(String, Vec<String>)>,
    env: Vec<String>,
    message: Option<String>,
    span: Option<Span>,
    file: Option<String>,
}

/// A diagnostic's `line:col-end_line:end_col`, all 1-based as §18.1 reports them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Span {
    line: u64,
    col: u64,
    end_line: u64,
    end_col: u64,
}

/// Reads a case's leading comment block into a [`Header`]. Each `//@ key: value` line
/// is one directive; an ordinary `//` comment is skipped; the first non-comment,
/// non-blank line (the first code line) ends the header. An unrecognized directive is a
/// hard test failure (it guards header typos).
fn parse_header(source: &str, case: &str) -> Header {
    let mut family = None;
    let mut expect: Option<Expect> = None;
    let mut services = None;
    let mut triggers = Vec::new();
    let mut agents = Vec::new();
    let mut sandboxes = Vec::new();
    let mut procs = Vec::new();
    let mut sandbox_net = Vec::new();
    let mut sandbox_read_write = Vec::new();
    let mut sandbox_read_only = Vec::new();
    let mut agent_allow = Vec::new();
    let mut env = Vec::new();
    let mut message = None;
    let mut span = None;
    let mut file = None;

    for raw in source.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        // The first non-comment line ends the header.
        let Some(after_slashes) = line.strip_prefix("//") else {
            break;
        };
        // A `//@ …` directive, or an ordinary `//` comment we skip.
        let Some(body) = after_slashes.trim_start().strip_prefix('@') else {
            continue;
        };
        let (key, value) = body
            .split_once(':')
            .unwrap_or_else(|| panic!("{case}: header directive missing `:` -> `{}`", body.trim()));
        let key = key.trim();
        let value = value.trim();
        let tokens: Vec<String> = value.split_whitespace().map(str::to_owned).collect();

        match key {
            "family" => family = Some(req(&tokens, 0, case, key).to_owned()),
            "expect" => expect = Some(parse_expect(&tokens, case)),
            "services" => {
                services = Some(
                    req(&tokens, 0, case, key)
                        .parse()
                        .unwrap_or_else(|_| panic!("{case}: `services` is not a number")),
                );
            }
            "triggers" => triggers = tokens,
            "agents" => agents = tokens,
            "jails" => sandboxes = tokens,
            "procs" => procs = tokens,
            "jail-net" => {
                sandbox_net.push((req(&tokens, 0, case, key).to_owned(), tokens[1..].to_vec()));
            }
            "jail-rw" => {
                sandbox_read_write
                    .push((req(&tokens, 0, case, key).to_owned(), tokens[1..].to_vec()));
            }
            "jail-ro" => {
                sandbox_read_only
                    .push((req(&tokens, 0, case, key).to_owned(), tokens[1..].to_vec()));
            }
            "agent-allow" => {
                agent_allow.push((req(&tokens, 0, case, key).to_owned(), tokens[1..].to_vec()));
            }
            "env" => env = tokens,
            // The message is the rest of the line verbatim: it holds quotes and spaces.
            "message" => message = Some(value.to_owned()),
            "span" => span = Some(parse_span(value, case)),
            "file" => file = Some(req(&tokens, 0, case, key).to_owned()),
            other => panic!("{case}: unknown header directive `{other}`"),
        }
    }

    Header {
        family,
        expect: expect.unwrap_or_else(|| panic!("{case}: missing `expect` directive")),
        services,
        triggers,
        agents,
        sandboxes,
        procs,
        sandbox_net,
        sandbox_read_write,
        sandbox_read_only,
        agent_allow,
        env,
        message,
        span,
        file,
    }
}

/// The `i`th token of a directive, or a hard failure naming the case and key.
fn req<'a>(tokens: &'a [String], i: usize, case: &str, key: &str) -> &'a str {
    tokens.get(i).map_or_else(
        || panic!("{case}: `{key}` directive is missing a token at position {i}"),
        String::as_str,
    )
}

/// Parses `expect: ok` / `expect: err`.
fn parse_expect(tokens: &[String], case: &str) -> Expect {
    match req(tokens, 0, case, "expect") {
        "ok" => Expect::Ok,
        "err" => Expect::Err,
        other => panic!("{case}: `expect` must be `ok` or `err`, got `{other}`"),
    }
}

/// Parses `span: <line>:<col>-<end_line>:<end_col>`.
fn parse_span(value: &str, case: &str) -> Span {
    let point = |text: &str| -> Option<(u64, u64)> {
        let (line, col) = text.split_once(':')?;
        Some((line.trim().parse().ok()?, col.trim().parse().ok()?))
    };
    let span = value.split_once('-').and_then(|(start, end)| {
        let ((line, col), (end_line, end_col)) = (point(start)?, point(end)?);
        Some(Span {
            line,
            col,
            end_line,
            end_col,
        })
    });
    span.unwrap_or_else(|| {
        panic!("{case}: `span` must be `line:col-end_line:end_col`, got `{value}`")
    })
}

// --- The model reads ---------------------------------------------------------

/// Every environment variable name a service-level `env` baseline binds. A
/// `with env.vars(…)` scope is code, not config data, so it is not read here. Backs the
/// `env:` directive.
fn env_names(config: &Config) -> BTreeSet<String> {
    config
        .services
        .iter()
        .flat_map(|svc| svc.env.iter().map(|binding| binding.name.clone()))
        .collect()
}

/// The atoms a sandbox policy carries under `key` (`read_only`/`read_write`),
/// flattening scalar and list shapes the same way `validate.rs::entry_atoms` does, less
/// the [`SCRATCH_BIND`] every lowered sandbox gains.
fn sandbox_paths<'a>(sandbox: &'a Sandbox, key: &str) -> BTreeSet<&'a str> {
    sandbox
        .policy
        .entries()
        .iter()
        .filter(|e| e.key == key)
        .flat_map(|e| match &e.value {
            Some(SettingsValue::Scalar(s)) => vec![s.as_str()],
            Some(SettingsValue::List(items)) => items.iter().map(String::as_str).collect(),
            Some(SettingsValue::Nil) | None => Vec::new(),
        })
        .filter(|atom| *atom != SCRATCH_BIND)
        .collect()
}

// --- Per-case assertions -----------------------------------------------------

/// Sends `value` through `serde_json` and back, and asserts it comes back equal, naming the case
/// and the `part` of its lowered program that differs.
fn assert_round_trips<T>(value: &T, name: &str, part: &str)
where
    T: Serialize + DeserializeOwned + PartialEq + Debug,
{
    let text = serde_json::to_string(value)
        .unwrap_or_else(|e| panic!("{name}: {part} does not serialise: {e}"));
    let read: T = serde_json::from_str(&text)
        .unwrap_or_else(|e| panic!("{name}: {part} does not read back: {e}"));
    assert_eq!(&read, value, "{name}: {part} differs after a round trip");
}

/// Asserts a loaded config's lowered program survives `serde_json`, part by part: its procs,
/// agents, lanes, secrets, script `main`, every service's bodies and the jail registry the
/// engine is handed, so what a confined process is sent reads back as it was.
fn round_trips(config: &Config, name: &str) {
    assert_round_trips(&config.workflows, name, "workflows");
    assert_round_trips(&config.agents, name, "agents");
    assert_round_trips(&config.queues, name, "queues");
    assert_round_trips(&config.secrets, name, "secrets");
    assert_round_trips(&config.main, name, "main");

    let bodies: Vec<&Code> = config.services.iter().flat_map(Service::bodies).collect();
    let text = serde_json::to_string(&bodies)
        .unwrap_or_else(|e| panic!("{name}: service bodies do not serialise: {e}"));
    let read: Vec<Code> = serde_json::from_str(&text)
        .unwrap_or_else(|e| panic!("{name}: service bodies do not read back: {e}"));
    assert!(
        bodies.iter().copied().eq(read.iter()),
        "{name}: service bodies differ after a round trip"
    );

    // `afkd_app::sandbox_registry` is crate-private, so the registry is built as it builds it.
    let registry: Vec<(String, SandboxPolicy)> = config
        .sandboxes
        .iter()
        .map(|s| (s.name.clone(), SandboxPolicy::new(s.policy.clone())))
        .collect();
    assert_round_trips(&registry, name, "the jail registry");
}

/// Asserts a positive case is a contract: it loads **and** validates (both layers,
/// hermetic), its lowered model matches the header's mandatory facts, every service has
/// an `on_run`, and each present optional directive holds.
fn run_valid_case(entry: &Path, header: &Header, name: &str) {
    let config = load(entry, &ProviderRegistry::builtin())
        .unwrap_or_else(|e| panic!("{name}: expected to load, got {e}"));
    let report = validate_report(entry, &ProviderRegistry::builtin());
    assert!(
        report.errors.is_empty(),
        "{name}: expected to validate, got {:?}",
        report.errors
    );
    round_trips(&config, name);

    assert!(
        matches!(header.expect, Expect::Ok),
        "{name}: a valid case must declare `expect: ok`"
    );

    let family = header
        .family
        .as_deref()
        .unwrap_or_else(|| panic!("{name}: positive case missing `family`"));
    assert!(
        FAMILIES.contains(&family),
        "{name}: `family: {family}` is not one of {FAMILIES:?}"
    );

    let services = header
        .services
        .unwrap_or_else(|| panic!("{name}: positive case missing `services`"));
    assert_eq!(
        config.services.len(),
        services,
        "{name}: service count differs"
    );

    assert!(
        !header.triggers.is_empty(),
        "{name}: positive case missing `triggers`"
    );
    let kinds: Vec<String> = service_plan(&config).map(|d| d.trigger_kind).collect();
    assert_eq!(kinds, header.triggers, "{name}: trigger kinds differ");

    // Every service has an `on_run`, header or not.
    for svc in &config.services {
        assert!(
            svc.on_trigger.is_some(),
            "{name}: service `{}` has no `on_run`",
            svc.name
        );
    }

    // Optional directives, each checked only when present.
    for agent in &header.agents {
        assert!(
            config.agents.iter().any(|a| &a.name == agent),
            "{name}: `agents` names `{agent}`, which is not defined"
        );
    }
    for sandbox in &header.sandboxes {
        assert!(
            config.sandboxes.iter().any(|s| &s.name == sandbox),
            "{name}: `jails` names `{sandbox}`, which is not defined"
        );
    }
    for proc in &header.procs {
        assert!(
            config.workflows.iter().any(|w| &w.name == proc),
            "{name}: `procs` names `{proc}`, which is not defined"
        );
    }
    for (sandbox, entries) in &header.sandbox_net {
        let sb = find_sandbox(&config, sandbox, name);
        assert_eq!(
            &sb.policy.list("network"),
            entries,
            "{name}: sandbox `{sandbox}` network differs"
        );
    }
    for (sandbox, paths) in &header.sandbox_read_write {
        assert_paths(&config, sandbox, "read_write", paths, name);
    }
    for (sandbox, paths) in &header.sandbox_read_only {
        assert_paths(&config, sandbox, "read_only", paths, name);
    }
    for (agent, allow) in &header.agent_allow {
        let a = config
            .agents
            .iter()
            .find(|a| &a.name == agent)
            .unwrap_or_else(|| panic!("{name}: `agent-allow` names undefined agent `{agent}`"));
        assert_eq!(
            &a.settings.list("allow"),
            allow,
            "{name}: agent `{agent}` allow differs"
        );
    }
    if !header.env.is_empty() {
        let bound = env_names(&config);
        for key in &header.env {
            assert!(
                bound.contains(key),
                "{name}: `env` names `{key}`, not bound anywhere; bound: {bound:?}"
            );
        }
    }
}

/// Asserts a negative case is rejected by `validate` with **exactly one** error — so a
/// cascade cannot pass for the fault the case is named for — and that the error is the
/// checker's §18.1 diagnostic with the message, span and file the header pins.
fn run_invalid_case(case_dir: &Path, header: &Header, name: &str) {
    assert!(
        matches!(header.expect, Expect::Err),
        "{name}: an invalid case must declare `expect: err`"
    );
    let message = header
        .message
        .as_deref()
        .unwrap_or_else(|| panic!("{name}: negative case missing `message`"));
    let span = header
        .span
        .unwrap_or_else(|| panic!("{name}: negative case missing `span`"));
    let rel = header.file.as_deref().unwrap_or(ENTRY);

    let report = validate_report(case_dir.join(ENTRY), &ProviderRegistry::builtin());
    let [finding] = report.errors.as_slice() else {
        let all: Vec<String> = report.errors.iter().map(|f| f.error.to_string()).collect();
        panic!(
            "{name}: expected exactly one error, got {}:\n{}",
            all.len(),
            all.join("\n")
        );
    };
    let ConfigError::Lang { json, .. } = &finding.error else {
        panic!(
            "{name}: expected a checker diagnostic, got {:?}",
            finding.error
        );
    };
    let diagnostic: serde_json::Value = serde_json::from_str(json)
        .unwrap_or_else(|e| panic!("{name}: the §18.1 JSON does not parse ({e}): {json}"));
    let number = |key: &str| {
        diagnostic[key]
            .as_u64()
            .unwrap_or_else(|| panic!("{name}: the diagnostic has no `{key}`: {json}"))
    };
    let actual = Span {
        line: number("line"),
        col: number("col"),
        end_line: number("end_line"),
        end_col: number("end_col"),
    };
    assert_eq!(diagnostic["message"], message, "{name}: message differs");
    assert_eq!(actual, span, "{name}: span differs");
    assert_eq!(diagnostic["severity"], "error", "{name}: severity differs");
    // The §18.1 `file` is relative to the entry's directory; the finding carries the
    // file as loaded, under the absolute corpus root.
    assert_eq!(diagnostic["file"], rel, "{name}: file differs");
    assert_eq!(
        finding.file,
        case_dir.join(rel),
        "{name}: finding file differs"
    );
}

fn find_sandbox<'a>(config: &'a Config, name: &str, case: &str) -> &'a Sandbox {
    config
        .sandboxes
        .iter()
        .find(|s| s.name == name)
        .unwrap_or_else(|| panic!("{case}: header references undefined sandbox `{name}`"))
}

fn assert_paths(config: &Config, sandbox: &str, key: &str, expected: &[String], name: &str) {
    let sb = find_sandbox(config, sandbox, name);
    let actual = sandbox_paths(sb, key);
    let expected: BTreeSet<&str> = expected.iter().map(String::as_str).collect();
    assert_eq!(
        actual, expected,
        "{name}: sandbox `{sandbox}` {key} paths differ"
    );
}

// --- The walks ---------------------------------------------------------------

/// The corpus root, anchored at the crate so the walk is hermetic — the same
/// `CARGO_MANIFEST_DIR` idiom the shipped-examples test uses. Absolute, so every
/// finding's file is too.
const FIXTURES_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures");

/// The case directories directly inside `dir`, sorted. A case's other package files
/// sit in its own subdirectories, so they are never walked as cases.
fn case_dirs(dir: &Path) -> Vec<PathBuf> {
    let mut cases: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", dir.display()))
        .map(|entry| entry.expect("dir entry").path())
        .filter(|p| p.is_dir())
        .collect();
    cases.sort();
    cases
}

fn case_name(path: &Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .expect("utf-8 case name")
        .to_owned()
}

/// A case's name and its parsed header, read from its `daemon.afk`.
fn read_case(case_dir: &Path) -> (String, Header) {
    let name = case_name(case_dir);
    let source = std::fs::read_to_string(case_dir.join(ENTRY))
        .unwrap_or_else(|e| panic!("{name}: no readable {ENTRY}: {e}"));
    let header = parse_header(&source, &name);
    (name, header)
}

#[test]
fn config_corpus_valid_fixtures_are_contracts() {
    let dir = Path::new(FIXTURES_ROOT).join("valid");

    let mut count = 0usize;
    let mut trigger_union = BTreeSet::new();
    let mut family_set = BTreeSet::new();
    for case_dir in case_dirs(&dir) {
        let (name, header) = read_case(&case_dir);
        run_valid_case(&case_dir.join(ENTRY), &header, &name);
        count += 1;
        trigger_union.extend(header.triggers.iter().cloned());
        if let Some(family) = &header.family {
            family_set.insert(family.clone());
        }
    }

    // At least thirty positive cases.
    assert!(count >= 30, "expected >= 30 positive cases, found {count}");
    // The union of trigger kinds covers every registered kind.
    for kind in REGISTERED_TRIGGER_KINDS {
        assert!(
            trigger_union.contains(kind),
            "no positive case exercises trigger kind `{kind}`; union: {trigger_union:?}"
        );
    }
    // Every breadth family appears.
    let families: BTreeSet<String> = FAMILIES.iter().map(ToString::to_string).collect();
    assert_eq!(
        family_set, families,
        "every breadth family must appear across the corpus"
    );
}

#[test]
fn config_corpus_invalid_fixtures_are_rejected() {
    let dir = Path::new(FIXTURES_ROOT).join("invalid");
    let cases = case_dirs(&dir);
    assert!(!cases.is_empty(), "the negative corpus has no case");
    for case_dir in cases {
        let (name, header) = read_case(&case_dir);
        run_invalid_case(&case_dir, &header, &name);
    }
}

// --- A nested sandbox that names no path -------------------------------------

/// The grant `compose` makes over the sandboxes `names` of `config`, outermost first, as
/// lowering left them, with `work` the work dir and `scratch` the run's scratch dir.
fn composed(config: &Config, names: &[&str], work: &Path, scratch: &Path) -> ResolvedPolicy {
    let stack = SandboxStack(
        names
            .iter()
            .map(|name| SandboxPolicy::new(find_sandbox(config, name, "nested").policy.clone()))
            .collect(),
    );
    let dirs =
        SpawnDirs::new(Some(work.to_path_buf()), Vec::new()).with_context(BTreeMap::from([(
            "scratch_dir".to_owned(),
            scratch.display().to_string(),
        )]));
    compose(&stack, &dirs)
        .expect("a well-formed stack composes")
        .expect("a non-empty stack composes to a policy")
}

/// A grant entry.
fn granted(path: &str, mode: FsMode) -> (PathBuf, FsMode) {
    (PathBuf::from(path), mode)
}

#[test]
fn a_nested_sandbox_naming_no_path_keeps_the_outer_paths() {
    let home = tempfile::TempDir::new().expect("a temp dir");
    let entry_file = home.path().join(ENTRY);
    std::fs::write(
        &entry_file,
        r#"import "afkd"
import "svc:manual"

repo_like :: jail {
  network    "index.crates.io:443"
  read_only  "/usr/", "/etc/ssl/"
  read_write "/srv/リポ"
}

offline :: jail {
  network [ ]
}

narrow :: jail {
  read_write "/srv/リポ/target"
}

nested :: service(manual) {
  on_run proc(run: afkd.Run) {
    jailed repo_like {
      jailed offline {
        $ true
      }
      jailed narrow {
        $ true
      }
    }
    jailed offline {
      $ true
    }
  }
}
"#,
    )
    .expect("the config is written");
    let config = load(&entry_file, &ProviderRegistry::builtin()).expect("the config loads");

    let work = Path::new("/work/リポ");
    let scratch = Path::new("/run/afkd/scratch/nested");
    let scratch_rw = granted("/run/afkd/scratch/nested", FsMode::ReadWrite);
    let grant = |names: &[&str]| -> BTreeSet<(PathBuf, FsMode)> {
        composed(&config, names, work, scratch)
            .fs
            .into_iter()
            .collect()
    };

    // An inner sandbox that names no path keeps the outer one's, and only narrows the network.
    assert_eq!(
        grant(&["repo_like", "offline"]),
        BTreeSet::from([
            granted("/usr", FsMode::ReadOnly),
            granted("/etc/ssl", FsMode::ReadOnly),
            granted("/srv/リポ", FsMode::ReadWrite),
            scratch_rw.clone(),
        ]),
        "[repo_like, offline] keeps the paths of repo_like"
    );
    assert!(
        composed(&config, &["repo_like", "offline"], work, scratch)
            .network
            .reaches_nothing(),
        "offline reaches no network"
    );

    // One that names its own path is still met with the outer's.
    assert_eq!(
        grant(&["repo_like", "narrow"]),
        BTreeSet::from([
            granted("/srv/リポ/target", FsMode::ReadWrite),
            scratch_rw.clone(),
        ]),
        "[repo_like, narrow] is met"
    );

    // With no level naming a path, the grant is the scratch dir alone.
    assert_eq!(
        grant(&["offline"]),
        BTreeSet::from([scratch_rw]),
        "[offline] alone grants the scratch dir"
    );

    // No stack grants the work dir, so each leaves it to the backend as an empty dir.
    for names in [
        &["repo_like", "offline"][..],
        &["repo_like", "narrow"],
        &["offline"],
    ] {
        assert_eq!(
            composed(&config, names, work, scratch).hidden_working_dir,
            Some(work.to_path_buf()),
            "{names:?} grants no path of the work dir"
        );
    }
}

//! The staged `env.NAME` (lang-v2 §14.6): until the next release makes it an error, it
//! loads as it always did, a `string` read where it is written, an unset one an error
//! unless `??` gives it a fallback, and warns with the `env.get("NAME")` it is now. The
//! one place in the repo that still writes it; the next change deletes this file.

mod support;

use afkd_lang::{
    check_top, format, needs_std_import, parse_settings, reads_env_by_field, resolve, CheckOptions,
    Diagnostic, SettingsFile, Severity, SourceFile,
};
use support::{
    assert_check, assert_text, config_dir, env_of, load_dir, typecheck, values, with_env,
    TestSchemas,
};

/// The resolver's and the checker's diagnostics for `dir`'s config under the environment
/// `vars`, and the constants of package `main` as [`values`] prints them.
fn load(dir: &std::path::Path, vars: &[(&str, &str)]) -> (Vec<Diagnostic>, String) {
    let program = load_dir(dir, &[]);
    let env = env_of(vars);
    let resolved = resolve(&program, &with_env(&[], &env));
    let schemas = TestSchemas::new();
    let opts = CheckOptions {
        installed: &[],
        schemas: &schemas,
        env: &env,
    };
    let checked = afkd_lang::check(&program, &resolved, &opts);
    let found = resolved
        .diagnostics
        .iter()
        .chain(&checked.diagnostics)
        .map(|d| d.diagnostic.clone())
        .collect();
    (found, values(&resolved, "main"))
}

/// `src` as a `top.afkd`, checked under the environment `vars`.
fn top(src: &str, vars: &[(&str, &str)]) -> Vec<Diagnostic> {
    let source = SourceFile::new("top.afkd", src);
    let parsed = parse_settings(source.text());
    let file = SettingsFile {
        file: None,
        source,
        body: parsed.body,
        diagnostics: parsed.diagnostics,
    };
    check_top(&file, &env_of(vars))
}

const EVERY_SITE: &str = r##"import "core"; import "core:env"; import "core:schedule"

HOME_DIR :: env.HOME
CARGO    :: "#{env.HOME}/.cargo/ — 日本 ✓"

work :: service(manual) {
  work_dir env.HOME
  on_run(run: core.Run) {
    h := env.HOME
    LOCAL :: env.HOME
    $ echo #{h} #{LOCAL} #{HOME_DIR} #{CARGO}
  }
}
"##;

#[test]
fn env_name_loads_at_every_site_with_one_warning_each() {
    let dir = config_dir(&[("daemon.afkd", EVERY_SITE)]);
    let vars = [("HOME", "/home/ユーザー ✓")];
    let (found, consts) = load(dir.path(), &vars);
    assert!(
        found.iter().all(|d| d.severity == Severity::Warning),
        "{found:?}"
    );
    assert!(found.iter().all(reads_env_by_field), "{found:?}");
    assert!(!found.iter().any(needs_std_import), "{found:?}");
    // One warning per read, at the read itself: two constants, a setting, a local and a
    // local definition.
    let at: Vec<&str> = found
        .iter()
        .map(|d| &EVERY_SITE[d.span.start..d.span.end])
        .collect();
    assert_eq!(at, ["env.HOME"; 5], "{found:?}");
    assert_eq!(found[0].message, "env.HOME is now env.get(\"HOME\")");
    assert!(
        consts.contains("HOME_DIR [HOME_DIR] = \"/home/ユーザー ✓\"\n"),
        "{consts}"
    );
    assert!(
        consts.contains("CARGO [CARGO] = \"/home/ユーザー ✓/.cargo/ — 日本 ✓\"\n"),
        "{consts}"
    );
    assert_text(
        &typecheck(dir.path(), &[], &vars),
        r##"daemon.afkd:3:13: warning: env.HOME is now env.get("HOME")
HOME_DIR :: env.HOME
            ^^^^^^^^
  hint: write env.get("HOME")
  note: env.get(name) reads a variable when it is evaluated, and is nil when it is unset
daemon.afkd:4:16: warning: env.HOME is now env.get("HOME")
CARGO    :: "#{env.HOME}/.cargo/ — 日本 ✓"
               ^^^^^^^^
  hint: write env.get("HOME")
  note: env.get(name) reads a variable when it is evaluated, and is nil when it is unset
daemon.afkd:7:12: warning: env.HOME is now env.get("HOME")
  work_dir env.HOME
           ^^^^^^^^
  hint: write env.get("HOME")
  note: env.get(name) reads a variable when it is evaluated, and is nil when it is unset
daemon.afkd:9:10: warning: env.HOME is now env.get("HOME")
    h := env.HOME
         ^^^^^^^^
  hint: write env.get("HOME")
  note: env.get(name) reads a variable when it is evaluated, and is nil when it is unset
daemon.afkd:10:14: warning: env.HOME is now env.get("HOME")
    LOCAL :: env.HOME
             ^^^^^^^^
  hint: write env.get("HOME")
  note: env.get(name) reads a variable when it is evaluated, and is nil when it is unset
"##,
    );
}

#[test]
fn the_hint_writes_the_name_the_file_binds() {
    let dir = config_dir(&[(
        "daemon.afkd",
        "import \"core:env\" as e\n\nTOKEN :: e.GH_TOKEN ?? \"none\"\n",
    )]);
    let (found, consts) = load(dir.path(), &[]);
    let [warning] = found.as_slice() else {
        panic!("one warning: {found:?}")
    };
    assert_eq!(warning.message, "e.GH_TOKEN is now e.get(\"GH_TOKEN\")");
    assert!(reads_env_by_field(warning));
    assert!(
        warning
            .labels
            .iter()
            .any(|l| l.message == "write e.get(\"GH_TOKEN\")"),
        "{warning:?}"
    );
    assert!(consts.contains("TOKEN [TOKEN] = \"none\"\n"), "{consts}");
}

#[test]
fn an_unset_env_name_is_still_a_load_error_and_coalesce_still_takes_it() {
    // The staged read keeps its load-time rules: unset is an error anywhere but the left
    // of `??`, and an empty variable is the value "", which `??` keeps.
    let dir = config_dir(&[(
        "daemon.afkd",
        r##"import "core:env"; import "vendor:claude"

TOKEN   :: env.GH_TOKEN
FALLS   :: env.GH_TOKEN ?? "x"
EMPTY   :: env.EMPTY_VAR ?? "x"
CHAINED :: env.GH_TOKEN ?? env.EMPTY_VAR ?? "x"
builder :: agent(claude) {
  model env.MODEL
  on_stop() {
    token := env.GH_TOKEN
  }
}
"##,
    )]);
    let vars = [("EMPTY_VAR", "")];
    assert_check(
        dir.path(),
        &[],
        &vars,
        r##"daemon.afkd:3:12: error: environment variable GH_TOKEN is not set
TOKEN   :: env.GH_TOKEN
           ^^^^^^^^^^^^
  hint: set it in the daemon's environment, or read it with env.get("GH_TOKEN") ?? "…"
daemon.afkd:8:9: error: environment variable MODEL is not set
  model env.MODEL
        ^^^^^^^^^
  hint: set it in the daemon's environment, or read it with env.get("MODEL") ?? "…"
daemon.afkd:10:14: error: environment variable GH_TOKEN is not set
    token := env.GH_TOKEN
             ^^^^^^^^^^^^
  hint: set it in the daemon's environment, or read it with env.get("GH_TOKEN") ?? "…"
"##,
    );
    let (_, consts) = load(dir.path(), &vars);
    for line in [
        "CHAINED [CHAINED] = \"\"\n",
        "EMPTY [EMPTY] = \"\"\n",
        "FALLS [FALLS] = \"x\"\n",
        "TOKEN [TOKEN] = -\n",
    ] {
        assert!(consts.contains(line), "{line} is not in {consts}");
    }
}

#[test]
fn a_settings_file_reads_env_name_with_the_warning() {
    let src = "endpoint \"orion:8788\"\npassword env.AFKD_PASSWORD\n";
    let found = top(src, &[("AFKD_PASSWORD", "s3cret — 日本")]);
    let [warning] = found.as_slice() else {
        panic!("one warning: {found:?}")
    };
    assert!(reads_env_by_field(warning));
    assert!(!needs_std_import(warning));
    assert_eq!(
        &src[warning.span.start..warning.span.end],
        "env.AFKD_PASSWORD"
    );
    assert_eq!(
        warning.message,
        "env.AFKD_PASSWORD is now env.get(\"AFKD_PASSWORD\")"
    );
    // `??` takes it, so unset is not an error there.
    let fallback = top("password env.AFKD_PASSWORD ?? \"none\"\n", &[]);
    assert!(fallback.iter().all(reads_env_by_field), "{fallback:?}");
    assert_eq!(fallback.len(), 1, "{fallback:?}");
    // Unset, a `string` read is an error first, then the warning.
    let unset = top(src, &[]);
    let severities: Vec<Severity> = unset.iter().map(|d| d.severity).collect();
    assert_eq!(
        severities,
        [Severity::Error, Severity::Warning],
        "{unset:?}"
    );
}

#[test]
fn fmt_rewrites_nothing() {
    // The warning is the checker's, and the printer prints a member as written: every
    // read stays `env.HOME`, and a formatted file formats to itself.
    let formatted = format(EVERY_SITE).expect("formats");
    assert_eq!(formatted.matches("env.HOME").count(), 5, "{formatted}");
    assert!(!formatted.contains("env.get"), "{formatted}");
    assert_eq!(format(&formatted).as_deref(), Ok(formatted.as_str()));
}

#[test]
fn only_the_env_name_warning_reads_env_by_field() {
    // A std name without its import warns too, and an `env[…]` is an error: neither is
    // the `env.NAME` warning.
    let dir = config_dir(&[(
        "daemon.afkd",
        "\nA :: env.get(\"A\") ?? \"a\"\nB :: env[\"B\"] ?? \"b\"\n",
    )]);
    let (found, _) = load(dir.path(), &[]);
    assert!(found.iter().any(needs_std_import), "{found:?}");
    assert!(
        found.iter().any(|d| d.severity == Severity::Error),
        "{found:?}"
    );
    assert!(!found.iter().any(reads_env_by_field), "{found:?}");
}

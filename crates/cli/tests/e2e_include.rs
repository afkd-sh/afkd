//! End-to-end **include splicing** tests: prove an `include`d definition is
//! spliced into the config graph and actually *runs* through the whole binary —
//! the happy path that `cli.rs` only covers in its missing/cycle failure modes —
//! plus the **drop-in directory** shape, driven against a real `read_dir` (which on
//! ext4 hands entries back in hash order, so the expansion's own sort is the only
//! thing that can produce the asserted order).
//!
//! `include` targets resolve relative to the main config file's directory
//! (`<dir>/.config/afkd/`), so the included `.conf` is written there with `write_sibling`.

mod common;

use common::*;

/// `afkd validate` over the seeded default config, returning `(stdout, stderr, code)`.
fn validate(dir: &std::path::Path) -> (String, String, Option<i32>) {
    let out = run_subcommand(dir, "validate");
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code(),
    )
}

/// The default `afkd.conf` carries only an `include "extra.conf"` directive; the
/// service that does the guarded, marker-touching work lives entirely in the
/// included file. If the artifact the *included* service produces appears, the
/// include was spliced and executed end-to-end.
#[test]
fn included_definitions_are_spliced_and_run() {
    let dir = v1::dir_with_config(r#"include "extra.conf""#);
    write_sibling(
        dir.path(),
        "extra.conf",
        r#"
        service worker {
          trigger interval { every 100ms }
          run {
            if run_cmd "test ! -f done.marker" {
              run_cmd "echo from-include > spliced.txt"
              run_cmd "touch done.marker"
            }
          }
        }
        "#,
    );

    let out = run_observing(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert_eq!(
        read_trimmed(dir.path(), "spliced.txt"),
        "from-include",
        "the service defined only in the included file ran"
    );

    // ADR-0075: the fragment was picked up by a **bare** `include "<name>.conf"`
    // sitting directly beside `afkd.conf`, and afkd created no `conf/` subdirectory to
    // hold it — that directory was never an afkd concept, only a shape one operator's own
    // config happened to spell. The whole config dir is exactly the two files.
    let mut entries: Vec<String> = std::fs::read_dir(config_dir(dir.path()))
        .expect("the config dir exists")
        .map(|e| {
            e.expect("dir entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    entries.sort();
    assert_eq!(
        entries,
        vec!["afkd.conf".to_string(), "extra.conf".to_string()],
        "the fragment sits beside afkd.conf, with no `conf/` subdirectory"
    );
}

#[test]
fn a_drop_in_directory_is_spliced_in_byte_order() {
    // The real filesystem, through `FsLoader`: a `conf.d/` written in a creation order
    // that disagrees with byte order, holding a hidden fragment, a non-matching file and
    // a *directory* whose name ends in `.conf`. `validate`'s "Checked N files" listing
    // prints the walk's discovery order, so it pins the expansion order AND that the
    // three skipped entries never entered the closure.
    let dir = v1::dir_with_config(
        "workflow before { run_cmd \"true\" }\n\
         include \"conf.d/*.conf\"\n\
         workflow after { run_cmd \"true\" }\n",
    );
    // Creation order 20 → 2 → 10; byte order is 10 → 2 → 20 ('1' < '2', and '-' < '0').
    write_sibling(
        dir.path(),
        "conf.d/20-watch.conf",
        "workflow twenty { run_cmd \"true\" }\n",
    );
    write_sibling(
        dir.path(),
        "conf.d/2-services.conf",
        "workflow two { run_cmd \"true\" }\n",
    );
    write_sibling(
        dir.path(),
        "conf.d/10-agents.conf",
        "workflow ten { run_cmd \"true\" }\n",
    );
    // Never expanded into: hidden, non-matching, and a directory (whose own `.conf`
    // child would be a parse error if the walk ever recursed into it).
    write_sibling(
        dir.path(),
        "conf.d/.draft.conf",
        "workflow draft { run_cmd \"true\" }\n",
    );
    write_sibling(dir.path(), "conf.d/notes.md", "not a config at all\n");
    write_sibling(
        dir.path(),
        "conf.d/nested.conf/inner.conf",
        "workflow nested { run_cmd \"true\" }\n",
    );

    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "the drop-in directory validates: {stderr}");
    let listing = format!(
        "Checked 4 files under {}:\n    afkd.conf\n    conf.d/10-agents.conf\n    \
         conf.d/2-services.conf\n    conf.d/20-watch.conf\n",
        config_dir(dir.path()).display()
    );
    assert!(
        stdout.contains(&listing),
        "expected the byte-ordered closure\n{listing}\nin:\n{stdout}"
    );
    for skipped in ["draft", "notes.md", "nested"] {
        assert!(
            !stdout.contains(skipped) && !stderr.contains(skipped),
            "`{skipped}` must never enter the closure: {stdout}{stderr}"
        );
    }
}

#[test]
fn an_empty_drop_in_directory_warns_in_source_position() {
    // An empty `conf.d/` stays legal — the config still loads `✓ valid`, exit 0 — but the
    // no-op include is never silent. The directive sits on the LAST line, after two
    // semantic warnings, so the row can only land last by being sorted into source
    // position rather than by being appended.
    let dir = v1::dir_with_config(
        "workflow hollow { }\n\
         bind {\n  listen \"198.51.100.4:7777\"\n  password none\n}\n\
         include \"conf.d/*.conf\"\n",
    );
    std::fs::create_dir_all(config_dir(dir.path()).join("conf.d")).expect("mk the empty conf.d");

    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "warnings alone stay valid: {stderr}");
    assert!(stdout.contains(": valid"), "{stdout}");
    let rows: Vec<&str> = stderr.lines().filter(|l| l.contains('⚠')).collect();
    assert_eq!(rows.len(), 3, "three nudges, one card: {stderr}");
    assert!(
        rows[2].contains("afkd.conf:6")
            && rows[2].contains("No file matches `conf.d/*.conf` — the include adds nothing")
            && rows[2].contains("→ Check the directory and the pattern, or drop the include"),
        "the walk's note renders last, at its own line: {stderr}"
    );
    assert!(
        rows[0].contains("afkd.conf:1") && rows[1].contains("afkd.conf:2"),
        "the semantic notes keep their earlier source positions: {stderr}"
    );
}

#[test]
fn a_fragment_reached_from_two_files_is_spliced_once() {
    // Reached twice, spliced once, `✓ valid`.
    let dir = v1::dir_with_config("include \"a.conf\"\ninclude \"b.conf\"\n");
    for leaf in ["a.conf", "b.conf"] {
        write_sibling(dir.path(), leaf, "include \"shared.conf\"\n");
    }
    write_sibling(
        dir.path(),
        "shared.conf",
        "const HELPER \"/opt/helper\"\n\
         workflow helper { run_cmd \"@HELPER\" }\n\
         service shared_svc {\n  trigger interval { every 1h }\n  run { run_workflow helper }\n}\n",
    );

    let (stdout, stderr, code) = validate(dir.path());
    assert_eq!(code, Some(0), "the diamond loads clean: {stderr}");
    assert!(
        !stderr.contains("defined twice"),
        "the shared fragment must splice once: {stderr}"
    );
    assert!(
        stdout.contains("Checked 4 files") && stdout.contains("shared.conf"),
        "the fragment is listed once, in first-discovery order: {stdout}"
    );
}

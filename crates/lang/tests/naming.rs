//! Naming conventions (reference §1.5): the example of lang-design §2.4 as a load reports it,
//! and a clean pass over every `.afk` file in the repo. Each misnamed declaration's error is a
//! conformance case in `tests/conformance/names/`.

use std::fs;
use std::path::Path;

use afkd_lang::{naming, parse, SourceFile};

use crate::support::{self, afk_files, assert_check, config_dir};

#[test]
fn the_specs_example_is_what_a_load_reports() {
    // §2.4's example, from a file whose line 5 declares `sites`.
    let spec = include_str!("../../../docs/lang-design.md");
    let section = spec
        .split_once("### 2.4 Identifiers and case")
        .expect("lang-design.md has a §2.4")
        .1;
    let example = section
        .split_once("```\n")
        .and_then(|(_, block)| block.split_once("```"))
        .expect("§2.4 has an example")
        .0;
    let dir = config_dir(&[(
        "daemon.afk",
        "\n\nREPO :: \"/srv/afkd\"\n\nsites :: { blog: \"/srv/blog\" }\n",
    )]);
    assert_check(dir.path(), &[], &[], example);
}

#[test]
fn every_afk_file_in_the_repo_is_named_by_the_rules() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut files = Vec::new();
    afk_files(&root, &mut files);
    let found: Vec<String> = files
        .iter()
        .map(|path| {
            let rel = path.strip_prefix(&root).unwrap();
            rel.to_string_lossy().replace('\\', "/")
        })
        .collect();
    for expected in [
        "crates/app/assets/default-config.afk",
        "crates/lang/tests/fixtures/selfdev/selfdev/selfdev.afk",
        "crates/cli/tests/fixtures/tree/tools/tools.afk",
    ] {
        assert!(
            found.iter().any(|f| f == expected),
            "{expected} not in {found:?}"
        );
    }
    let mut report = String::new();
    for (path, rel) in files.iter().zip(&found) {
        let source = SourceFile::new(rel, fs::read_to_string(path).unwrap());
        let parsed = parse(source.text(), support::agents());
        for diagnostic in naming::check(&parsed.file, source.text()) {
            report.push_str(&diagnostic.render(&source));
        }
    }
    assert!(report.is_empty(), "{report}");
}

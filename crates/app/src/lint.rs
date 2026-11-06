//! `afkd lint`'s style rules: what a config should keep that the loader and the formatter leave
//! alone. Each rule runs over each file of the closure `validate` checked, after a clean
//! `validate`, and a new rule is one more entry in [`LINT_RULES`]. A finding is a §18.1 warning,
//! rendered as `validate` renders one, whose message leads with the rule's name.

use std::fs;
use std::path::{Path, PathBuf};

use afkd_lang::{Diagnostic, SourceFile, Span};

use crate::runs::plural;

/// The longest line, in characters, the `line-length` rule passes.
pub const MAX_LINE_CHARS: usize = 100;

/// One style rule: the name a finding carries, what it checks, and the check itself.
#[derive(Debug, Clone, Copy)]
pub struct LintRule {
    /// The rule's kebab-case name, which leads every finding it makes.
    pub name: &'static str,
    /// What the rule checks, as one sentence on one line.
    pub description: &'static str,
    /// The findings in one file, without the rule's name, which the runner adds.
    check: fn(&SourceFile) -> Vec<Diagnostic>,
}

/// Every rule `afkd lint` runs, in the order its findings print within a file.
pub const LINT_RULES: &[LintRule] = &[LintRule {
    name: "line-length",
    description: "No line is longer than 100 characters.",
    check: line_length,
}];

/// One rule broken in one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LintFinding {
    /// The name of the rule it breaks.
    pub rule: &'static str,
    /// The file it is in, as the load read it.
    pub file: PathBuf,
    /// The §18.1 text form, ending in a newline.
    pub rendered: String,
    /// The §18.1 JSON object, for `--log-format json`.
    pub json: String,
}

/// Runs every rule over each of `files`, the closure the config at `root` loads, and returns
/// the findings in file order, then rule order, then line order. A file prints relative to
/// `root`'s directory, as the load's own diagnostics print it.
///
/// # Errors
///
/// A file that cannot be read, as `cannot read <path>: <error>`.
pub fn lint_files(root: &Path, files: &[PathBuf]) -> Result<Vec<LintFinding>, String> {
    let dir = match root.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    let mut findings = Vec::new();
    for path in files {
        let text = fs::read_to_string(path)
            .map_err(|err| format!("cannot read {}: {err}", path.display()))?;
        let file = SourceFile::new(display(dir, path), text);
        for rule in LINT_RULES {
            for mut diagnostic in (rule.check)(&file) {
                diagnostic.message = format!("{}: {}", rule.name, diagnostic.message);
                findings.push(LintFinding {
                    rule: rule.name,
                    file: path.clone(),
                    rendered: diagnostic.render(&file),
                    json: diagnostic.to_json(&file),
                });
            }
        }
    }
    Ok(findings)
}

/// The verdict line: `✓ <root>: no findings — 1 rule over 3 files`, or `✗` with the count.
#[must_use]
pub fn lint_verdict(root: &str, findings: usize, files: usize) -> String {
    let rules = LINT_RULES.len();
    let (glyph, found) = if findings == 0 {
        ('✓', "no findings".to_owned())
    } else {
        ('✗', format!("{findings} finding{}", plural(findings)))
    };
    format!(
        "{glyph} {root}: {found} — {rules} rule{} over {files} file{}",
        plural(rules),
        plural(files)
    )
}

/// The `line-length` rule: one finding per line longer than [`MAX_LINE_CHARS`] characters,
/// at the first character past the limit. A line ends at `\n`, and a `\r` before it is the
/// line ending too, so neither counts.
fn line_length(file: &SourceFile) -> Vec<Diagnostic> {
    let mut findings = Vec::new();
    let mut start = 0;
    for raw in file.text().split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if let Some((over, _)) = line.char_indices().nth(MAX_LINE_CHARS) {
            let chars = MAX_LINE_CHARS + line[over..].chars().count();
            let at = start + over;
            findings.push(Diagnostic::warning(
                Span::new(at, at),
                format!("line is {chars} characters long, over the limit of {MAX_LINE_CHARS}"),
            ));
        }
        start += raw.len() + 1;
    }
    findings
}

/// `path` as the load's diagnostics print it: relative to `dir` and `/`-separated, or in
/// full outside it.
fn display(dir: &Path, path: &Path) -> String {
    match path.strip_prefix(dir) {
        Ok(rel) => rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/"),
        Err(_) => path.display().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The 1-based `(line, col)` of each `line-length` finding in `text`.
    fn positions(text: &str) -> Vec<(usize, usize)> {
        let file = SourceFile::new("daemon.afkd", text);
        line_length(&file)
            .iter()
            .map(|d| {
                let at = file.position(d.span.start);
                (at.line, at.col)
            })
            .collect()
    }

    #[test]
    fn line_length_counts_characters_not_bytes() {
        let ascii = |n: usize| "x".repeat(n);
        assert_eq!(positions(&ascii(100)), vec![], "100 ASCII characters pass");
        assert_eq!(
            positions(&ascii(101)),
            vec![(1, 101)],
            "101 ASCII characters"
        );
        // Two bytes each: a byte count would flag 100 of them.
        assert_eq!(positions(&"å".repeat(100)), vec![], "100 å pass");
        assert_eq!(positions(&"å".repeat(101)), vec![(1, 101)], "101 å");
        // The line ending is not counted, a CRLF one included.
        assert_eq!(positions(&format!("{}\r\n", ascii(100))), vec![], "CRLF");
        assert_eq!(positions(&format!("{}\n", ascii(100))), vec![], "LF");
        // A last line with no newline is a line.
        assert_eq!(
            positions(&format!("short\n{}", ascii(101))),
            vec![(2, 101)],
            "an unterminated last line"
        );
        // A tab is one character.
        assert_eq!(positions(&format!("\t{}", ascii(99))), vec![], "a tab");
        assert_eq!(
            positions(&format!("\t{}", ascii(100))),
            vec![(1, 101)],
            "a tab"
        );

        // A wide glyph is one character, and the caret sits under the 101st as a terminal
        // shows it: two columns for each of the 100 before it.
        let wide = "日".repeat(101);
        let file = SourceFile::new("daemon.afkd", wide.as_str());
        let found = line_length(&file);
        assert_eq!(found.len(), 1, "one finding: {found:?}");
        assert_eq!(file.position(found[0].span.start).col, 101, "at col 101");
        let rendered = found[0].render(&file);
        let lines: Vec<&str> = rendered.lines().collect();
        assert_eq!(
            lines,
            vec![
                "daemon.afkd:1:101: warning: line is 101 characters long, over the limit of 100",
                wide.as_str(),
                &format!("{}^", " ".repeat(200)),
            ],
            "{rendered}"
        );
    }

    #[test]
    fn every_kind_of_line_counts() {
        // One over-long line in a comment, a string, a prose block and code, each among
        // short lines that pass.
        let long = "w".repeat(90);
        let sum = vec!["1"; 50].join(" + ");
        let text = [
            "import \"afkd\"; import \"service:manual\"",
            "",
            &format!("// A comment that runs past the margin {long}"),
            "notes :: service(manual) {",
            "  on_run proc(run: afkd.Run) {",
            &format!("    $ echo \"a string that runs past the margin {long}\""),
            "    brief := `",
            &format!("      prose that runs past the margin, inside a block {long}"),
            "    `",
            &format!("    total := {sum}"),
            "  }",
            "}",
            "",
        ]
        .join("\n");
        let lines: Vec<usize> = positions(&text).into_iter().map(|(line, _)| line).collect();
        assert_eq!(lines, vec![3, 6, 8, 10], "{text}");
    }

    #[test]
    fn lint_files_names_the_rule_and_the_file() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("daemon.afkd");
        let package = home.path().join("lun/lun.afkd");
        fs::create_dir_all(package.parent().unwrap()).unwrap();
        let long = format!("// {}", "å".repeat(98));
        fs::write(&root, format!("import \"lun\"\n{long}\n")).unwrap();
        fs::write(&package, format!("{long}\n")).unwrap();

        let found = lint_files(&root, &[root.clone(), package.clone()]).unwrap();
        let heads: Vec<(&str, &Path, &str)> = found
            .iter()
            .map(|f| (f.rule, f.file.as_path(), f.rendered.lines().next().unwrap()))
            .collect();
        let message = "warning: line-length: line is 101 characters long, over the limit of 100";
        assert_eq!(
            heads,
            vec![
                (
                    "line-length",
                    root.as_path(),
                    &*format!("daemon.afkd:2:101: {message}")
                ),
                (
                    "line-length",
                    package.as_path(),
                    &*format!("lun/lun.afkd:1:101: {message}")
                ),
            ],
            "{found:?}"
        );
        for finding in &found {
            let json: serde_json::Value = serde_json::from_str(&finding.json).unwrap();
            assert_eq!(json["col"], 101, "{json}");
            assert_eq!(json["severity"], "warning", "{json}");
            let message = json["message"].as_str().unwrap();
            assert!(message.starts_with("line-length: "), "{json}");
        }

        // A file gone between the load and the lint is named.
        let gone = home.path().join("gone.afkd");
        let err = lint_files(&root, &[root.clone(), gone.clone()]).unwrap_err();
        assert!(
            err.starts_with(&format!("cannot read {}: ", gone.display())),
            "{err}"
        );
    }

    #[test]
    fn rules_are_named_and_described() {
        let mut names: Vec<&str> = LINT_RULES.iter().map(|rule| rule.name).collect();
        for rule in LINT_RULES {
            assert!(
                !rule.name.is_empty()
                    && rule.name.split('-').all(
                        |word| !word.is_empty() && word.chars().all(|c| c.is_ascii_lowercase())
                    ),
                "{} is kebab-case",
                rule.name
            );
            assert!(
                !rule.description.contains('\n') && rule.description.ends_with('.'),
                "{}'s description is one sentence on one line",
                rule.name
            );
        }
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), LINT_RULES.len(), "rule names are unique");
        let line_length = LINT_RULES.iter().find(|rule| rule.name == "line-length");
        assert!(
            line_length.is_some_and(|rule| rule.description.contains(&MAX_LINE_CHARS.to_string())),
            "line-length's description names the limit"
        );
    }

    #[test]
    fn lint_verdict_counts_findings_rules_and_files() {
        assert_eq!(
            lint_verdict("/h/daemon.afkd", 0, 1),
            "✓ /h/daemon.afkd: no findings — 1 rule over 1 file"
        );
        assert_eq!(
            lint_verdict("/h/daemon.afkd", 1, 3),
            "✗ /h/daemon.afkd: 1 finding — 1 rule over 3 files"
        );
        assert_eq!(
            lint_verdict("daemon.afkd", 2, 2),
            "✗ daemon.afkd: 2 findings — 1 rule over 2 files"
        );
    }
}

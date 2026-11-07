//! `afkd lint`'s rules: what a config should keep that loads and runs all the same. A text rule
//! runs over each file of the closure `validate` checked, a load rule takes the checker's
//! findings, which the load hands to `afkd lint` alone, a config rule reads the loaded config, and
//! a top rule reads `top.afkd` beside the entry file. `afkd lint` runs after a clean `validate`,
//! and a new rule is one more [`Lint`] and one more entry in [`LINT_RULES`]. A finding is a §18.1
//! warning, rendered as `validate` renders one, whose message leads with the rule's name.

use std::fs;
use std::path::{Path, PathBuf};

use afkd_lang::{Config, ConfigWarning, Diagnostic, Lint, LintFinding, SourceFile, Span, TopConf};

use crate::configload;
use crate::factories::ProviderRegistry;
use crate::runs::plural;
use crate::ValidationReport;

/// The longest line, in characters, the `line-length` rule passes.
pub const MAX_LINE_CHARS: usize = 100;

/// One rule: the [`Lint`] its findings name, what it checks, and where its findings come from.
#[derive(Debug, Clone, Copy)]
pub struct LintRule {
    /// The rule, whose kebab-case name leads every finding it makes.
    pub lint: Lint,
    /// What the rule checks, as one sentence on one line.
    pub description: &'static str,
    /// Where its findings come from.
    check: Check,
}

impl LintRule {
    /// The rule's kebab-case name.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        self.lint.name()
    }
}

/// Where a rule's findings come from.
#[derive(Debug, Clone, Copy)]
enum Check {
    /// A check over one file's text, whose findings the runner names.
    Text(fn(&SourceFile) -> Vec<Diagnostic>),
    /// The checker's findings of the rule, which the load carries already named.
    Load,
    /// A check over the loaded config, whose findings the runner places in their files.
    Config(fn(&Config) -> Vec<ConfigFinding>),
    /// A check over the `top.afkd` beside the entry file, whose findings the runner places in
    /// it.
    Top(fn(&TopConf) -> Vec<ConfigFinding>),
}

/// A config or top rule's finding: the line of `file` it is about, the text on that line the caret
/// goes under, and its words.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ConfigFinding {
    /// The file the finding is in.
    file: PathBuf,
    /// Its 1-based line in `file`.
    line: usize,
    /// The text on `line` the caret goes under; the line's first character when it is not
    /// there.
    needle: String,
    /// The finding's message, without the rule's name.
    message: String,
    /// What to do about it, when there is something to suggest.
    hint: Option<String>,
}

/// Every rule `afkd lint` runs, in [`Lint::ALL`]'s order, which is the order its findings
/// print within a file.
pub const LINT_RULES: &[LintRule] = &[
    LintRule {
        lint: Lint::LineLength,
        description: "No line is longer than 100 characters.",
        check: Check::Text(line_length),
    },
    load_rule(
        Lint::UnusedValue,
        "A call's value is used, or dropped on purpose with `_ =`.",
    ),
    load_rule(
        Lint::NeverRuns,
        "No statement follows one that ends every path.",
    ),
    load_rule(
        Lint::ShDuplicatesStd,
        "No `sh` command does what a std call does without a shell.",
    ),
    load_rule(
        Lint::RedundantAs,
        "No `as` renames an import to the name it binds without it.",
    ),
    load_rule(
        Lint::ScratchDirBound,
        "No sandbox lists the run's scratch dir, which every sandbox binds.",
    ),
    load_rule(
        Lint::WorkDirUnbound,
        "A sandboxed service's `work_dir` is under a path its sandbox binds.",
    ),
    load_rule(
        Lint::PausedQueue,
        "No queue is declared at capacity 0, which pauses it.",
    ),
    load_rule(
        Lint::InstancesAuto,
        "`instances auto` is on a service that claims work, on a lane that admits more than one run.",
    ),
    load_rule(
        Lint::MonthlyDay,
        "No `monthly` day is one some months lack: a day past 28 or a fifth weekday.",
    ),
    load_rule(
        Lint::ShortWebhookSecret,
        "Every webhook `secret` is at least 32 characters long.",
    ),
    load_rule(
        Lint::PasswordNil,
        "No `daemon` block binds its TCP endpoint unauthenticated with `password nil`.",
    ),
    load_rule(
        Lint::UnbundledSkill,
        "Every skill an agent names is bundled or provided by an installed plugin.",
    ),
    load_rule(
        Lint::UnreadFile,
        "Every plugin config file is read by an installed plugin with a config schema.",
    ),
    load_rule(
        Lint::SkippedService,
        "A file with a `main` proc declares no service, which running it by hand skips.",
    ),
    LintRule {
        lint: Lint::UnknownModel,
        description: "Every claude agent's `model` is one afkd's claude worker knows.",
        check: Check::Config(unknown_model),
    },
    LintRule {
        lint: Lint::KeySteal,
        description: "No `keys` binding in `top.afkd` takes a key another action holds.",
        check: Check::Top(key_steal),
    },
];

/// A rule whose findings the load carries.
const fn load_rule(lint: Lint, description: &'static str) -> LintRule {
    LintRule {
        lint,
        description,
        check: Check::Load,
    }
}

/// Every finding in the config at `root`, which `report`, a clean `validate` of it, loaded: the
/// text rules over each of its files, the load's own findings, the `skipped-service` findings
/// of a load of `root` by hand, the one load that raises them, the config rules over the loaded
/// config, and the top rules over the `top.afkd` beside `root` when it loads. They come back file
/// by file in `report.files`' order, a file outside it last, then in rule order, then in each
/// source's order. A file prints relative to `root`'s directory, as the load's own diagnostics
/// print it.
///
/// # Errors
///
/// A file that cannot be read, as `cannot read <path>: <error>`, or the config's load fault
/// when it no longer loads.
pub fn lint_files(
    root: &Path,
    report: &ValidationReport,
    providers: &ProviderRegistry,
) -> Result<Vec<LintFinding>, String> {
    let dir = match root.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    let mut findings = Vec::new();
    for path in &report.files {
        let text = fs::read_to_string(path)
            .map_err(|err| format!("cannot read {}: {err}", path.display()))?;
        let file = SourceFile::new(display(dir, path), text);
        for rule in LINT_RULES {
            let Check::Text(check) = rule.check else {
                continue;
            };
            for diagnostic in check(&file) {
                let named = diagnostic.named();
                findings.push(LintFinding {
                    lint: rule.lint,
                    file: path.clone(),
                    rendered: named.render(&file),
                    json: named.to_json(&file),
                });
            }
        }
    }
    findings.extend(report.lints.iter().cloned());
    // Run by hand, a file with `main` skips its services. The rest of that load is the
    // script's, which `validate` did not ask about.
    let by_hand = configload::collecting_script(root, providers);
    findings.extend(
        by_hand
            .lints
            .into_iter()
            .filter(|finding| finding.lint == Lint::SkippedService),
    );
    let config = configload::strict(root, providers).map_err(|err| err.to_string())?;
    // A `top.afkd` that does not load is `afkd top`'s to report, so its rules find nothing.
    let top = configload::top(root);
    for rule in LINT_RULES {
        let placed = match (rule.check, &top) {
            (Check::Config(check), _) => check(&config),
            (Check::Top(check), Some(top)) => check(top),
            _ => continue,
        };
        for finding in placed {
            findings.push(place(dir, rule.lint, finding)?);
        }
    }
    let rank = |finding: &LintFinding| {
        let file = report.files.iter().position(|path| *path == finding.file);
        let rule = LINT_RULES.iter().position(|rule| rule.lint == finding.lint);
        (
            file.unwrap_or(report.files.len()),
            rule.unwrap_or(LINT_RULES.len()),
        )
    };
    findings.sort_by_key(rank);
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
                Lint::LineLength,
                Span::new(at, at),
                format!("line is {chars} characters long, over the limit of {MAX_LINE_CHARS}"),
            ));
        }
        start += raw.len() + 1;
    }
    findings
}

/// The `unknown-model` rule: one finding per claude agent whose `model` the claude worker does
/// not know, at the `model` setting with the caret on its value as written. Its hint names a
/// known model only when one is near, and never an older generation of the same family.
fn unknown_model(config: &Config) -> Vec<ConfigFinding> {
    config
        .agents
        .iter()
        .filter(|agent| {
            let kind = match agent.worker_kind.as_str() {
                "" => crate::DEFAULT_WORKER_KIND,
                kind => kind,
            };
            kind == afkd_claude::WORKER_KIND
        })
        .filter_map(|agent| {
            let model = agent.settings.opt_scalar("model")?;
            (!afkd_claude::is_known_model(model)).then(|| ConfigFinding {
                file: agent.file.clone(),
                line: agent.settings.line_of("model"),
                needle: format!("\"{model}\""),
                message: format!(
                    "unrecognized model `{model}` in agent `{}` — forwarded to the worker as \
                     written",
                    agent.name
                ),
                hint: afkd_claude::suggest_model(model)
                    .map(|known| format!("did you mean `{known}`?")),
            })
        })
        .collect()
}

/// The `key-steal` rule: one finding per key a `keys` binding in `top.afkd` took from another
/// action, at the winning binding with the caret on the key as written.
fn key_steal(top: &TopConf) -> Vec<ConfigFinding> {
    top.steals
        .iter()
        .map(|steal| {
            let ConfigWarning::KeySteal {
                key, line, file, ..
            } = steal;
            ConfigFinding {
                file: file.clone(),
                line: *line,
                needle: format!("\"{key}\""),
                message: steal.message(),
                hint: Some(steal.hint()),
            }
        })
        .collect()
}

/// `finding` of `lint` as `afkd lint` prints it: rendered against the file it is in, read
/// afresh and named relative to `dir`, with the caret placed by [`needle_span`].
///
/// # Errors
///
/// The file, when it cannot be read, as `cannot read <path>: <error>`.
fn place(dir: &Path, lint: Lint, finding: ConfigFinding) -> Result<LintFinding, String> {
    let text = fs::read_to_string(&finding.file)
        .map_err(|err| format!("cannot read {}: {err}", finding.file.display()))?;
    let file = SourceFile::new(display(dir, &finding.file), text);
    let mut diagnostic = Diagnostic::warning(lint, needle_span(&file, &finding), finding.message);
    if let Some(hint) = finding.hint {
        diagnostic = diagnostic.hint(hint);
    }
    let named = diagnostic.named();
    Ok(LintFinding {
        lint,
        file: finding.file,
        rendered: named.render(&file),
        json: named.to_json(&file),
    })
}

/// Where `finding`'s caret goes in `file`: under its needle on its line, else under the
/// line's first non-blank character.
fn needle_span(file: &SourceFile, finding: &ConfigFinding) -> Span {
    let text = file.text();
    let start: usize = text
        .split_inclusive('\n')
        .take(finding.line.saturating_sub(1))
        .map(str::len)
        .sum();
    let line = text[start..].split('\n').next().unwrap_or_default();
    if let Some(at) = line.find(&finding.needle) {
        Span::new(start + at, start + at + finding.needle.len())
    } else {
        let lead = start + line.len() - line.trim_start().len();
        Span::new(lead, lead)
    }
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
    use std::path::PathBuf;

    use super::*;
    use crate::testconfig::write_tree;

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

    /// Every finding `lint_files` gives for the config at `root`, after the clean `validate`
    /// `afkd lint` runs first.
    fn lint(root: &Path) -> Vec<LintFinding> {
        let providers = ProviderRegistry::builtin();
        let report = crate::validate_report(root, &providers);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        lint_files(root, &report, &providers).unwrap()
    }

    /// Each finding's rule name and headline.
    fn headlines(found: &[LintFinding]) -> Vec<(&str, &str)> {
        found
            .iter()
            .map(|f| (f.lint.name(), f.rendered.lines().next().unwrap()))
            .collect()
    }

    #[test]
    fn lint_files_names_the_rule_and_the_file() {
        let long = format!("// {}", "å".repeat(98));
        let (home, root) = write_tree(&[
            ("daemon.afkd", format!("import \"lun\"\n{long}\n")),
            ("lun/lun.afkd", format!("{long}\n")),
        ]);
        let package = home.path().join("lun/lun.afkd");

        let found = lint(&root);
        let files: Vec<&Path> = found.iter().map(|f| f.file.as_path()).collect();
        assert_eq!(files, vec![root.as_path(), package.as_path()]);
        let message = "warning: line-length: line is 101 characters long, over the limit of 100";
        assert_eq!(
            headlines(&found),
            vec![
                ("line-length", &*format!("daemon.afkd:2:101: {message}")),
                ("line-length", &*format!("lun/lun.afkd:1:101: {message}")),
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
        let providers = ProviderRegistry::builtin();
        let mut report = crate::validate_report(&root, &providers);
        let gone = home.path().join("gone.afkd");
        report.files.push(gone.clone());
        let err = lint_files(&root, &report, &providers).unwrap_err();
        assert!(
            err.starts_with(&format!("cannot read {}: ", gone.display())),
            "{err}"
        );
    }

    #[test]
    fn lint_files_orders_by_file_then_rule() {
        // In each file, a value nothing uses ahead of a line past the margin, so source order
        // alone would print the unused value first; and a plugin config file no load reads.
        let long = format!("// 長い行 {}", "w".repeat(95));
        let service = |name: &str, cmd: &str| {
            format!(
                "{name} :: service(manual) {{\n  on_run proc(run: afkd.Run) {{\n    sh(\"{cmd}\")\n  }}\n}}\n\n{long}\n"
            )
        };
        let (home, root) = write_tree(&[
            (
                "daemon.afkd",
                format!(
                    "import \"afkd\"; import \"service:manual\"\nimport \"lun\"\n\n{}",
                    service("notes", "true")
                ),
            ),
            (
                "lun/lun.afkd",
                format!(
                    "import \"afkd\"; import \"service:manual\"\n\n{}",
                    service("media", "echo 日本")
                ),
            ),
            (
                "plugins/@nobody/ghost.afkd",
                "token \"s3cret\"\n".to_owned(),
            ),
        ]);

        let found = lint(&root);
        let placed: Vec<(&str, PathBuf)> = found
            .iter()
            .map(|f| (f.lint.name(), f.file.clone()))
            .collect();
        let at = |rel: &str| home.path().join(rel);
        assert_eq!(
            placed,
            vec![
                ("line-length", at("daemon.afkd")),
                ("unused-value", at("daemon.afkd")),
                ("line-length", at("lun/lun.afkd")),
                ("unused-value", at("lun/lun.afkd")),
                ("unread-file", at("plugins/@nobody/ghost.afkd")),
            ],
            "{:#?}",
            headlines(&found)
        );
        assert!(
            headlines(&found)[3].1.starts_with(
                "lun/lun.afkd:5:5: warning: unused-value: the afkd.Process_Result that sh returns "
            ),
            "{:?}",
            headlines(&found)
        );
    }

    #[test]
    fn skipped_service_comes_from_the_by_hand_load_once() {
        // A file with `main` and two services: the daemon's load reports nothing, and the
        // load by hand skips each service once. Its other findings are the daemon load's,
        // so the unused value in `tick` is reported once too.
        let (_home, root) = write_tree(&[(
            "daemon.afkd",
            "import \"afkd\"; import \"service:manual\"\n\nmain :: proc() {\n  $ echo 日本\n}\n\ntick :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    sh(\"true\")\n  }\n}\n\npool :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    $ echo 工作\n  }\n}\n",
        )]);
        let found = lint(&root);
        assert_eq!(
            headlines(&found),
            vec![
                (
                    "unused-value",
                    "daemon.afkd:9:5: warning: unused-value: the afkd.Process_Result that sh returns is never used"
                ),
                (
                    "skipped-service",
                    "daemon.afkd:7:1: warning: skipped-service: tick is a service and is skipped \
                     when the file runs as a script"
                ),
                (
                    "skipped-service",
                    "daemon.afkd:13:1: warning: skipped-service: pool is a service and is skipped \
                     when the file runs as a script"
                ),
            ],
        );
    }

    #[test]
    fn unknown_model_lands_at_the_agents_own_file() {
        // A package agent on a model afkd does not know, beside a codex agent whose model is
        // its own worker's to judge: one finding, in the package file, with the caret on the
        // value as written, and no hint, since every sonnet afkd knows is older than 6.
        let (home, root) = write_tree(&[
            (
                "daemon.afkd",
                r#"import "afkd"; import "service:interval"; import "agents"

// Line 6 of this file is a comment, so a finding placed here would point at it.
//
// — prose with a dash and 漢字, as a real comment has.
s :: service(interval) {
  every 1m
  on_run proc(run: afkd.Run) {
    _ = agents.critic("x")
    _ = agents.reviewer("y")
  }
}
"#,
            ),
            (
                "agents/agents.afkd",
                r#"import "agent:claude"; import "agent:codex"

// The critic: a model afkd's list does not carry yet.
critic :: claude.agent(
  ~timeout=20m,
  ~model="claude-sonnet-6",
)

reviewer :: codex.agent(~model="gpt-5.1-codex")
"#,
            ),
        ]);
        let found = lint(&root);
        let files: Vec<&Path> = found.iter().map(|f| f.file.as_path()).collect();
        assert_eq!(
            files,
            vec![home.path().join("agents/agents.afkd")],
            "{found:?}"
        );
        assert_eq!(
            found[0].rendered,
            "agents/agents.afkd:6:10: warning: unknown-model: unrecognized model \
             `claude-sonnet-6` in agent `agents.critic` — forwarded to the worker as written\n  \
             ~model=\"claude-sonnet-6\",\n         ^^^^^^^^^^^^^^^^^\n",
        );

        // A near miss is hinted with the model it misses.
        let (_home, root) = write_tree(&[(
            "daemon.afkd",
            "import \"agent:claude\"\n\nbot :: claude.agent(~model=\"opus-4-8\")\n",
        )]);
        let found = lint(&root);
        assert_eq!(headlines(&found), vec![("unknown-model", "daemon.afkd:3:28: warning: unknown-model: unrecognized model `opus-4-8` in agent `bot` — forwarded to the worker as written")]);
        assert!(
            found[0]
                .rendered
                .ends_with("  hint: did you mean `claude-opus-4-8`?\n"),
            "{}",
            found[0].rendered
        );
    }

    #[test]
    fn a_key_steal_lands_in_top_afkd_after_the_config_files() {
        // `service_start` takes `x` from `service_stop`, and `service_peek` rebinds its own
        // chords, which steals nothing. The steal prints after the entry file's own finding.
        let long = format!("// 夜間 — {}", "x".repeat(93));
        let top = "// The keymap a night operator types with.\nkeys {\n  overview {\n    \
                   service_start \"x\"\n    service_peek  \"enter\", \"space\"\n  }\n}\n";
        let (home, root) = write_tree(&[
            ("daemon.afkd", format!("{long}\n")),
            ("top.afkd", top.to_owned()),
        ]);
        let found = lint(&root);
        let files: Vec<PathBuf> = found.iter().map(|f| f.file.clone()).collect();
        assert_eq!(
            files,
            vec![
                home.path().join("daemon.afkd"),
                home.path().join("top.afkd")
            ],
            "{found:?}"
        );
        assert_eq!(
            found[1].rendered,
            format!(
                "top.afkd:4:19: warning: key-steal: key `x` moves from `service_stop` to \
                 `service_start` in `overview` — the last binding wins\n    service_start \"x\"\n\
                 {}^^^\n  hint: drop one binding, or rebind one action\n",
                " ".repeat(18)
            ),
        );

        // A `top.afkd` that does not load is `afkd top`'s to report: the same steal beside an
        // action the keymap does not know gives no finding and no error.
        let broken = top.replace("service_peek ", "service_peeek");
        let (_home, root) = write_tree(&[("daemon.afkd", "\n".to_owned()), ("top.afkd", broken)]);
        assert_eq!(headlines(&lint(&root)), vec![]);
    }

    #[test]
    fn a_config_finding_off_its_needle_sits_under_the_lines_first_character() {
        let file = SourceFile::new("daemon.afkd", "a\n\t  ~model=MODEL\r\n");
        let at = |needle: &str| {
            let span = needle_span(
                &file,
                &ConfigFinding {
                    file: PathBuf::from("daemon.afkd"),
                    line: 2,
                    needle: needle.to_owned(),
                    message: String::new(),
                    hint: None,
                },
            );
            (file.position(span.start).col, span.end - span.start)
        };
        assert_eq!(at("MODEL"), (11, 5), "on the needle");
        assert_eq!(
            at("\"MODEL\""),
            (4, 0),
            "under the first non-blank character"
        );
    }

    #[test]
    fn rules_are_named_and_described() {
        let lints: Vec<Lint> = LINT_RULES.iter().map(|rule| rule.lint).collect();
        assert_eq!(lints, Lint::ALL, "one rule per lint, in its order");
        for rule in LINT_RULES {
            assert_eq!(rule.name(), rule.lint.name());
            assert!(
                !rule.description.contains('\n') && rule.description.ends_with('.'),
                "{}'s description is one sentence on one line",
                rule.name()
            );
        }
        let line_length = LINT_RULES.iter().find(|rule| rule.name() == "line-length");
        assert!(
            line_length.is_some_and(|rule| rule.description.contains(&MAX_LINE_CHARS.to_string())),
            "line-length's description names the limit"
        );
    }

    #[test]
    fn lint_verdict_counts_findings_rules_and_files() {
        assert_eq!(
            lint_verdict("/h/daemon.afkd", 0, 1),
            "✓ /h/daemon.afkd: no findings — 17 rules over 1 file"
        );
        assert_eq!(
            lint_verdict("/h/daemon.afkd", 1, 3),
            "✗ /h/daemon.afkd: 1 finding — 17 rules over 3 files"
        );
        assert_eq!(
            lint_verdict("daemon.afkd", 2, 2),
            "✗ daemon.afkd: 2 findings — 17 rules over 2 files"
        );
    }
}

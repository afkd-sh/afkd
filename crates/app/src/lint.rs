//! `afk lint` over a config on disk: the rules, their order and the text rules are
//! `afkd_lang::lint`'s, and this module runs them over the files a clean `validate` loaded,
//! takes the load's findings, and runs the one config rule, `unknown-model`, which reads afkd's
//! claude model catalogue.

use std::fs;
use std::path::Path;

use afkd_lang::lint::{placed, rule_rank, text_findings, ConfigFinding, Source, LINT_RULES};
use afkd_lang::{Config, Lint, LintFinding, SourceFile};
use afkd_wire::card::ValidationReport;

use crate::factories::ProviderRegistry;
use afkd_plugin_host::configload;

/// Every finding in the config at `root`, which `report`, a clean `validate` of it, loaded: the
/// text rules over each of its files, the load's own findings, the `skipped-service` findings
/// of a load of `root` by hand, the one load that raises them, and the config rules over the
/// loaded config. They come back file by file in `report.files`' order, a file outside it last,
/// then in rule order, then in each source's order. A file prints relative to `root`'s
/// directory, as the load's own diagnostics print it.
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
        let file = read(dir, path)?;
        for diagnostic in text_findings(&file) {
            let Some(lint) = diagnostic.lint else {
                continue;
            };
            let named = diagnostic.named();
            findings.push(LintFinding {
                lint,
                file: path.clone(),
                rendered: named.render(&file),
                json: named.to_json(&file),
            });
        }
    }
    findings.extend(report.lints.iter().cloned());
    // Run by hand, a file with `main` skips its services. The rest of that load is the
    // script's, which `validate` did not ask about.
    let by_hand = configload::collecting_script(root, &providers.plugins, crate::agents());
    findings.extend(
        by_hand
            .lints
            .into_iter()
            .filter(|finding| finding.lint == Lint::SkippedService),
    );
    let config = configload::strict(root, &providers.plugins, crate::agents())
        .map_err(|err| err.to_string())?;
    let config_rules = LINT_RULES
        .iter()
        .filter(|rule| rule.source() == Source::Config)
        .filter_map(|rule| Some((rule.lint, config_check(rule.lint)?)));
    for (lint, check) in config_rules {
        for finding in check(&config) {
            // Read the file afresh: the load's own text is gone.
            let file = read(dir, &finding.file)?;
            findings.push(placed(&file, lint, finding));
        }
    }
    let rank = |finding: &LintFinding| {
        let file = report.files.iter().position(|path| *path == finding.file);
        (file.unwrap_or(report.files.len()), rule_rank(finding.lint))
    };
    findings.sort_by_key(rank);
    Ok(findings)
}

/// The check of the config rule `lint`, which reads the loaded config.
fn config_check(lint: Lint) -> Option<fn(&Config) -> Vec<ConfigFinding>> {
    match lint {
        Lint::UnknownModel => Some(unknown_model),
        _ => None,
    }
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

/// The file at `path`, named relative to `dir`.
///
/// # Errors
///
/// The file, when it cannot be read, as `cannot read <path>: <error>`.
fn read(dir: &Path, path: &Path) -> Result<SourceFile, String> {
    let text =
        fs::read_to_string(path).map_err(|err| format!("cannot read {}: {err}", path.display()))?;
    Ok(SourceFile::new(display(dir, path), text))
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
    use std::fmt::Write as _;
    use std::path::PathBuf;

    use afkd_lang::Tests;
    use afkd_plugin_host::configload::Reading;

    use super::*;
    use crate::testconfig::write_tree;

    /// Every finding `lint_files` gives for the config at `root`, after the clean `validate`
    /// `afk lint` runs first, which reads the test files and test blocks and runs none
    /// (reference §19.4).
    fn lint(root: &Path) -> Vec<LintFinding> {
        let providers = ProviderRegistry::builtin();
        let (report, ran, wants) =
            crate::validate_report_as(root, &providers, Reading::Tests(Tests::Check));
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(ran.is_empty(), "lint runs no test: {ran:?}");
        assert!(wants.is_empty(), "lint writes no want: {wants:?}");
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
        // The package declares a service, so importing it is no unused import (§12.4).
        let (home, root) = write_tree(&[
            ("daemon.afk", format!("import \"lun\"\n{long}\n")),
            (
                "lun/lun.afk",
                format!(
                    "{long}\nimport \"svc:manual\"\n\nlun :: service(manual) {{\n  \
                     on_run proc(_run) {{\n    $ echo 日本\n  }}\n}}\n"
                ),
            ),
        ]);
        let package = home.path().join("lun/lun.afk");

        let found = lint(&root);
        let files: Vec<&Path> = found.iter().map(|f| f.file.as_path()).collect();
        assert_eq!(files, vec![root.as_path(), package.as_path()]);
        let message = "warning: line-length: line is 101 characters long, over the limit of 100";
        assert_eq!(
            headlines(&found),
            vec![
                ("line-length", &*format!("daemon.afk:2:101: {message}")),
                ("line-length", &*format!("lun/lun.afk:1:101: {message}")),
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
        let gone = home.path().join("gone.afk");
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
                "{name} :: service(manual) {{\n  on_run proc(_run: afkd.Run) {{\n    len(\"{cmd}\")\n  }}\n}}\n\n{long}\n"
            )
        };
        let (home, root) = write_tree(&[
            (
                "daemon.afk",
                format!(
                    "import \"afkd\"; import \"svc:manual\"\nimport \"lun\"\n\n{}",
                    service("notes", "true")
                ),
            ),
            (
                "lun/lun.afk",
                format!(
                    "import \"afkd\"; import \"svc:manual\"\n\n{}",
                    service("media", "echo 日本")
                ),
            ),
            ("plugins/@nobody/ghost.afk", "token \"s3cret\"\n".to_owned()),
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
                ("line-length", at("daemon.afk")),
                ("unused-value", at("daemon.afk")),
                ("line-length", at("lun/lun.afk")),
                ("unused-value", at("lun/lun.afk")),
                ("unread-file", at("plugins/@nobody/ghost.afk")),
            ],
            "{:#?}",
            headlines(&found)
        );
        assert!(
            headlines(&found)[3]
                .1
                .starts_with("lun/lun.afk:5:5: warning: unused-value: the int that len returns "),
            "{:?}",
            headlines(&found)
        );
    }

    #[test]
    fn a_test_file_and_a_test_block_are_linted_once_and_none_is_run() {
        // A line past the margin and an unused value in `shared/commits_test.afk`, and an unused
        // value in a test block of `daemon.afk`, each found once; the block's `fail(…)` is never
        // run, so a test that would fail changes nothing (reference §19.4).
        let long = format!("// {}", "å".repeat(98));
        let (home, root) = write_tree(&[
            (
                "daemon.afk",
                "import \"afkd\"; import \"svc:manual\"\nimport \"shared\"\n\nhello :: service(manual) {\n  on_run proc(_run: afkd.Run) {\n    _ = shared.check(\"日本\")\n  }\n}\n\ntest \"counts\" {\n  len(\"日本\")\n  fail(\"this test would fail\")\n}\n".to_owned(),
            ),
            (
                "shared/commits.afk",
                "check :: proc(message: str) -> bool {\n  message != \"\"\n}\n".to_owned(),
            ),
            (
                "shared/commits_test.afk",
                format!("{long}\n\ntest \"counts too\" {{\n  len(\"x\")\n}}\n"),
            ),
        ]);
        let found = lint(&root);
        let at = |rel: &str| home.path().join(rel);
        let placed: Vec<(&str, PathBuf)> = found
            .iter()
            .map(|f| (f.lint.name(), f.file.clone()))
            .collect();
        assert_eq!(
            placed,
            vec![
                ("unused-value", at("daemon.afk")),
                ("line-length", at("shared/commits_test.afk")),
                ("unused-value", at("shared/commits_test.afk")),
            ],
            "{:#?}",
            headlines(&found)
        );
        assert_eq!(
            headlines(&found),
            vec![
                (
                    "unused-value",
                    "daemon.afk:11:3: warning: unused-value: the int that len returns is never used"
                ),
                (
                    "line-length",
                    "shared/commits_test.afk:1:101: warning: line-length: line is 101 characters long, over the limit of 100"
                ),
                (
                    "unused-value",
                    "shared/commits_test.afk:4:3: warning: unused-value: the int that len returns is never used"
                ),
            ]
        );
        // The same config without its tests loads as `validate` does and finds none of them.
        let providers = ProviderRegistry::builtin();
        let validated = crate::validate_report(&root, &providers);
        assert!(validated.errors.is_empty() && validated.lints.is_empty());
    }

    #[test]
    fn skipped_service_comes_from_the_by_hand_load_once() {
        // A file with `main` and two services: the daemon's load reports nothing, and the
        // load by hand skips each service once. Its other findings are the daemon load's,
        // so the unused value in `tick` is reported once too.
        let (_home, root) = write_tree(&[(
            "daemon.afk",
            "import \"afkd\"; import \"svc:manual\"\n\nmain :: proc() {\n  $ echo 日本\n}\n\ntick :: service(manual) {\n  on_run proc(_run: afkd.Run) {\n    len(\"true\")\n  }\n}\n\npool :: service(manual) {\n  on_run proc(_run: afkd.Run) {\n    $ echo 工作\n  }\n}\n",
        )]);
        let found = lint(&root);
        assert_eq!(
            headlines(&found),
            vec![
                (
                    "unused-value",
                    "daemon.afk:9:5: warning: unused-value: the int that len returns is never used"
                ),
                (
                    "skipped-service",
                    "daemon.afk:7:1: warning: skipped-service: tick is a service and is skipped \
                     when the file runs as a script"
                ),
                (
                    "skipped-service",
                    "daemon.afk:13:1: warning: skipped-service: pool is a service and is skipped \
                     when the file runs as a script"
                ),
            ],
        );
    }

    #[test]
    fn too_many_positionals_counts_positional_parameters() {
        // Three positionals pass, with any number of `~` ones; a fourth is a finding,
        // defaulted or not, and so is a proc type's; a hook afkd sets is not counted.
        let (_home, root) = write_tree(&[(
            "daemon.afk",
            r#"import "afkd"; import "svc:fswatch"; import "std:duration"; import "std:int"

sync_dir :: proc(from: str, to: str, mode: str) {
  $ cp -#{mode} #{from} #{to}
}

ship :: proc(t: str, m: map[str, int], site: str, names: list[str]) {
  $ echo #{t} #{int.to_str(len(m))} #{site} #{int.to_str(len(names))}
}

deploy :: proc(target: str, site: str, tag: str, ~notes: list[str] = [ ], ~via: str) {
  $ echo #{target} #{site} #{tag} #{int.to_str(len(notes))} #{via}
}

retry :: proc(cmd: str, dir: str, tries: int, pause := 5s) {
  $ echo #{cmd} #{dir} #{int.to_str(tries)} #{duration.to_str(pause)}
}

Step :: proc(dir: str, tag: str, site: str, dry: bool) -> bool

docs :: service(fswatch) {
  paths [ "docs/", "日本語/メモ.md" ]
  on_run proc(run: afkd.Run, changes: list[str]) {
    $ echo #{run.id} #{int.to_str(len(changes))}
    counts: map[str, int] = {}
    handlers: list[Step] = [ ]
    sync_dir("a", "b", "r")
    ship("t", counts, "s", [ ])
    deploy("t", "s", "g", via="v")
    retry("c", "d", 3)
    $ echo #{int.to_str(len(handlers))}
  }
}
"#,
        )]);
        let found = lint(&root);
        let message = |at: &str, name: &str| {
            format!(
                "daemon.afk:{at}: warning: too-many-positionals: `{name}` takes 4 positional \
                 parameters, and at most 3 read at a call"
            )
        };
        assert_eq!(
            headlines(&found),
            vec![
                ("too-many-positionals", &*message("7:1", "ship")),
                ("too-many-positionals", &*message("15:1", "retry")),
                ("too-many-positionals", &*message("19:1", "Step")),
            ],
            "{found:?}"
        );
        assert!(
            found[0]
                .rendered
                .ends_with("  hint: make the rest named-only with ~, or pass them as one struct\n"),
            "{}",
            found[0].rendered
        );
    }

    #[test]
    fn too_many_lines_counts_the_code_lines_of_a_proc() {
        // Each proc a case of its own: 100 lines of code pass and 101 do not; blank and
        // comment lines past 100 are not counted; a local proc over the cap is found, and its
        // lines count toward the proc around it too; a 90-line prompt counts as one line.
        let steps = |count: usize, indent: &str| -> String {
            (0..count).fold(String::new(), |mut text, i| {
                let _ = writeln!(
                    text,
                    "{indent}$ echo \"steg {i} — 日本\" >> /tmp/リリース.log"
                );
                text
            })
        };
        let mut spaced = String::new();
        for i in 0..100 {
            let _ = writeln!(spaced, "  $ echo \"steg {i}\"");
            if i % 5 == 0 {
                spaced.push('\n');
            }
            if i % 10 == 0 {
                spaced.push_str("  // the next step ships, 次のステップ\n");
            }
        }
        spaced.push_str(
            "  /*\n    held back until the mirror is up:\n    $ cp -r /srv /mnt\n  \
                         */\n\n",
        );
        let prompt = (0..90).fold(String::new(), |mut text, i| {
            let _ = writeln!(text, "    Läs diffen och svara kort, punkt {i}: #{{tag}}");
            text
        });
        let text = format!(
            "exactly :: proc() {{\n{}}}\n\n\
             over :: proc() {{\n{}}}\n\n\
             spaced :: proc() {{\n{spaced}}}\n\n\
             outer :: proc() {{\n{}  inner :: proc() {{\n{}  }}\n  inner()\n{}}}\n\n\
             prompted :: proc(tag: str) -> str {{\n{}  `\n{prompt}  `\n}}\n\n\
             main :: proc() {{\n  exactly()\n  over()\n  spaced()\n  outer()\n  \
             _ = prompted(\"日本\")\n}}\n",
            steps(100, "  "),
            steps(101, "  "),
            steps(30, "  "),
            steps(101, "    "),
            steps(28, "  "),
            steps(35, "  "),
        );
        let line_of = |name: &str| {
            1 + text
                .lines()
                .position(|line| line.trim_start().starts_with(&format!("{name} :: proc(")))
                .unwrap()
        };
        let (_home, root) = write_tree(&[("daemon.afk", text.as_str())]);
        let found = lint(&root);
        let message = |name: &str, col: usize, lines: usize| {
            format!(
                "daemon.afk:{}:{col}: warning: too-many-lines: `{name}` is {lines} lines long, \
                 and a proc reads best at 100 or fewer",
                line_of(name)
            )
        };
        // The outer proc's 162: 30 steps, the local proc's 101 and its two brace lines, the
        // call and 28 steps.
        assert_eq!(
            headlines(&found),
            vec![
                ("too-many-lines", &*message("over", 1, 101)),
                ("too-many-lines", &*message("outer", 1, 162)),
                ("too-many-lines", &*message("inner", 3, 101)),
            ],
            "{found:?}"
        );
        assert!(
            found[0]
                .rendered
                .ends_with("  hint: split it into procs that each do one step\n"),
            "{}",
            found[0].rendered
        );
    }

    #[test]
    fn unknown_model_lands_at_the_agents_own_file() {
        // A package agent on a model afkd does not know, beside a codex agent whose model is
        // its own worker's to judge: one finding, in the package file, with the caret on the
        // value as written, and no hint, since every sonnet afkd knows is older than 6.
        let (home, root) = write_tree(&[
            (
                "daemon.afk",
                r#"import "afkd"; import "svc:interval"; import "agents"

// Line 6 of this file is a comment, so a finding placed here would point at it.
//
// — prose with a dash and 漢字, as a real comment has.
s :: service(interval) {
  every 1m
  jail unconfined
  on_run proc(_run: afkd.Run) {
    _ = ask agents.critic("x")
    _ = ask agents.reviewer("y")
  }
}
"#,
            ),
            (
                "agents/agents.afk",
                r#"import "ai:claude"; import "ai:codex"

// The critic: a model afkd's list does not carry yet.
critic :: agent(claude) {
  timeout 20m
  model   "claude-sonnet-6"
}

reviewer :: agent(codex) { model "gpt-5.1-codex" }
"#,
            ),
        ]);
        let found = lint(&root);
        let files: Vec<&Path> = found.iter().map(|f| f.file.as_path()).collect();
        assert_eq!(
            files,
            vec![home.path().join("agents/agents.afk")],
            "{found:?}"
        );
        assert_eq!(
            found[0].rendered,
            "agents/agents.afk:6:11: warning: unknown-model: unrecognized model \
             `claude-sonnet-6` in agent `agents.critic` — forwarded to the worker as written\n  \
             model   \"claude-sonnet-6\"\n          ^^^^^^^^^^^^^^^^^\n",
        );

        // A near miss is hinted with the model it misses.
        let (_home, root) = write_tree(&[(
            "daemon.afk",
            "import \"ai:claude\"\n\nbot :: agent(claude) { model \"opus-4-8\" }\n",
        )]);
        let found = lint(&root);
        assert_eq!(headlines(&found), vec![("unknown-model", "daemon.afk:3:30: warning: unknown-model: unrecognized model `opus-4-8` in agent `bot` — forwarded to the worker as written")]);
        assert!(
            found[0]
                .rendered
                .ends_with("  hint: did you mean `claude-opus-4-8`?\n"),
            "{}",
            found[0].rendered
        );
    }

    #[test]
    fn every_config_rule_has_its_check() {
        for rule in LINT_RULES {
            assert_eq!(
                config_check(rule.lint).is_some(),
                rule.source() == Source::Config,
                "{} has a config check iff it is a config rule",
                rule.lint.name()
            );
        }
    }

    #[test]
    fn the_tree_lint_finds_what_lint_files_finds_on_disk() {
        // One tree with a finding of each kind of source, in two packages and a plugin config
        // file no load reads, written to disk and held in memory: a line of wide glyphs past
        // the margin, a stray `// fmt: on`, an ungrouped long number, an unused value, a
        // redundant `as`, a proc nothing names that ends on a `return` `afk fmt` takes out,
        // an import nothing names, a service beside `main`, and that unread file. Each file
        // also holds a PascalCase type that its code names, which is cased as a type and gives
        // no finding.
        let wide = format!("// 夜間ビルド {}", "日".repeat(92));
        let tree = [
            (
                "daemon.afk",
                format!(
                    "import \"afkd\"; import \"svc:manual\"; import \"std:int\"\nimport \"jobs\"\n\n{wide}\n\n\
                     DeployTarget :: struct {{\n  path: str,\n}}\n\nmain :: proc() {{\n  \
                     $ echo 日本\n}}\n\nnotes :: service(manual) {{\n  on_run proc(_run: afkd.Run) \
                     {{\n    // fmt: on\n    limit := 20000\n    $ echo 上限 #{{int.to_str(limit)}}\n    \
                     len(\"echo 媒体 ✓\")\n    target := DeployTarget{{ path: \"/srv/リポ\" }}\n    \
                     jobs.ship(target.path)\n  }}\n}}\n"
                ),
            ),
            (
                "jobs/jobs.afk",
                format!(
                    "import \"std:fs\" as fs\nimport \"std:path\"\n\nShipTarget :: struct {{\n  \
                     path: str,\n}}\n\nship :: proc(dir: str) {{\n  \
                     target := ShipTarget{{ path: dir }}\n  \
                     _ = fs.write_file(\"#{{target.path}}/ノート.md\", \"夜間 ✓\")\n}}\n\n\
                     list_phase_names :: proc() -> list[str] {{\n  return [\"準備\", \"実行\"]\n}}\n\n\
                     {wide}\n"
                ),
            ),
            (
                "jobs/jobs_test.afk",
                format!("{wide}\n\ntest \"counts\" {{\n  len(\"日本\")\n}}\n"),
            ),
            ("plugins/@nobody/ghost.afk", "token \"s3cret\"\n".to_owned()),
        ];
        let (_home, root) = write_tree(&tree);
        let on_disk: Vec<(Lint, String, String)> = lint(&root)
            .into_iter()
            .map(|f| (f.lint, f.rendered, f.json))
            .collect();

        let files: Vec<(String, String)> = tree
            .iter()
            .map(|(path, text)| ((*path).to_owned(), text.clone()))
            .collect();
        let plugins = afkd_lang::fence::Plugins::new(&[], crate::agents()).unwrap();
        let env = |name: &str| std::env::var(name).ok();
        let in_memory: Vec<(Lint, String, String)> =
            afkd_lang::lint::lint_tree(&files, &plugins, &env)
                .into_iter()
                .map(|f| {
                    let named = f.diagnostic.named();
                    (
                        named.lint.unwrap(),
                        named.render(&f.file),
                        named.to_json(&f.file),
                    )
                })
                .collect();

        let rules: Vec<&str> = on_disk.iter().map(|(lint, ..)| lint.name()).collect();
        assert_eq!(
            rules,
            [
                "line-length",
                "fmt-marker",
                "digit-grouping",
                "unused-value",
                "skipped-service",
                "line-length",
                "needless-return",
                "redundant-as",
                "unused-declaration",
                "unused-import",
                "line-length",
                "unused-value",
                "unread-file",
            ],
            "{on_disk:#?}"
        );
        assert_eq!(in_memory, on_disk);
    }
}

//! End-to-end **faked tests** (reference §19.6): the real `afkd test` over a configuration whose
//! proc runs `sh` with an interpolated command and a `$ touch` line, and tests that fake them
//! with `test.fake_sh`. A matched command runs nothing, a command no fake answers fails its
//! test with the words below, and `afkd test -h` is the screen that shows how. A second config
//! fetches a URL with `net.http_get` and fakes the network with `test.fake_http`: a matched URL
//! is answered, and one no fake matches fails its test. A third proc writes files, and
//! `test.fake_fs` gives its test an in-memory file system, so the proc writes nothing to the disk;
//! the example reference §19.6 documents passes as written, and guide §13.4 and `afkd test -h`
//! show it too; and one proc of realistic `fs` calls, run as a script over real files, prints what
//! a faked test over the same files must get back.

use std::path::Path;
use std::process::{Command, Stdio};

use tempfile::TempDir;

use crate::common::*;

/// The config's text, a `touch` of `marker`, a file only a real run would create.
fn config(marker: &Path) -> String {
    let marker = marker.display();
    format!(
        r#"import "afkd"; import "svc:manual"; import "std:test"

hello :: service(manual) {{
  on_run proc(run: afkd.Run) {{
    $ true
  }}
}}

log_of :: proc(rev: str) -> str {{
  r := sh("git log --oneline #{{rev}}")
  if Ok(out) := r {{
    return out.stdout
  }}
  ""
}}

stamp :: proc() {{
  $ touch {marker}
}}

test "a faked log is answered" {{
  test.fake_sh("git log --oneline *", Ok("abc fix: 日本\n"))
  log := log_of("feature/日本 x")
  if log != "abc fix: 日本\n" {{
    fail("got #{{log}}")
  }}
}}

test "an unmatched command fails" {{
  test.fake_sh("git status", Ok(""))
  _ = log_of("main")
}}

test "a matched touch runs nothing" {{
  test.fake_sh("touch *", Ok(""))
  stamp()
}}
"#
    )
}

/// Runs `afkd test args…` from `dir` and returns `(exit code, stdout, stderr)`.
fn afkd_test(dir: &Path, args: &[&str]) -> (Option<i32>, String, String) {
    let mut words = vec!["test"];
    words.extend(args);
    let out = run_subcommand_args(dir, &words);
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// The 1-based line of the first `needle` in `text`.
fn line_of(text: &str, needle: &str) -> usize {
    let at = text.find(needle).expect("the needle is in the text");
    text[..at].matches('\n').count() + 1
}

#[test]
fn a_faked_test_passes_an_unmatched_command_fails_and_a_matched_one_runs_nothing() {
    let dir = dir_with_config("");
    let marker = dir.path().join("marker");
    let text = config(&marker);
    std::fs::write(daemon_afk(dir.path()), &text).expect("write daemon.afk");

    let (code, stdout, stderr) = afkd_test(dir.path(), &[]);
    assert_eq!((code, stderr.as_str()), (Some(1), ""), "stdout=\n{stdout}");
    let line = line_of(&text, "r := sh(");
    assert_eq!(
        stdout,
        format!(
            "ok   main  a faked log is answered\n\
             FAIL main  an unmatched command fails: no test.fake_sh answers git log --oneline main (daemon.afk:{line})\n\
             ok   main  a matched touch runs nothing\n\
             2 passed, 1 failed\n"
        )
    );
    assert!(!marker.exists(), "a faked `$ touch` ran nothing");
}

/// A config whose proc fetches a URL with `net.http_get`, reached through a second proc, and two
/// tests: one fakes the URL, the other a different one.
const HTTP_CONFIG: &str = r#"import "afkd"; import "svc:manual"; import "std:net"; import "std:test"

hello :: service(manual) {
  on_run proc(run: afkd.Run) {
    $ true
  }
}

fetch :: proc(url: str) -> str {
  match net.http_get(url) {
    Ok(r) => return r.body
    Err(e) => return e.message
  }
}

latest :: proc() -> str {
  return fetch("https://api.example.com/v2/latest")
}

test "a faked fetch is answered" {
  test.fake_http("https://api.example.com/*", Ok({ status: 200, body: "v2 日本" }))
  got := latest()
  if got != "v2 日本" {
    fail("got #{got}")
  }
}

test "an unmatched URL fails" {
  test.fake_http("https://other.example.com/*", Ok({ status: 200, body: "" }))
  _ = latest()
}
"#;

#[test]
fn a_faked_fetch_passes_and_an_unmatched_url_fails_with_its_message() {
    let dir = dir_with_config("");
    std::fs::write(daemon_afk(dir.path()), HTTP_CONFIG).expect("write daemon.afk");

    let (code, stdout, stderr) = afkd_test(dir.path(), &[]);
    assert_eq!((code, stderr.as_str()), (Some(1), ""), "stdout=\n{stdout}");
    let line = line_of(HTTP_CONFIG, "match net.http_get(url)");
    assert_eq!(
        stdout,
        format!(
            "ok   main  a faked fetch is answered\n\
             FAIL main  an unmatched URL fails: no test.fake_http answers https://api.example.com/v2/latest (daemon.afk:{line})\n\
             1 passed, 1 failed\n"
        )
    );
}

#[test]
fn a_faked_test_alone_exits_0() {
    let dir = dir_with_config("");
    let text = config(&dir.path().join("marker"));
    std::fs::write(daemon_afk(dir.path()), &text).expect("write daemon.afk");
    let (code, stdout, stderr) = afkd_test(dir.path(), &["faked log", "matched touch"]);
    assert_eq!((code, stderr.as_str()), (Some(0), ""), "stdout=\n{stdout}");
    assert_eq!(
        stdout,
        "ok   main  a faked log is answered\n\
         ok   main  a matched touch runs nothing\n\
         2 passed, 0 failed\n"
    );
    assert!(!dir.path().join("marker").exists());
}

#[test]
fn test_help_prints_the_test_screen_and_exits_0() {
    let dir = dir_with_config("");
    for flag in ["-h", "--help"] {
        let (code, stdout, stderr) = afkd_test(dir.path(), &[flag]);
        assert_eq!((code, stderr.as_str()), (Some(0), ""), "{flag}");
        assert!(stdout.starts_with("afkd test "), "{flag}: {stdout}");
        for want in [
            "afkd test [PATH] [NAME…]",
            "--update",
            "FAKES",
            "import \"std:test\"",
            "test.fake_sh(command, answer)",
            "Ok(text)",
            "Err({ code, message, stdout, stderr })",
            "test.fake_http(url, answer)",
            "Ok({ status, body, headers })",
            "Err({ message })",
            "no test.fake_http answers <url>",
            "test.fake_fs(files)",
        ] {
            assert!(stdout.contains(want), "{flag}: {want}\n{stdout}");
        }
        assert!(!stdout.contains("COMMANDS"), "{flag}: {stdout}");
    }
    // Every other command keeps the main screen.
    let out = run_subcommand_args(dir.path(), &["lint", "-h"]);
    assert_eq!(out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&out.stdout).contains("COMMANDS"));
}

/// A config whose proc writes files under `base`, a directory only a real run would create.
fn writing_config(base: &Path) -> String {
    let base = base.display();
    format!(
        r##"import "afkd"; import "svc:manual"; import "std:fs"; import "std:test"

hello :: service(manual) {{
  on_run proc(run: afkd.Run) {{
    $ true
  }}
}}

publish :: proc(dir: str) {{
  _ = fs.make_dir("#{{dir}}/日本", parents=true)
  _ = fs.write_file("#{{dir}}/日本/notes.txt", "one\n")
  _ = fs.append_file("#{{dir}}/日本/notes.txt", "two\n")
}}

test "a proc that writes files writes them into the tree" {{
  test.fake_fs({{ "{base}/seed.txt": "s" }})
  publish("{base}/out")
  got := ok(fs.read_file("{base}/out/日本/notes.txt")) ?? "missing"
  if got != "one\ntwo\n" {{
    fail("got #{{got}}")
  }}
  if fs.exists("{base}/out/日本/seed.txt") {{
    fail("a file nobody wrote")
  }}
}}

test "a test with no file fake has the empty tree" {{
  test.fake_sh("*", Ok(""))
  publish("{base}/other")
  if fs.exists("{base}/seed.txt") {{
    fail("the tree of another test")
  }}
}}
"##
    )
}

#[test]
fn a_proc_that_writes_files_passes_over_the_tree_and_leaves_the_disk_alone() {
    let dir = dir_with_config("");
    let base = dir.path().join("fs-base");
    std::fs::write(daemon_afk(dir.path()), writing_config(&base)).expect("write daemon.afk");

    let (code, stdout, stderr) = afkd_test(dir.path(), &[]);
    assert_eq!((code, stderr.as_str()), (Some(0), ""), "stdout=\n{stdout}");
    assert_eq!(
        stdout,
        "ok   main  a proc that writes files writes them into the tree\n\
         ok   main  a test with no file fake has the empty tree\n\
         2 passed, 0 failed\n"
    );
    assert!(!base.exists(), "a faked `fs.make_dir` made nothing");
}

/// The doc example's reference section and guide section, and the heading each is under.
const REFERENCE_MD: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../docs/language/reference.md"
));
const GUIDE_MD: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../docs/language/guide.md"
));

/// The `afk fragment` block under `heading` in `doc` that holds `needle`, as a file's text.
fn fragment_under(doc: &str, heading: &str, needle: &str) -> String {
    let start = doc.find(heading).expect("the heading is in the doc") + heading.len();
    let section = &doc[start..];
    let mut rest = &section[..section.find("\n### ").unwrap_or(section.len())];
    let open = "```afk fragment\n";
    while let Some(at) = rest.find(open) {
        let body = &rest[at + open.len()..];
        let close = body.find("\n```").expect("the block closes");
        if body[..close].contains(needle) {
            return format!("{}\n", &body[..close]);
        }
        rest = &body[close..];
    }
    panic!("no block holding {needle} under {heading}");
}

#[test]
fn the_documented_example_passes_as_written_and_the_guide_and_the_help_show_it() {
    let example = fragment_under(REFERENCE_MD, "### 19.6 Fakes", "test.fake_fs(");
    let dir = dir_with_config("");
    std::fs::write(daemon_afk(dir.path()), &example).expect("write daemon.afk");

    let (code, stdout, stderr) = afkd_test(dir.path(), &[]);
    assert_eq!((code, stderr.as_str()), (Some(0), ""), "stdout=\n{stdout}");
    assert_eq!(
        stdout,
        "ok   main  an app that is behind is restarted and its version rewritten\n\
         1 passed, 0 failed\n"
    );

    let guide = fragment_under(GUIDE_MD, "### 13.4 Laying out a package", "test.fake_fs(");
    assert_eq!(guide, example, "the guide shows the reference's example");

    let (code, help, stderr) = afkd_test(dir.path(), &["-h"]);
    assert_eq!((code, stderr.as_str()), (Some(0), ""));
    for line in example.lines().filter(|line| !line.is_empty()) {
        assert!(help.contains(line), "{line}\n{help}");
    }
}

/// The files the parity test's script runs over, and its faked test is seeded with.
const PARITY_FILES: [(&str, &str); 4] = [
    ("日本/メモ.txt", "héllo ✓"),
    ("empty.txt", ""),
    ("docs/a.md", "A"),
    ("docs/b.md", "B"),
];

/// The imports of the parity proc `report`.
const REPORT_IMPORTS: &str = "import \"std:fs\"\nimport \"std:int\"\nimport \"std:str\"\n";

/// A proc of realistic `fs` calls on relative paths, read as text: a unicode name, an empty file,
/// missing paths, a directory read as a file, listings, globs, a stat's size and kind, a hash,
/// copies, moves, links and removals, and the messages of what fails. No time, `path.abs` or
/// `path.home` is in it, since a real run's differ.
const REPORT_PROCS: &str = r##"text_of :: proc(r: result[str, fs.Error]) -> str {
  match r {
    Ok(text) => return "ok [#{text}]"
    Err(e) => return "err #{e.message} (#{e.path})"
  }
}

done_of :: proc(r: result[nil, fs.Error]) -> str {
  match r {
    Ok() => return "ok"
    Err(e) => return "err #{e.message} (#{e.path})"
  }
}

names_of :: proc(r: result[list[str], fs.Error]) -> str {
  match r {
    Ok(names) => return "ok [#{str.join(names, ",")}]"
    Err(e) => return "err #{e.message} (#{e.path})"
  }
}

kind_of :: proc(p: str) -> str {
  match fs.stat(p) {
    Ok(s) => {
      if s.is_link {
        return "link #{int.to_str(s.size)}"
      }
      if s.is_dir {
        return "dir"
      }
      return "file #{int.to_str(s.size)}"
    }
    Err(e) => return "err #{e.message} (#{e.path})"
  }
}

yes :: proc(b: bool) -> str {
  if b {
    return "yes"
  }
  return "no"
}

note :: proc(mut out: str, label: str, what: str) {
  out = "#{out}#{label}: #{what}\n"
}

report :: proc() -> str {
  mut out := ""
  note(mut out, "read unicode", text_of(fs.read_file("日本/メモ.txt")))
  note(mut out, "read empty", text_of(fs.read_file("empty.txt")))
  note(mut out, "read missing", text_of(fs.read_file("nope.txt")))
  note(mut out, "read dir", text_of(fs.read_file("docs")))
  note(mut out, "read under file", text_of(fs.read_file("empty.txt/x")))
  note(mut out, "sha256", text_of(fs.sha256("日本/メモ.txt")))
  note(mut out, "sha256 missing", text_of(fs.sha256("nope.txt")))
  note(mut out, "list docs", names_of(fs.list_dir("docs")))
  note(mut out, "list missing", names_of(fs.list_dir("nope")))
  note(mut out, "list file", names_of(fs.list_dir("empty.txt")))
  note(mut out, "glob md", names_of(fs.glob("**/*.md")))
  note(mut out, "glob unicode", names_of(fs.glob("日本/*")))
  note(mut out, "glob empty", names_of(fs.glob("")))
  note(mut out, "glob bad", names_of(fs.glob("a**")))
  note(mut out, "stat file", kind_of("日本/メモ.txt"))
  note(mut out, "stat empty", kind_of("empty.txt"))
  note(mut out, "stat dir", kind_of("docs"))
  note(mut out, "stat missing", kind_of("nope"))
  note(mut out, "write unicode", done_of(fs.write_file("日本/ノート ✓.txt", "新しい")))
  note(mut out, "list unicode", names_of(fs.list_dir("日本")))
  note(mut out, "write no dir", done_of(fs.write_file("missing/x.txt", "x")))
  note(mut out, "write dir", done_of(fs.write_file("docs", "x")))
  note(mut out, "append", done_of(fs.append_file("log.txt", "a")))
  note(mut out, "append again", done_of(fs.append_file("log.txt", "b")))
  note(mut out, "append no dir", done_of(fs.append_file("missing/log.txt", "a")))
  note(mut out, "read log", text_of(fs.read_file("log.txt")))
  note(mut out, "mkdir", done_of(fs.make_dir("new")))
  note(mut out, "mkdir again", done_of(fs.make_dir("new")))
  note(mut out, "mkdir no parent", done_of(fs.make_dir("deep/er/dir")))
  note(mut out, "mkdir parents", done_of(fs.make_dir("deep/er/dir", parents=true)))
  note(mut out, "mkdir parents again", done_of(fs.make_dir("deep/er/dir", parents=true)))
  note(mut out, "mkdir over file", done_of(fs.make_dir("empty.txt", parents=true)))
  note(mut out, "copy", done_of(fs.copy("docs/a.md", "docs/c.md")))
  note(mut out, "copy missing", done_of(fs.copy("nope.txt", "x")))
  note(mut out, "copy onto dir", done_of(fs.copy("docs/a.md", "docs")))
  note(mut out, "copy same", done_of(fs.copy("docs/a.md", "docs/a.md")))
  note(mut out, "copy dir onto dir", done_of(fs.copy("docs", "docs")))
  note(mut out, "copy into itself", done_of(fs.copy("docs", "docs/in")))
  note(mut out, "copy dir", done_of(fs.copy("docs", "docs2")))
  note(mut out, "list copy", names_of(fs.list_dir("docs2")))
  note(mut out, "move", done_of(fs.move("docs/c.md", "docs/d.md")))
  note(mut out, "move missing", done_of(fs.move("nope.txt", "x")))
  note(mut out, "move dir onto dir", done_of(fs.move("docs2", "docs")))
  note(mut out, "move file onto dir", done_of(fs.move("empty.txt", "docs")))
  note(mut out, "move into itself", done_of(fs.move("docs", "docs/x")))
  note(mut out, "move dir", done_of(fs.move("docs2", "deep/er/dir/docs2")))
  note(mut out, "list moved", names_of(fs.list_dir("deep/er/dir")))
  note(mut out, "symlink", done_of(fs.symlink("docs/a.md", "link")))
  note(mut out, "read link", text_of(fs.read_file("link")))
  note(mut out, "stat link", kind_of("link"))
  note(mut out, "relink", done_of(fs.symlink("docs/b.md", "link")))
  note(mut out, "read relink", text_of(fs.read_file("link")))
  note(mut out, "symlink onto dir", done_of(fs.symlink("x", "docs")))
  note(mut out, "symlink no dir", done_of(fs.symlink("x", "nope/l")))
  note(mut out, "is_file link", yes(fs.is_file("link")))
  note(mut out, "is_dir link", yes(fs.is_dir("link")))
  note(mut out, "is_dir docs", yes(fs.is_dir("docs")))
  note(mut out, "exists missing", yes(fs.exists("nope")))
  note(mut out, "rm missing", done_of(fs.remove_file("nope.txt")))
  note(mut out, "rm force", done_of(fs.remove_file("nope.txt", force=true)))
  note(mut out, "rm dir", done_of(fs.remove_file("docs")))
  note(mut out, "rm link", done_of(fs.remove_file("link")))
  note(mut out, "rm file", done_of(fs.remove_file("docs/d.md")))
  note(mut out, "rmdir missing", done_of(fs.remove_dir("nope")))
  note(mut out, "rmdir force", done_of(fs.remove_dir("nope", force=true)))
  note(mut out, "rmdir file", done_of(fs.remove_dir("empty.txt")))
  note(mut out, "rmdir full", done_of(fs.remove_dir("docs")))
  note(mut out, "rmdir", done_of(fs.remove_dir("new")))
  note(mut out, "rmdir tree", done_of(fs.remove_dir("deep", recursive=true)))
  note(mut out, "exists tree", yes(fs.exists("deep")))
  note(mut out, "glob docs", names_of(fs.glob("docs/**")))
  return out
}
"##;

/// `text` as an afk string literal, as `inspect` writes a str.
fn afk_string(text: &str) -> String {
    let mut literal = String::from('"');
    for c in text.chars() {
        match c {
            '\\' => literal.push_str("\\\\"),
            '"' => literal.push_str("\\\""),
            '\n' => literal.push_str("\\n"),
            c => literal.push(c),
        }
    }
    literal.push('"');
    literal
}

#[test]
fn a_faked_test_gets_what_the_same_proc_prints_over_real_files() {
    // The script, run in a real directory that holds the files.
    let work = TempDir::new().expect("a temp dir for the files");
    for (rel, text) in PARITY_FILES {
        let path = work.path().join(rel);
        std::fs::create_dir_all(path.parent().expect("has a parent")).expect("mk its dir");
        std::fs::write(&path, text).expect("write the file");
    }
    let home = TempDir::new().expect("a temp HOME");
    std::fs::create_dir(home.path().join("tmp")).expect("mk TMPDIR");
    let scripts = TempDir::new().expect("a temp dir for the script");
    let script = scripts.path().join("report.afk");
    let source = format!(
        "{REPORT_IMPORTS}import \"std:io\"\n\n{REPORT_PROCS}\nmain :: proc() {{\n  io.println(report())\n}}\n"
    );
    std::fs::write(&script, source).expect("write the script");
    let mut cmd = Command::new(bin_path());
    clear_layout_env(&mut cmd)
        .current_dir(work.path())
        .env("HOME", home.path())
        .env("TMPDIR", home.path().join("tmp"))
        .arg(&script)
        .stdin(Stdio::null());
    let out = cmd.output().expect("run the script");
    let printed = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout=\n{printed}\nstderr=\n{stderr}"
    );
    let report = printed.strip_suffix('\n').expect("println ends its line");
    assert!(report.lines().count() > 60, "{report}");
    assert!(!report.contains("#{"), "{report}");

    // The same proc in a faked test over the same files, whose `want` is what the script printed.
    let files: Vec<String> = PARITY_FILES
        .iter()
        .map(|(rel, text)| format!("{}: {}", afk_string(rel), afk_string(text)))
        .collect();
    let want = afk_string(&afk_string(report));
    let config = format!(
        r#"import "afkd"; import "svc:manual"; import "std:test"
{REPORT_IMPORTS}
hello :: service(manual) {{
  on_run proc(run: afkd.Run) {{
    $ true
  }}
}}

{REPORT_PROCS}
test "the report is what real files give" {{
  test.fake_fs({{ {files} }})
  inspect(report(), want={want})
}}
"#,
        files = files.join(", ")
    );
    let dir = dir_with_config("");
    std::fs::write(daemon_afk(dir.path()), config).expect("write daemon.afk");
    let (code, stdout, stderr) = afkd_test(dir.path(), &[]);
    assert_eq!((code, stderr.as_str()), (Some(0), ""), "stdout=\n{stdout}");
    assert_eq!(
        stdout,
        "ok   main  the report is what real files give\n1 passed, 0 failed\n"
    );
}

//! End to end through the real daemon: a service lists, globs, copies, moves, appends,
//! links and stats with `std:fs` (reference §14.3), and runs blocks in a temp dir and under a
//! lock (§4.12), on a work dir seeded with unicode names. The results land on disk, and each
//! write and each scope is an `fs` node of the run's `trace.jsonl`, a scope holding its
//! block's nodes.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::Value;

use crate::common::*;

/// One opened node of a trace: its parent's id, its kind and its label.
type Opened = (Option<u64>, String, String);

/// The nodes `trace` opened, by id, each relabelled as the trace relabels it.
fn opened(trace: &str) -> BTreeMap<u64, Opened> {
    let mut nodes = BTreeMap::new();
    for line in trace.lines() {
        let event: Value = serde_json::from_str(line).expect("a trace line is JSON");
        // A run's own records, such as when it began, belong to no node.
        let Some(id) = event["id"].as_u64() else {
            continue;
        };
        match event["ev"].as_str() {
            Some("opened") => {
                let parent = event["parent"].as_u64();
                let kind = event["kind"].as_str().unwrap_or_default().to_owned();
                let label = event["label"].as_str().unwrap_or_default().to_owned();
                nodes.insert(id, (parent, kind, label));
            }
            Some("relabeled") => {
                if let Some(node) = nodes.get_mut(&id) {
                    event["label"]
                        .as_str()
                        .unwrap_or_default()
                        .clone_into(&mut node.2);
                }
            }
            _ => {}
        }
    }
    nodes
}

/// The id of the node labelled `label` in `nodes`.
fn id_of(nodes: &BTreeMap<u64, Opened>, label: &str) -> u64 {
    nodes
        .iter()
        .find_map(|(id, (_, _, l))| (l == label).then_some(*id))
        .unwrap_or_else(|| panic!("no node {label:?} in {nodes:?}"))
}

fn read(dir: &Path, name: &str) -> String {
    std::fs::read_to_string(dir.join(name)).unwrap_or_else(|err| panic!("read {name}: {err}"))
}

#[test]
fn a_service_lists_copies_moves_links_and_locks_with_fs() {
    let dir = dir_with_config(
        r##"import "afkd"; import "svc:interval"; import "std:bool"; import "std:fs"; import "std:path"

keeper :: service(interval) {
  every     100ms
  keep_runs Always

  on_run proc(run: afkd.Run) {
    if !fs.exists("done.marker") {
      mut out := ""
      match fs.list_dir("site — 日本") {
        Ok(names) => {
          for name in names {
            out = "#{out}list #{name}\n"
          }
        }
        Err(err) => out = "#{out}list failed: #{err.message}\n"
      }
      for page in ok(fs.glob("site — 日本/**/*.md")) ?? [ ] {
        out = "#{out}glob #{page}\n"
      }
      _ = fs.copy("site — 日本", "backup ✓")
      _ = fs.move("backup ✓/index.md", "backup ✓/moved — ü.md")
      _ = fs.append_file("deploy.log", "一 ✓\n")
      _ = fs.append_file("deploy.log", "二 — \"two\"\n")
      _ = fs.symlink("site — 日本", "current")
      match fs.stat("current") {
        Ok(stat) => out = "#{out}stat #{bool.to_str(stat.is_link)} #{bool.to_str(stat.is_dir)}\n"
        Err(serr) => out = "#{out}stat failed: #{serr.message}\n"
      }
      outside := path.abs("from-temp.txt")
      with fs.temp_dir() {
        _ = fs.write_file(outside, path.abs("."))
        _ = fs.write_file("left.txt", "x")
      }
      with fs.lock("build — 日本.lock") {
        $ echo inside the lock
      }
      _ = fs.write_file("fs.out", out)
      $ touch done.marker
    }
  }
}
"##,
    );
    let site = dir.path().join("site — 日本");
    std::fs::create_dir_all(site.join("docs/深い")).expect("seed the site");
    std::fs::create_dir(site.join(".git")).expect("seed .git");
    for (name, text) in [
        ("index.md", "# 計画 ✓\n"),
        ("docs/a b.md", "a\n"),
        ("docs/深い/c.md", "c\n"),
        (".git/HEAD.md", "ref\n"),
        ("logo.svg", "<svg/>\n"),
    ] {
        std::fs::write(site.join(name), text).expect("seed a file");
    }

    let out = run_observing(dir.path(), DONE);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{stderr}");

    assert_eq!(
        read(dir.path(), "fs.out"),
        "list .git\nlist docs\nlist index.md\nlist logo.svg\n\
         glob site — 日本/docs/a b.md\nglob site — 日本/docs/深い/c.md\nglob site — 日本/index.md\n\
         stat true false\n",
        "stderr=\n{stderr}"
    );
    let backup = dir.path().join("backup ✓");
    assert_eq!(
        read(&backup, "docs/深い/c.md"),
        "c\n",
        "the tree is copied whole"
    );
    assert_eq!(read(&backup, ".git/HEAD.md"), "ref\n", "a hidden name too");
    assert_eq!(read(&backup, "moved — ü.md"), "# 計画 ✓\n");
    assert!(!backup.join("index.md").exists(), "the move took it away");
    assert!(site.join("index.md").is_file(), "the source stays");
    assert_eq!(read(dir.path(), "deploy.log"), "一 ✓\n二 — \"two\"\n");
    assert_eq!(
        std::fs::read_link(dir.path().join("current")).expect("current is a link"),
        Path::new("site — 日本")
    );
    let temp = read(dir.path(), "from-temp.txt");
    assert!(
        temp.contains("/temp-1/."),
        "the block ran in temp-1 under the scratch dir: {temp}"
    );
    let temp_dir = temp.trim_end_matches("/.");
    assert!(
        !Path::new(temp_dir).exists(),
        "the temp dir is gone: {temp_dir}"
    );
    assert!(
        dir.path().join("build — 日本.lock").is_file(),
        "the lock file is left"
    );

    // Each write and each scope is an `fs` node, the scopes holding their blocks' nodes.
    let trace = run_traces(dir.path(), "keeper")
        .into_iter()
        .map(|path| std::fs::read_to_string(path).expect("read a trace"))
        .find(|trace| trace.contains("fs.lock(\\\"build — 日本.lock\\\")"))
        .unwrap_or_else(|| panic!("no run traced the lock; stderr=\n{stderr}"));
    let nodes = opened(&trace);
    for label in [
        "fs.copy(\"site — 日本\", \"backup ✓\")",
        "fs.move(\"backup ✓/index.md\", \"backup ✓/moved — ü.md\")",
        "fs.append_file(\"deploy.log\", \"一 ✓\\n\")",
        "fs.symlink(\"site — 日本\", \"current\")",
        "fs.lock(\"build — 日本.lock\")",
    ] {
        let (_, kind, _) = &nodes[&id_of(&nodes, label)];
        assert_eq!(kind, "fs", "{label}: {trace}");
    }
    let temp_node = id_of(&nodes, &format!("fs.temp_dir() {temp_dir}"));
    let left = id_of(&nodes, "fs.write_file(\"left.txt\", \"x\")");
    assert_eq!(nodes[&left].0, Some(temp_node), "{trace}");
    let lock = id_of(&nodes, "fs.lock(\"build — 日本.lock\")");
    let echo = id_of(&nodes, "echo inside the lock");
    assert_eq!(nodes[&echo].0, Some(lock), "{trace}");
    assert!(
        !nodes
            .values()
            .any(|(_, _, label)| label.starts_with("fs.list_dir")
                || label.starts_with("fs.glob")
                || label.starts_with("fs.stat")),
        "a read opens no node: {trace}"
    );
}

//! Where claude keeps a conversation, and moving one there: claude writes each under its
//! projects root, in a folder named for the directory it ran in, as `<id>.jsonl` beside an
//! `<id>/` folder, and `--resume` looks only in the folder for its own working directory.
//! A session that comes back in another directory, a fresh worktree each run, is moved to
//! the folder its call reads before the resume (ADR-0067).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// claude's cap on a folder name: a longer one is cut and suffixed with a hash of its
/// runtime's, which afkd cannot reproduce.
const MAX_NAME: usize = 200;

/// Where the child's claude keeps its state, from the value `child` gives each variable the
/// child gets: `<CLAUDE_CONFIG_DIR>` and the name to join to it, else `<HOME>` with the name
/// to join under `.claude`, else the same under `passwd_home`, where claude finds its home
/// without a `HOME`. `None` when the winning value is empty or relative, rather than guess,
/// or when there is none.
fn state_root(
    child: impl Fn(&str) -> Option<OsString>,
    passwd_home: Option<&Path>,
    in_config: &str,
    in_home: &str,
) -> Option<PathBuf> {
    let absolute = |value: PathBuf| Some(value).filter(|value| value.is_absolute());
    if let Some(config) = child("CLAUDE_CONFIG_DIR") {
        return absolute(config.into()).map(|config| config.join(in_config));
    }
    let home = match child("HOME") {
        Some(home) => absolute(home.into())?,
        None => absolute(passwd_home?.to_path_buf())?,
    };
    Some(home.join(in_home))
}

/// The projects root the child's claude reads: `<CLAUDE_CONFIG_DIR>/projects`, else
/// `<HOME>/.claude/projects`, else under `passwd_home`; `None` as [`state_root`] says.
pub(crate) fn projects_dir_from(
    child: impl Fn(&str) -> Option<OsString>,
    passwd_home: Option<&Path>,
) -> Option<PathBuf> {
    state_root(child, passwd_home, "projects", ".claude/projects")
}

/// The `.claude.json` the child's claude reads, which holds its user and local MCP servers:
/// `<CLAUDE_CONFIG_DIR>/.claude.json`, else `<HOME>/.claude.json`, else under `passwd_home`;
/// `None` as [`state_root`] says.
pub(crate) fn claude_json_from(
    child: impl Fn(&str) -> Option<OsString>,
    passwd_home: Option<&Path>,
) -> Option<PathBuf> {
    state_root(child, passwd_home, ".claude.json", ".claude.json")
}

/// The folder claude keeps `dir`'s conversations in: each character that is not ASCII
/// alphanumeric becomes one `-` per UTF-16 unit, since claude's pattern matches those.
/// `None` for a path that is not UTF-8, or a name over claude's cap.
pub(crate) fn project_dir_name(dir: &Path) -> Option<String> {
    let mut name = String::new();
    for c in dir.to_str()?.chars() {
        if c.is_ascii_alphanumeric() {
            name.push(c);
        } else {
            name.extend(std::iter::repeat_n('-', c.len_utf16()));
        }
    }
    (name.len() <= MAX_NAME).then_some(name)
}

/// What [`relocate`] found and did.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Relocation {
    /// No folder holds the conversation, so the call starts cold.
    Absent,
    /// The target folder already holds it.
    InPlace,
    /// It was moved from the folder `from`.
    Moved { from: PathBuf },
}

/// Moves conversation `id` into `<projects>/<target>/` when another folder holds it: of
/// several, the most recently written, with its `<id>/` folder when the target has none.
/// Creates the target folder only to move one in.
///
/// # Errors
///
/// Returns the [`std::io::Error`] of a read or a move that fails; a missing root is
/// [`Relocation::Absent`].
pub(crate) fn relocate(projects: &Path, target: &str, id: &str) -> std::io::Result<Relocation> {
    let file = format!("{id}.jsonl");
    let target = projects.join(target);
    if target.join(&file).is_file() {
        return Ok(Relocation::InPlace);
    }
    let entries = match std::fs::read_dir(projects) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Relocation::Absent),
        Err(err) => return Err(err),
    };
    let mut newest: Option<(SystemTime, PathBuf)> = None;
    for entry in entries {
        let folder = entry?.path();
        let Ok(meta) = std::fs::metadata(folder.join(&file)) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let modified = meta.modified()?;
        if newest.as_ref().is_none_or(|(seen, _)| modified > *seen) {
            newest = Some((modified, folder));
        }
    }
    let Some((_, from)) = newest else {
        return Ok(Relocation::Absent);
    };
    std::fs::create_dir_all(&target)?;
    std::fs::rename(from.join(&file), target.join(&file))?;
    let (folder, moved) = (from.join(id), target.join(id));
    if folder.is_dir() && !moved.exists() {
        std::fs::rename(folder, moved)?;
    }
    Ok(Relocation::Moved { from })
}

#[cfg(test)]
mod tests {
    use super::*;
    use afkd_system::SpawnSpec;
    use std::collections::BTreeMap;
    use std::time::Duration;

    /// Where a claude child's state is rooted: its config dir, or its home.
    #[derive(Debug, PartialEq, Eq)]
    enum Base {
        Config(PathBuf),
        Home(PathBuf),
    }

    impl Base {
        /// The projects root under it, and the `.claude.json` under it.
        fn paths(&self) -> (PathBuf, PathBuf) {
            match self {
                Self::Config(dir) => (dir.join("projects"), dir.join(".claude.json")),
                Self::Home(dir) => (dir.join(".claude/projects"), dir.join(".claude.json")),
            }
        }
    }

    /// The projects root and the `.claude.json` a claude child of `spec` reads, `passed` the
    /// daemon's names a confined spawn passes, over a fake daemon environment,
    /// `account_home` the passwd entry's.
    fn root(
        spec: &SpawnSpec,
        passed: Option<&[String]>,
        daemon: &BTreeMap<&str, &str>,
        account_home: Option<&Path>,
    ) -> (Option<PathBuf>, Option<PathBuf>) {
        let child =
            |name: &str| spec.child_var(passed, name, |name| daemon.get(name).map(OsString::from));
        (
            projects_dir_from(child, account_home),
            claude_json_from(child, account_home),
        )
    }

    /// Both paths are `expected`'s, or neither is found.
    #[track_caller]
    fn assert_roots(
        got: &(Option<PathBuf>, Option<PathBuf>),
        expected: Option<&Base>,
        label: &str,
    ) {
        let expected = expected.map_or((None, None), |base| {
            let (projects, json) = base.paths();
            (Some(projects), Some(json))
        });
        assert_eq!(*got, expected, "{label}");
    }

    #[test]
    fn the_projects_root_and_claude_json_follow_the_environment_the_child_gets() {
        // (label, the child's spec, the names its sandbox passes, the daemon's variables,
        // the base both paths sit under).
        type Case<'a> = (
            &'a str,
            SpawnSpec,
            Option<&'a [String]>,
            &'a BTreeMap<&'a str, &'a str>,
            Option<Base>,
        );
        let config = "/srv/クロード ✓/config";
        let home = "/home/ünï 日本";
        let task_config = "/work/tâche — config";
        let task_home = "/work/tâche — home";
        let account_home = Path::new("/var/lib/afkd — passwd");
        let both = BTreeMap::from([("CLAUDE_CONFIG_DIR", config), ("HOME", home)]);
        let only_home = BTreeMap::from([("HOME", home)]);
        let with = |vars: &[(&str, &str)]| SpawnSpec::new("claude").envs(vars.iter().copied());
        let names = |names: &[&str]| names.iter().map(|&n| n.to_owned()).collect::<Vec<_>>();
        let (nothing, home_only, config_only) =
            (names(&[]), names(&["HOME"]), names(&["CLAUDE_CONFIG_DIR"]));
        let under_home = |home: &str| Some(Base::Home(home.into()));
        let under_config = |config: &str| Some(Base::Config(config.into()));
        let cases: [Case<'_>; 9] = [
            (
                "unconfined, the daemon's config dir",
                SpawnSpec::new("claude"),
                None,
                &both,
                under_config(config),
            ),
            (
                "unconfined, the daemon's home",
                SpawnSpec::new("claude"),
                None,
                &only_home,
                under_home(home),
            ),
            (
                "the task's config dir beats the daemon's",
                with(&[("CLAUDE_CONFIG_DIR", task_config)]),
                None,
                &both,
                under_config(task_config),
            ),
            (
                "the task's home loses to a config dir the child inherits",
                with(&[("HOME", task_home)]),
                None,
                &both,
                under_config(config),
            ),
            (
                "confined, passing nothing: the passwd home",
                SpawnSpec::new("claude"),
                Some(&nothing),
                &both,
                under_home(&account_home.to_string_lossy()),
            ),
            (
                "confined, passing nothing: the task's home",
                with(&[("HOME", task_home)]),
                Some(&nothing),
                &both,
                under_home(task_home),
            ),
            (
                "confined, passing nothing: the task's config dir",
                with(&[("CLAUDE_CONFIG_DIR", task_config)]),
                Some(&nothing),
                &both,
                under_config(task_config),
            ),
            (
                "confined, passing HOME: the daemon's, its config dir ignored",
                SpawnSpec::new("claude"),
                Some(&home_only),
                &both,
                under_home(home),
            ),
            (
                "confined, passing CLAUDE_CONFIG_DIR: the daemon's",
                SpawnSpec::new("claude"),
                Some(&config_only),
                &both,
                under_config(config),
            ),
        ];
        for (label, spec, passed, daemon, expected) in cases {
            assert_roots(
                &root(&spec, passed, daemon, Some(account_home)),
                expected.as_ref(),
                label,
            );
        }

        let none = BTreeMap::new();
        assert_roots(
            &root(&SpawnSpec::new("claude"), None, &none, None),
            None,
            "nothing anywhere",
        );
        for (label, vars) in [
            ("an empty config dir", [("CLAUDE_CONFIG_DIR", "")]),
            ("a relative config dir", [("CLAUDE_CONFIG_DIR", "config")]),
            ("an empty home", [("HOME", "")]),
            ("a relative home", [("HOME", "home/ünï")]),
        ] {
            assert_roots(
                &root(&with(&vars), None, &none, Some(account_home)),
                None,
                label,
            );
        }
        assert_roots(
            &root(
                &SpawnSpec::new("claude"),
                None,
                &none,
                Some(Path::new("home")),
            ),
            None,
            "a relative passwd home",
        );
    }

    #[test]
    fn a_folder_is_named_as_claude_names_it() {
        let at = |dir: &str| project_dir_name(Path::new(dir));
        assert_eq!(
            at("/srv/u/afkd/.afkd/worktrees/conf-3/shop_flow.impl.0/261120-072848").as_deref(),
            Some("-srv-u-afkd--afkd-worktrees-conf-3-shop-flow-impl-0-261120-072848")
        );
        assert_eq!(at("/a.b_c/d").as_deref(), Some("-a-b-c-d"));
        assert_eq!(at("/tmp/作業 ✓").as_deref(), Some("-tmp-----"));
        assert_eq!(
            at("/tmp/🦀x").as_deref(),
            Some("-tmp---x"),
            "two UTF-16 units"
        );
        let fits = format!("/{}", "a".repeat(199));
        assert_eq!(at(&fits).map(|name| name.len()), Some(200));
        assert_eq!(at(&format!("/{}", "a".repeat(200))), None, "over the cap");
    }

    /// Writes conversation `id` under `<projects>/<folder>/`, with its sibling folder,
    /// modified `age` ago.
    fn seed(projects: &Path, folder: &str, id: &str, age: Duration) {
        let dir = projects.join(folder);
        std::fs::create_dir_all(dir.join(id).join("subagents")).unwrap();
        let file = dir.join(format!("{id}.jsonl"));
        std::fs::write(&file, format!("{{\"cwd\":\"{folder}\"}}\n")).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(SystemTime::now() - age)
            .unwrap();
    }

    #[test]
    fn a_conversation_moves_into_the_folder_its_call_reads() {
        let id = "f55e8485-eae3-5e12-b858-e9e2b34dc52a";
        let file = format!("{id}.jsonl");
        let (old, new) = ("-tmp-wt-1", "-tmp-wt-2----");

        let temp = tempfile::TempDir::new().unwrap();
        let projects = temp.path().join("projects ✓");
        seed(&projects, old, id, Duration::ZERO);
        assert_eq!(
            relocate(&projects, new, id).unwrap(),
            Relocation::Moved {
                from: projects.join(old)
            }
        );
        assert!(projects.join(new).join(&file).is_file());
        assert!(projects.join(new).join(id).join("subagents").is_dir());
        assert!(!projects.join(old).join(&file).exists());
        assert!(!projects.join(old).join(id).exists());

        // Already there, and left as it is.
        let before = std::fs::read_to_string(projects.join(new).join(&file)).unwrap();
        seed(&projects, old, id, Duration::ZERO);
        assert_eq!(relocate(&projects, new, id).unwrap(), Relocation::InPlace);
        assert_eq!(
            std::fs::read_to_string(projects.join(new).join(&file)).unwrap(),
            before
        );
        assert!(projects.join(old).join(&file).is_file());

        // Nowhere, and no folder made for it.
        let other = "0b5f6a1e-2c3d-5e4f-8a9b-0c1d2e3f4a5b";
        assert_eq!(
            relocate(&projects, "-tmp-wt-3", other).unwrap(),
            Relocation::Absent
        );
        assert!(!projects.join("-tmp-wt-3").exists());
        let missing = temp.path().join("no projects");
        assert_eq!(relocate(&missing, new, id).unwrap(), Relocation::Absent);
        assert!(!missing.exists());

        // In two folders: the newer one moves.
        let temp = tempfile::TempDir::new().unwrap();
        let projects = temp.path();
        seed(projects, "-tmp-older", id, Duration::from_secs(3600));
        seed(projects, "-tmp-newer", id, Duration::from_secs(60));
        assert_eq!(
            relocate(projects, new, id).unwrap(),
            Relocation::Moved {
                from: projects.join("-tmp-newer")
            }
        );
        assert_eq!(
            std::fs::read_to_string(projects.join(new).join(&file)).unwrap(),
            "{\"cwd\":\"-tmp-newer\"}\n"
        );
        assert!(projects.join("-tmp-older").join(&file).is_file());
    }
}

//! What the daemon checks of a request a jailed body sent before it starts a plugin child for
//! it. The body wrote every field of the request, so none of them is trusted: the stack the
//! child runs under is the daemon's own record of the scope's, narrowed by the levels the body
//! pushed ([`afkd_sandbox::narrowed`]), and each path, environment name and token the body sent
//! is held to what that composed policy and the record allow. What passes is what the child is
//! started with; what does not is a refusal that starts nothing.
//!
//! The paths are held to the composed policy's binds by their canonical form, since a symlink
//! under a bound directory is a way out of it, and the canonical path is what goes on to the
//! spawn. The check and the spawn are two steps on a path a confiner binds: a directory swapped
//! for a symlink in between is not caught here, which takes a process outside the daemon's own
//! to do.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use afkd_engine::context::{RunContext, RunToken};
use afkd_engine::sandbox::{SandboxStack, SpawnDirs};
use afkd_sandbox::{compose, narrowed, FsMode};

/// What a jailed body's request sent, borrowed from the frame it came in.
#[derive(Clone, Copy)]
pub(crate) struct Sent<'a> {
    /// The working directory the child runs in.
    pub(crate) work_dir: &'a Path,
    /// The directories bound read-write beside it.
    pub(crate) read_write: &'a [PathBuf],
    /// The subpaths of those forced back to read-only.
    pub(crate) carveouts: &'a [PathBuf],
    /// The directory of a tool server the daemon itself holds open, which is bound read-write
    /// though no bind of the policy holds it; `None` where the caller admits none.
    pub(crate) tools_dir: Option<&'a Path>,
    /// The environment the child is given on top of what its sandbox passes.
    pub(crate) extra_env: &'a BTreeMap<String, String>,
    /// The confinement stack the body runs under.
    pub(crate) stack: &'a SandboxStack,
    /// The token the child's process group is registered under.
    pub(crate) token: &'a str,
}

/// What a request passed: the values its child is started with.
#[derive(Debug)]
pub(crate) struct Checked {
    /// The working directory, canonical.
    pub(crate) work_dir: PathBuf,
    /// The read-write directories, canonical.
    pub(crate) read_write: Vec<PathBuf>,
    /// The read-only carve-outs, canonical.
    pub(crate) carveouts: Vec<PathBuf>,
    /// The admitted tool server's directory, canonical.
    pub(crate) tools_dir: Option<PathBuf>,
    /// The environment, every name of it one the child may be given.
    pub(crate) extra_env: BTreeMap<String, String>,
    /// The record's levels, the levels the body pushed and the ceiling that holds the axes the
    /// record leaves unset.
    pub(crate) stack: SandboxStack,
    /// The token, one the record's covers.
    pub(crate) token: String,
}

/// `sent`, held to the daemon's `record` of the scope the body runs in.
///
/// The stack is [`narrowed`] against the record and composed with the record's own working
/// dir, backing store and run context, and then:
///
/// - each sent path is made canonical, which resolves a symlink and a `..`. A working dir or a
///   read-write dir whose longest canonical bind of the composed policy is not read-write is
///   refused, and so is a carve-out under no bind. The one exception is a working dir that is
///   the record's own: the composed policy binds it only as its grant reaches it, so it passes
///   whatever the binds. An unconfined scope has no bind to hold a path to, so its paths only
///   become canonical;
/// - each environment name is one the composed policy passes or one the record sets itself.
///   The value of a name only the policy passes comes from the daemon's own environment at the
///   spawn, which the chokepoint reads by that list alone. A name the body chose is refused
///   otherwise: the launcher that raises the jail runs outside it with the child's
///   environment, so such a name, `LD_PRELOAD` say, could load the body's code there;
/// - the token is the record's or one it covers, as a `parallel` branch's is.
///
/// # Errors
///
/// Why the request is refused, as a sentence naming what was sent.
pub(crate) fn checked(record: &RunContext, sent: Sent<'_>) -> Result<Checked, String> {
    if !RunToken::covers(record.run_token.as_str(), sent.token) {
        return Err(format!(
            "the run token {} is not this scope's {}",
            sent.token, record.run_token
        ));
    }
    let context = record.run_context_map();
    let stack = narrowed(&record.sandbox, sent.stack, &context).map_err(|err| err.to_string())?;
    let dirs = SpawnDirs::new(
        Some(record.working_dir.clone()),
        record.backing_store.read_write.clone(),
    )
    .with_carveouts(record.backing_store.read_only.clone())
    .with_context(context);
    let policy = compose(&stack, &dirs).map_err(|err| err.to_string())?;
    let binds = policy.as_ref().map(|policy| canonical_binds(&policy.fs));

    // The record's own working dir is bound only as the composed policy grants it, so it
    // passes whatever the binds; any other working dir has to be under a read-write bind.
    let own_dir = matches!(
        (canonical(sent.work_dir), canonical(&record.working_dir)),
        (Ok(sent), Ok(own)) if sent == own
    );
    let work_binds = if own_dir { None } else { binds.as_deref() };
    let work_dir = held(sent.work_dir, "working dir", Held::ReadWrite, work_binds)?;
    let read_write = sent
        .read_write
        .iter()
        .map(|dir| held(dir, "read-write dir", Held::ReadWrite, binds.as_deref()))
        .collect::<Result<_, _>>()?;
    let carveouts = sent
        .carveouts
        .iter()
        .map(|path| {
            held(
                path,
                "read-only carve-out",
                Held::Anywhere,
                binds.as_deref(),
            )
        })
        .collect::<Result<_, _>>()?;
    let tools_dir = sent
        .tools_dir
        .map(|dir| held(dir, "tool server dir", Held::Admitted, binds.as_deref()))
        .transpose()?;

    if let Some(policy) = &policy {
        for name in sent.extra_env.keys() {
            if !policy.env.contains(name) && !record.extra_env.contains_key(name) {
                return Err(format!(
                    "the environment variable {name} is set inside the jail and not listed in \
                     the jail's env, so no plugin gets it: list it there, or set it around the \
                     jailed block"
                ));
            }
        }
    }
    Ok(Checked {
        work_dir,
        read_write,
        carveouts,
        tools_dir,
        extra_env: sent.extra_env.clone(),
        stack,
        token: sent.token.to_owned(),
    })
}

/// What a sent path must be to pass.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Held {
    /// Under a bind that is read-write.
    ReadWrite,
    /// Under any bind.
    Anywhere,
    /// Neither: the daemon holds it open itself.
    Admitted,
}

/// `path` as canonical, if the binds hold it as `held` says. `None` for `binds` is an unconfined
/// scope, which holds every path.
fn held(
    path: &Path,
    what: &str,
    held: Held,
    binds: Option<&[(PathBuf, FsMode)]>,
) -> Result<PathBuf, String> {
    let real = canonical(path).map_err(|why| format!("the {what} {why}"))?;
    let (Some(binds), Held::ReadWrite | Held::Anywhere) = (binds, held) else {
        return Ok(real);
    };
    let longest = binds
        .iter()
        .filter(|(bind, _)| real.starts_with(bind))
        .max_by_key(|(bind, _)| bind.components().count());
    let named = || {
        if real == path {
            format!("{}", path.display())
        } else {
            format!("{} (at {})", path.display(), real.display())
        }
    };
    match (longest, held) {
        (Some((_, FsMode::ReadWrite)), Held::ReadWrite) | (Some(_), Held::Anywhere) => Ok(real),
        (Some(_), _) => Err(format!(
            "the {what} {} is not under a read-write path of this scope's sandbox",
            named()
        )),
        (None, _) => Err(format!(
            "the {what} {} is under no path of this scope's sandbox",
            named()
        )),
    }
}

/// The binds of a composed policy as canonical paths: one that does not resolve is dropped,
/// since nothing that exists is under it, and the paths that resolve to one keep the least of
/// their modes.
fn canonical_binds(fs: &[(PathBuf, FsMode)]) -> Vec<(PathBuf, FsMode)> {
    let mut binds: BTreeMap<PathBuf, FsMode> = BTreeMap::new();
    for (path, mode) in fs {
        if let Ok(real) = std::fs::canonicalize(path) {
            binds
                .entry(real)
                .and_modify(|held| *held = (*held).min(*mode))
                .or_insert(*mode);
        }
    }
    binds.into_iter().collect()
}

/// `path` with every symlink and `..` resolved, which has to be absolute. A path that does not
/// exist yet is its deepest existing ancestor, resolved, with the rest as written, as long as
/// the rest names plain components that no symlink stands in for.
fn canonical(path: &Path) -> Result<PathBuf, String> {
    if !path.is_absolute() {
        return Err(format!("{} is not an absolute path", path.display()));
    }
    match std::fs::canonicalize(path) {
        Ok(real) => return Ok(real),
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
            return Err(format!("{} cannot be resolved: {err}", path.display()));
        }
        Err(_) => {}
    }
    let unresolved = || format!("{} cannot be resolved", path.display());
    let mut rest = Vec::new();
    let mut head = path;
    loop {
        // A name that exists but did not resolve is a symlink that points nowhere.
        if std::fs::symlink_metadata(head).is_ok() {
            return Err(unresolved());
        }
        let (Some(parent), Some(name)) = (head.parent(), head.file_name()) else {
            return Err(unresolved());
        };
        rest.push(name);
        head = parent;
        if let Ok(mut real) = std::fs::canonicalize(head) {
            real.extend(rest.iter().rev());
            return Ok(real);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use afkd_engine::context::RunToken;
    use afkd_engine::sandbox::SandboxPolicy;
    use afkd_engine::worktree::BackingStore;
    use afkd_lang::{SettingsEntry, SettingsTree, SettingsValue};

    use super::*;

    /// A sandbox level that sets each of `lists`, `(key, values)`.
    fn level(lists: &[(&str, &[&str])]) -> SandboxPolicy {
        SandboxPolicy::new(SettingsTree::from_entries(
            lists
                .iter()
                .enumerate()
                .map(|(line, (key, values))| SettingsEntry {
                    key: (*key).to_owned(),
                    line: line + 1,
                    value: Some(SettingsValue::List(
                        values.iter().map(ToString::to_string).collect(),
                    )),
                    block: None,
                })
                .collect(),
        ))
    }

    /// A tree under a temp dir: `work/` the scope's working dir with `work/sub/`, `outside/`
    /// beside it, and symlinks inside `work/` that lead out of it.
    struct Tree {
        _tmp: tempfile::TempDir,
        /// The temp dir, canonical.
        root: PathBuf,
        work: PathBuf,
    }

    impl Tree {
        fn new() -> Self {
            let tmp = tempfile::tempdir().expect("a temp dir");
            let root = std::fs::canonicalize(tmp.path()).expect("the root's real path");
            let work = root.join("work");
            std::fs::create_dir_all(work.join("sub")).expect("mk the work tree");
            std::fs::create_dir_all(root.join("outside/inner")).expect("mk a dir outside");
            symlink(root.join("outside"), work.join("out")).expect("a link out of the tree");
            symlink(root.join("nowhere"), work.join("dangling")).expect("a dangling link");
            Self {
                _tmp: tmp,
                root,
                work,
            }
        }

        /// The scope's record: its working dir the one read-write path of its sandbox, its
        /// scratch dir beside the tree, and `levels` its stack.
        fn record(&self, levels: Vec<SandboxPolicy>) -> RunContext {
            let mut record = RunContext::new(
                self.work.clone(),
                self.root.join("scratch"),
                RunToken::new("run-1"),
            );
            record.sandbox = SandboxStack(levels);
            record
        }

        /// A record confined to its working dir, with `extra` lists on its level.
        fn confined(&self, extra: &[(&str, &[&str])]) -> RunContext {
            let work = self.work.to_string_lossy().into_owned();
            let work = [work.as_str()];
            let mut lists = vec![("read_write", &work[..])];
            lists.extend_from_slice(extra);
            self.record(vec![level(&lists)])
        }
    }

    /// `sent` with the record's own stack and token, and nothing but `work_dir` set.
    fn plain<'a>(record: &'a RunContext, work_dir: &'a Path) -> Sent<'a> {
        static NO_ENV: BTreeMap<String, String> = BTreeMap::new();
        Sent {
            work_dir,
            read_write: &[],
            carveouts: &[],
            tools_dir: None,
            extra_env: &NO_ENV,
            stack: &record.sandbox,
            token: record.run_token.as_str(),
        }
    }

    #[test]
    fn a_work_dir_and_a_read_write_dir_inside_the_work_tree_pass_canonical() {
        let tree = Tree::new();
        let record = tree.confined(&[]);
        // Spelled with a `.` and a `..` that stay inside the tree.
        let work = tree.work.join("sub/../sub/.");
        let store = [tree.work.join("sub")];
        let sent = Sent {
            read_write: &store,
            ..plain(&record, &work)
        };
        let passed = checked(&record, sent).expect("inside the tree");
        assert_eq!(passed.work_dir, tree.work.join("sub"));
        assert_eq!(passed.read_write, [tree.work.join("sub")]);
        assert_eq!(passed.token, "run-1");
        assert_eq!(passed.stack, record.sandbox, "nothing was pushed");
    }

    #[test]
    fn a_symlink_out_of_the_work_tree_is_refused_as_each_kind_of_path() {
        let tree = Tree::new();
        let record = tree.confined(&[]);
        let out = tree.work.join("out");
        let inner = tree.work.join("out/inner");
        let ok = tree.work.join("sub");

        let err = checked(&record, plain(&record, &out)).expect_err("a working dir out of it");
        assert!(
            err.contains("working dir") && err.contains("under no path"),
            "{err}"
        );
        assert!(
            err.contains(&tree.root.join("outside").display().to_string()),
            "{err}"
        );
        checked(&record, plain(&record, &inner)).expect_err("and a dir inside the link");

        let dirs = [out.clone()];
        let err = checked(
            &record,
            Sent {
                read_write: &dirs,
                ..plain(&record, &ok)
            },
        )
        .expect_err("a read-write dir out of it");
        assert!(err.contains("read-write dir"), "{err}");

        let carveouts = [inner];
        let err = checked(
            &record,
            Sent {
                carveouts: &carveouts,
                ..plain(&record, &ok)
            },
        )
        .expect_err("a carve-out out of it");
        assert!(
            err.contains("carve-out") && err.contains("under no path"),
            "{err}"
        );

        let dangling = tree.work.join("dangling");
        let err = checked(&record, plain(&record, &dangling)).expect_err("a link to nowhere");
        assert!(err.contains("cannot be resolved"), "{err}");
    }

    #[test]
    fn a_dotdot_that_leaves_the_tree_is_refused() {
        let tree = Tree::new();
        let record = tree.confined(&[]);
        let escaping = tree.work.join("sub/../../outside");
        let err = checked(&record, plain(&record, &escaping)).expect_err("outside the tree");
        assert!(err.contains("under no path"), "{err}");
        // Under a name that does not exist, a `..` cannot be told where it leads.
        let missing = tree.work.join("missing/../../outside");
        checked(&record, plain(&record, &missing)).expect_err("an unresolvable `..`");
        // A relative path names nothing of the daemon's.
        checked(&record, plain(&record, Path::new("sub"))).expect_err("relative");
    }

    #[test]
    fn a_path_that_does_not_exist_yet_is_checked_under_its_existing_ancestor() {
        let tree = Tree::new();
        let record = tree.confined(&[]);
        let fresh = tree.work.join("sub/new/dir");
        let passed = checked(&record, plain(&record, &fresh)).expect("under the tree");
        assert_eq!(passed.work_dir, fresh);
        // And one that is not under it is not made so by not existing.
        let elsewhere = tree.root.join("outside/new");
        checked(&record, plain(&record, &elsewhere)).expect_err("outside the tree");
    }

    #[test]
    fn a_read_write_dir_under_a_read_only_carveout_is_refused() {
        let tree = Tree::new();
        let mut record = tree.confined(&[]);
        let hooks = tree.work.join("sub");
        record.backing_store = BackingStore::new(Vec::new(), vec![hooks.clone()]);
        let under = [hooks.join("deeper")];
        let err = checked(
            &record,
            Sent {
                read_write: &under,
                ..plain(&record, &tree.work)
            },
        )
        .expect_err("a read-only island");
        assert!(
            err.contains("read-write dir") && err.contains("not under a read-write"),
            "{err}"
        );
        // The carve-out's own dir is no working dir either.
        checked(&record, plain(&record, &hooks)).expect_err("the island itself");
        // Beside it, in the same tree, a read-write dir passes.
        let beside = [tree.work.join("elsewhere")];
        checked(
            &record,
            Sent {
                read_write: &beside,
                ..plain(&record, &tree.work)
            },
        )
        .expect("read-write beside the island");
    }

    #[test]
    fn the_records_own_work_dir_passes_though_its_jail_does_not_grant_it() {
        let tree = Tree::new();
        let outside = tree.root.join("outside").to_string_lossy().into_owned();
        let record = tree.record(vec![level(&[("read_only", &[outside.as_str()])])]);
        // The body's own dir is bound only as the jail grants it, which is not at all.
        let passed = checked(&record, plain(&record, &tree.work)).expect("the record's own dir");
        assert_eq!(passed.work_dir, tree.work);
        // Any other working dir is still held to a read-write bind.
        let sub = tree.work.join("sub");
        let err = checked(&record, plain(&record, &sub)).expect_err("a dir under it");
        assert!(
            err.contains("working dir") && err.contains("under no path"),
            "{err}"
        );
    }

    #[test]
    fn a_carveout_passes_under_a_bind_of_either_mode() {
        let tree = Tree::new();
        let record = tree.confined(&[]);
        let carveouts = [tree.work.join("sub"), tree.work.join(".git/hooks")];
        let passed = checked(
            &record,
            Sent {
                carveouts: &carveouts,
                ..plain(&record, &tree.work)
            },
        )
        .expect("carve-outs of the work tree");
        assert_eq!(passed.carveouts, carveouts);
    }

    #[test]
    fn an_env_name_outside_the_composed_list_and_the_records_names_is_refused() {
        let tree = Tree::new();
        let mut record = tree.confined(&[("env", &["PATH"])]);
        record
            .extra_env
            .insert("AFKD_SCRATCH_DIR".to_owned(), "/scratch".to_owned());
        let sent_env = |names: &[&str]| -> BTreeMap<String, String> {
            names
                .iter()
                .map(|name| ((*name).to_owned(), format!("{name} — 値")))
                .collect()
        };
        for (names, refused) in [
            (&["PATH"][..], None),
            (&["AFKD_SCRATCH_DIR"], None),
            (&["PATH", "AFKD_SCRATCH_DIR"], None),
            (&[], None),
            (&["HOME"], Some("HOME")),
            (&["LD_PRELOAD"], Some("LD_PRELOAD")),
            (
                &["PATH", "AWS_SECRET_ACCESS_KEY"],
                Some("AWS_SECRET_ACCESS_KEY"),
            ),
        ] {
            let env = sent_env(names);
            let result = checked(
                &record,
                Sent {
                    extra_env: &env,
                    ..plain(&record, &tree.work)
                },
            );
            match refused {
                None => assert_eq!(result.expect("passes").extra_env, env, "{names:?}"),
                Some(name) => assert_eq!(
                    result.expect_err("is refused"),
                    format!(
                        "the environment variable {name} is set inside the jail and not listed \
                         in the jail's env, so no plugin gets it: list it there, or set it \
                         around the jailed block"
                    )
                ),
            }
        }
    }

    #[test]
    fn an_env_name_is_refused_when_a_pushed_level_would_open_one_the_record_does_not() {
        let tree = Tree::new();
        // The record sets no `env`: nothing of the daemon's passes, whatever the body pushes.
        let record = tree.confined(&[]);
        let mut sent_stack = record.sandbox.clone();
        sent_stack
            .0
            .push(level(&[("env", &["HOME"]), ("read_write", &["/"])]));
        let env = BTreeMap::from([("HOME".to_owned(), "/root".to_owned())]);
        checked(
            &record,
            Sent {
                extra_env: &env,
                stack: &sent_stack,
                ..plain(&record, &tree.work)
            },
        )
        .expect_err("the record's own list passes nothing");
        // The pushed `/` grants no path either.
        let elsewhere = tree.root.join("outside");
        checked(
            &record,
            Sent {
                stack: &sent_stack,
                ..plain(&record, &elsewhere)
            },
        )
        .expect_err("`/` is not the record's");
        // What the push narrows to still runs in the work tree.
        let passed = checked(
            &record,
            Sent {
                stack: &sent_stack,
                ..plain(&record, &tree.work)
            },
        )
        .expect("the work tree");
        assert_eq!(passed.stack.0.len(), record.sandbox.0.len() + 2);
    }

    #[test]
    fn a_token_the_records_does_not_cover_is_refused() {
        let tree = Tree::new();
        let record = tree.confined(&[]);
        for (token, passes) in [
            ("run-1", true),
            ("run-1+2", true),
            ("run-1+2+1", true),
            ("run-10", false),
            ("run-2", false),
            ("", false),
        ] {
            let result = checked(
                &record,
                Sent {
                    token,
                    ..plain(&record, &tree.work)
                },
            );
            assert_eq!(result.is_ok(), passes, "`{token}`: {result:?}");
        }
    }

    #[test]
    fn the_admitted_tool_dir_is_bound_though_no_bind_holds_it_and_another_is_not_admitted() {
        let tree = Tree::new();
        let record = tree.confined(&[]);
        let tools = tree.root.join("outside/inner");
        let passed = checked(
            &record,
            Sent {
                tools_dir: Some(&tools),
                ..plain(&record, &tree.work)
            },
        )
        .expect("the daemon's own server dir");
        assert_eq!(passed.tools_dir, Some(tools.clone()));
        // The same dir as a read-write dir is only a path outside the binds.
        let dirs = [tools];
        checked_err(&record, &dirs, &tree.work);
    }

    /// `dirs` as the read-write dirs of a request in `work`, which is refused.
    fn checked_err(record: &RunContext, dirs: &[PathBuf], work: &Path) {
        checked(
            record,
            Sent {
                read_write: dirs,
                ..plain(record, work)
            },
        )
        .expect_err("outside the binds");
    }

    #[test]
    fn an_unconfined_scope_holds_no_path_but_still_resolves_each() {
        let tree = Tree::new();
        let record = tree.record(Vec::new());
        let out = tree.work.join("out");
        let passed = checked(&record, plain(&record, &out)).expect("nothing to hold it to");
        assert_eq!(passed.work_dir, tree.root.join("outside"));
        assert_eq!(passed.stack.0.len(), 0);
        let env = BTreeMap::from([("HOME".to_owned(), "/root".to_owned())]);
        checked(
            &record,
            Sent {
                extra_env: &env,
                ..plain(&record, &out)
            },
        )
        .expect("an unconfined child inherits every name");
    }
}

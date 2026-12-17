//! Deterministic, **always-on** integration coverage of the cross-crate
//! confinement path: a `jail` body's settings tree →
//! `afkd_sandbox::compose` (validate + per-axis meet + structural-dir forcing) →
//! `afkd_bwrap::BwrapConfiner` **argv** — asserted **without executing `bwrap`**.
//!
//! This complements two existing suites without duplicating either: the in-src
//! `afkd-bwrap` argv tests build a `ResolvedPolicy` *directly* (bypassing
//! `compose`), and `live_bwrap_confinement.rs` actually exec's under `bwrap`
//! (gated on the host). Here the whole **compose → translate** seam runs for real,
//! hermetically — so a drift in either the algebra or the argv mapping is caught by
//! default `cargo test`.
//!
//! Every tree here is assembled in memory; nothing touches disk.

use std::path::PathBuf;

use afkd_bwrap::BwrapConfiner;
use afkd_engine::sandbox::{SandboxPolicy, SandboxStack, SpawnDirs};
use afkd_lang::{SettingsEntry, SettingsTree, SettingsValue};
use afkd_sandbox::{compose, Confiner};

/// The afkd binary the confiner launches each sandbox through; never run here.
const AFKD: &str = "/opt/afkd/afkd";

/// The `bwrap` the confiner starts, by the absolute path the daemon found; never run here.
const BWRAP: &str = "/usr/local/bin/bwrap";

/// A scalar settings value.
fn scalar(v: &str) -> SettingsValue {
    SettingsValue::Scalar(v.into())
}

/// A list settings value.
fn list(items: &[&str]) -> SettingsValue {
    SettingsValue::List(items.iter().map(ToString::to_string).collect())
}

/// A `jail`-body settings tree from `(key, value)` entries.
fn tree(entries: &[(&str, SettingsValue)]) -> SettingsTree {
    SettingsTree::from_entries(
        entries
            .iter()
            .map(|(key, value)| SettingsEntry {
                key: key.to_string(),
                line: 0,
                value: Some(value.clone()),
                block: None,
            })
            .collect(),
    )
}

/// A single-level stack from a `jail` body's entries.
fn stack(entries: &[(&str, SettingsValue)]) -> SandboxStack {
    SandboxStack(vec![SandboxPolicy::new(tree(entries))])
}

/// The full `bwrap` argv the backend produces for `stack` composed with `dirs`.
/// Panics if the stack is empty (composes to unsandboxed) — the callers that want
/// that case check `compose` directly.
fn argv(stack: &SandboxStack, dirs: &SpawnDirs) -> Vec<String> {
    let resolved = compose(stack, dirs)
        .expect("well-formed policy")
        .expect("a non-empty stack composes to a policy");
    BwrapConfiner::new(Some(PathBuf::from(AFKD)), Some(PathBuf::from(BWRAP)))
        .confine(&resolved)
        .expect("bwrap translates a composed policy")
        .launcher
}

/// Whether `argv` contains `flag` immediately followed by `value` (the shape the
/// backend emits for `--bind <p> <p>` / `--ro-bind <p> <p>` / `--unshare-net`).
fn has_flag_arg(argv: &[String], flag: &str, value: &str) -> bool {
    argv.windows(2).any(|w| w[0] == flag && w[1] == value)
}

/// No `dirs`: a bare policy with no working dir.
fn no_dirs() -> SpawnDirs {
    SpawnDirs::new(None, Vec::new())
}

#[test]
fn the_always_present_prefix_leads_every_argv() {
    let argv = argv(&stack(&[("network", list(&[]))]), &no_dirs());
    // `network []` is one list with no entry, which the launcher reads as reaching nothing.
    assert_eq!(
        argv[..5],
        [AFKD, "jail-net", "--list", "--", BWRAP],
        "the network launcher starts bwrap by its path; argv={argv:?}"
    );
    assert!(
        argv.contains(&"--die-with-parent".to_owned()),
        "the sandbox ties its lifetime to the parent"
    );
    assert!(
        argv.windows(2)
            .any(|w| w == ["--die-with-parent", "--unshare-pid"]),
        "the pid namespace is unshared right after the lifetime flag: it is what \
         makes the whole confined tree die with the step (--die-with-parent is one \
         PDEATHSIG, which a fork does not inherit) and what makes the /proc below a \
         private procfs rather than the host's; argv={argv:?}"
    );
    let uts = argv
        .windows(4)
        .position(|w| w == ["--unshare-pid", "--unshare-uts", "--hostname", "afkd-jail"])
        .unwrap_or_else(|| {
            panic!(
                "the jail gets its own UTS namespace and hostname right after the pid \
                 namespace, so it neither sees the host's name nor sets it; argv={argv:?}"
            )
        });
    let proc_mount = argv
        .iter()
        .position(|a| a == "--proc")
        .expect("/proc is mounted");
    assert!(
        uts < proc_mount,
        "the UTS flags lead the mounts; argv={argv:?}"
    );
    assert!(
        has_flag_arg(&argv, "--proc", "/proc") && has_flag_arg(&argv, "--dev", "/dev"),
        "/proc + /dev are always mounted — /dev synthesized by bwrap, /proc private \
         by virtue of the unshared pid namespace; argv={argv:?}"
    );
    assert_eq!(
        argv.last().map(String::as_str),
        Some("--"),
        "argv ends with --"
    );
}

/// The files of a jail child's images, as the confiner names them: afkd and bwrap, a shared
/// object under a multiarch directory, the loader, and one under a path with a space.
const IMAGES: [&str; 5] = [
    AFKD,
    BWRAP,
    "/usr/lib/x86_64-linux-gnu/libc.so.6",
    "/lib64/ld-linux-x86-64.so.2",
    "/opt/my app/lib/libgit ü.so.1",
];

#[test]
fn a_jail_childs_images_bind_as_exact_files_and_no_parent_dir() {
    let dirs = no_dirs().with_read_only_paths(IMAGES.iter().map(PathBuf::from).collect());
    let argv = argv(&stack(&[("network", list(&[]))]), &dirs);
    for image in IMAGES {
        assert!(
            argv.windows(3).any(|w| w == ["--ro-bind", image, image]),
            "{image} is bound read-only at its own path; argv={argv:?}"
        );
    }
    // Nothing above an image is bound, however it is bound: only the files are in.
    for ancestor in [
        "/opt/afkd",
        "/opt/my app",
        "/opt/my app/lib",
        "/opt",
        "/usr/local/bin",
        "/usr/local",
        "/usr/lib/x86_64-linux-gnu",
        "/usr/lib",
        "/usr",
        "/lib64",
        "/lib",
        "/",
    ] {
        for flag in ["--ro-bind", "--bind", "--dev-bind"] {
            assert!(
                !has_flag_arg(&argv, flag, ancestor),
                "{flag} {ancestor} would bind more than the images; argv={argv:?}"
            );
        }
    }
}

#[test]
fn a_jail_childs_image_listed_by_a_link_under_a_read_only_root_is_left_to_it() {
    // Arch's loader names `libcap.so.2` by a link under `/usr`, and the confiner lists the
    // link's target beside it: a bind of either would land inside the `/usr` bound read-only.
    let reached = [
        "/usr/lib/libcap.so.2",
        "/usr/lib/libcap.so.2.78",
        "/usr/bin/bwrap",
    ];
    let dirs = no_dirs().with_read_only_paths(
        std::iter::once(AFKD)
            .chain(reached)
            .map(PathBuf::from)
            .collect(),
    );
    let argv = argv(
        &stack(&[("read_only", scalar("/usr/")), ("network", list(&[]))]),
        &dirs,
    );
    assert!(
        has_flag_arg(&argv, "--ro-bind", "/usr/"),
        "the grant binds /usr as it spells it; argv={argv:?}"
    );
    assert!(
        argv.windows(3).any(|w| w == ["--ro-bind", AFKD, AFKD]),
        "{AFKD}, which no grant reaches, is bound at its own path; argv={argv:?}"
    );
    for image in reached {
        assert!(
            !argv.iter().any(|arg| arg == image),
            "{image} is reached by the /usr grant, so no bind names it; argv={argv:?}"
        );
    }
}

#[test]
fn every_list_of_the_stack_reaches_the_launcher_and_no_network_is_unshared() {
    // Each level's list goes to the launcher, which checks a connection against all of
    // them; a level that sets none adds none. The sandbox never gets a network of its own.
    let nested = SandboxStack(vec![
        SandboxPolicy::new(tree(&[("network", list(&["localhost:*", "*:443"]))])),
        SandboxPolicy::new(tree(&[("read_only", scalar("/usr"))])),
        SandboxPolicy::new(tree(&[("network", list(&["localhost:5432"]))])),
    ]);
    let listed = argv(&nested, &no_dirs());
    let end = listed
        .iter()
        .position(|a| a == "--")
        .expect("the network ends");
    assert_eq!(
        listed[2..end],
        ["--list", "*:443", "localhost:*", "--list", "localhost:5432"],
        "argv={listed:?}"
    );
    assert!(
        !listed.contains(&"--unshare-net".to_owned()),
        "argv={listed:?}"
    );
    let nothing = argv(&stack(&[("read_only", scalar("/usr"))]), &no_dirs());
    assert_eq!(nothing[..3], [AFKD, "jail-net", "--"], "argv={nothing:?}");
}

#[test]
fn each_grant_binds_as_its_mode_says() {
    // No sandbox anywhere composes to None: the spawn is unconfined.
    let composed = compose(&SandboxStack(vec![]), &no_dirs()).expect("empty is well-formed");
    assert!(composed.is_none(), "an empty stack is unsandboxed");

    // A read_write grant binds read-write and a read_only one read-only. Under `/dev` a
    // read_write grant is the GPU case: a render node must reach `bwrap` as a *device*
    // bind, or it arrives on a `nodev` mount as a plain file the run cannot open (and the
    // run falls back to software rasterisation). Containment is component-wise, so a
    // `/dev`-prefixed near miss stays a plain bind, and the repeatable key folds every
    // line the way a real config's do. bwrap has no read-only device bind, and a read-only
    // *mount* would stop neither writes nor ioctls to a node, so a read_only grant under
    // `/dev` gains no device access: that is what a read_write grant buys, and only that.
    let argv = argv(
        &stack(&[
            ("network", list(&[])),
            ("read_write", scalar("/dev/dri/renderD128")),
            ("read_write", scalar("/development")),
            ("read_write", scalar("/repo")),
            ("read_only", scalar("/etc/ssl")),
            ("read_only", scalar("/dev/dri/card0")),
        ]),
        &no_dirs(),
    );
    for (flag, path, bound) in [
        ("--dev-bind", "/dev/dri/renderD128", true),
        ("--bind", "/dev/dri/renderD128", false),
        ("--bind", "/development", true),
        ("--dev-bind", "/development", false),
        ("--bind", "/repo", true),
        ("--ro-bind", "/etc/ssl", true),
        ("--ro-bind", "/dev/dri/card0", true),
        ("--dev-bind", "/dev/dri/card0", false),
    ] {
        assert_eq!(
            has_flag_arg(&argv, flag, path),
            bound,
            "{flag} {path}; argv={argv:?}"
        );
    }
}

/// The scratch dir the named and unnamed rows below both run against: a real stamped run
/// dir under the central `runs_dir`, with a packaged `pkg.name` service segment.
const SCRATCH: &str = "/home/u/.local/state/afkd/runs/afkd.selfdev/260721-024129-card-5rFcFYFa-1";

/// The spawn dirs a command builds (ADR-0011 §4.3): a bound working dir, **no**
/// structural grants (outside a worktree body the backing store is empty — and the
/// scratch dir is pushed in by no one), and the run **context** (`scratch_dir`
/// → value) so a policy naming `@{run:scratch_dir}` can late-bind. One fixture, so the
/// rows below differ only in whether the policy names scratch.
fn command_dirs() -> SpawnDirs {
    SpawnDirs::new(Some("/work".into()), Vec::new()).with_context(
        [("scratch_dir".to_owned(), SCRATCH.to_owned())]
            .into_iter()
            .collect(),
    )
}

#[test]
fn the_scratch_dir_is_bound_only_when_the_policy_names_it() {
    // ADR-0011 §4.3 amendment: a `read_write "@{run:scratch_dir}"` grant survives config
    // load as a literal ref (loading adds it to every declared sandbox); the composer
    // late-binds it against the run's run context, so it reaches `bwrap` as a
    // `--bind <resolved>` of the real scratch dir — never the literal `@{run:…}` text. The
    // deterministic half of the live pair: the composer adds no scratch path of its own,
    // so a stack without the reference, which only a hand-built one can be, produces NO
    // bind for it, even though `scratch_dir` is right there in the run context. Either way
    // the working dir, which no grant reaches, is an empty unwritable dir, not a bind. Same
    // fixture; only the policy differs.
    for (grant, named) in [("@{run:scratch_dir}", true), ("/repo", false)] {
        let argv = argv(
            &stack(&[("network", list(&[])), ("read_write", scalar(grant))]),
            &command_dirs(),
        );
        assert_eq!(
            has_flag_arg(&argv, "--bind", SCRATCH),
            named,
            "{grant}; argv={argv:?}"
        );
        assert_eq!(
            argv.iter().any(|a| a == SCRATCH),
            named,
            "{grant}; argv={argv:?}"
        );
        assert!(
            !argv.iter().any(|a| a.contains("@{run:")),
            "no literal `@{{run:…}}` ref leaks into the argv; argv={argv:?}"
        );
        assert!(
            !has_flag_arg(&argv, "--bind", "/work"),
            "{grant}; argv={argv:?}"
        );
        assert_hidden_window(&argv, "/work");
    }
}

/// Asserts `argv` makes `dir` an empty unwritable dir: `--perms 0555 --dir <dir>` after every
/// bind, `--chmod 0555 <dir>` right after it, and both before any `--symlink` and the
/// closing `--`.
fn assert_hidden_window(argv: &[String], dir: &str) {
    let at = |wanted: &[&str]| argv.windows(wanted.len()).position(|w| w == wanted);
    let window = at(&["--perms", "0555", "--dir", dir])
        .unwrap_or_else(|| panic!("no empty dir at {dir}; argv={argv:?}"));
    let last_bind = argv
        .iter()
        .rposition(|a| matches!(a.as_str(), "--bind" | "--ro-bind" | "--dev-bind"))
        .map_or(0, |at| at + 2);
    assert!(
        window > last_bind,
        "the dir follows every bind; argv={argv:?}"
    );
    assert_eq!(
        at(&["--chmod", "0555", dir]),
        Some(window + 4),
        "the chmod follows the dir at once; argv={argv:?}"
    );
    let end = argv.iter().rposition(|a| a == "--").expect("the argv ends");
    assert!(window + 6 < end, "both precede `--`; argv={argv:?}");
    if let Some(symlink) = argv.iter().position(|a| a == "--symlink") {
        assert!(
            window + 6 < symlink,
            "both precede the links; argv={argv:?}"
        );
    }
}

#[test]
fn the_working_dir_is_bound_as_the_policy_grants_it() {
    // (label, the policy's grants, the bind flag naming /work or none, a grant below it).
    type Row<'a> = (
        &'a str,
        &'a [(&'a str, &'a str)],
        Option<&'a str>,
        Option<&'a str>,
    );
    // The current directory is bound only as the composed grant reaches it: read-only,
    // read-write, or not at all, where the spawn still starts in an empty unwritable dir.
    let dirs = SpawnDirs::new(Some("/work".into()), Vec::new());
    let rows: [Row<'_>; 4] = [
        (
            "read-only",
            &[("read_only", "/work")],
            Some("--ro-bind"),
            None,
        ),
        (
            "read-write",
            &[("read_write", "/work")],
            Some("--bind"),
            None,
        ),
        ("no grant", &[], None, None),
        (
            "a grant below it",
            &[("read_only", "/work/cache")],
            None,
            Some("/work/cache"),
        ),
    ];
    for (label, grants, flag, below) in rows {
        let mut entries = vec![("network", list(&[]))];
        entries.extend(grants.iter().map(|(key, path)| (*key, scalar(path))));
        let argv = argv(&stack(&entries), &dirs);
        for other in ["--bind", "--ro-bind"] {
            assert_eq!(
                has_flag_arg(&argv, other, "/work"),
                flag == Some(other),
                "{label}: {other} /work; argv={argv:?}"
            );
        }
        if let Some(below) = below {
            assert!(
                argv.windows(3).any(|w| w == ["--ro-bind", below, below]),
                "{label}: {below} is bound; argv={argv:?}"
            );
        }
        if flag.is_some() {
            assert!(
                !argv.iter().any(|a| a == "--dir" || a == "--chmod"),
                "{label}: a granted working dir is no empty dir; argv={argv:?}"
            );
        } else {
            assert_hidden_window(&argv, "/work");
        }
    }
}

#[test]
fn a_read_only_carveout_survives_over_its_read_write_parent() {
    // A read-only island inside a read-write structural grant, as a worktree has: the copy
    // is a granted dir, the parent binds read-write, the carve-out binds read-only after it
    // (ADR-0015 §6).
    let dirs = SpawnDirs::new(Some("/work".into()), vec!["/work".into()])
        .with_carveouts(vec!["/work/.git/hooks".into()]);
    let argv = argv(&stack(&[("network", list(&[]))]), &dirs);
    assert!(
        has_flag_arg(&argv, "--bind", "/work"),
        "the parent is bound read-write; argv={argv:?}"
    );
    assert!(
        has_flag_arg(&argv, "--ro-bind", "/work/.git/hooks"),
        "the carve-out is bound read-only over its read-write parent; argv={argv:?}"
    );
}

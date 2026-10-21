//! Deterministic, **always-on** integration coverage of the cross-crate
//! confinement path: a `sandbox` body's settings tree →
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

use afkd_bwrap::BwrapConfiner;
use afkd_engine::sandbox::{SandboxPolicy, SandboxStack, SpawnDirs};
use afkd_lang::{SettingsEntry, SettingsTree, SettingsValue};
use afkd_sandbox::{compose, validate, Confiner};

/// A scalar settings value.
fn scalar(v: &str) -> SettingsValue {
    SettingsValue::Scalar(v.into())
}

/// A `sandbox`-body settings tree from `(key, value)` entries.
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

/// A single-level stack from a `sandbox` body's entries.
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
    BwrapConfiner
        .confine(&resolved)
        .expect("bwrap translates a composed policy")
        .launcher
}

/// Whether `argv` contains `flag` immediately followed by `value` (the shape the
/// backend emits for `--bind <p> <p>` / `--ro-bind <p> <p>` / `--unshare-net`).
fn has_flag_arg(argv: &[String], flag: &str, value: &str) -> bool {
    argv.windows(2).any(|w| w[0] == flag && w[1] == value)
}

/// No `dirs`: a bare policy with no structural working dir.
fn no_dirs() -> SpawnDirs {
    SpawnDirs::new(None, Vec::new())
}

#[test]
fn an_empty_stack_composes_to_unsandboxed_none() {
    // No sandbox anywhere ⇒ compose yields None (the spawn is unconfined).
    let composed = compose(&SandboxStack(vec![]), &no_dirs()).expect("empty is well-formed");
    assert!(composed.is_none(), "an empty stack is unsandboxed");
}

#[test]
fn the_always_present_prefix_leads_every_argv() {
    let argv = argv(&stack(&[("network", scalar("none"))]), &no_dirs());
    assert_eq!(argv[0], "bwrap");
    assert!(
        argv.contains(&"--die-with-parent".to_string()),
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

#[test]
fn network_none_unshares_the_net_namespace() {
    let argv = argv(&stack(&[("network", scalar("none"))]), &no_dirs());
    assert!(
        argv.contains(&"--unshare-net".to_string()),
        "network none unshares the net namespace; argv={argv:?}"
    );
}

#[test]
fn network_loopback_also_unshares_for_v1() {
    // Loopback's relay plumbing is deferred, so for v1 it is namespace isolation —
    // the same flag as none (ADR-0011 §4.1).
    let argv = argv(&stack(&[("network", scalar("loopback"))]), &no_dirs());
    assert!(
        argv.contains(&"--unshare-net".to_string()),
        "network loopback also unshares for v1; argv={argv:?}"
    );
}

#[test]
fn network_host_leaves_the_net_namespace_shared() {
    let argv = argv(&stack(&[("network", scalar("host"))]), &no_dirs());
    assert!(
        !argv.contains(&"--unshare-net".to_string()),
        "network host leaves the host network in place; argv={argv:?}"
    );
}

#[test]
fn a_read_write_grant_binds_read_write() {
    let argv = argv(
        &stack(&[("network", scalar("host")), ("read_write", scalar("/repo"))]),
        &no_dirs(),
    );
    assert!(
        has_flag_arg(&argv, "--bind", "/repo"),
        "a read_write grant is bound read-write; argv={argv:?}"
    );
}

#[test]
fn a_read_write_grant_under_dev_binds_as_a_device() {
    // The GPU case, through the real compose → translate seam: a policy that names a
    // render node read-write must reach `bwrap` as a *device* bind, or the node
    // arrives on a `nodev` mount as a plain file the run cannot open (and the run
    // falls back to software rasterisation). Three `read_write` lines under the one
    // repeatable key, so the composer folds them the way a real config's do: the
    // device node, an ordinary tree, and a `/dev`-prefixed near miss that must stay
    // a plain bind.
    let argv = argv(
        &stack(&[
            ("network", scalar("host")),
            ("read_write", scalar("/dev/dri/renderD128")),
            ("read_write", scalar("/development")),
            ("read_write", scalar("/repo")),
        ]),
        &no_dirs(),
    );
    assert!(
        has_flag_arg(&argv, "--dev-bind", "/dev/dri/renderD128"),
        "a read_write grant under /dev is bound as a device; argv={argv:?}"
    );
    assert!(
        !has_flag_arg(&argv, "--bind", "/dev/dri/renderD128"),
        "the device node must not be bound as a plain file; argv={argv:?}"
    );
    assert!(
        has_flag_arg(&argv, "--bind", "/repo"),
        "an ordinary read_write grant keeps its plain bind; argv={argv:?}"
    );
    assert!(
        has_flag_arg(&argv, "--bind", "/development")
            && !has_flag_arg(&argv, "--dev-bind", "/development"),
        "containment is component-wise: /development is not under /dev; argv={argv:?}"
    );
}

#[test]
fn a_read_only_grant_under_dev_gains_no_device_access() {
    // The companion: the same node named `read_only` stays a plain read-only bind.
    // bwrap has no read-only device bind, and a read-only *mount* would stop neither
    // writes nor ioctls to a node — so device access is what a read_write grant
    // buys, and only that.
    let argv = argv(
        &stack(&[
            ("network", scalar("host")),
            ("read_only", scalar("/dev/dri/renderD128")),
        ]),
        &no_dirs(),
    );
    assert!(
        has_flag_arg(&argv, "--ro-bind", "/dev/dri/renderD128"),
        "a read_only grant under /dev is bound read-only; argv={argv:?}"
    );
    assert!(
        !argv.iter().any(|a| a == "--dev-bind"),
        "no device bind is emitted for a read_only grant; argv={argv:?}"
    );
}

/// The scratch dir the named/unnamed pair below both run against: a real stamped run
/// dir under the central `runs_dir`, with a packaged `pkg.name` service segment.
const SCRATCH: &str = "/home/u/.local/state/afkd/runs/afkd.selfdev/260721-024129-card-5rFcFYFa-1";

/// The spawn dirs a `run_cmd` builds post-ADR-0011 §4.3: a bound working dir, **no**
/// structural grants (outside a worktree body the backing store is empty — and the
/// scratch dir is no longer pushed in by anyone), and the run **context** (`scratch_dir`
/// → value) so a policy naming `@{run:scratch_dir}` can late-bind. One fixture, so the
/// two tests below differ only in whether the policy names scratch.
fn run_cmd_dirs() -> SpawnDirs {
    SpawnDirs::new(Some("/work".into()), Vec::new()).with_context(
        [("scratch_dir".to_string(), SCRATCH.to_string())]
            .into_iter()
            .collect(),
    )
}

#[test]
fn a_named_scratch_dir_resolves_to_a_real_bind_at_spawn() {
    // ADR-0011 §4.3 amendment: a `read_write "@{run:scratch_dir}"` grant survives config
    // load as a literal ref; the composer late-binds it against the run's run context,
    // so it reaches `bwrap` as a `--bind <resolved>` of the real scratch dir — not the
    // literal `@{run:…}` text. Observed all the way through the compose→argv seam.
    let argv = argv(
        &stack(&[
            ("network", scalar("none")),
            ("read_write", scalar("@{run:scratch_dir}")),
        ]),
        &run_cmd_dirs(),
    );
    assert!(
        has_flag_arg(&argv, "--bind", SCRATCH),
        "the named scratch dir binds read-write at its resolved path; argv={argv:?}"
    );
    assert!(
        !argv.iter().any(|a| a.contains("@{run:")),
        "no literal `@{{run:…}}` ref leaks into the argv; argv={argv:?}"
    );
}

#[test]
fn an_unnamed_scratch_dir_never_reaches_the_argv() {
    // With the auto-bind removed, a
    // policy that does not name scratch produces NO bwrap bind for it — even though
    // `scratch_dir` is right there in the run context — while the structural
    // working dir is still forced read-write. Same fixture as the named test
    // above; only the policy differs.
    let argv = argv(
        &stack(&[("network", scalar("none")), ("read_write", scalar("/repo"))]),
        &run_cmd_dirs(),
    );
    assert!(
        !argv.iter().any(|a| a == SCRATCH),
        "an unnamed scratch dir must not be bound at all; argv={argv:?}"
    );
    assert!(
        has_flag_arg(&argv, "--bind", "/work"),
        "the structural working dir is still bound read-write; argv={argv:?}"
    );
}

#[test]
fn a_read_only_grant_binds_read_only() {
    let argv = argv(
        &stack(&[
            ("network", scalar("host")),
            ("read_only", scalar("/etc/ssl")),
        ]),
        &no_dirs(),
    );
    assert!(
        has_flag_arg(&argv, "--ro-bind", "/etc/ssl"),
        "a read_only grant is bound read-only; argv={argv:?}"
    );
}

#[test]
fn the_structural_working_dir_is_forced_read_write() {
    // §4.3: the working dir is bound read-write regardless of the policy — even a
    // policy that names it read_only cannot narrow the structural grant.
    let dirs = SpawnDirs::new(Some("/work".into()), Vec::new());
    let argv = argv(
        &stack(&[("network", scalar("host")), ("read_only", scalar("/work"))]),
        &dirs,
    );
    assert!(
        has_flag_arg(&argv, "--bind", "/work"),
        "the structural working dir is forced read-write; argv={argv:?}"
    );
    assert!(
        !has_flag_arg(&argv, "--ro-bind", "/work"),
        "the working dir must not be left read-only; argv={argv:?}"
    );
}

#[test]
fn a_read_only_carveout_survives_over_its_read_write_parent() {
    // A read-only island inside a read-write structural grant: the parent binds
    // read-write, the carve-out binds read-only after it (ADR-0015 §6).
    let dirs = SpawnDirs::new(Some("/work".into()), Vec::new())
        .with_carveouts(vec!["/work/.git/hooks".into()]);
    let argv = argv(&stack(&[("network", scalar("host"))]), &dirs);
    assert!(
        has_flag_arg(&argv, "--bind", "/work"),
        "the parent is bound read-write; argv={argv:?}"
    );
    assert!(
        has_flag_arg(&argv, "--ro-bind", "/work/.git/hooks"),
        "the carve-out is bound read-only over its read-write parent; argv={argv:?}"
    );
}

#[test]
fn validate_rejects_an_unknown_network_mode() {
    let err = validate(&stack(&[("network", scalar("bogus"))]))
        .expect_err("an unknown network mode is not well-formed");
    assert!(
        err.message().contains("network"),
        "the error names the offending network setting: {}",
        err.message()
    );
}

#[test]
fn validate_rejects_the_removed_enforcement_key() {
    // `enforcement` was removed from the DSL (ADR-0011 §5): it is now an unknown key.
    let err = validate(&stack(&[
        ("network", scalar("none")),
        ("enforcement", scalar("required")),
    ]))
    .expect_err("the removed enforcement key is rejected");
    assert!(
        err.message().contains("enforcement"),
        "the error names the unknown enforcement key: {}",
        err.message()
    );
}

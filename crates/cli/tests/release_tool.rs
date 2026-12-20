//! The release contract: **`tools/release` publishes the `afk` and `afkd` binaries of each
//! arch, bare and packed together in a tarball, and their checksums as the channel its run is
//! for, and refuses any other before it changes anything.**
//!
//! `.github/workflows/release.yml` holds no release logic of its own: it asks the script which
//! channel a run is (`resolve`), packs the tarballs (`pack`), writes the checksums (`sums`) and
//! publishes (`publish`) with it. Each case runs the real script in a temp repository with a
//! bare `origin` and a fake `gh` first on `PATH`, which logs every call and answers
//! `release view` from a directory of the releases that exist. The real `gh` is never run.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;

/// The repository root, reached from this crate the way the `llms.txt` contract reaches it.
const REPO_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");

/// The commit subject of every fixture's HEAD, with backticks and a typographic apostrophe as a
/// real subject has them.
const SUBJECT: &str = "fix(cli): `afkd --version` names the nightly’s commit";

/// A workspace manifest whose `[workspace.package]` version sits between two other tables'
/// `version` keys, so a read that takes the first or the last one is caught.
const MANIFEST: &str = r#"[package]
name = "fixture"
version = "1"

[workspace.package]
version = "0.2.600"
edition = "2021"

[workspace.dependencies.lexopt]
version = "0.3"
"#;

/// The fake `gh`: appends its arguments to `$FAKE_GH_LOG`, each ended by a NUL and the call by
/// a record separator, and answers `release view NAME` by whether `$FAKE_GH_RELEASES/NAME`
/// exists. Every other call succeeds.
const FAKE_GH: &str = r#"#!/bin/sh
printf '%s\000' "$@" >> "$FAKE_GH_LOG"
printf '\036' >> "$FAKE_GH_LOG"
if [ "$1" = release ] && [ "$2" = view ]; then
  [ -e "$FAKE_GH_RELEASES/$3" ]
  exit
fi
"#;

/// The four bare binaries a release carries, `afk` then `afkd` of each arch, as the workflow
/// copies them into `dist`.
const BINARIES: [&str; 4] = [
    "afk-x86_64-linux",
    "afkd-x86_64-linux",
    "afk-aarch64-linux",
    "afkd-aarch64-linux",
];

/// The two tarballs `pack` writes, each holding its arch's `afk` and `afkd`.
const PACKS: [&str; 2] = ["afkd-x86_64-linux.tar.gz", "afkd-aarch64-linux.tar.gz"];

/// The seven files every publish uploads, as the script is handed `dist`, in upload order.
const FILES: [&str; 7] = [
    "dist/afk-x86_64-linux",
    "dist/afkd-x86_64-linux",
    "dist/afk-aarch64-linux",
    "dist/afkd-aarch64-linux",
    "dist/afkd-x86_64-linux.tar.gz",
    "dist/afkd-aarch64-linux.tar.gz",
    "dist/SHA256SUMS",
];

fn script() -> PathBuf {
    Path::new(REPO_ROOT).join("tools/release")
}

/// A `git` that reads no config of the host's and commits as a fixed author.
fn git_in(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "afkd")
        .env("GIT_AUTHOR_EMAIL", "afkd@example.invalid")
        .env("GIT_COMMITTER_NAME", "afkd")
        .env("GIT_COMMITTER_EMAIL", "afkd@example.invalid");
    cmd
}

/// Runs `git args` in `dir` and returns its trimmed stdout, panicking with its stderr on a
/// failure.
fn git(dir: &Path, args: &[&str]) -> String {
    let out = git_in(dir).args(args).output().expect("run git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .expect("git prints UTF-8")
        .trim_end()
        .to_owned()
}

fn stdout(out: &Output) -> String {
    String::from_utf8(out.stdout.clone()).expect("the script prints UTF-8")
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// A temp repository on `master` with `.gitignore`d `dist/` holding the four binaries, the two
/// tarballs and their `SHA256SUMS`, its bare `origin`, and the fake `gh` with its log and its
/// releases.
struct Fixture {
    root: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let fixture = Self {
            root: TempDir::new().expect("temp dir"),
        };
        let root = fixture.root.path();
        let bin = root.join("bin");
        fs::create_dir(&bin).expect("make bin");
        fs::write(bin.join("gh"), FAKE_GH).expect("write fake gh");
        fs::set_permissions(bin.join("gh"), fs::Permissions::from_mode(0o755))
            .expect("make fake gh executable");
        fs::create_dir(fixture.releases()).expect("make releases");
        git(root, &["init", "-q", "--bare", "origin.git"]);
        git(root, &["init", "-q", "-b", "master", "work"]);

        let work = fixture.work();
        fs::write(work.join("Cargo.toml"), MANIFEST).expect("write manifest");
        fs::write(work.join(".gitignore"), "/dist/\n").expect("write gitignore");
        fixture.commit(SUBJECT);
        let origin = root.join("origin.git");
        git(
            &work,
            &[
                "remote",
                "add",
                "origin",
                origin.to_str().expect("utf-8 path"),
            ],
        );
        git(&work, &["push", "-q", "origin", "master"]);

        fs::create_dir(work.join("dist")).expect("make dist");
        for name in BINARIES {
            let body = format!("\x7fELF stand-in for {name}\n");
            let path = work.join("dist").join(name);
            fs::write(&path, body).expect("write binary");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644))
                .expect("make the stand-in non-executable");
        }
        for verb in ["pack", "sums"] {
            let out = fixture.release(&[verb, "dist"]);
            assert!(out.status.success(), "{verb} failed: {}", stderr(&out));
        }
        fixture
    }

    fn work(&self) -> PathBuf {
        self.root.path().join("work")
    }

    fn releases(&self) -> PathBuf {
        self.root.path().join("releases")
    }

    fn log(&self) -> PathBuf {
        self.root.path().join("gh.log")
    }

    /// Commits the whole work tree with `subject`.
    fn commit(&self, subject: &str) {
        git(&self.work(), &["add", "-A"]);
        git(&self.work(), &["commit", "-q", "-m", subject]);
    }

    fn head(&self) -> String {
        git(&self.work(), &["rev-parse", "HEAD"])
    }

    /// Records that the release `name` exists, as `gh release view` will answer.
    fn add_release(&self, name: &str) {
        fs::write(self.releases().join(name), "").expect("record release");
    }

    /// The commit `origin`'s tag `name` points at, if it has one.
    fn origin_tag(&self, name: &str) -> Option<String> {
        let out = git_in(&self.root.path().join("origin.git"))
            .args(["rev-parse", "-q", "--verify", &format!("refs/tags/{name}")])
            .output()
            .expect("run git");
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim_end().to_owned())
    }

    /// Runs `tools/release args` in the work tree, the fake `gh` first on `PATH`.
    fn release(&self, args: &[&str]) -> Output {
        let path = std::env::var("PATH").unwrap_or_default();
        let bin = self.root.path().join("bin");
        Command::new(script())
            .args(args)
            .current_dir(self.work())
            .env("PATH", format!("{}:{path}", bin.display()))
            .env("FAKE_GH_LOG", self.log())
            .env("FAKE_GH_RELEASES", self.releases())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("run tools/release")
    }

    /// Every `gh` call so far, each as its arguments.
    fn calls(&self) -> Vec<Vec<String>> {
        let Ok(log) = fs::read_to_string(self.log()) else {
            return Vec::new();
        };
        log.split_terminator('\u{1e}')
            .map(|call| {
                call.split_terminator('\0')
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .collect()
    }
}

/// The arguments `gh` is called with to create `channel` with `notes`, the channel's flags
/// last.
fn create(channel: &str, title: &str, notes: &str, flags: &[&str]) -> Vec<String> {
    let mut call = vec!["release", "create", channel];
    call.extend(FILES);
    call.extend(["--verify-tag", "--title", title, "--notes", notes]);
    call.extend(flags);
    call.into_iter().map(str::to_owned).collect()
}

fn view(channel: &str) -> Vec<String> {
    ["release", "view", channel].map(str::to_owned).to_vec()
}

#[test]
fn a_first_nightly_creates_a_prerelease_never_latest_and_tags_head() {
    let fixture = Fixture::new();
    let out = fixture.release(&["publish", "nightly", "dist"]);
    assert!(out.status.success(), "publish failed: {}", stderr(&out));

    let head = fixture.head();
    let notes = format!("Built from {head}: {SUBJECT}");
    assert_eq!(
        fixture.calls(),
        [
            view("nightly"),
            create(
                "nightly",
                "afkd nightly",
                &notes,
                &["--prerelease", "--latest=false"]
            ),
        ],
        "a first nightly is looked up, then created whole"
    );
    assert_eq!(
        fixture.origin_tag("nightly").as_deref(),
        Some(head.as_str()),
        "the nightly tag is pushed at HEAD before the release is created"
    );
}

#[test]
fn the_next_nightly_moves_the_tag_and_replaces_the_files_in_place() {
    let fixture = Fixture::new();
    let first = fixture.head();
    git(
        &fixture.work(),
        &["push", "-q", "origin", "HEAD:refs/tags/nightly"],
    );
    fixture.add_release("nightly");
    fs::write(fixture.work().join("README.md"), "afkd\n").expect("write readme");
    fixture.commit("docs: say what afkd is");
    let head = fixture.head();

    let out = fixture.release(&["publish", "nightly", "dist"]);
    assert!(out.status.success(), "publish failed: {}", stderr(&out));

    let notes = format!("Built from {head}: docs: say what afkd is");
    let edit = [
        "release",
        "edit",
        "nightly",
        "--title",
        "afkd nightly",
        "--notes",
        &notes,
        "--prerelease",
        "--latest=false",
    ];
    let mut upload = vec!["release", "upload", "nightly"];
    upload.extend(FILES);
    upload.push("--clobber");
    assert_eq!(
        fixture.calls(),
        [
            view("nightly"),
            edit.map(str::to_owned).to_vec(),
            upload.into_iter().map(str::to_owned).collect(),
        ],
        "an existing nightly is edited and its files replaced, never created again"
    );
    assert_ne!(first, head, "the fixture made a second commit");
    assert_eq!(
        fixture.origin_tag("nightly").as_deref(),
        Some(head.as_str()),
        "the nightly tag moves to the new HEAD"
    );
}

/// A changelog whose `0.2.600` section is neither first nor last, has a subsection, and sits
/// beside a version it is a prefix of.
const CHANGELOG: &str = "# Changelog

## 0.2.6000

- A version 0.2.600 is a prefix of.

## [v0.2.600] - 2026-11-20

### Fixed

- `afkd --version` names the nightly’s commit.
- A tag that does not match the version is refused.


## 0.2.599

- The one before.
";

/// The body of [`CHANGELOG`]'s `0.2.600` section, without its heading or the blank lines
/// around it.
const SECTION: &str = "### Fixed

- `afkd --version` names the nightly’s commit.
- A tag that does not match the version is refused.";

#[test]
fn a_stable_tag_is_published_latest_with_its_changelog_section() {
    let fixture = Fixture::new();
    fs::write(fixture.work().join("CHANGELOG.md"), CHANGELOG).expect("write changelog");
    fixture.commit(SUBJECT);
    git(
        &fixture.work(),
        &["push", "-q", "origin", "HEAD:refs/tags/v0.2.600"],
    );
    let head = fixture.head();

    let out = fixture.release(&["publish", "v0.2.600", "dist"]);
    assert!(out.status.success(), "publish failed: {}", stderr(&out));
    assert_eq!(
        fixture.calls(),
        [
            view("v0.2.600"),
            create("v0.2.600", "afkd 0.2.600", SECTION, &["--latest"]),
        ],
        "a stable release carries exactly its own changelog section"
    );
    assert_eq!(
        fixture.origin_tag("v0.2.600").as_deref(),
        Some(head.as_str()),
        "the hand-pushed tag stays where it was"
    );
    assert_eq!(
        fixture.origin_tag("nightly"),
        None,
        "a stable release pushes no tag"
    );
}

#[test]
fn a_changelog_section_that_ends_the_file_reads_to_its_end() {
    let fixture = Fixture::new();
    let changelog =
        format!("# Changelog\n\n## 0.2.601\n\n- Next.\n\n## 0.2.600\n\n{SECTION}\n\n\n");
    fs::write(fixture.work().join("CHANGELOG.md"), changelog).expect("write changelog");

    let out = fixture.release(&["notes", "v0.2.600"]);
    assert!(out.status.success(), "notes failed: {}", stderr(&out));
    assert_eq!(stdout(&out), format!("{SECTION}\n"), "the last section");
}

/// The repo's own changelog, as the release of the version it opens with would print it: the
/// notes of 1.0.0 say nothing before 1 is kept, and are the changelog's section, not the
/// commit line.
#[test]
fn the_1_0_0_notes_say_nothing_before_1_is_kept() {
    let fixture = Fixture::new();
    fs::write(
        fixture.work().join("Cargo.toml"),
        MANIFEST.replace("0.2.600", "1.0.0"),
    )
    .expect("write manifest");
    fs::copy(
        Path::new(REPO_ROOT).join("CHANGELOG.md"),
        fixture.work().join("CHANGELOG.md"),
    )
    .expect("copy the repo's changelog");

    let out = fixture.release(&["notes", "v1.0.0"]);
    assert!(out.status.success(), "notes failed: {}", stderr(&out));
    let notes = stdout(&out);
    assert!(
        notes.contains("Nothing before 1 is kept"),
        "the 1.0.0 notes: {notes}"
    );
    assert!(
        !notes.contains("Built from"),
        "the changelog's section, not the commit line: {notes}"
    );
}

#[test]
fn a_stable_tag_without_a_changelog_names_its_commit() {
    let fixture = Fixture::new();
    git(
        &fixture.work(),
        &["push", "-q", "origin", "HEAD:refs/tags/v0.2.600"],
    );
    let head = fixture.head();

    let out = fixture.release(&["publish", "v0.2.600", "dist"]);
    assert!(out.status.success(), "publish failed: {}", stderr(&out));
    let notes = format!("Built from {head}: {SUBJECT}");
    assert_eq!(
        fixture.calls(),
        [
            view("v0.2.600"),
            create("v0.2.600", "afkd 0.2.600", &notes, &["--latest"]),
        ],
        "with no changelog the notes are the commit line"
    );
    assert_eq!(
        fixture.origin_tag("nightly"),
        None,
        "a stable release pushes no tag"
    );
}

#[test]
fn a_tag_that_is_not_the_workspace_version_is_refused_before_anything_changes() {
    let fixture = Fixture::new();
    for (tag, why) in [
        (
            "v0.2.601",
            "tag v0.2.601 does not match the workspace version 0.2.600",
        ),
        ("v0.2", "tag v0.2 is neither nightly nor vX.Y.Z"),
        ("latest", "tag latest is neither nightly nor vX.Y.Z"),
    ] {
        let out = fixture.release(&["publish", tag, "dist"]);
        assert!(!out.status.success(), "{tag} was published");
        assert!(
            stderr(&out).contains(why),
            "{tag} was refused without {why:?}: {}",
            stderr(&out)
        );
    }
    assert_eq!(
        fixture.calls(),
        Vec::<Vec<String>>::new(),
        "a refused tag calls no gh at all"
    );
    assert_eq!(fixture.origin_tag("nightly"), None, "no tag was pushed");
}

#[test]
fn a_dry_run_prints_what_it_would_change_and_changes_nothing() {
    let fixture = Fixture::new();
    let head = fixture.head();
    let plus = |out: &Output| {
        stdout(out)
            .lines()
            .filter(|line| line.starts_with("+ "))
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let create_line = |channel: &str| {
        format!(
            "+ gh release create {channel} {} --verify-tag --title afkd\\ ",
            FILES.join(" ")
        )
    };

    let out = fixture.release(&["publish", "nightly", "dist", "--dry-run"]);
    assert!(out.status.success(), "dry run failed: {}", stderr(&out));
    let lines = plus(&out);
    assert_eq!(lines.len(), 2, "a new nightly's two changes: {lines:?}");
    assert_eq!(
        lines[0],
        format!("+ git push origin +{head}:refs/tags/nightly"),
        "the tag move comes first"
    );
    assert!(
        lines[1].starts_with(&create_line("nightly")),
        "then the create: {}",
        lines[1]
    );

    let out = fixture.release(&["publish", "v0.2.600", "dist", "--dry-run"]);
    assert!(out.status.success(), "dry run failed: {}", stderr(&out));
    let lines = plus(&out);
    assert_eq!(lines.len(), 1, "a stable release only creates: {lines:?}");
    assert!(
        lines[0].starts_with(&create_line("v0.2.600")),
        "the stable create: {}",
        lines[0]
    );

    fixture.add_release("nightly");
    let out = fixture.release(&["publish", "nightly", "dist", "--dry-run"]);
    assert!(out.status.success(), "dry run failed: {}", stderr(&out));
    let lines = plus(&out);
    assert_eq!(
        lines.len(),
        3,
        "an existing nightly's three changes: {lines:?}"
    );
    assert!(
        lines[1].starts_with("+ gh release edit nightly ")
            && lines[2].starts_with("+ gh release upload nightly "),
        "the dry run takes the existing release's branch: {lines:?}"
    );

    assert_eq!(
        fixture.calls(),
        [view("nightly"), view("v0.2.600"), view("nightly")],
        "a dry run only looks releases up"
    );
    assert_eq!(fixture.origin_tag("nightly"), None, "no tag was pushed");
}

#[test]
fn pack_holds_exactly_afk_and_afkd_per_arch_byte_equal_to_the_bare_files() {
    let fixture = Fixture::new();
    let dist = fixture.work().join("dist");
    for (arch, pack) in ["x86_64", "aarch64"].into_iter().zip(PACKS) {
        let tarball = dist.join(pack);
        let listing = Command::new("tar")
            .arg("-tvzf")
            .arg(&tarball)
            .output()
            .expect("run tar -t");
        assert!(
            listing.status.success(),
            "tar -t failed: {}",
            stderr(&listing)
        );
        let entries: Vec<(String, String, String)> = stdout(&listing)
            .lines()
            .map(|line| {
                let mut fields = line.split_whitespace();
                let mode = fields.next().expect("a mode").to_owned();
                let owner = fields.next().expect("an owner").to_owned();
                let name = line.split_whitespace().last().expect("a name").to_owned();
                (mode, owner, name)
            })
            .collect();
        assert_eq!(
            entries,
            [
                ("-rwxr-xr-x".to_owned(), "0/0".to_owned(), "afk".to_owned()),
                ("-rwxr-xr-x".to_owned(), "0/0".to_owned(), "afkd".to_owned()),
            ],
            "{pack} lists exactly afk and afkd, mode 0755, owned by 0:0, without a `./`"
        );

        let out = TempDir::new().expect("temp dir");
        let extract = Command::new("tar")
            .arg("-xzf")
            .arg(&tarball)
            .arg("-C")
            .arg(out.path())
            .output()
            .expect("run tar -x");
        assert!(
            extract.status.success(),
            "tar -x failed: {}",
            stderr(&extract)
        );
        for name in ["afk", "afkd"] {
            assert_eq!(
                fs::read(out.path().join(name)).expect("read extracted file"),
                fs::read(dist.join(format!("{name}-{arch}-linux"))).expect("read bare file"),
                "{pack}'s {name} is the bare {name}-{arch}-linux"
            );
        }
    }
}

#[test]
fn pack_refuses_a_missing_bare_binary_and_writes_no_tarball() {
    let fixture = Fixture::new();
    let dist = fixture.work().join("dist");
    for pack in PACKS {
        fs::remove_file(dist.join(pack)).expect("remove tarball");
    }
    fs::remove_file(dist.join("afk-aarch64-linux")).expect("remove arm64 afk");

    let out = fixture.release(&["pack", "dist"]);
    assert!(!out.status.success(), "pack passed without a binary");
    assert!(
        stderr(&out).contains("dist/afk-aarch64-linux is missing"),
        "pack named no missing binary: {}",
        stderr(&out)
    );
    for pack in PACKS {
        assert!(!dist.join(pack).exists(), "a failed pack wrote {pack}");
    }
}

#[test]
fn sums_lists_all_six_files_by_bare_name_and_needs_all() {
    let fixture = Fixture::new();
    let dist = fixture.work().join("dist");
    let sums = fs::read_to_string(dist.join("SHA256SUMS")).expect("read SHA256SUMS");
    let names: Vec<_> = sums
        .lines()
        .map(|line| line.split_once("  ").expect("hash, two spaces, name").1)
        .collect();
    let expected: Vec<_> = BINARIES.into_iter().chain(PACKS).collect();
    assert_eq!(
        names, expected,
        "one line per binary then per tarball, in order, by bare name"
    );
    let check = Command::new("sha256sum")
        .args(["-c", "SHA256SUMS"])
        .current_dir(&dist)
        .output()
        .expect("run sha256sum");
    assert!(
        check.status.success(),
        "sha256sum -c refused the file: {}",
        String::from_utf8_lossy(&check.stdout)
    );

    fs::remove_file(dist.join("SHA256SUMS")).expect("remove SHA256SUMS");
    fs::remove_file(dist.join(PACKS[1])).expect("remove arm64 tarball");
    let out = fixture.release(&["sums", "dist"]);
    assert!(!out.status.success(), "sums passed without a tarball");
    assert!(
        stderr(&out).contains("dist/afkd-aarch64-linux.tar.gz is missing"),
        "sums named no missing tarball: {}",
        stderr(&out)
    );
    assert!(
        !dist.join("SHA256SUMS").exists(),
        "a failed sums wrote SHA256SUMS"
    );
}

#[test]
fn version_reads_the_workspace_package_table_only() {
    let fixture = Fixture::new();
    let out = fixture.release(&["version"]);
    assert!(out.status.success(), "version failed: {}", stderr(&out));
    assert_eq!(stdout(&out), "0.2.600\n", "the [workspace.package] version");
}

#[test]
fn resolve_gives_a_pull_request_exactly_the_tag_path() {
    let fixture = Fixture::new();
    let sha = fixture.head();
    let resolve = |event: &str, git_ref: &str| fixture.release(&["resolve", event, git_ref, &sha]);

    let out = resolve("push", "refs/heads/master");
    assert!(out.status.success(), "master failed: {}", stderr(&out));
    assert_eq!(
        stdout(&out),
        format!("channel=nightly\nstamp={sha}\nexpected=0.2.600 (nightly {sha})\n"),
        "a push to master is the stamped nightly"
    );

    let tag = resolve("push", "refs/tags/v0.2.600");
    assert!(tag.status.success(), "tag failed: {}", stderr(&tag));
    assert_eq!(
        stdout(&tag),
        "channel=v0.2.600\nstamp=\nexpected=0.2.600\n",
        "a tag push is that stable release, unstamped"
    );

    let pull = resolve("pull_request", "refs/pull/12/merge");
    assert!(
        pull.status.success(),
        "pull request failed: {}",
        stderr(&pull)
    );
    assert_eq!(
        stdout(&pull),
        stdout(&tag),
        "a pull request takes the tag's channel, stamp and line"
    );

    for (event, git_ref) in [
        ("push", "refs/tags/v0.2.601"),
        ("push", "refs/heads/feature"),
        ("workflow_dispatch", "refs/heads/master"),
    ] {
        let out = resolve(event, git_ref);
        assert!(!out.status.success(), "{event} {git_ref} resolved");
        assert_eq!(stdout(&out), "", "{event} {git_ref} printed outputs");
    }
}

#[test]
fn resolve_expects_the_line_the_binary_prints() {
    // The script and `version_line` each write the version line, and the release run checks
    // one against the other in every container. Hold them equal for the form this build has.
    let afkd = Command::new(env!("CARGO_BIN_EXE_afkd"))
        .arg("--version")
        .output()
        .expect("run afkd --version");
    let line = String::from_utf8(afkd.stdout).expect("UTF-8 version");
    let afk = Command::new(env!("CARGO_BIN_EXE_afk"))
        .arg("--version")
        .output()
        .expect("run afk --version");
    assert_eq!(
        String::from_utf8(afk.stdout).expect("UTF-8 version"),
        line,
        "afk and afkd print the same version line"
    );
    let (event, git_ref, sha) = match option_env!("AFKD_NIGHTLY_COMMIT") {
        Some(stamp) if !stamp.is_empty() => ("push", "refs/heads/master", stamp),
        _ => (
            "pull_request",
            "refs/pull/1/merge",
            "05da7689bdb7e3bd263843fbb94220bdfa8e56d6",
        ),
    };
    let out = Command::new(script())
        .args(["resolve", event, git_ref, sha])
        .current_dir(REPO_ROOT)
        .output()
        .expect("run tools/release");
    assert!(out.status.success(), "resolve failed: {}", stderr(&out));
    assert!(
        stdout(&out)
            .lines()
            .any(|l| l == format!("expected={}", line.trim_end())),
        "resolve expects another line than afk and afkd print ({line:?}): {}",
        stdout(&out)
    );
}

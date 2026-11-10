//! Getting a plugin's tree onto this host from the source an operator named: a directory is
//! copied, a git URL cloned, a `.tar.gz` URL streamed through a decoder, each into a
//! caller-owned staging directory. Nothing here places, validates or records anything, so the
//! guards can be tested over a tempdir. An archive is untrusted: every member is checked
//! before it is written, and a body is capped while it streams, never buffered and judged. A
//! tarball URL may hold [`PLATFORM_PLACEHOLDER`], filled with this host's platform just
//! before the GET, so a compiled plugin's one recorded address reaches the finished binary
//! built for this host.

use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use afkd_system::{ChildProcessGroups, SpawnSpec, SpawnStdio};

use crate::install::{wait_bounded, Bounded, InstallProgress};

/// How long `git clone` may take: without a bound an unreachable host would wedge
/// `afkd install` with no way to reach the child.
pub(crate) const CLONE_TIMEOUT: Duration = Duration::from_secs(120);

/// How long an anonymous GET may spend dialling, shared with [`crate::pluginindex`].
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// The whole-call budget for an anonymous GET, the one that also covers a peer that goes
/// silent mid-body. Shared with [`crate::pluginindex`].
pub(crate) const FETCH_TIMEOUT: Duration = Duration::from_secs(120);

/// The most a plugin tarball may weigh, enforced on the streamed reader.
const MAX_TARBALL_BYTES: u64 = 64 * 1024 * 1024;

/// How many tarball bytes pass between two progress events.
const REPORT_STEP: u64 = 64 * 1024;

/// The archive extensions that make an `http(s)` URL a tarball rather than a clone.
const TARBALL_SUFFIXES: [&str; 2] = [".tar.gz", ".tgz"];

/// The word in a tarball URL that stands for [`host_platform`]: the URL as written is what is
/// recorded, so `update` asks the same fixed address for this host's archive each time.
pub(crate) const PLATFORM_PLACEHOLDER: &str = "{platform}";

/// This host's platform as a release names its archive, `<arch>-<os>`: `x86_64-linux`,
/// `aarch64-linux`, `aarch64-macos`.
pub(crate) fn host_platform() -> String {
    format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS)
}

/// Where a plugin is being installed from, decided from the operator's word alone: pure over
/// the string, so a typo faults the same whatever the network does. A bare name is resolved
/// through the index before it gets here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PluginSource {
    /// A directory on this host.
    Path(PathBuf),
    /// A git remote: a `git://`, `ssh://` or `file://` URL, a `git@host:path`, a URL ending
    /// `.git`, or any other `http(s)` URL, so a bare forge URL clones.
    Git(String),
    /// An `http(s)` URL ending `.tar.gz` or `.tgz`, perhaps holding [`PLATFORM_PLACEHOLDER`].
    Tarball(String),
}

impl PluginSource {
    /// Classifies `raw`. Total: anything not recognisably a URL is a path.
    #[expect(
        clippy::case_sensitive_file_extension_comparisons,
        reason = "the word is lowercased first, and `Path::extension` would miss a bare `.git`"
    )]
    pub(crate) fn classify(raw: &str) -> Self {
        let word = raw.trim();
        let lower = word.to_ascii_lowercase();
        let http = lower.starts_with("http://") || lower.starts_with("https://");
        // An archive URL is a tarball even though the clone rule would claim it too.
        if http && TARBALL_SUFFIXES.iter().any(|ext| lower.ends_with(ext)) {
            return Self::Tarball(word.to_owned());
        }
        let git_scheme = ["git://", "ssh://", "git+ssh://", "file://"]
            .iter()
            .any(|scheme| lower.starts_with(scheme));
        if git_scheme || lower.ends_with(".git") || is_scp_form(word) || http {
            return Self::Git(word.to_owned());
        }
        Self::Path(PathBuf::from(word))
    }

    /// The installed manifest's recorded `source`, for `update` to re-resolve: a URL verbatim,
    /// a path canonicalised, which is where an unrecognised word finally fails.
    pub(crate) fn recorded(&self) -> Result<String, FetchFault> {
        match self {
            Self::Path(path) => {
                let resolved = fs::canonicalize(path).map_err(|_| FetchFault::UnknownSource {
                    word: path.display().to_string(),
                })?;
                if !resolved.is_dir() {
                    return Err(FetchFault::UnknownSource {
                        word: path.display().to_string(),
                    });
                }
                Ok(resolved.to_string_lossy().into_owned())
            }
            Self::Git(url) | Self::Tarball(url) => Ok(url.clone()),
        }
    }
}

/// Whether `word` is git's scp-like `user@host:path`, the one remote form with no scheme. A
/// `/` before the colon makes it a relative path that merely contains an `@`.
fn is_scp_form(word: &str) -> bool {
    if word.contains("://") {
        return false;
    }
    match word.split_once(':') {
        Some((head, tail)) => head.contains('@') && !head.contains('/') && !tail.is_empty(),
        None => false,
    }
}

/// Why a fetch did not land a tree; each variant names the source or entry involved.
#[derive(Debug, thiserror::Error)]
pub(crate) enum FetchFault {
    /// The word names no URL afkd understands and no directory on this host.
    #[error(
        "`{word}` is not a directory on this host, and not a git or tarball URL \
         (a local path must already exist)"
    )]
    UnknownSource {
        /// The word as the operator typed it.
        word: String,
    },
    /// Copying a local checkout into staging failed part-way.
    #[error("{} could not be copied: {source}", path.display())]
    Copy {
        /// The entry whose copy failed.
        path: PathBuf,
        /// The underlying I/O fault.
        source: io::Error,
    },
    /// `git` could not be started.
    #[error("git could not be run to clone `{url}`: {reason} (is git installed?)")]
    GitMissing {
        /// The remote the clone was for.
        url: String,
        /// The spawn failure, worded by the OS.
        reason: String,
    },
    /// The clone ran and refused.
    #[error("git clone of `{url}` failed (exit {status}): {stderr}")]
    Git {
        /// The remote.
        url: String,
        /// How git worded its exit: a status or a signal note.
        status: String,
        /// git's captured stderr, folded to one line.
        stderr: String,
    },
    /// The clone outlived [`CLONE_TIMEOUT`], and its process group was ended.
    #[error("git clone of `{url}` did not finish within {}s and was cut short", seconds.as_secs())]
    GitTimedOut {
        /// The remote.
        url: String,
        /// The budget it exceeded.
        seconds: Duration,
    },
    /// A URL naming this host's platform answered 404: the release publishes no archive
    /// built for it. Its own fault, so it never reads as a broken link.
    #[error("no archive is published for {platform}, this host's platform (GET {url} answered HTTP 404)")]
    NoPlatformArchive {
        /// The URL requested, the placeholder filled.
        url: String,
        /// This host's platform, as the URL spelled it.
        platform: String,
    },
    /// The server answered, with a status that is not a success.
    #[error("GET {url} answered HTTP {status}")]
    Http {
        /// The URL requested.
        url: String,
        /// The status code.
        status: u16,
    },
    /// The request produced no response at all.
    #[error("GET {url} failed: {reason}")]
    Transport {
        /// The URL requested.
        url: String,
        /// Why, worded by the transport.
        reason: String,
    },
    /// The whole call outlived [`FETCH_TIMEOUT`].
    #[error("GET {url} did not finish within {}s", seconds.as_secs())]
    HttpTimedOut {
        /// The URL requested.
        url: String,
        /// The budget it exceeded.
        seconds: Duration,
    },
    /// The body hit [`MAX_TARBALL_BYTES`] while streaming.
    #[error("the archive at {url} is larger than the {} MiB a plugin may weigh", cap / (1024 * 1024))]
    TooLarge {
        /// The URL requested.
        url: String,
        /// The cap, in bytes.
        cap: u64,
    },
    /// An archive member would have been written outside the staging directory.
    #[error(
        "the archive at {url} holds a member named `{entry}`, which would be written \
         outside the directory it is unpacked into; refusing to unpack it"
    )]
    UnsafeEntry {
        /// The URL requested.
        url: String,
        /// The member's path as the archive spells it.
        entry: String,
    },
    /// The archive could not be read or written out.
    #[error("the archive at {url} could not be unpacked: {reason}")]
    Unpack {
        /// The URL requested.
        url: String,
        /// The decoder's or the filesystem's own complaint.
        reason: String,
    },
}

/// Lands `source`'s tree under `stage`, which must exist and be empty, and returns the
/// directory the plugin lives in: `stage`, or a tarball's single wrapper directory, stepped
/// through rather than moved. A tarball's GET goes through `proxy`; a copy and a clone do not
/// use it. `progress` hears the leg and the running byte count.
pub(crate) fn fetch_into(
    source: &PluginSource,
    stage: &Path,
    groups: &Arc<ChildProcessGroups>,
    proxy: Option<ureq::Proxy>,
    progress: &dyn Fn(InstallProgress),
) -> Result<PathBuf, FetchFault> {
    match source {
        PluginSource::Path(path) => {
            progress(InstallProgress::Copying {
                path: path.display().to_string(),
            });
            let from = fs::canonicalize(path).map_err(|_| FetchFault::UnknownSource {
                word: path.display().to_string(),
            })?;
            copy_tree(&from, stage).map_err(|(path, source)| FetchFault::Copy { path, source })?;
            Ok(stage.to_path_buf())
        }
        PluginSource::Git(url) => {
            progress(InstallProgress::Cloning { url: url.clone() });
            clone_into(url, stage, groups)?;
            // A checkout is a size cost, and `update` re-resolves the source rather than
            // pulling.
            let _ = fs::remove_dir_all(stage.join(".git"));
            Ok(stage.to_path_buf())
        }
        PluginSource::Tarball(url) => {
            unpack_tarball(url, stage, proxy, progress)?;
            Ok(archive_root(stage))
        }
    }
}

/// Copies the directory `src` onto `dst`, keeping permission bits (a plugin's `exec` may be a
/// `+x` script) and skipping the top-level `.git`. A symlink's target is copied, so a
/// stranger's link is never reproduced in the config directory. The error names the entry.
fn copy_tree(src: &Path, dst: &Path) -> Result<(), (PathBuf, io::Error)> {
    copy_tree_inner(src, dst, true)
}

fn copy_tree_inner(src: &Path, dst: &Path, top: bool) -> Result<(), (PathBuf, io::Error)> {
    fs::create_dir_all(dst).map_err(|err| (dst.to_path_buf(), err))?;
    let entries = fs::read_dir(src).map_err(|err| (src.to_path_buf(), err))?;
    for entry in entries {
        let entry = entry.map_err(|err| (src.to_path_buf(), err))?;
        let from = entry.path();
        let name = entry.file_name();
        if top && name == ".git" {
            continue;
        }
        let to = dst.join(&name);
        let kind = fs::metadata(&from).map_err(|err| (from.clone(), err))?;
        if kind.is_dir() {
            copy_tree_inner(&from, &to, false)?;
        } else {
            fs::copy(&from, &to).map_err(|err| (from.clone(), err))?;
        }
    }
    Ok(())
}

/// `git clone --depth 1` `url` into `stage`, through the chokepoint, under
/// [`CLONE_TIMEOUT`]. Argv-exec, so a URL is never shell words. The empty stack is a stated
/// decision not to confine an operator-typed fetch, and the chokepoint puts the clone in a
/// killable group.
fn clone_into(url: &str, stage: &Path, groups: &Arc<ChildProcessGroups>) -> Result<(), FetchFault> {
    let spec = SpawnSpec::new("git")
        .args(["clone", "--depth", "1", "--quiet"])
        .arg(url)
        .arg(stage)
        .stdio(SpawnStdio::PipedCapture);
    let token = format!("install-fetch-{}", std::process::id());
    match wait_bounded(groups, &token, &spec, CLONE_TIMEOUT) {
        Ok(output) if output.status.success() => Ok(()),
        Ok(output) => Err(FetchFault::Git {
            url: url.to_owned(),
            status: exit_note(output.status),
            stderr: one_line(&String::from_utf8_lossy(&output.stderr)),
        }),
        Err(Bounded::SpawnFailed(reason)) => Err(FetchFault::GitMissing {
            url: url.to_owned(),
            reason,
        }),
        Err(Bounded::TimedOut) => Err(FetchFault::GitTimedOut {
            url: url.to_owned(),
            seconds: CLONE_TIMEOUT,
        }),
    }
}

/// GET `template`, its [`PLATFORM_PLACEHOLDER`] filled, through `proxy`, and stream its body
/// through gunzip into `stage`, buffering nothing: a member that would escape `stage` is
/// refused before any of it is written.
fn unpack_tarball(
    template: &str,
    stage: &Path,
    proxy: Option<ureq::Proxy>,
    progress: &dyn Fn(InstallProgress),
) -> Result<(), FetchFault> {
    let platform = host_platform();
    let url = &template.replace(PLATFORM_PLACEHOLDER, &platform);
    let per_platform = url != template;
    let agent = agent_config(proxy).new_agent();
    let response = agent.get(url).call().map_err(|err| match err {
        ureq::Error::StatusCode(404) if per_platform => FetchFault::NoPlatformArchive {
            url: url.clone(),
            platform: platform.clone(),
        },
        ureq::Error::StatusCode(status) => FetchFault::Http {
            url: url.clone(),
            status,
        },
        ureq::Error::Timeout(_) => FetchFault::HttpTimedOut {
            url: url.clone(),
            seconds: FETCH_TIMEOUT,
        },
        other => FetchFault::Transport {
            url: url.clone(),
            reason: other.to_string(),
        },
    })?;

    // Read before `into_body()` consumes it. ureq answers `None` for a decompressed body,
    // whose stated length is not what this side reads.
    progress(InstallProgress::Downloading {
        url: url.clone(),
        total: response.body().content_length(),
    });

    // `flate2` and `tar` may fold an inner `io::Error` into their own, so the watch is what
    // lets the fault say "too large" rather than "corrupt".
    let capped = response
        .into_body()
        .into_with_config()
        .limit(MAX_TARBALL_BYTES)
        .reader();
    let over_cap = Arc::new(AtomicBool::new(false));
    let watched = CapWatch {
        inner: capped,
        tripped: Arc::clone(&over_cap),
        received: 0,
        reported: 0,
        progress,
    };
    let unpack_fault = |reason: String| {
        if over_cap.load(Ordering::Relaxed) {
            FetchFault::TooLarge {
                url: url.clone(),
                cap: MAX_TARBALL_BYTES,
            }
        } else {
            FetchFault::Unpack {
                url: url.clone(),
                reason,
            }
        }
    };

    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(watched));
    let entries = archive
        .entries()
        .map_err(|err| unpack_fault(err.to_string()))?;
    for entry in entries {
        let mut entry = entry.map_err(|err| unpack_fault(err.to_string()))?;
        let path = entry
            .path()
            .map_err(|err| unpack_fault(err.to_string()))?
            .into_owned();
        if !is_contained(&path) {
            return Err(FetchFault::UnsafeEntry {
                url: url.clone(),
                entry: path.to_string_lossy().into_owned(),
            });
        }
        // Both guards are kept: ours names the member, and tar's has had more eyes.
        let written = entry
            .unpack_in(stage)
            .map_err(|err| unpack_fault(err.to_string()))?;
        if !written {
            return Err(FetchFault::UnsafeEntry {
                url: url.clone(),
                entry: path.to_string_lossy().into_owned(),
            });
        }
    }
    // `tar` stops before the gzip trailer and padding; drain them so the byte count reaches
    // the stated length and a download bar fills.
    let mut watched = archive.into_inner().into_inner();
    let _ = io::copy(&mut watched, &mut io::sink());
    Ok(())
}

/// The tarball agent's config: [`CONNECT_TIMEOUT`], [`FETCH_TIMEOUT`] and exactly `proxy`. The
/// agent never reads a proxy from the environment itself. A production fetch passes
/// `ureq::Proxy::try_from_env()`, which honours `*_PROXY` and `NO_PROXY`; a loopback test
/// passes `None`, so its fetch resolves no proxy host.
pub(crate) fn agent_config(proxy: Option<ureq::Proxy>) -> ureq::config::Config {
    ureq::Agent::config_builder()
        .timeout_connect(Some(CONNECT_TIMEOUT))
        .timeout_global(Some(FETCH_TIMEOUT))
        .proxy(proxy)
        .build()
}

/// Whether a member's path stays inside its directory: no root, no prefix, no `..`.
fn is_contained(path: &Path) -> bool {
    path.components()
        .all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
}

/// The directory a freshly unpacked archive's plugin lives in: its single top-level
/// directory, else `stage`.
fn archive_root(stage: &Path) -> PathBuf {
    let Ok(dir) = fs::read_dir(stage) else {
        return stage.to_path_buf();
    };
    let entries: Vec<PathBuf> = dir.filter_map(Result::ok).map(|e| e.path()).collect();
    match entries.as_slice() {
        [only] if only.is_dir() => only.clone(),
        _ => stage.to_path_buf(),
    }
}

/// A reader that remembers whether the cap beneath it tripped: `flate2` and `tar` re-word
/// the inner error, so by the walk's end the original may be lost. The one read every body
/// byte passes, so it also reports the running count each [`REPORT_STEP`].
struct CapWatch<'a, R> {
    inner: R,
    tripped: Arc<AtomicBool>,
    /// Body bytes read so far.
    received: u64,
    /// The count last handed to `progress`.
    reported: u64,
    progress: &'a dyn Fn(InstallProgress),
}

impl<R> CapWatch<'_, R> {
    fn report(&mut self) {
        self.reported = self.received;
        (self.progress)(InstallProgress::Downloaded {
            bytes: self.received,
        });
    }
}

impl<R: io::Read> io::Read for CapWatch<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let out = self.inner.read(buf);
        match &out {
            Ok(0) if !buf.is_empty() && self.received != self.reported => self.report(),
            Ok(n) => {
                self.received += *n as u64;
                if self.received / REPORT_STEP > self.reported / REPORT_STEP {
                    self.report();
                }
            }
            Err(err) => {
                let exceeded = err
                    .get_ref()
                    .and_then(|inner| inner.downcast_ref::<ureq::Error>())
                    .is_some_and(|inner| matches!(inner, ureq::Error::BodyExceedsLimit(_)));
                if exceeded {
                    self.tripped.store(true, Ordering::Relaxed);
                }
            }
        }
        out
    }
}

/// How a child's exit is worded in a fault: its code, or the signal that ended it.
fn exit_note(status: std::process::ExitStatus) -> String {
    use std::os::unix::process::ExitStatusExt;
    match (status.code(), status.signal()) {
        (Some(code), _) => code.to_string(),
        (None, Some(signal)) => format!("signal {signal}"),
        (None, None) => "unknown".to_owned(),
    }
}

/// Folds a child's captured output onto one line; an empty capture is a stated absence.
pub(crate) fn one_line(text: &str) -> String {
    let folded = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("; ");
    if folded.is_empty() {
        "it said nothing".to_owned()
    } else {
        folded
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    /// Every spelling an operator plausibly types, and the two that must not be mistaken
    /// for one another: a forge's archive endpoint and the same forge's clone URL.
    #[test]
    fn classifies_every_source_spelling() {
        let cases: &[(&str, PluginSource)] = &[
            (
                "https://github.com/example/afkd-linear",
                PluginSource::Git("https://github.com/example/afkd-linear".into()),
            ),
            (
                "https://github.com/example/afkd-linear.git",
                PluginSource::Git("https://github.com/example/afkd-linear.git".into()),
            ),
            (
                "git@github.com:example/afkd-linear.git",
                PluginSource::Git("git@github.com:example/afkd-linear.git".into()),
            ),
            (
                "ssh://git@forge.internal:2222/plugins/linear.git",
                PluginSource::Git("ssh://git@forge.internal:2222/plugins/linear.git".into()),
            ),
            (
                "file:///srv/mirrors/afkd-linear",
                PluginSource::Git("file:///srv/mirrors/afkd-linear".into()),
            ),
            (
                "https://codeberg.org/example/linear/archive/v0.3.1.tar.gz",
                PluginSource::Tarball(
                    "https://codeberg.org/example/linear/archive/v0.3.1.tar.gz".into(),
                ),
            ),
            (
                "http://plugins.internal/linear-0.3.1.tgz",
                PluginSource::Tarball("http://plugins.internal/linear-0.3.1.tgz".into()),
            ),
            // A tarball's uppercase spelling is the same tarball.
            (
                "https://plugins.internal/Linear-0.3.1.TAR.GZ",
                PluginSource::Tarball("https://plugins.internal/Linear-0.3.1.TAR.GZ".into()),
            ),
            ("./afkd-linear", PluginSource::Path("./afkd-linear".into())),
            (
                "/srv/plugins/linear",
                PluginSource::Path("/srv/plugins/linear".into()),
            ),
            (
                "../plugins/nope",
                PluginSource::Path("../plugins/nope".into()),
            ),
            // An `@` that is not a remote: a path under a directory holding one.
            (
                "/home/ops@corp/plugins/linear",
                PluginSource::Path("/home/ops@corp/plugins/linear".into()),
            ),
            ("", PluginSource::Path("".into())),
        ];
        for (raw, want) in cases {
            assert_eq!(&PluginSource::classify(raw), want, "classifying {raw:?}");
        }
    }

    #[test]
    fn a_path_that_is_not_a_directory_is_named_in_the_refusal() {
        let root = tempfile::tempdir().expect("tempdir");
        let file = root.path().join("afkd-plugin.toml");
        fs::write(&file, "name = \"linear\"\n").expect("write");

        // A file, not a directory: the fault must name the word as typed.
        let fault = PluginSource::classify(&file.to_string_lossy())
            .recorded()
            .expect_err("a file is not a plugin directory");
        assert!(
            fault.to_string().contains(&file.display().to_string()),
            "{fault}"
        );

        let absent = root.path().join("nope");
        let fault = PluginSource::classify(&absent.to_string_lossy())
            .recorded()
            .expect_err("an absent path is not a plugin directory");
        assert!(fault.to_string().contains("nope"), "{fault}");
    }

    #[test]
    fn copy_tree_drops_dot_git_and_keeps_exec_bits() {
        let root = tempfile::tempdir().expect("tempdir");
        let src = root.path().join("src");
        let nested = src.join("lib").join("skills");
        fs::create_dir_all(&nested).expect("mk nested");
        fs::create_dir_all(src.join(".git").join("objects")).expect("mk .git");
        fs::write(src.join(".git").join("HEAD"), "ref: refs/heads/main\n").expect("HEAD");

        fs::write(src.join("afkd-plugin.toml"), "name = \"linear\"\n").expect("manifest");
        let exec = src.join("afkd-linear");
        fs::write(&exec, "#!/bin/sh\nexec cat\n").expect("exec");
        fs::set_permissions(&exec, fs::Permissions::from_mode(0o755)).expect("+x");
        // A nested `.git` is a real directory name inside a plugin's own tree (a vendored
        // fixture); only the TOP-level one is the checkout being dropped.
        fs::create_dir_all(nested.join(".git")).expect("mk nested .git");
        fs::write(nested.join(".git").join("keep"), "kept\n").expect("keep");
        // A unicode filename, because a plugin's tree is a stranger's tree.
        fs::write(nested.join("説明書.md"), "# 説明\n").expect("cjk file");

        let dst = root.path().join("stage");
        copy_tree(&src, &dst).expect("copy");

        assert!(!dst.join(".git").exists(), "the top-level .git is dropped");
        assert!(dst.join("afkd-plugin.toml").is_file());
        assert!(
            dst.join("lib/skills/.git/keep").is_file(),
            "a nested .git is part of the plugin's own tree"
        );
        assert_eq!(
            fs::read_to_string(dst.join("lib/skills/説明書.md")).expect("read cjk"),
            "# 説明\n"
        );
        let mode = fs::metadata(dst.join("afkd-linear"))
            .expect("stat exec")
            .permissions()
            .mode();
        assert_eq!(
            mode & 0o111,
            0o111,
            "the exec bit survives the copy: {mode:o}"
        );
    }

    /// Builds a `.tar.gz` in memory from `(path, body)` pairs, plus optional explicit
    /// directory entries — enough to hand-shape an archive no `tar(1)` would produce.
    ///
    /// Member names are written into the **raw** header field rather than through
    /// `set_path`, which refuses a `..` of its own accord. That refusal is precisely what
    /// these fixtures must get past: the guard under test has to face an archive a hostile
    /// author hand-wrote, not one this crate's builder was willing to make.
    fn tar_gz(members: &[(&str, &str)], dirs: &[&str]) -> Vec<u8> {
        let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut builder = tar::Builder::new(gz);
        for dir in dirs {
            let mut header = tar::Header::new_gnu();
            header.set_size(0);
            header.set_mode(0o755);
            header.set_entry_type(tar::EntryType::Directory);
            set_raw_name(&mut header, dir);
            header.set_cksum();
            builder.append(&header, io::empty()).expect("append dir");
        }
        for (path, body) in members {
            let mut header = tar::Header::new_gnu();
            header.set_size(body.len() as u64);
            header.set_mode(0o644);
            set_raw_name(&mut header, path);
            header.set_cksum();
            builder
                .append(&header, body.as_bytes())
                .expect("append file");
        }
        builder
            .into_inner()
            .expect("finish tar")
            .finish()
            .expect("finish gz")
    }

    /// Writes `name` straight into a GNU header's 100-byte name field.
    fn set_raw_name(header: &mut tar::Header, name: &str) {
        let gnu = header.as_gnu_mut().expect("a gnu header");
        let bytes = name.as_bytes();
        assert!(
            bytes.len() < gnu.name.len(),
            "a fixture name has to fit the 100-byte field"
        );
        gnu.name = [0; 100];
        gnu.name[..bytes.len()].copy_from_slice(bytes);
    }

    /// Walks `bytes` through exactly the guard `unpack_tarball` applies, without a server —
    /// the entry check and the write are the part under test; the transport is not.
    fn unpack_bytes(bytes: &[u8], stage: &Path) -> Result<(), FetchFault> {
        let url = "https://plugins.internal/linear.tar.gz";
        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(bytes));
        for entry in archive.entries().expect("entries") {
            let mut entry = entry.expect("entry");
            let path = entry.path().expect("path").into_owned();
            if !is_contained(&path) {
                return Err(FetchFault::UnsafeEntry {
                    url: url.to_owned(),
                    entry: path.to_string_lossy().into_owned(),
                });
            }
            entry.unpack_in(stage).expect("unpack");
        }
        Ok(())
    }

    #[test]
    fn a_tarball_entry_escaping_the_stage_is_refused() {
        let root = tempfile::tempdir().expect("tempdir");

        // The four shapes a hostile archive uses to climb out of where it is unpacked.
        for (label, escape) in [
            ("relative", "../escaped.sh"),
            ("absolute", "/srv/escaped.sh"),
            ("interior", "linear/../../escaped.sh"),
            ("deep", "linear/../../../opt/afkd/escaped.sh"),
        ] {
            let stage = root.path().join(label);
            fs::create_dir_all(&stage).expect("mk stage");
            let bytes = tar_gz(
                &[
                    ("linear/afkd-plugin.toml", "name = \"linear\"\n"),
                    (escape, "#!/bin/sh\necho hi\n"),
                ],
                &[],
            );
            let fault = unpack_bytes(&bytes, &stage)
                .expect_err("an escaping member must refuse the whole archive");
            assert!(
                matches!(fault, FetchFault::UnsafeEntry { .. }),
                "{escape:?} ⇒ {fault}"
            );
            assert!(
                fault.to_string().contains(escape.trim_start_matches('/')),
                "the refusal names the member: {fault}"
            );
        }

        // The negative control: the same archive without the escaping member unpacks.
        let stage = root.path().join("ok");
        fs::create_dir_all(&stage).expect("mk stage");
        let bytes = tar_gz(&[("linear/afkd-plugin.toml", "name = \"linear\"\n")], &[]);
        unpack_bytes(&bytes, &stage).expect("a contained archive unpacks");
        assert!(stage.join("linear/afkd-plugin.toml").is_file());
    }

    #[test]
    fn a_single_top_level_directory_is_unwrapped_and_a_flat_archive_is_not() {
        let root = tempfile::tempdir().expect("tempdir");

        // The shape every forge's archive endpoint serves: one wrapper directory, often
        // carrying the tag in its name.
        let wrapped = root.path().join("wrapped");
        fs::create_dir_all(&wrapped).expect("mk");
        unpack_bytes(
            &tar_gz(
                &[
                    ("linear-0.3.1/afkd-plugin.toml", "name = \"linear\"\n"),
                    ("linear-0.3.1/afkd-linear", "#!/bin/sh\n"),
                ],
                &["linear-0.3.1/"],
            ),
            &wrapped,
        )
        .expect("unpack");
        assert_eq!(archive_root(&wrapped), wrapped.join("linear-0.3.1"));

        // A `tar czf … *` archive: the manifest is at the top and there is no wrapper.
        let flat = root.path().join("flat");
        fs::create_dir_all(&flat).expect("mk");
        unpack_bytes(
            &tar_gz(
                &[
                    ("afkd-plugin.toml", "name = \"linear\"\n"),
                    ("lib/helper.sh", "#!/bin/sh\n"),
                ],
                &[],
            ),
            &flat,
        )
        .expect("unpack");
        assert_eq!(
            archive_root(&flat),
            flat,
            "a top-level manifest beside a directory is not a wrapper"
        );

        // One top-level *file* and nothing else is not a wrapper either.
        let single = root.path().join("single");
        fs::create_dir_all(&single).expect("mk");
        unpack_bytes(&tar_gz(&[("afkd-plugin.toml", "x\n")], &[]), &single).expect("unpack");
        assert_eq!(archive_root(&single), single);
    }

    #[test]
    fn a_body_over_the_cap_is_told_apart_from_a_corrupt_one() {
        // The watch is what keeps `TooLarge` distinguishable once `flate2` has re-worded
        // the inner error, so it is driven over the very error ureq raises.
        let tripped = Arc::new(AtomicBool::new(false));
        let over = io::Error::other(ureq::Error::BodyExceedsLimit(MAX_TARBALL_BYTES));
        let mut watch = CapWatch {
            inner: FailingReader(Some(over)),
            tripped: Arc::clone(&tripped),
            received: 0,
            reported: 0,
            progress: &|_| {},
        };
        let mut sink = Vec::new();
        assert!(io::copy(&mut watch, &mut sink).is_err());
        assert!(
            tripped.load(Ordering::Relaxed),
            "the cap breach is recorded"
        );

        // A short-read archive is NOT over the cap, and must not borrow its sentence.
        let tripped = Arc::new(AtomicBool::new(false));
        let mut watch = CapWatch {
            inner: FailingReader(Some(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "peer disconnected",
            ))),
            tripped: Arc::clone(&tripped),
            received: 0,
            reported: 0,
            progress: &|_| {},
        };
        assert!(io::copy(&mut watch, &mut Vec::new()).is_err());
        assert!(!tripped.load(Ordering::Relaxed));
    }

    /// A reader that yields one error and nothing else.
    struct FailingReader(Option<io::Error>);

    impl io::Read for FailingReader {
        fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
            match self.0.take() {
                Some(err) => Err(err),
                None => Ok(0),
            }
        }
    }

    #[test]
    fn a_failed_clone_is_a_named_fault_and_leaves_the_stage_empty() {
        if !git_available() {
            eprintln!("SKIP: git is not on PATH");
            return;
        }
        let root = tempfile::tempdir().expect("tempdir");
        let stage = root.path().join("work");
        fs::create_dir_all(&stage).expect("mk stage");
        // A `file://` URL at a directory that is not a repository: git refuses it locally
        // and instantly, so this is hermetic on a network-blocked runner.
        let not_a_repo = root.path().join("not-a-repo");
        fs::create_dir_all(&not_a_repo).expect("mk");
        let url = format!("file://{}", not_a_repo.display());

        let groups = ChildProcessGroups::new();
        let fault = clone_into(&url, &stage, &groups).expect_err("cloning a non-repo must fail");
        assert!(
            matches!(fault, FetchFault::Git { .. }),
            "a refusing clone is the Git fault: {fault}"
        );
        let rendered = fault.to_string();
        assert!(
            rendered.contains(&url),
            "the fault names the remote: {rendered}"
        );
        assert!(
            rendered.contains("repository"),
            "the fault carries git's own words: {rendered}"
        );
        assert_eq!(
            fs::read_dir(&stage).expect("read stage").count(),
            0,
            "a refused clone leaves nothing in the stage"
        );
    }

    /// Whether `git` is on `PATH` — the house idiom for a test that needs it (the e2e
    /// suite's `git_available`), so a git-less host skips loudly rather than failing.
    fn git_available() -> bool {
        let groups = ChildProcessGroups::new();
        let spec = SpawnSpec::new("git")
            .arg("--version")
            .stdio(SpawnStdio::PipedCapture);
        wait_bounded(&groups, "fetch-test-git-probe", &spec, CLONE_TIMEOUT)
            .is_ok_and(|out| out.status.success())
    }

    /// Serves `body` once from a loopback port under `status`, with a `Content-Length`, at a
    /// `.tar.gz` URL. Returns the URL and the server thread, which hands back the request
    /// line once the fetch is done.
    fn serve_tarball(status: &str, body: Vec<u8>) -> (String, std::thread::JoinHandle<String>) {
        serve_tarball_at("/linear-0.3.1.tar.gz", status, body)
    }

    /// [`serve_tarball`] at `path`, which may hold the placeholder.
    fn serve_tarball_at(
        path: &str,
        status: &str,
        body: Vec<u8>,
    ) -> (String, std::thread::JoinHandle<String>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let status = status.to_owned();
        let server = std::thread::spawn(move || {
            let Ok((mut socket, _)) = listener.accept() else {
                return String::new();
            };
            let mut request = [0u8; 1024];
            let read = io::Read::read(&mut socket, &mut request).unwrap_or(0);
            {
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/gzip\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(head.as_bytes());
                let _ = socket.write_all(&body);
                let _ = socket.flush();
            }
            let request = String::from_utf8_lossy(&request[..read]);
            request.lines().next().unwrap_or_default().to_owned()
        });
        (format!("http://127.0.0.1:{port}{path}"), server)
    }

    #[test]
    fn a_tarball_fetch_over_a_loopback_server_lands_a_tree_or_names_the_status() {
        // The whole leg, end to end, without a network: a one-shot loopback server hands
        // back a real `.tar.gz` and the fetch streams it into the stage, stepping through
        // its wrapper directory, reporting the total and then the cumulative bytes. A
        // near-incompressible member (printable noise gzips to ~82%) makes the body ~250 KiB,
        // so the 64 KiB report step is crossed several times rather than the count arriving
        // in one final event. A refused GET is a named fault and writes nothing. The fetch
        // goes through no proxy, so an exported `*_PROXY` cannot send it to a host lookup.
        let mut lcg: u32 = 0x2545_f491;
        let noise: String = (0..300 * 1024)
            .map(|_| {
                lcg = lcg.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                char::from(b'!' + ((lcg >> 16) % 94) as u8)
            })
            .collect();
        let archive = tar_gz(
            &[
                ("linear-0.3.1/afkd-plugin.toml", "name = \"linear\"\n"),
                ("linear-0.3.1/afkd-linear", "#!/bin/sh\nexec cat\n"),
                ("linear-0.3.1/assets/ノイズ.bin", &noise),
            ],
            &["linear-0.3.1/"],
        );
        let size = archive.len() as u64;
        assert!(size > 3 * REPORT_STEP, "the body is {size} bytes");
        let groups = ChildProcessGroups::new();
        for (status, body, lands) in [
            ("200 OK", archive, true),
            ("404 Not Found", Vec::new(), false),
        ] {
            let (url, server) = serve_tarball(status, body);
            let root = tempfile::tempdir().expect("tempdir");
            let stage = root.path().join("work");
            fs::create_dir_all(&stage).expect("mk stage");
            let seen = std::cell::RefCell::new(Vec::new());
            let fetched = fetch_into(
                &PluginSource::classify(&url),
                &stage,
                &groups,
                None,
                &|event| {
                    seen.borrow_mut().push(event);
                },
            );
            let _ = server.join();
            assert_eq!(fetched.is_ok(), lands, "{status}");
            match fetched {
                Ok(landed) => {
                    assert_eq!(landed, stage.join("linear-0.3.1"), "{status}");
                    assert!(landed.join("afkd-plugin.toml").is_file());
                    assert!(landed.join("afkd-linear").is_file());
                    let seen = seen.into_inner();
                    assert_eq!(
                        seen.first(),
                        Some(&InstallProgress::Downloading {
                            url: url.clone(),
                            total: Some(size),
                        }),
                        "{seen:?}"
                    );
                    let counts: Vec<u64> = seen[1..]
                        .iter()
                        .map(|event| match event {
                            InstallProgress::Downloaded { bytes } => *bytes,
                            other => panic!("only byte counts follow the header: {other:?}"),
                        })
                        .collect();
                    assert!(
                        counts.len() >= 3,
                        "the step throttles, not silences: {counts:?}"
                    );
                    assert!(
                        counts.windows(2).all(|pair| pair[0] < pair[1]),
                        "{counts:?}"
                    );
                    assert_eq!(
                        counts.last(),
                        Some(&size),
                        "the count ends at the body's size"
                    );
                }
                Err(fault) => {
                    assert!(
                        matches!(fault, FetchFault::Http { status: 404, .. }),
                        "{status}: {fault}"
                    );
                    assert!(fault.to_string().contains("404"), "{fault}");
                    assert_eq!(
                        fs::read_dir(&stage).expect("read stage").count(),
                        0,
                        "a refused GET writes nothing"
                    );
                }
            }
        }
    }

    #[test]
    fn a_platform_url_fetches_this_hosts_archive_and_a_404_names_the_platform() {
        // A compiled plugin publishes one archive per platform behind one templated URL: the
        // GET, and what `Downloading` shows, carry this host's platform; the template is what
        // `recorded` keeps, so `update` asks the same address next time. A 404 there is "no
        // archive for this host", not a broken link; on a plain URL it stays a plain 404.
        let platform = host_platform();
        // The two names the release workflows publish under.
        #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
        assert_eq!(platform, "x86_64-linux");
        #[cfg(all(target_arch = "aarch64", target_os = "linux"))]
        assert_eq!(platform, "aarch64-linux");
        let template = "/releases/download/linear/afkd-linear-{platform}.tar.gz";
        let filled = template.replace(PLATFORM_PLACEHOLDER, &platform);
        let archive = tar_gz(
            &[
                ("afkd-linear/afkd-plugin.toml", "name = \"@acme/linear\"\n"),
                ("afkd-linear/afkd-linear", "\x7fELF…\n"),
                (
                    "afkd-linear/skills/linear/SKILL.md",
                    "---\nname: linear\n---\n",
                ),
            ],
            &["afkd-linear/"],
        );
        let groups = ChildProcessGroups::new();

        let (url, server) = serve_tarball_at(template, "200 OK", archive);
        let source = PluginSource::classify(&url);
        assert!(matches!(source, PluginSource::Tarball(_)), "{source:?}");
        assert_eq!(
            source.recorded().expect("a URL"),
            url,
            "the template is recorded"
        );
        let root = tempfile::tempdir().expect("tempdir");
        let seen = std::cell::RefCell::new(Vec::new());
        let landed = fetch_into(&source, root.path(), &groups, None, &|event| {
            seen.borrow_mut().push(event);
        })
        .expect("this host's archive lands");
        assert_eq!(
            server.join().expect("server"),
            format!("GET {filled} HTTP/1.1")
        );
        assert!(landed.join("skills/linear/SKILL.md").is_file());
        assert!(
            matches!(
                seen.borrow().first(),
                Some(InstallProgress::Downloading { url: shown, .. }) if *shown == url.replace(PLATFORM_PLACEHOLDER, &platform)
            ),
            "{:?}",
            seen.borrow()
        );

        for (path, per_platform) in [(template, true), ("/linear-0.3.1.tar.gz", false)] {
            let (url, server) = serve_tarball_at(path, "404 Not Found", Vec::new());
            let root = tempfile::tempdir().expect("tempdir");
            let fault = fetch_into(
                &PluginSource::classify(&url),
                root.path(),
                &groups,
                None,
                &|_| {},
            )
            .expect_err("a 404 lands nothing");
            let _ = server.join();
            let expanded = url.replace(PLATFORM_PLACEHOLDER, &platform);
            match (per_platform, &fault) {
                (
                    true,
                    FetchFault::NoPlatformArchive {
                        url,
                        platform: named,
                    },
                ) => {
                    assert_eq!((url, named), (&expanded, &platform));
                    assert_eq!(
                        fault.to_string(),
                        format!(
                            "no archive is published for {platform}, this host's platform \
                             (GET {expanded} answered HTTP 404)"
                        )
                    );
                }
                (false, FetchFault::Http { status: 404, url }) => assert_eq!(url, &expanded),
                _ => panic!("{path}: {fault:?}"),
            }
            assert_eq!(fs::read_dir(root.path()).expect("read").count(), 0);
        }
    }

    #[test]
    fn the_fetch_agent_takes_its_proxy_from_the_caller_and_never_the_environment() {
        // The loopback tests' `None` builds an agent with no proxy whatever `*_PROXY` this
        // process inherited, and a caller's proxy, such as production's `try_from_env()`
        // value, reaches the agent unchanged.
        assert_eq!(agent_config(None).proxy(), None);
        let proxy = ureq::Proxy::new("http://proxy.invalid:3128").expect("a proxy URI");
        assert_eq!(agent_config(Some(proxy.clone())).proxy(), Some(&proxy));
    }
}

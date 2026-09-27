//! Getting a plugin's tree onto this host from the source an operator named (ADR-0082 §11).
//!
//! Three legs, one signature: a local directory is copied, a git URL is cloned, and a
//! `.tar.gz` URL is streamed through a decoder into a directory. Each lands a tree in a
//! **caller-owned staging directory** and returns the directory the plugin actually lives
//! in — `stage` itself, or, for the archive shape every forge serves, the single wrapper
//! directory inside it. Nothing here places, validates or records anything: that is
//! [`crate::install`]'s, and keeping the two apart is what lets the guards below
//! (a `..`-bearing tar member, an oversized body, a clone that hangs) be tested over a
//! tempdir with no verb around them.
//!
//! **This module owns afkd's only anonymous binary download and its only `git` spawn
//! outside a worktree.** The HTTP call lives here rather than in `afkd_forge`'s `http`
//! because that module is a JSON-API scaffold — a shared pooled agent keyed for
//! long-lived polling, per-vendor error vocabularies, a URI-eliding mapper protecting
//! credentials — and a one-shot anonymous GET is not that shape. The `git` spawn goes
//! through [`ChildProcessGroups`], the ADR-0008 §7 chokepoint, like every other child
//! this product starts.
//!
//! **An archive is untrusted input.** A tar member may name an absolute path or climb out
//! of the directory it is unpacked into, so every entry is checked *before* it is written
//! and a body is capped while it streams — never buffered and then judged.

use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use afkd_system::{ChildProcessGroups, SpawnSpec, SpawnStdio};

use crate::install::{wait_bounded, Bounded, InstallProgress};

/// How long `git clone` may take before the fetch gives up on it (ADR-0082 §11).
///
/// A bound has to exist: without one an unreachable host wedges `afkd install` with no way
/// for the operator to reach the child's process group, which is the same reason
/// `doctor`'s probes carry theirs. Two minutes covers a shallow clone over a slow link.
pub(crate) const CLONE_TIMEOUT: Duration = Duration::from_secs(120);

/// How long an anonymous GET may spend dialling. Shared with [`crate::pluginindex`]: both
/// are one unauthenticated request at a static file, and two budgets to keep in step would
/// teach an operator nothing the one does not.
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// The whole-call budget for an anonymous GET, measured from the request's start — the
/// only budget that also covers a peer which accepts and then goes silent mid-body. Shared
/// with [`crate::pluginindex`], like [`CONNECT_TIMEOUT`].
pub(crate) const FETCH_TIMEOUT: Duration = Duration::from_secs(120);

/// The most a plugin tarball may weigh. Enforced on the **streamed** reader, so an
/// oversized archive is refused without ever being held in memory. Far above any plausible
/// plugin and far below a memory or disk hazard.
const MAX_TARBALL_BYTES: u64 = 64 * 1024 * 1024;

/// How many tarball bytes pass between two [`InstallProgress::Downloaded`] events, so a
/// fast loopback body does not drown the observer in one event per read.
const REPORT_STEP: u64 = 64 * 1024;

/// The archive extensions that make an `http(s)` URL a tarball rather than a clone.
const TARBALL_SUFFIXES: [&str; 2] = [".tar.gz", ".tgz"];

/// Where a plugin is being installed from, decided from the operator's word alone.
///
/// Classification is **pure over the string** — no host is touched — so the whole grammar
/// is unit-testable, and so a typo is refused by the same fault whatever the network is
/// doing. A bare *name* is resolved through the published index by [`crate::pluginindex`]
/// before it ever reaches here (ADR-0082 §11); this is the primitive that one resolves down
/// to, which is why an index outage never blocks an install someone can spell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PluginSource {
    /// A directory on this host — a checkout the operator already has.
    Path(PathBuf),
    /// A git remote: a `git://`/`ssh://`/`file://` URL, a `git@host:path` scp-form, a URL
    /// ending `.git`, or any other `http(s)` URL (a bare forge URL is a clone, which is
    /// what makes `https://github.com/example/afkd-linear` work).
    Git(String),
    /// An `http(s)` URL ending `.tar.gz` or `.tgz`.
    Tarball(String),
}

impl PluginSource {
    /// Classify `raw`. Total: anything that is not recognisably a URL is a path, which is
    /// what makes `afkd install ./afkd-linear` and `afkd install /srv/plugins/linear` read
    /// the way an operator expects.
    pub(crate) fn classify(raw: &str) -> Self {
        let word = raw.trim();
        let lower = word.to_ascii_lowercase();
        let http = lower.starts_with("http://") || lower.starts_with("https://");
        // Order matters: an archive URL is a tarball even though it is also an `http` URL
        // the clone rule below would otherwise claim.
        if http && TARBALL_SUFFIXES.iter().any(|ext| lower.ends_with(ext)) {
            return PluginSource::Tarball(word.to_string());
        }
        let git_scheme = ["git://", "ssh://", "git+ssh://", "file://"]
            .iter()
            .any(|scheme| lower.starts_with(scheme));
        if git_scheme || lower.ends_with(".git") || is_scp_form(word) || http {
            return PluginSource::Git(word.to_string());
        }
        PluginSource::Path(PathBuf::from(word))
    }

    /// What goes into the installed manifest's `source`, so `update` can re-resolve it
    /// later from an arbitrary working directory.
    ///
    /// A URL is recorded verbatim; a path is **canonicalised to an absolute one**, and a
    /// path that does not resolve to a directory is where an unrecognised word finally
    /// fails — naming exactly what afkd tried to open.
    pub(crate) fn recorded(&self) -> Result<String, FetchFault> {
        match self {
            PluginSource::Path(path) => {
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
            PluginSource::Git(url) | PluginSource::Tarball(url) => Ok(url.clone()),
        }
    }
}

/// Whether `word` is git's scp-like remote form, `user@host:path` — the one remote
/// spelling that carries no scheme at all, and so the one a path would otherwise swallow.
/// A `/` before the colon rules out a relative path that merely contains an `@`.
fn is_scp_form(word: &str) -> bool {
    if word.contains("://") {
        return false;
    }
    match word.split_once(':') {
        Some((head, tail)) => head.contains('@') && !head.contains('/') && !tail.is_empty(),
        None => false,
    }
}

/// Why a fetch did not land a tree.
///
/// Every variant names the source it was working on or the entry it refused: a failed
/// install's whole value is the sentence it leaves behind, and "could not fetch" is not
/// one.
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
    /// `git` itself could not be started — it is not on `PATH`, or not executable.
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
        /// How git worded its exit — its own status, or a signal note.
        status: String,
        /// git's captured stderr, folded to one line.
        stderr: String,
    },
    /// The clone outlived [`CLONE_TIMEOUT`] and its whole process group was ended.
    #[error("git clone of `{url}` did not finish within {}s and was cut short", seconds.as_secs())]
    GitTimedOut {
        /// The remote.
        url: String,
        /// The budget it exceeded.
        seconds: Duration,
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

/// Land `source`'s tree under `stage` and return the directory the plugin lives in.
///
/// Usually that is `stage` itself. A tarball whose only top-level entry is a directory —
/// the shape every `git archive` and every forge's archive endpoint produces — returns
/// that directory instead, so the wrapper is stepped through rather than shuffled on disk.
///
/// `stage` must exist and be empty: the git leg hands it straight to `git clone`, which
/// refuses a directory holding anything.
///
/// `progress` hears which leg ran (`Copying`, `Cloning` or `Downloading`), and the tarball
/// leg's running byte count.
pub(crate) fn fetch_into(
    source: &PluginSource,
    stage: &Path,
    groups: &Arc<ChildProcessGroups>,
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
            // A checkout in the operator's config directory is a surprise and a size cost,
            // and `update` re-resolves the recorded source rather than pulling, so nothing
            // downstream ever wants it.
            let _ = fs::remove_dir_all(stage.join(".git"));
            Ok(stage.to_path_buf())
        }
        PluginSource::Tarball(url) => {
            unpack_tarball(url, stage, progress)?;
            Ok(archive_root(stage))
        }
    }
}

/// Copy the directory `src` onto `dst`, preserving each file's permission bits — a
/// scripting plugin's `exec` is a `+x` script, and a copy that dropped the bit would
/// install a plugin that cannot run.
///
/// The top-level `.git` is **skipped**, for the same reason the clone leg drops its own.
///
/// Deliberately not `afkd_system`'s `copy_dir_all`: that one is `pub(crate)` to its own
/// crate and copies everything, and widening a crate's public API only to then diverge
/// from it on policy is the worse trade. A symlink is resolved and its target copied —
/// afkd never reproduces a stranger's link into the operator's config directory.
///
/// The error carries the offending entry, so a half-copy says which file stopped it.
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

/// `git clone --depth 1` the remote `url` into `stage`, through the spawn chokepoint and
/// under [`CLONE_TIMEOUT`].
///
/// Argv-exec, no shell: the URL is an argument, never a word in a command line, so a
/// remote spelled with a shell metacharacter is a remote and not an injection. The empty
/// [`SandboxStack`] composes to an identity plan — `install` is an operator-typed verb and
/// does not confine the code it was asked to fetch — and routing through the chokepoint
/// anyway is what makes that a stated decision rather than an omission, and what puts the
/// clone in a killable process group.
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
            url: url.to_string(),
            status: exit_note(&output.status),
            stderr: one_line(&String::from_utf8_lossy(&output.stderr)),
        }),
        Err(Bounded::SpawnFailed(reason)) => Err(FetchFault::GitMissing {
            url: url.to_string(),
            reason,
        }),
        Err(Bounded::TimedOut) => Err(FetchFault::GitTimedOut {
            url: url.to_string(),
            seconds: CLONE_TIMEOUT,
        }),
    }
}

/// GET `url` and stream its body through gunzip into `stage`.
///
/// Nothing is buffered: the capped reader feeds the decoder, which feeds the archive
/// walker, which writes each member out. So an archive far over the cap costs one read
/// buffer, and a member that would escape `stage` is refused before any of it is written.
///
/// `progress` hears `Downloading` once the response headers are in — with the length the
/// server stated, if any — and then the running count from the [`CapWatch`].
fn unpack_tarball(
    url: &str,
    stage: &Path,
    progress: &dyn Fn(InstallProgress),
) -> Result<(), FetchFault> {
    let agent = ureq::Agent::config_builder()
        .timeout_connect(Some(CONNECT_TIMEOUT))
        .timeout_global(Some(FETCH_TIMEOUT))
        .build()
        .new_agent();
    let response = agent.get(url).call().map_err(|err| match err {
        ureq::Error::StatusCode(status) => FetchFault::Http {
            url: url.to_string(),
            status,
        },
        ureq::Error::Timeout(_) => FetchFault::HttpTimedOut {
            url: url.to_string(),
            seconds: FETCH_TIMEOUT,
        },
        other => FetchFault::Transport {
            url: url.to_string(),
            reason: other.to_string(),
        },
    })?;

    // Read before `into_body()` consumes the response. ureq answers `None` for a body with
    // no stated length and for one it is decompressing, whose stated length is not the
    // count of bytes this side will read.
    progress(InstallProgress::Downloading {
        url: url.to_string(),
        total: response.body().content_length(),
    });

    // The cap is ureq's, so the bytes never accumulate anywhere. The watch is ours,
    // because `flate2` and `tar` are each free to fold an inner `io::Error` into one of
    // their own — and the fault an operator reads has to say "too large", not "corrupt".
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
    let unpack_fault = |reason: String| match over_cap.load(Ordering::Relaxed) {
        true => FetchFault::TooLarge {
            url: url.to_string(),
            cap: MAX_TARBALL_BYTES,
        },
        false => FetchFault::Unpack {
            url: url.to_string(),
            reason,
        },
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
                url: url.to_string(),
                entry: path.to_string_lossy().into_owned(),
            });
        }
        // `unpack_in` applies tar's own containment rule too, and answers `false` when it
        // declines. Both guards are kept: ours names the member in the fault an operator
        // sees, and tar's is the one that has been read by more eyes than this file.
        let written = entry
            .unpack_in(stage)
            .map_err(|err| unpack_fault(err.to_string()))?;
        if !written {
            return Err(FetchFault::UnsafeEntry {
                url: url.to_string(),
                entry: path.to_string_lossy().into_owned(),
            });
        }
    }
    // `tar` stops at the end-of-archive blocks and never reads the gzip trailer or the
    // record padding, so without this the count would end short of the stated length and a
    // download bar would never fill. The tree is already written: a drain fault changes
    // nothing an operator needs, and the cap and the whole-call budget still bound it.
    let mut watched = archive.into_inner().into_inner();
    let _ = io::copy(&mut watched, &mut io::sink());
    Ok(())
}

/// Whether an archive member's path stays inside the directory it is unpacked into: no
/// leading separator, no drive prefix, and no upward component anywhere along it.
fn is_contained(path: &Path) -> bool {
    path.components()
        .all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
}

/// The directory a freshly unpacked archive's plugin lives in: the single top-level
/// directory when that is all there is (the shape `git archive` and every forge's archive
/// endpoint produce), else `stage` itself.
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

/// A reader that remembers whether the cap underneath it was the thing that failed.
///
/// `flate2` and `tar` both re-word an inner `io::Error`, and ureq signals a breached limit
/// by wrapping [`ureq::Error::BodyExceedsLimit`] in one — so by the time the archive walk
/// gives up, the original is two layers down and may not be recoverable at all. Observing
/// it here, at the one read that can raise it, costs a flag and keeps the fault honest.
///
/// It is also the one read every body byte passes, which is why the download's running
/// count lives here rather than in a second wrapper stacked on top: it reports
/// [`InstallProgress::Downloaded`] each time the count crosses a [`REPORT_STEP`], and once
/// more at the end of the body.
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
fn exit_note(status: &std::process::ExitStatus) -> String {
    use std::os::unix::process::ExitStatusExt;
    match (status.code(), status.signal()) {
        (Some(code), _) => code.to_string(),
        (None, Some(signal)) => format!("signal {signal}"),
        (None, None) => "unknown".to_string(),
    }
}

/// Fold a child's captured output onto one line, so a fault fits the one-sentence contract
/// every message in this crate honours. An empty capture becomes a stated absence rather
/// than a trailing colon.
pub(crate) fn one_line(text: &str) -> String {
    let folded = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("; ");
    match folded.is_empty() {
        true => "it said nothing".to_string(),
        false => folded,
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
        std::fs::write(&file, "name = \"linear\"\n").expect("write");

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
    fn a_local_path_is_recorded_absolute_and_a_url_verbatim() {
        let root = tempfile::tempdir().expect("tempdir");
        let nested = root.path().join("checkouts").join("linear");
        std::fs::create_dir_all(&nested).expect("mk");

        // `update` re-resolves the recorded source from an arbitrary working directory, so
        // a relative spelling has to be canonicalised on the way in.
        let recorded = PluginSource::Path(nested.join("..").join("linear"))
            .recorded()
            .expect("an existing directory resolves");
        assert_eq!(
            recorded,
            std::fs::canonicalize(&nested)
                .expect("canonicalize")
                .to_string_lossy()
        );

        let url = "https://github.com/example/afkd-linear";
        assert_eq!(
            PluginSource::classify(url).recorded().expect("a url"),
            url,
            "a URL is recorded exactly as typed"
        );
    }

    #[test]
    fn copy_tree_drops_dot_git_and_keeps_exec_bits() {
        let root = tempfile::tempdir().expect("tempdir");
        let src = root.path().join("src");
        let nested = src.join("lib").join("skills");
        std::fs::create_dir_all(&nested).expect("mk nested");
        std::fs::create_dir_all(src.join(".git").join("objects")).expect("mk .git");
        std::fs::write(src.join(".git").join("HEAD"), "ref: refs/heads/main\n").expect("HEAD");

        std::fs::write(src.join("afkd-plugin.toml"), "name = \"linear\"\n").expect("manifest");
        let exec = src.join("afkd-linear");
        std::fs::write(&exec, "#!/bin/sh\nexec cat\n").expect("exec");
        std::fs::set_permissions(&exec, std::fs::Permissions::from_mode(0o755)).expect("+x");
        // A nested `.git` is a real directory name inside a plugin's own tree (a vendored
        // fixture); only the TOP-level one is the checkout being dropped.
        std::fs::create_dir_all(nested.join(".git")).expect("mk nested .git");
        std::fs::write(nested.join(".git").join("keep"), "kept\n").expect("keep");
        // A unicode filename, because a plugin's tree is a stranger's tree.
        std::fs::write(nested.join("説明書.md"), "# 説明\n").expect("cjk file");

        let dst = root.path().join("stage");
        copy_tree(&src, &dst).expect("copy");

        assert!(!dst.join(".git").exists(), "the top-level .git is dropped");
        assert!(dst.join("afkd-plugin.toml").is_file());
        assert!(
            dst.join("lib/skills/.git/keep").is_file(),
            "a nested .git is part of the plugin's own tree"
        );
        assert_eq!(
            std::fs::read_to_string(dst.join("lib/skills/説明書.md")).expect("read cjk"),
            "# 説明\n"
        );
        let mode = std::fs::metadata(dst.join("afkd-linear"))
            .expect("stat exec")
            .permissions()
            .mode();
        assert_eq!(
            mode & 0o111,
            0o111,
            "the exec bit survives the copy: {mode:o}"
        );
    }

    /// Build a `.tar.gz` in memory from `(path, body)` pairs, plus optional explicit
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
            builder
                .append(&header, std::io::empty())
                .expect("append dir");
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

    /// Write `name` straight into a GNU header's 100-byte name field.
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

    /// Walk `bytes` through exactly the guard `unpack_tarball` applies, without a server —
    /// the entry check and the write are the part under test; the transport is not.
    fn unpack_bytes(bytes: &[u8], stage: &Path) -> Result<(), FetchFault> {
        let url = "https://plugins.internal/linear.tar.gz";
        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(bytes));
        for entry in archive.entries().expect("entries") {
            let mut entry = entry.expect("entry");
            let path = entry.path().expect("path").into_owned();
            if !is_contained(&path) {
                return Err(FetchFault::UnsafeEntry {
                    url: url.to_string(),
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
            std::fs::create_dir_all(&stage).expect("mk stage");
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
        std::fs::create_dir_all(&stage).expect("mk stage");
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
        std::fs::create_dir_all(&wrapped).expect("mk");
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
        std::fs::create_dir_all(&flat).expect("mk");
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
        std::fs::create_dir_all(&single).expect("mk");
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
    fn one_line_folds_a_multi_line_capture_and_says_so_when_there_is_none() {
        let stderr = "fatal: could not read Username for 'https://github.com'\n\
                      terminal prompts disabled\n\n";
        assert_eq!(
            one_line(stderr),
            "fatal: could not read Username for 'https://github.com'; terminal prompts disabled"
        );
        assert_eq!(one_line("   \n\n"), "it said nothing");
    }

    #[test]
    fn a_failed_clone_is_a_named_fault_and_leaves_the_stage_empty() {
        if !git_available() {
            eprintln!("SKIP: git is not on PATH");
            return;
        }
        let root = tempfile::tempdir().expect("tempdir");
        let stage = root.path().join("work");
        std::fs::create_dir_all(&stage).expect("mk stage");
        // A `file://` URL at a directory that is not a repository: git refuses it locally
        // and instantly, so this is hermetic on a network-blocked runner.
        let not_a_repo = root.path().join("not-a-repo");
        std::fs::create_dir_all(&not_a_repo).expect("mk");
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
            std::fs::read_dir(&stage).expect("read stage").count(),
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
            .map(|out| out.status.success())
            .unwrap_or(false)
    }

    /// Serve `body` once from a loopback port, with a `Content-Length`, at a `.tar.gz` URL.
    /// Returns the URL and the server thread to join once the fetch is done.
    fn serve_tarball(body: Vec<u8>) -> (String, std::thread::JoinHandle<()>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let server = std::thread::spawn(move || {
            if let Ok((mut socket, _)) = listener.accept() {
                let mut sink = [0u8; 1024];
                let _ = io::Read::read(&mut socket, &mut sink);
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/gzip\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(head.as_bytes());
                let _ = socket.write_all(&body);
                let _ = socket.flush();
            }
        });
        (
            format!("http://127.0.0.1:{port}/linear-0.3.1.tar.gz"),
            server,
        )
    }

    #[test]
    fn a_tarball_fetch_lands_a_tree_over_a_loopback_server() {
        // The whole leg, end to end, without a network: a one-shot loopback server hands
        // back a real `.tar.gz` and the fetch streams it into the stage.
        let archive = tar_gz(
            &[
                ("linear-0.3.1/afkd-plugin.toml", "name = \"linear\"\n"),
                ("linear-0.3.1/afkd-linear", "#!/bin/sh\nexec cat\n"),
            ],
            &["linear-0.3.1/"],
        );
        let (url, server) = serve_tarball(archive);

        let root = tempfile::tempdir().expect("tempdir");
        let stage = root.path().join("work");
        std::fs::create_dir_all(&stage).expect("mk stage");
        let groups = ChildProcessGroups::new();
        let landed =
            fetch_into(&PluginSource::classify(&url), &stage, &groups, &|_| {}).expect("fetch");
        let _ = server.join();

        assert_eq!(
            landed,
            stage.join("linear-0.3.1"),
            "the wrapper is stepped through"
        );
        assert!(landed.join("afkd-plugin.toml").is_file());
        assert!(landed.join("afkd-linear").is_file());
    }

    #[test]
    fn a_tarball_url_answering_a_status_is_a_named_fault() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let server = std::thread::spawn(move || {
            if let Ok((mut socket, _)) = listener.accept() {
                let mut sink = [0u8; 1024];
                let _ = io::Read::read(&mut socket, &mut sink);
                let _ = socket.write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                let _ = socket.flush();
            }
        });

        let root = tempfile::tempdir().expect("tempdir");
        let stage = root.path().join("work");
        std::fs::create_dir_all(&stage).expect("mk stage");
        let url = format!("http://127.0.0.1:{port}/gone.tar.gz");
        let groups = ChildProcessGroups::new();
        let fault = fetch_into(&PluginSource::classify(&url), &stage, &groups, &|_| {})
            .expect_err("404 fails");
        let _ = server.join();

        assert!(
            matches!(fault, FetchFault::Http { status: 404, .. }),
            "{fault}"
        );
        assert!(fault.to_string().contains("404"), "{fault}");
        assert_eq!(
            std::fs::read_dir(&stage).expect("read stage").count(),
            0,
            "a refused GET writes nothing"
        );
    }

    #[test]
    fn a_tarball_fetch_reports_its_total_then_cumulative_bytes() {
        // A near-incompressible member (printable noise gzips to ~82%), so the served body
        // is ~250 KiB and the 64 KiB step is crossed several times rather than the count
        // arriving in one final event.
        let mut state: u32 = 0x2545_f491;
        let noise: String = (0..300 * 1024)
            .map(|_| {
                state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                char::from(b'!' + ((state >> 16) % 94) as u8)
            })
            .collect();
        let archive = tar_gz(
            &[
                ("linear-0.3.1/afkd-plugin.toml", "name = \"linear\"\n"),
                ("linear-0.3.1/assets/ノイズ.bin", &noise),
            ],
            &["linear-0.3.1/"],
        );
        let size = archive.len() as u64;
        assert!(size > 3 * REPORT_STEP, "the body is {size} bytes");
        let (url, server) = serve_tarball(archive);

        let root = tempfile::tempdir().expect("tempdir");
        let stage = root.path().join("work");
        std::fs::create_dir_all(&stage).expect("mk stage");
        let groups = ChildProcessGroups::new();
        let seen = std::cell::RefCell::new(Vec::new());
        fetch_into(&PluginSource::classify(&url), &stage, &groups, &|event| {
            seen.borrow_mut().push(event)
        })
        .expect("fetch");
        let _ = server.join();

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
            "the count is cumulative: {counts:?}"
        );
        assert_eq!(
            counts.last(),
            Some(&size),
            "the count ends at the body's size"
        );
    }
}

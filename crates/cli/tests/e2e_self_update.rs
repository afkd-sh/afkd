//! End-to-end `afkd_app::self_update` against release files served on loopback, the way
//! `AFKD_RELEASES_URL` points it at a folder of them: real files in a temp dir, real
//! requests, and a real daemon whose binary is replaced while it runs.
//!
//! The update replaces the pair, `afk` and `afkd`, so every case serves both. The installed
//! "binaries" outside the daemon cases are `#!/bin/sh` scripts that print a version line,
//! so the update runs them as it runs a release binary, and every one is planted with
//! [`write_executable`] so no descriptor of this process is open on it. The server records
//! each request's path, so a case can say which files were fetched, or that nothing was.

use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use afkd_app::{
    ask_to_restart, self_update, Build, Channel, CopyKind, Done, Request, RunningCopy,
    SelfUpdateFault,
};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

use crate::common::*;

/// The version line the installed binary reports in every case.
const OLD_VERSION: &str = "0.2.597 (nightly 1c0ffee1c0ffee1c0ffee1c0ffee1c0ffee1c0ff)";

/// The version line the served script prints.
const NEW_VERSION: &str = "0.2.598 (nightly d6dc0f4e8a1b2c3d4e5f60718293a4b5c6d7e8f9)";

/// A version line other than the two above, for a served pair that disagrees.
const OTHER_VERSION: &str = "0.2.599 (nightly 0123456789abcdef0123456789abcdef01234567)";

/// The prefix of the update's temp files, which no case may leave behind.
const TEMP_PREFIX: &str = ".afkd-self-update-";

/// Where the nightly's files are served, under the base.
const NIGHTLY: &str = "/download/nightly";

/// Where the newest stable release's files are served, under the base.
const STABLE: &str = "/latest/download";

/// This machine's `afk` release binary, as the release workflow names it.
fn afk_asset() -> String {
    format!("afk-{}-linux", std::env::consts::ARCH)
}

/// This machine's `afkd` release binary, as the release workflow names it.
fn afkd_asset() -> String {
    format!("afkd-{}-linux", std::env::consts::ARCH)
}

/// The other platform's pair of release binaries, which `SHA256SUMS` lists beside this
/// one's.
fn other_assets() -> [&'static str; 2] {
    if std::env::consts::ARCH == "aarch64" {
        ["afk-x86_64-linux", "afkd-x86_64-linux"]
    } else {
        ["afk-aarch64-linux", "afkd-aarch64-linux"]
    }
}

/// The SHA-256 of `bytes` in lowercase hex, as `sha256sum` prints it.
fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// A `SHA256SUMS` listing `entries`, in the format `tools/release` writes.
fn sums(entries: &[(&str, &str)]) -> Vec<u8> {
    entries
        .iter()
        .fold(String::new(), |mut out, (sum, name)| {
            let _ = writeln!(out, "{sum}  {name}");
            out
        })
        .into_bytes()
}

/// A script that prints `version` for `--version`, the stand-in for a release binary.
fn script(version: &str) -> Vec<u8> {
    format!("#!/bin/sh\necho '{version}'\n").into_bytes()
}

/// Like [`script`], with a comment that makes its bytes, and so its sum, differ from the
/// `afk` script of the same version.
fn afkd_script(version: &str) -> Vec<u8> {
    let mut body = script(version);
    body.extend_from_slice(b"# afkd\n");
    body
}

/// A `SHA256SUMS` listing this machine's pair for the two bodies and the other platform's
/// pair, the four lines `tools/release` writes.
fn pair_sums(cli_body: &[u8], daemon_body: &[u8]) -> Vec<u8> {
    let [other_cli, other_daemon] = other_assets();
    sums(&[
        (&sha256(cli_body), &afk_asset()),
        (&sha256(daemon_body), &afkd_asset()),
        (&"e".repeat(64), other_cli),
        (&"f".repeat(64), other_daemon),
    ])
}

/// A loopback that serves release files by path, answers 404 for any other, and records the
/// path of every request.
struct Releases {
    base: String,
    port: u16,
    paths: Arc<Mutex<Vec<String>>>,
    shutdown: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Releases {
    /// Serves each `(path, body)` of `files` from `127.0.0.1:0`.
    fn serve(files: Vec<(String, Vec<u8>)>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind the release server");
        let port = listener.local_addr().expect("its address").port();
        let files: Arc<Vec<(String, Vec<u8>)>> = Arc::new(files);
        let paths = Arc::new(Mutex::new(Vec::new()));
        let shutdown = Arc::new(AtomicBool::new(false));
        let (seen, stop) = (Arc::clone(&paths), Arc::clone(&shutdown));
        let handle = std::thread::spawn(move || {
            for conn in listener.incoming() {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(stream) = conn else { continue };
                let (files, seen) = (Arc::clone(&files), Arc::clone(&seen));
                std::thread::spawn(move || answer(stream, &files, &seen));
            }
        });
        Self {
            base: format!("http://127.0.0.1:{port}"),
            port,
            paths,
            shutdown,
            handle: Some(handle),
        }
    }

    /// Serves the two bodies as this machine's pair under `dir`, with a `SHA256SUMS` that
    /// lists their sums and the other platform's pair.
    fn release(dir: &str, cli_body: &[u8], daemon_body: &[u8]) -> Self {
        Self::serve(vec![
            (
                format!("{dir}/SHA256SUMS"),
                pair_sums(cli_body, daemon_body),
            ),
            (format!("{dir}/{}", afk_asset()), cli_body.to_vec()),
            (format!("{dir}/{}", afkd_asset()), daemon_body.to_vec()),
        ])
    }

    /// The paths requested so far, in order.
    fn paths(&self) -> Vec<String> {
        self.paths
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl Drop for Releases {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        // Wake the blocked `accept`, so the loop reads the flag.
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Reads one request off `stream`, records its path and answers it from `files`.
fn answer(mut stream: TcpStream, files: &[(String, Vec<u8>)], seen: &Mutex<Vec<String>>) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone the connection"));
    let mut start = String::new();
    if reader.read_line(&mut start).is_err() || start.is_empty() {
        return;
    }
    let path = start.split(' ').nth(1).unwrap_or_default().to_owned();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).is_err() || line.trim_end().is_empty() {
            break;
        }
    }
    let body = files
        .iter()
        .find(|(served, _)| *served == path)
        .map(|(_, body)| body.as_slice());
    seen.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(path);
    let (status, body) = match body {
        Some(body) => ("200 OK", body),
        None => ("404 Not Found", &b""[..]),
    };
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nContent-Type: application/octet-stream\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

/// An installed pair: `<root>/bin/afk` and `<root>/bin/afkd`, scripts printing
/// [`OLD_VERSION`]. The root has its symlinks resolved, as `current_exe` reads the path.
struct Install {
    _dir: TempDir,
    afk: PathBuf,
    afkd: PathBuf,
}

impl Install {
    fn new() -> Self {
        let install = Self::without_afkd();
        write_executable(&install.afkd, afkd_script(OLD_VERSION));
        install
    }

    /// An install holding only `afk`: `afkd` is the path where it would be.
    fn without_afkd() -> Self {
        let dir = TempDir::new().expect("the install's dir");
        let root = dir
            .path()
            .canonicalize()
            .expect("resolve the install's dir");
        let bin = root.join("bin");
        std::fs::create_dir(&bin).expect("mk its bin dir");
        let afk = bin.join("afk");
        write_executable(&afk, script(OLD_VERSION));
        let daemon = bin.join("afkd");
        Self {
            _dir: dir,
            afk,
            afkd: daemon,
        }
    }

    fn bin(&self) -> &Path {
        self.afk.parent().expect("the binary has a dir")
    }

    /// The installed `afk` and `afkd` bodies.
    fn bodies(&self) -> (Vec<u8>, Vec<u8>) {
        (
            std::fs::read(&self.afk).expect("read the installed afk"),
            std::fs::read(&self.afkd).expect("read the installed afkd"),
        )
    }

    /// The update's temp files left beside the binary.
    fn temps(&self) -> Vec<String> {
        std::fs::read_dir(self.bin())
            .expect("list the bin dir")
            .map(|entry| entry.expect("a bin dir entry").file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .filter(|name| name.starts_with(TEMP_PREFIX))
            .collect()
    }

    /// The request a release binary of `build` makes against `releases`.
    fn request(&self, build: Build, channel: Option<Channel>, releases: &Releases) -> Request {
        Request {
            afk: self.afk.clone(),
            afkd: self.afkd.clone(),
            build,
            channel,
            releases: Some(releases.base.clone()),
            version: OLD_VERSION.to_owned(),
            proxy: None,
        }
    }
}

/// Runs the update, returning its end and every URL it said it was downloading.
fn update(req: &Request) -> (Result<Done, SelfUpdateFault>, Vec<String>) {
    let downloading = Mutex::new(Vec::new());
    let done = self_update(req, &|url: &str| {
        downloading
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(url.to_owned());
    });
    let said = downloading
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner);
    (done, said)
}

/// The paths a whole update of `channel_dir` requests, in order: `SHA256SUMS`, `afk`, then
/// `afkd`.
fn release_paths(channel_dir: &str) -> Vec<String> {
    vec![
        format!("{channel_dir}/SHA256SUMS"),
        format!("{channel_dir}/{}", afk_asset()),
        format!("{channel_dir}/{}", afkd_asset()),
    ]
}

/// The mode bits of the file at `path`.
fn mode_of(path: &Path) -> u32 {
    std::fs::metadata(path)
        .expect("stat the file")
        .permissions()
        .mode()
        & 0o777
}

#[test]
fn a_nightly_updates_to_the_newest_nightly() {
    let install = Install::new();
    let (new_afk, new_afkd) = (script(NEW_VERSION), afkd_script(NEW_VERSION));
    let releases = Releases::release(NIGHTLY, &new_afk, &new_afkd);
    let req = install.request(Build::Release(Channel::Nightly), None, &releases);

    let (done, downloading) = update(&req);

    assert_eq!(
        done.unwrap(),
        Done::Updated {
            afk: install.afk.clone(),
            afkd: install.afkd.clone(),
            channel: Channel::Nightly,
            from: OLD_VERSION.to_owned(),
            to: NEW_VERSION.to_owned(),
            copies: Vec::new(),
        },
        "the nightly pair is replaced by the newest nightly pair"
    );
    assert_eq!(
        install.bodies(),
        (new_afk, new_afkd),
        "each installed binary is the served one"
    );
    for exe in [&install.afk, &install.afkd] {
        assert_eq!(
            mode_of(exe),
            0o755,
            "{} is executable by all",
            exe.display()
        );
    }
    assert_eq!(
        install.temps(),
        Vec::<String>::new(),
        "no temp file is left"
    );
    assert_eq!(
        releases.paths(),
        release_paths(NIGHTLY),
        "SHA256SUMS, afk then afkd, all the nightly's"
    );
    assert_eq!(
        downloading,
        vec![
            format!("{}{NIGHTLY}/{}", releases.base, afk_asset()),
            format!("{}{NIGHTLY}/{}", releases.base, afkd_asset()),
        ],
        "each binary's URL is announced before it is fetched, afk first"
    );
}

#[test]
fn a_stable_binary_follows_the_latest_stable() {
    let install = Install::new();
    let (new_afk, new_afkd) = (script(NEW_VERSION), afkd_script(NEW_VERSION));
    let releases = Releases::release(STABLE, &new_afk, &new_afkd);
    let req = install.request(Build::Release(Channel::Stable), None, &releases);

    let (done, downloading) = update(&req);

    assert!(
        matches!(
            done,
            Ok(Done::Updated {
                channel: Channel::Stable,
                ..
            })
        ),
        "a stable binary updates on the stable channel, got {done:?}"
    );
    assert_eq!(install.bodies(), (new_afk, new_afkd), "both are replaced");
    assert_eq!(downloading.len(), 2, "two URLs are announced");
    assert_eq!(
        releases.paths(),
        release_paths(STABLE),
        "only the latest stable release is read"
    );
}

#[test]
fn a_flag_moves_the_binary_to_the_other_channel() {
    for (built, asked, dir) in [
        (Channel::Stable, Channel::Nightly, NIGHTLY),
        (Channel::Nightly, Channel::Stable, STABLE),
    ] {
        let install = Install::new();
        let (new_afk, new_afkd) = (script(NEW_VERSION), afkd_script(NEW_VERSION));
        let releases = Releases::release(dir, &new_afk, &new_afkd);
        let req = install.request(Build::Release(built), Some(asked), &releases);

        let (done, downloading) = update(&req);

        assert!(
            matches!(&done, Ok(Done::Updated { channel, .. }) if *channel == asked),
            "a {built} binary asked for {asked} moves to it, got {done:?}"
        );
        assert_eq!(
            install.bodies(),
            (new_afk, new_afkd),
            "a {built} binary asked for {asked} has both files replaced"
        );
        assert_eq!(
            downloading.len(),
            2,
            "a {built} binary asked for {asked} announces two URLs"
        );
        assert_eq!(
            releases.paths(),
            release_paths(dir),
            "a {built} binary asked for {asked} reads only {asked}'s files"
        );
    }
}

#[test]
fn the_newest_binary_is_left_alone() {
    let install = Install::new();
    let installed = install.bodies();
    let inodes = [&install.afk, &install.afkd].map(|exe| std::fs::metadata(exe).unwrap().ino());
    let releases = Releases::release(NIGHTLY, &installed.0, &installed.1);
    let req = install.request(Build::Release(Channel::Nightly), None, &releases);

    let (done, downloading) = update(&req);

    assert_eq!(
        done.unwrap(),
        Done::Newest {
            channel: Channel::Nightly,
            version: OLD_VERSION.to_owned(),
        },
        "both installed binaries hash to their listed sums"
    );
    assert_eq!(
        releases.paths(),
        vec![format!("{NIGHTLY}/SHA256SUMS")],
        "only SHA256SUMS is fetched"
    );
    assert!(
        downloading.is_empty(),
        "nothing is announced: {downloading:?}"
    );
    assert_eq!(
        [&install.afk, &install.afkd].map(|exe| std::fs::metadata(exe).unwrap().ino()),
        inodes,
        "the installed files are the same ones"
    );
    assert_eq!(install.bodies(), installed, "and unchanged");
    assert_eq!(
        install.temps(),
        Vec::<String>::new(),
        "the write probe's temp file is gone"
    );
}

#[test]
fn a_tampered_checksum_replaces_nothing() {
    let install = Install::new();
    let installed = install.bodies();
    let (served_afk, served_afkd) = (script(NEW_VERSION), afkd_script(NEW_VERSION));
    let listed = "0123456789abcdef".repeat(4);
    let releases = Releases::serve(vec![
        (
            format!("{NIGHTLY}/SHA256SUMS"),
            sums(&[
                (&sha256(&served_afk), &afk_asset()),
                (&listed, &afkd_asset()),
            ]),
        ),
        (format!("{NIGHTLY}/{}", afk_asset()), served_afk),
        (format!("{NIGHTLY}/{}", afkd_asset()), served_afkd.clone()),
    ]);
    let req = install.request(Build::Release(Channel::Nightly), None, &releases);

    let (done, _) = update(&req);

    let fault = done.unwrap_err();
    assert!(
        matches!(
            &fault,
            SelfUpdateFault::Mismatch { url, expected, got }
                if url.ends_with(&format!("/{}", afkd_asset()))
                    && *expected == listed
                    && *got == sha256(&served_afkd)
        ),
        "afkd's download differs from its listed sum, got {fault:?}"
    );
    let said = fault.to_string();
    assert!(
        said.contains(&listed) && said.contains(&sha256(&served_afkd)),
        "the fault names both sums: {said}"
    );
    assert!(said.contains("nothing was replaced"), "and says so: {said}");
    assert_eq!(
        install.bodies(),
        installed,
        "neither installed binary is touched"
    );
    assert_eq!(
        install.temps(),
        Vec::<String>::new(),
        "no temp file is left"
    );
}

#[test]
fn no_stable_release_yet_points_at_the_nightly() {
    let install = Install::new();
    let releases = Releases::serve(Vec::new());
    let req = install.request(Build::Release(Channel::Stable), None, &releases);

    let (done, _) = update(&req);

    let fault = done.unwrap_err();
    assert!(
        matches!(fault, SelfUpdateFault::NoStable { .. }),
        "a 404 for the stable SHA256SUMS: no stable release, got {fault:?}"
    );
    assert!(
        fault.to_string().contains("afk self-update --nightly"),
        "the fault names the way to the nightly: {fault}"
    );
    assert_eq!(
        install.temps(),
        Vec::<String>::new(),
        "no temp file is left"
    );
}

#[test]
fn an_unlisted_platform_is_a_plain_fault() {
    let install = Install::new();
    let [other_afk, other_afkd] = other_assets();
    let releases = Releases::serve(vec![(
        format!("{NIGHTLY}/SHA256SUMS"),
        sums(&[(&"e".repeat(64), other_afk), (&"f".repeat(64), other_afkd)]),
    )]);
    let req = install.request(Build::Release(Channel::Nightly), None, &releases);

    let (done, _) = update(&req);

    let fault = done.unwrap_err();
    assert!(
        matches!(&fault, SelfUpdateFault::NotListed { asset: listed, .. } if *listed == afk_asset()),
        "SHA256SUMS lists only the other platform, so afk is the first missing, got {fault:?}"
    );
    assert_eq!(
        releases.paths(),
        vec![format!("{NIGHTLY}/SHA256SUMS")],
        "no binary is fetched"
    );
}

#[test]
fn a_sums_file_missing_one_of_the_pair_names_it() {
    for (listed, missing) in [(afk_asset(), afkd_asset()), (afkd_asset(), afk_asset())] {
        let install = Install::new();
        let installed = install.bodies();
        let releases = Releases::serve(vec![(
            format!("{NIGHTLY}/SHA256SUMS"),
            sums(&[(&"a".repeat(64), &listed)]),
        )]);
        let req = install.request(Build::Release(Channel::Nightly), None, &releases);

        let (done, downloading) = update(&req);

        let fault = done.unwrap_err();
        assert!(
            matches!(&fault, SelfUpdateFault::NotListed { asset, .. } if *asset == missing),
            "SHA256SUMS lists only {listed}, so {missing} is named, got {fault:?}"
        );
        assert!(
            fault.to_string().contains(&missing),
            "the message names {missing}: {fault}"
        );
        assert_eq!(
            releases.paths(),
            vec![format!("{NIGHTLY}/SHA256SUMS")],
            "no binary is fetched when only {listed} is listed"
        );
        assert!(downloading.is_empty(), "nothing is announced");
        assert_eq!(install.bodies(), installed, "nothing is replaced");
        assert_eq!(
            install.temps(),
            Vec::<String>::new(),
            "no temp file is left"
        );
    }
}

#[test]
fn a_source_build_is_refused_before_any_request() {
    let install = Install::new();
    let installed = install.bodies();
    let releases = Releases::release(NIGHTLY, &script(NEW_VERSION), &afkd_script(NEW_VERSION));
    let mut req = install.request(Build::Source, None, &releases);

    let (done, _) = update(&req);
    let fault = done.unwrap_err();
    assert!(
        matches!(fault, SelfUpdateFault::SourceBuild),
        "a source build is refused, got {fault:?}"
    );
    assert!(
        fault.to_string().contains("cargo xtask install"),
        "and told how it is updated: {fault}"
    );

    // A bad AFKD_RELEASES_URL does not hide that the build is a source build.
    req.releases = Some("ftp://x".to_owned());
    let (done, _) = update(&req);
    assert!(
        matches!(done, Err(SelfUpdateFault::SourceBuild)),
        "the source refusal wins over the URL fault, got {done:?}"
    );

    assert_eq!(releases.paths(), Vec::<String>::new(), "no request is made");
    assert_eq!(
        install.bodies(),
        installed,
        "the installed binaries are untouched"
    );
    assert_eq!(
        install.temps(),
        Vec::<String>::new(),
        "no temp file is made"
    );
}

#[test]
fn a_package_managed_binary_is_refused_before_any_request() {
    let releases = Releases::release(NIGHTLY, &script(NEW_VERSION), &afkd_script(NEW_VERSION));
    let req = Request {
        afk: PathBuf::from("/usr/bin/afk"),
        afkd: PathBuf::from("/usr/bin/afkd"),
        build: Build::Release(Channel::Stable),
        channel: None,
        releases: Some(releases.base.clone()),
        version: OLD_VERSION.to_owned(),
        proxy: None,
    };

    let (done, _) = update(&req);

    let fault = done.unwrap_err();
    assert!(
        matches!(
            fault,
            SelfUpdateFault::PackageManaged {
                dir: "/usr/bin",
                ..
            }
        ),
        "a binary in /usr/bin is the package manager's, got {fault:?}"
    );
    assert!(
        fault.to_string().contains("package manager"),
        "the fault says whose it is: {fault}"
    );
    assert_eq!(releases.paths(), Vec::<String>::new(), "no request is made");
}

#[test]
fn an_afkd_in_a_package_managers_directory_is_refused_too() {
    let install = Install::new();
    let releases = Releases::release(NIGHTLY, &script(NEW_VERSION), &afkd_script(NEW_VERSION));
    let mut req = install.request(Build::Release(Channel::Nightly), None, &releases);
    req.afkd = PathBuf::from("/usr/bin/afkd");

    let (done, _) = update(&req);

    let fault = done.unwrap_err();
    assert!(
        matches!(
            &fault,
            SelfUpdateFault::PackageManaged { exe, dir: "/usr/bin" } if exe == &req.afkd
        ),
        "a package-managed afkd is refused though afk is not, got {fault:?}"
    );
    assert_eq!(releases.paths(), Vec::<String>::new(), "no request is made");
    assert_eq!(
        install.temps(),
        Vec::<String>::new(),
        "no temp file is made"
    );
}

#[test]
fn an_unwritable_install_is_refused_before_any_request() {
    // SAFETY: `geteuid` takes no argument and cannot fail.
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("SKIP: root writes a 0555 directory, so it cannot be made unwritable");
        return;
    }
    let install = Install::new();
    let installed = install.bodies();
    // The install is also the newest, so only the refusal can stop the update.
    let releases = Releases::release(NIGHTLY, &installed.0, &installed.1);
    let req = install.request(Build::Release(Channel::Nightly), None, &releases);
    let mode = |bits| std::fs::Permissions::from_mode(bits);
    std::fs::set_permissions(install.bin(), mode(0o555)).unwrap();

    let (done, _) = update(&req);

    std::fs::set_permissions(install.bin(), mode(0o755)).unwrap();
    let fault = done.unwrap_err();
    assert!(
        matches!(&fault, SelfUpdateFault::Write { dir, .. } if dir == install.bin()),
        "an unwritable dir is refused, not reported newest, got {fault:?}"
    );
    assert!(
        fault
            .to_string()
            .contains(&install.bin().display().to_string()),
        "the fault names the dir: {fault}"
    );
    assert_eq!(releases.paths(), Vec::<String>::new(), "no request is made");
    assert_eq!(
        install.bodies(),
        installed,
        "the installed binaries are untouched"
    );
}

#[test]
fn a_bad_releases_url_is_refused_before_any_request() {
    let install = Install::new();
    let releases = Releases::serve(Vec::new());
    let mut req = install.request(Build::Release(Channel::Nightly), None, &releases);
    req.releases = Some("ftp://releases.example/afkd".to_owned());

    let (done, _) = update(&req);

    let fault = done.unwrap_err();
    assert!(
        matches!(&fault, SelfUpdateFault::ReleasesUrl { value } if value == "ftp://releases.example/afkd"),
        "a non-http base is refused, got {fault:?}"
    );
    assert_eq!(
        install.temps(),
        Vec::<String>::new(),
        "no temp file is made"
    );
}

#[test]
fn a_download_that_does_not_run_replaces_nothing() {
    let install = Install::new();
    let installed = install.bodies();
    let releases = Releases::release(NIGHTLY, b"\x00\x01", b"\x00\x02");
    let req = install.request(Build::Release(Channel::Nightly), None, &releases);

    let (done, _) = update(&req);

    let fault = done.unwrap_err();
    assert!(
        matches!(&fault, SelfUpdateFault::DoesNotRun { url, .. } if url.ends_with(&afk_asset())),
        "a matching download that is no program does not run, naming afk's URL, got {fault:?}"
    );
    assert!(
        fault.to_string().contains(&afk_asset()),
        "the fault names the download that failed: {fault}"
    );
    assert!(
        fault.to_string().contains("nothing was replaced"),
        "the fault says nothing changed: {fault}"
    );
    assert_eq!(
        install.bodies(),
        installed,
        "the installed binaries are untouched"
    );
    assert_eq!(
        install.temps(),
        Vec::<String>::new(),
        "no temp file is left"
    );
}

#[test]
fn a_missing_afkd_is_installed_next_to_afk() {
    let install = Install::without_afkd();
    // `afk` is already the release's, so only the missing `afkd` makes the pair differ.
    let cli_body = std::fs::read(&install.afk).unwrap();
    let daemon_body = afkd_script(OLD_VERSION);
    let releases = Releases::release(NIGHTLY, &cli_body, &daemon_body);
    let req = install.request(Build::Release(Channel::Nightly), None, &releases);

    let (done, downloading) = update(&req);

    assert_eq!(
        done.unwrap(),
        Done::Updated {
            afk: install.afk.clone(),
            afkd: install.afkd.clone(),
            channel: Channel::Nightly,
            from: OLD_VERSION.to_owned(),
            to: OLD_VERSION.to_owned(),
            copies: Vec::new(),
        },
        "a missing afkd is different, not newest"
    );
    assert_eq!(
        std::fs::read(&install.afkd).unwrap(),
        daemon_body,
        "afkd is installed beside afk"
    );
    assert_eq!(mode_of(&install.afkd), 0o755, "and is executable by all");
    assert_eq!(
        std::fs::read(&install.afk).unwrap(),
        cli_body,
        "afk holds the served bytes"
    );
    assert_eq!(
        releases.paths(),
        release_paths(NIGHTLY),
        "SHA256SUMS, afk then afkd are fetched"
    );
    assert_eq!(downloading.len(), 2, "two URLs are announced");
    assert_eq!(
        install.temps(),
        Vec::<String>::new(),
        "no temp file is left"
    );
}

#[test]
fn a_pair_of_different_versions_replaces_neither() {
    let install = Install::new();
    let installed = install.bodies();
    let releases = Releases::release(NIGHTLY, &script(NEW_VERSION), &afkd_script(OTHER_VERSION));
    let req = install.request(Build::Release(Channel::Nightly), None, &releases);

    let (done, _) = update(&req);

    let fault = done.unwrap_err();
    assert!(
        matches!(
            &fault,
            SelfUpdateFault::VersionsDiffer { afk, afkd }
                if afk == NEW_VERSION && afkd == OTHER_VERSION
        ),
        "the two --version lines differ, got {fault:?}"
    );
    let said = fault.to_string();
    assert!(
        said.contains(NEW_VERSION) && said.contains(OTHER_VERSION),
        "the fault quotes both lines: {said}"
    );
    assert!(said.contains("nothing was replaced"), "and says so: {said}");
    assert_eq!(
        install.bodies(),
        installed,
        "neither installed binary is touched"
    );
    assert_eq!(
        install.temps(),
        Vec::<String>::new(),
        "no temp file is left"
    );
}

/// The lines in the ticks file, or 0 before its first.
fn ticks(path: &Path) -> usize {
    std::fs::read_to_string(path).map_or(0, |text| text.lines().count())
}

/// Waits up to 20 s for the ticks file to pass `count` lines.
fn ticks_pass(path: &Path, count: usize) -> bool {
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if ticks(path) > count {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

/// What `/proc/<pid>/exe` reads.
fn exe_of(pid: u32) -> String {
    std::fs::read_link(format!("/proc/{pid}/exe"))
        .unwrap_or_else(|err| panic!("read pid {pid}'s exe: {err}"))
        .to_string_lossy()
        .into_owned()
}

/// Accepts one connection on `listener` within 10 s.
fn accept_within(listener: &UnixListener) -> std::os::unix::net::UnixStream {
    listener
        .set_nonblocking(true)
        .expect("make the listener non-blocking");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match listener.accept() {
            Ok((stream, _)) => return stream,
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "the tool proxy never connected");
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(err) => panic!("accept the tool proxy: {err}"),
        }
    }
}

/// A temp install of the real binaries: `<root>/bin/afk` and `<root>/bin/afkd`, copies of
/// the built ones, planted so no descriptor of this process is open on either.
fn real_install() -> (TempDir, PathBuf, PathBuf, PathBuf) {
    let dir = TempDir::new().expect("the install's dir");
    let root = dir
        .path()
        .canonicalize()
        .expect("resolve the install's dir");
    std::fs::create_dir(root.join("bin")).expect("mk its bin dir");
    let afk = root.join("bin").join("afk");
    let afkd = root.join("bin").join("afkd");
    copy_executable(&afk_path(), &afk);
    copy_executable(&afkd_path(), &afkd);
    (dir, root, afk, afkd)
}

/// The built binaries each with a marker after its end, which ELF ignores, so the sums
/// differ and both still run: the new release's `afk` and `afkd`.
fn marked_release() -> (Vec<u8>, Vec<u8>) {
    let mark = |path: PathBuf, text: &[u8]| {
        let mut body = std::fs::read(path).expect("read a built binary");
        body.extend_from_slice(text);
        body
    };
    (
        mark(afk_path(), b"\nafk self-update e2e release\n"),
        mark(afkd_path(), b"\nafkd self-update e2e release\n"),
    )
}

/// A home whose daemon runs a service that appends a line to `ticks_file` every 200 ms.
fn ticking_home(ticks_file: &Path) -> TempDir {
    let service = format!(
        r"t :: service(interval) {{
  every 200ms

  on_run proc(run: afkd.Run) {{
    $ echo tick >> {}
  }}
}}
",
        ticks_file.display()
    );
    dir_with_config(&format!("{}\n\n{service}", std_imports(&service)))
}

#[test]
fn a_daemon_carries_on_with_its_services_after_the_update() {
    // The daemon runs a copy of the binary, the one the update replaces; no descriptor of
    // this process is open on it when it is run.
    let (_install, root, afk, exe) = real_install();

    let ticks_file = root.join("ticks");
    let home = ticking_home(&ticks_file);
    let daemon = spawn_headless_from(&exe, home.path(), &[], &[]);
    let pid = daemon.id();
    assert!(
        ticks_pass(&ticks_file, 0),
        "the daemon runs its service before the update"
    );

    // Beside it, a tool proxy of the same binary, as the daemon mounts one for an agent
    // send: connected to its socket, with its stdin held open, so it stays up.
    let socket = root.join("s");
    let listener = UnixListener::bind(&socket).unwrap();
    let mut proxy = Daemon::new(
        Command::new(&exe)
            .arg("tool-proxy")
            .arg(&socket)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let server_side = accept_within(&listener);
    let proxy_pid = proxy.id();
    let path = exe.to_string_lossy().into_owned();
    assert_eq!(exe_of(pid), path, "the daemon runs the installed binary");
    assert_eq!(exe_of(proxy_pid), path, "and so does its tool proxy");

    // The new release: the same pair with a marker after each end, so the sums differ and
    // both still run.
    let (served_afk, served_afkd) = marked_release();
    let releases = Releases::release(NIGHTLY, &served_afk, &served_afkd);
    let req = Request {
        afk: afk.clone(),
        afkd: exe.clone(),
        build: Build::Release(Channel::Nightly),
        channel: None,
        releases: Some(releases.base.clone()),
        version: OLD_VERSION.to_owned(),
        proxy: None,
    };
    let version = Command::new(afkd_path()).arg("--version").output().unwrap();
    let version = String::from_utf8_lossy(&version.stdout).trim().to_owned();

    let (done, _) = update(&req);

    let Ok(Done::Updated { to, copies, .. }) = done else {
        panic!("the update replaces the binary, got {done:?}");
    };
    assert_eq!(
        to, version,
        "the new binary's own --version line is reported"
    );
    assert_eq!(
        copies,
        vec![RunningCopy {
            pid,
            exe: exe.clone(),
            args: Vec::new(),
            kind: CopyKind::Other,
        }],
        "the hand-run daemon is the one copy, and the tool proxy is left out"
    );
    assert!(
        proc_live(proxy_pid as i32),
        "the tool proxy is not disturbed"
    );
    drop(proxy.stdin.take());
    drop(server_side);
    drop(listener);
    let out = wait_or_kill(proxy, Duration::from_secs(10));
    assert!(
        out.status.success(),
        "the tool proxy ends with its send: {out:?}"
    );

    // The old daemon runs on from the unlinked inode.
    assert_eq!(
        exe_of(pid),
        format!("{path} (deleted)"),
        "the daemon still runs the replaced file"
    );
    let before = ticks(&ticks_file);
    assert!(
        ticks_pass(&ticks_file, before),
        "the daemon's service carries on after the swap"
    );

    // Restart it as its process manager would: drain, then start the same path again.
    ask_to_restart(pid).unwrap();
    let out = wait_or_kill(daemon, Duration::from_secs(30));
    assert_eq!(
        out.status.code(),
        Some(0),
        "SIGTERM drains the daemon to a clean exit; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let at_restart = ticks(&ticks_file);
    let daemon = spawn_headless_from(&exe, home.path(), &[], &[]);
    // Read the exe only after the first tick: a tick shows the pid runs afkd, as for the
    // first daemon.
    assert!(
        ticks_pass(&ticks_file, at_restart),
        "the service carries on under the new binary"
    );
    assert_eq!(
        exe_of(daemon.id()),
        path,
        "the restarted daemon runs the installed path"
    );
    assert_eq!(
        std::fs::read(&exe).unwrap(),
        served_afkd,
        "which holds the new release"
    );
    assert_eq!(
        std::fs::read(&afk).unwrap(),
        served_afk,
        "and so does afk beside it"
    );
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, Duration::from_secs(30));
    assert_eq!(out.status.code(), Some(0), "the new daemon drains cleanly");
}

#[test]
fn a_managed_afkd_copy_is_asked_to_restart() {
    let (_install, root, afk, afkd) = real_install();
    let ticks_file = root.join("ticks");
    let home = ticking_home(&ticks_file);
    // As the packaged unit starts it.
    let daemon = spawn_headless_from(&afkd, home.path(), &["--managed"], &[]);
    let pid = daemon.id();
    assert!(
        ticks_pass(&ticks_file, 0),
        "the managed daemon runs its service before the update"
    );

    let (served_afk, served_afkd) = marked_release();
    let releases = Releases::release(NIGHTLY, &served_afk, &served_afkd);
    let req = Request {
        afk,
        afkd: afkd.clone(),
        build: Build::Release(Channel::Nightly),
        channel: None,
        releases: Some(releases.base.clone()),
        version: OLD_VERSION.to_owned(),
        proxy: None,
    };

    let (done, _) = update(&req);

    let Ok(Done::Updated { copies, .. }) = done else {
        panic!("the update replaces the pair, got {done:?}");
    };
    let copy = copies
        .iter()
        .find(|copy| copy.pid == pid)
        .unwrap_or_else(|| panic!("the managed daemon (pid {pid}) is a copy: {copies:?}"));
    assert_eq!(copy.kind, CopyKind::Managed, "a --managed daemon restarts");
    assert_eq!(copy.exe, afkd, "it ran the afkd path");
    assert!(
        copy.args.iter().any(|arg| arg == "--managed"),
        "its args hold --managed: {:?}",
        copy.args
    );

    ask_to_restart(pid).unwrap();
    let out = wait_or_kill(daemon, Duration::from_secs(30));
    assert_eq!(
        out.status.code(),
        Some(0),
        "SIGTERM drains the managed daemon to a clean exit; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn a_stable_release_missing_its_binary_is_a_plain_http_fault() {
    // The stable SHA256SUMS is there, so a stable release is published: a 404 on its binary
    // is a broken release, not "no stable release yet".
    let install = Install::new();
    let releases = Releases::serve(vec![(
        format!("{STABLE}/SHA256SUMS"),
        pair_sums(&script(NEW_VERSION), &afkd_script(NEW_VERSION)),
    )]);
    let req = install.request(Build::Release(Channel::Stable), None, &releases);

    let (done, _) = update(&req);

    let fault = done.unwrap_err();
    assert!(
        matches!(&fault, SelfUpdateFault::Http { status: 404, url } if url.ends_with(&afk_asset())),
        "the missing afk binary is its own 404, got {fault:?}"
    );
    assert!(
        !fault.to_string().contains("--nightly"),
        "and does not send the operator to the nightly: {fault}"
    );
    assert_eq!(
        releases.paths(),
        release_paths(STABLE)[..2],
        "SHA256SUMS then afk, whose 404 stops the update before afkd"
    );
    assert_eq!(
        install.temps(),
        Vec::<String>::new(),
        "no temp file is left"
    );
}

#[test]
fn an_oversized_sums_file_is_refused() {
    // A server that answers SHA256SUMS with a megabyte is not an afkd release.
    let install = Install::new();
    let installed = install.bodies();
    let mut huge = pair_sums(&script(NEW_VERSION), &afkd_script(NEW_VERSION));
    huge.extend(std::iter::repeat_n(b'#', 1024 * 1024));
    let releases = Releases::serve(vec![(format!("{NIGHTLY}/SHA256SUMS"), huge)]);
    let req = install.request(Build::Release(Channel::Nightly), None, &releases);

    let (done, _) = update(&req);

    let fault = done.unwrap_err();
    assert!(
        matches!(&fault, SelfUpdateFault::TooLarge { cap: 65_536, url } if url.ends_with("/SHA256SUMS")),
        "SHA256SUMS over its 64 KiB cap is refused, got {fault:?}"
    );
    assert_eq!(
        releases.paths(),
        vec![format!("{NIGHTLY}/SHA256SUMS")],
        "no binary is fetched"
    );
    assert_eq!(
        install.bodies(),
        installed,
        "the installed binaries are untouched"
    );
    assert_eq!(
        install.temps(),
        Vec::<String>::new(),
        "no temp file is left"
    );
}

#[test]
fn the_source_built_binary_says_so_and_fetches_nothing() {
    // The binary under test is built from source unless the build stamped it.
    if option_env!("AFKD_NIGHTLY_COMMIT").is_some() {
        eprintln!("SKIP: this afkd carries a release stamp, so it is no source build");
        return;
    }
    let home = TempDir::new().expect("a home");
    let releases = Releases::release(NIGHTLY, &script(NEW_VERSION), &afkd_script(NEW_VERSION));

    let out = run_subcommand_args_with_env(
        home.path(),
        &["self-update"],
        &[("AFKD_RELEASES_URL", &releases.base)],
    );

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "a refusal exits 1: {stderr}");
    assert!(
        stderr.starts_with("afk self-update: this afkd was built from source")
            && stderr.contains("cargo xtask install"),
        "stderr says it was built from source and how it is updated: {stderr}"
    );
    assert!(out.stdout.is_empty(), "nothing on stdout: {:?}", out.stdout);
    assert_eq!(releases.paths(), Vec::<String>::new(), "no request is made");
}

#[test]
fn self_update_takes_one_channel() {
    let home = TempDir::new().expect("a home");
    for (args, offenders, hint) in [
        (
            &["self-update", "--nightly", "--stable"][..],
            "--nightly --stable",
            Some("self-update moves to one channel: --nightly or --stable"),
        ),
        (&["self-update", "extra"], "extra", None),
    ] {
        let out = run_subcommand_args(home.path(), args);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(2),
            "{args:?} is a usage refusal: {stderr}"
        );
        assert!(
            stderr.starts_with(&format!("afk: refusing unrecognized input: {offenders}\n")),
            "{args:?} names its offenders: {stderr}"
        );
        if let Some(hint) = hint {
            assert!(
                stderr.contains(&format!("  → {hint}")),
                "{args:?} says what to type: {stderr}"
            );
        }
    }
}

#[test]
fn the_help_screen_lists_self_update_and_its_flags() {
    let home = TempDir::new().expect("a home");
    let out = run_subcommand_args(home.path(), &["--help"]);
    let help = String::from_utf8_lossy(&out.stdout);
    let row = |label: &str| {
        help.lines()
            .find(|line| line.trim_start().starts_with(&format!("{label}  ")))
            .unwrap_or_else(|| panic!("`afkd --help` has a {label:?} row:\n{help}"))
            .trim()
            .to_owned()
    };
    assert!(
        row("self-update").contains("newest release of its channel"),
        "the command row says what it does"
    );
    assert!(
        row("--nightly, --stable")
            .strip_prefix("--nightly, --stable")
            .is_some_and(|desc| desc.trim_start().starts_with("With self-update:")),
        "the flags row names the command they belong to"
    );
    assert!(
        row("update [NAME]").ends_with("afkd itself: self-update."),
        "the plugin update row points at self-update"
    );
}

#[test]
fn the_manual_says_where_self_update_downloads_from() {
    let read = |path: &str| {
        std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../..")
                .join(path),
        )
        .unwrap_or_else(|e| panic!("cannot read {path}: {e}"))
    };
    let manual = read("docs/cli.md");
    let section: Vec<&str> = manual
        .lines()
        .skip_while(|line| !line.starts_with("### `afk self-update`"))
        .enumerate()
        .take_while(|(i, line)| *i == 0 || !line.starts_with("### "))
        .map(|(_, line)| line)
        .collect();
    assert!(
        !section.is_empty(),
        "docs/cli.md has an `afk self-update` section"
    );
    let section = section.join("\n");
    // The URLs the cases above serve, relative to the base the manual names.
    for dir in [STABLE, NIGHTLY] {
        for file in [
            "SHA256SUMS",
            "afk-<arch>-linux",
            "afkd-<arch>-linux",
            "afkd-<arch>-linux.tar.gz",
        ] {
            let url = format!("<base>{dir}/{file}");
            assert!(
                section.contains(&url),
                "the self-update section names {url}:\n{section}"
            );
        }
    }
    let flat = section.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        flat.contains("both binaries"),
        "the self-update section says the archive holds both binaries:\n{section}"
    );
    assert!(
        section.contains("`AFKD_RELEASES_URL` replaces it"),
        "the self-update section says AFKD_RELEASES_URL replaces the base:\n{section}"
    );

    let commands = read("llms.txt");
    let entry: Vec<&str> = commands
        .lines()
        .skip_while(|line| !line.starts_with("afk self-update"))
        .enumerate()
        .take_while(|(i, line)| *i == 0 || line.starts_with(' '))
        .map(|(_, line)| line.trim())
        .collect();
    let entry = entry.join(" ");
    assert!(
        entry.contains("AFKD_RELEASES_URL replaces"),
        "llms.txt's self-update entry says AFKD_RELEASES_URL replaces the base: {entry:?}"
    );
}

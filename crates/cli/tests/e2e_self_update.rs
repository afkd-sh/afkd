//! End-to-end `afkd_app::self_update` against release files served on loopback, the way
//! `AFKD_RELEASES_URL` points it at a folder of them: real files in a temp dir, real
//! requests, and a real daemon whose binary is replaced while it runs.
//!
//! The installed "binaries" outside the daemon case are `#!/bin/sh` scripts that print a
//! version line, so the update runs them as it runs a release binary, and every one is
//! planted with [`write_executable`] so no descriptor of this process is open on it. The
//! server records each request's path, so a case can say which files were fetched, or that
//! nothing was.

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

/// The prefix of the update's temp file, which no case may leave behind.
const TEMP_PREFIX: &str = ".afkd-self-update-";

/// Where the nightly's files are served, under the base.
const NIGHTLY: &str = "/download/nightly";

/// Where the newest stable release's files are served, under the base.
const STABLE: &str = "/latest/download";

/// This machine's release binary, as the release workflow names it.
fn asset() -> String {
    format!("afkd-{}-linux", std::env::consts::ARCH)
}

/// The other platform's release binary, which `SHA256SUMS` lists beside this one's.
fn other_asset() -> &'static str {
    if std::env::consts::ARCH == "aarch64" {
        "afkd-x86_64-linux"
    } else {
        "afkd-aarch64-linux"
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

    /// Serves `body` as this machine's binary under `dir`, with a `SHA256SUMS` that lists its
    /// sum and the other platform's.
    fn release(dir: &str, body: &[u8]) -> Self {
        let listed = sums(&[(&sha256(body), &asset()), (&"e".repeat(64), other_asset())]);
        Self::serve(vec![
            (format!("{dir}/SHA256SUMS"), listed),
            (format!("{dir}/{}", asset()), body.to_vec()),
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

/// An installed afkd: `<root>/bin/afkd`, a script printing [`OLD_VERSION`]. The root has its
/// symlinks resolved, as `current_exe` reads the path.
struct Install {
    _dir: TempDir,
    exe: PathBuf,
}

impl Install {
    fn new() -> Self {
        let dir = TempDir::new().expect("the install's dir");
        let root = dir
            .path()
            .canonicalize()
            .expect("resolve the install's dir");
        let bin = root.join("bin");
        std::fs::create_dir(&bin).expect("mk its bin dir");
        let exe = bin.join("afkd");
        write_executable(&exe, script(OLD_VERSION));
        Self { _dir: dir, exe }
    }

    fn bin(&self) -> &Path {
        self.exe.parent().expect("the binary has a dir")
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
            exe: self.exe.clone(),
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

/// The paths a whole update of `channel_dir` requests, in order.
fn release_paths(channel_dir: &str) -> Vec<String> {
    vec![
        format!("{channel_dir}/SHA256SUMS"),
        format!("{channel_dir}/{}", asset()),
    ]
}

#[test]
fn a_nightly_updates_to_the_newest_nightly() {
    let install = Install::new();
    let new = script(NEW_VERSION);
    let releases = Releases::release(NIGHTLY, &new);
    let req = install.request(Build::Release(Channel::Nightly), None, &releases);

    let (done, downloading) = update(&req);

    assert_eq!(
        done.unwrap(),
        Done::Updated {
            exe: install.exe.clone(),
            channel: Channel::Nightly,
            from: OLD_VERSION.to_owned(),
            to: NEW_VERSION.to_owned(),
            copies: Vec::new(),
        },
        "the nightly is replaced by the newest nightly"
    );
    assert_eq!(
        std::fs::read(&install.exe).unwrap(),
        new,
        "the installed binary is the served one"
    );
    let mode = std::fs::metadata(&install.exe)
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o755, "the new binary is executable by all");
    assert_eq!(
        install.temps(),
        Vec::<String>::new(),
        "no temp file is left"
    );
    assert_eq!(
        releases.paths(),
        release_paths(NIGHTLY),
        "SHA256SUMS then the binary, both the nightly's"
    );
    assert_eq!(
        downloading,
        vec![format!("{}{NIGHTLY}/{}", releases.base, asset())],
        "the binary's URL is announced before it is fetched"
    );
}

#[test]
fn a_stable_binary_follows_the_latest_stable() {
    let install = Install::new();
    let releases = Releases::release(STABLE, &script(NEW_VERSION));
    let req = install.request(Build::Release(Channel::Stable), None, &releases);

    let (done, _) = update(&req);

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
        let releases = Releases::release(dir, &script(NEW_VERSION));
        let req = install.request(Build::Release(built), Some(asked), &releases);

        let (done, _) = update(&req);

        assert!(
            matches!(&done, Ok(Done::Updated { channel, .. }) if *channel == asked),
            "a {built} binary asked for {asked} moves to it, got {done:?}"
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
    let installed = std::fs::read(&install.exe).unwrap();
    let inode = std::fs::metadata(&install.exe).unwrap().ino();
    let releases = Releases::release(NIGHTLY, &installed);
    let req = install.request(Build::Release(Channel::Nightly), None, &releases);

    let (done, downloading) = update(&req);

    assert_eq!(
        done.unwrap(),
        Done::Newest {
            channel: Channel::Nightly,
            version: OLD_VERSION.to_owned(),
        },
        "the installed binary hashes to the listed sum"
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
        std::fs::metadata(&install.exe).unwrap().ino(),
        inode,
        "the installed file is the same one"
    );
    assert_eq!(
        std::fs::read(&install.exe).unwrap(),
        installed,
        "and unchanged"
    );
    assert_eq!(
        install.temps(),
        Vec::<String>::new(),
        "the write probe's temp file is gone"
    );
}

#[test]
fn a_tampered_checksum_replaces_nothing() {
    let install = Install::new();
    let installed = std::fs::read(&install.exe).unwrap();
    let served = script(NEW_VERSION);
    let listed = "0123456789abcdef".repeat(4);
    let releases = Releases::serve(vec![
        (
            format!("{NIGHTLY}/SHA256SUMS"),
            sums(&[(&listed, &asset())]),
        ),
        (format!("{NIGHTLY}/{}", asset()), served.clone()),
    ]);
    let req = install.request(Build::Release(Channel::Nightly), None, &releases);

    let (done, _) = update(&req);

    let fault = done.unwrap_err();
    assert!(
        matches!(
            &fault,
            SelfUpdateFault::Mismatch { expected, got, .. }
                if *expected == listed && *got == sha256(&served)
        ),
        "the download's sum differs from the listed one, got {fault:?}"
    );
    let said = fault.to_string();
    assert!(
        said.contains(&listed) && said.contains(&sha256(&served)),
        "the fault names both sums: {said}"
    );
    assert!(said.contains("nothing was replaced"), "and says so: {said}");
    assert_eq!(
        std::fs::read(&install.exe).unwrap(),
        installed,
        "the installed binary is untouched"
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
        fault.to_string().contains("afkd self-update --nightly"),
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
    let releases = Releases::serve(vec![(
        format!("{NIGHTLY}/SHA256SUMS"),
        sums(&[(&"e".repeat(64), other_asset())]),
    )]);
    let req = install.request(Build::Release(Channel::Nightly), None, &releases);

    let (done, _) = update(&req);

    let fault = done.unwrap_err();
    assert!(
        matches!(&fault, SelfUpdateFault::NotListed { asset: listed, .. } if *listed == asset()),
        "SHA256SUMS lists only the other platform, got {fault:?}"
    );
    assert_eq!(
        releases.paths(),
        vec![format!("{NIGHTLY}/SHA256SUMS")],
        "no binary is fetched"
    );
}

#[test]
fn a_source_build_is_refused_before_any_request() {
    let install = Install::new();
    let installed = std::fs::read(&install.exe).unwrap();
    let releases = Releases::release(NIGHTLY, &script(NEW_VERSION));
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
        std::fs::read(&install.exe).unwrap(),
        installed,
        "the installed binary is untouched"
    );
    assert_eq!(
        install.temps(),
        Vec::<String>::new(),
        "no temp file is made"
    );
}

#[test]
fn a_package_managed_binary_is_refused_before_any_request() {
    let releases = Releases::release(NIGHTLY, &script(NEW_VERSION));
    let req = Request {
        exe: PathBuf::from("/usr/bin/afkd"),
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
fn an_unwritable_install_is_refused_before_any_request() {
    // SAFETY: `geteuid` takes no argument and cannot fail.
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("SKIP: root writes a 0555 directory, so it cannot be made unwritable");
        return;
    }
    let install = Install::new();
    let installed = std::fs::read(&install.exe).unwrap();
    // The install is also the newest, so only the refusal can stop the update.
    let releases = Releases::release(NIGHTLY, &installed);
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
        std::fs::read(&install.exe).unwrap(),
        installed,
        "the installed binary is untouched"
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
    let installed = std::fs::read(&install.exe).unwrap();
    let releases = Releases::release(NIGHTLY, b"\x00\x01");
    let req = install.request(Build::Release(Channel::Nightly), None, &releases);

    let (done, _) = update(&req);

    let fault = done.unwrap_err();
    assert!(
        matches!(fault, SelfUpdateFault::DoesNotRun { .. }),
        "a matching download that is no program does not run, got {fault:?}"
    );
    assert!(
        fault.to_string().contains("nothing was replaced"),
        "the fault says nothing changed: {fault}"
    );
    assert_eq!(
        std::fs::read(&install.exe).unwrap(),
        installed,
        "the installed binary is untouched"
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

#[test]
fn a_daemon_carries_on_with_its_services_after_the_update() {
    // The daemon runs a copy of the binary, the one the update replaces; no descriptor of
    // this process is open on it when it is run.
    let install = TempDir::new().unwrap();
    let root = install.path().canonicalize().unwrap();
    std::fs::create_dir(root.join("bin")).unwrap();
    let exe = root.join("bin").join("afkd");
    copy_executable(&afkd_path(), &exe);

    let ticks_file = root.join("ticks");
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
    let home = dir_with_config(&format!("{}\n\n{service}", std_imports(&service)));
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

    // The new release: the same afkd with a marker after its end, which ELF ignores, so its
    // sum differs and it still runs.
    let mut served = std::fs::read(afkd_path()).unwrap();
    served.extend_from_slice(b"\nafkd self-update e2e release\n");
    let releases = Releases::release(NIGHTLY, &served);
    let req = Request {
        exe: exe.clone(),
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
        served,
        "which holds the new release"
    );
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, Duration::from_secs(30));
    assert_eq!(out.status.code(), Some(0), "the new daemon drains cleanly");
}

#[test]
fn a_stable_release_missing_its_binary_is_a_plain_http_fault() {
    // The stable SHA256SUMS is there, so a stable release is published: a 404 on its binary
    // is a broken release, not "no stable release yet".
    let install = Install::new();
    let releases = Releases::serve(vec![(
        format!("{STABLE}/SHA256SUMS"),
        sums(&[(&sha256(&script(NEW_VERSION)), &asset())]),
    )]);
    let req = install.request(Build::Release(Channel::Stable), None, &releases);

    let (done, _) = update(&req);

    let fault = done.unwrap_err();
    assert!(
        matches!(&fault, SelfUpdateFault::Http { status: 404, url } if url.ends_with(&asset())),
        "the missing binary is its own 404, got {fault:?}"
    );
    assert!(
        !fault.to_string().contains("--nightly"),
        "and does not send the operator to the nightly: {fault}"
    );
    assert_eq!(
        releases.paths(),
        release_paths(STABLE),
        "SHA256SUMS then the binary"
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
    let installed = std::fs::read(&install.exe).unwrap();
    let mut huge = sums(&[(&sha256(&script(NEW_VERSION)), &asset())]);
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
        std::fs::read(&install.exe).unwrap(),
        installed,
        "the installed binary is untouched"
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
    let releases = Releases::release(NIGHTLY, &script(NEW_VERSION));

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
        .skip_while(|line| !line.starts_with("### `afkd self-update`"))
        .enumerate()
        .take_while(|(i, line)| *i == 0 || !line.starts_with("### "))
        .map(|(_, line)| line)
        .collect();
    assert!(
        !section.is_empty(),
        "docs/cli.md has an `afkd self-update` section"
    );
    let section = section.join("\n");
    // The URLs the cases above serve, relative to the base the manual names.
    for dir in [STABLE, NIGHTLY] {
        for file in ["SHA256SUMS", "afkd-<arch>-linux"] {
            let url = format!("<base>{dir}/{file}");
            assert!(
                section.contains(&url),
                "the self-update section names {url}:\n{section}"
            );
        }
    }
    assert!(
        section.contains("`AFKD_RELEASES_URL` replaces it"),
        "the self-update section says AFKD_RELEASES_URL replaces the base:\n{section}"
    );

    let commands = read("llms.txt");
    let entry: Vec<&str> = commands
        .lines()
        .skip_while(|line| !line.starts_with("afkd self-update"))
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

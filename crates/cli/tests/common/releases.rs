//! Release files served on loopback, the way `AFKD_RELEASES_URL` points `afk self-update` and
//! `install.sh` at a folder of them. The server records each request's path, so a case can say
//! which files were fetched, or that nothing was.

use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;

use sha2::{Digest, Sha256};

/// Where the nightly's files are served, under the base.
pub(crate) const NIGHTLY: &str = "/download/nightly";

/// Where the newest stable release's files are served, under the base.
pub(crate) const STABLE: &str = "/latest/download";

/// This machine's `afk` release binary, as the release workflow names it.
pub(crate) fn afk_asset() -> String {
    format!("afk-{}-linux", std::env::consts::ARCH)
}

/// This machine's `afkd` release binary, as the release workflow names it.
pub(crate) fn afkd_asset() -> String {
    format!("afkd-{}-linux", std::env::consts::ARCH)
}

/// The other platform's pair of release binaries, which `SHA256SUMS` lists beside this
/// one's.
pub(crate) fn other_assets() -> [&'static str; 2] {
    if std::env::consts::ARCH == "aarch64" {
        ["afk-x86_64-linux", "afkd-x86_64-linux"]
    } else {
        ["afk-aarch64-linux", "afkd-aarch64-linux"]
    }
}

/// The SHA-256 of `bytes` in lowercase hex, as `sha256sum` prints it.
pub(crate) fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// A `SHA256SUMS` listing `entries`, in the format `tools/release` writes.
pub(crate) fn sums(entries: &[(&str, &str)]) -> Vec<u8> {
    entries
        .iter()
        .fold(String::new(), |mut out, (sum, name)| {
            let _ = writeln!(out, "{sum}  {name}");
            out
        })
        .into_bytes()
}

/// A script that prints `version` for `--version`, the stand-in for a release binary.
pub(crate) fn script(version: &str) -> Vec<u8> {
    format!("#!/bin/sh\necho '{version}'\n").into_bytes()
}

/// Like [`script`], with a comment that makes its bytes, and so its sum, differ from the
/// `afk` script of the same version.
pub(crate) fn afkd_script(version: &str) -> Vec<u8> {
    let mut body = script(version);
    body.extend_from_slice(b"# afkd\n");
    body
}

/// A `SHA256SUMS` listing this machine's pair for the two bodies and the other platform's
/// pair, as `tools/release` lists the four bare binaries.
pub(crate) fn pair_sums(cli_body: &[u8], daemon_body: &[u8]) -> Vec<u8> {
    let [other_cli, other_daemon] = other_assets();
    sums(&[
        (&sha256(cli_body), &afk_asset()),
        (&sha256(daemon_body), &afkd_asset()),
        (&"e".repeat(64), other_cli),
        (&"f".repeat(64), other_daemon),
    ])
}

/// The paths a whole fetch of `channel_dir`'s pair requests, in order: `SHA256SUMS`, `afk`,
/// then `afkd`.
pub(crate) fn release_paths(channel_dir: &str) -> Vec<String> {
    vec![
        format!("{channel_dir}/SHA256SUMS"),
        format!("{channel_dir}/{}", afk_asset()),
        format!("{channel_dir}/{}", afkd_asset()),
    ]
}

/// A loopback that serves release files by path, answers 404 for any other, and records the
/// path of every request.
pub(crate) struct Releases {
    /// The URL to point `AFKD_RELEASES_URL` at.
    pub(crate) base: String,
    port: u16,
    paths: Arc<Mutex<Vec<String>>>,
    shutdown: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Releases {
    /// Serves each `(path, body)` of `files` from `127.0.0.1:0`.
    pub(crate) fn serve(files: Vec<(String, Vec<u8>)>) -> Self {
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
    pub(crate) fn release(dir: &str, cli_body: &[u8], daemon_body: &[u8]) -> Self {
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
    pub(crate) fn paths(&self) -> Vec<String> {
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

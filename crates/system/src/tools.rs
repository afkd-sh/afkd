//! The tool server an agent's CLI reaches its procs by (reference §7.6), on this machine: a
//! Unix socket in a fresh `0700` directory per send, and the bridge the CLI starts as its
//! stdio MCP server, `afkd tool-proxy <socket>`, which moves bytes between the two. A file
//! socket, not a TCP port, so a confined agent whose network reaches nothing gets to it once its
//! directory is bound.

use std::ffi::OsStr;
use std::fs::Permissions;
use std::io::{self, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

use afkd_engine::tools::{ToolConnection, ToolHost, ToolListener, ToolMount};

/// The command word the afkd binary serves the bridge under.
pub const PROXY_COMMAND: &str = "tool-proxy";

/// The longest path a Unix socket address holds on Linux, its terminating NUL left out.
pub const SOCKET_PATH_MAX: usize = 107;

/// The tool host of a process on this machine: each send's server is a socket in a
/// directory of its own under the temp dir, which the bridge, the afkd binary at the path this
/// process was started from, connects to. It keeps the directories of the servers it has open,
/// shared by its clones, so [`holds`](ToolHost::holds) tells one of them from any other
/// directory a caller names.
#[derive(Debug, Default, Clone)]
pub struct SocketToolHost {
    /// The directory of each server opened and not yet closed.
    open: OpenDirs,
}

/// The directories of the servers a [`SocketToolHost`] has open.
type OpenDirs = Arc<Mutex<Vec<PathBuf>>>;

/// `dirs` locked; a holder that panicked leaves a list that is still right.
fn locked(dirs: &OpenDirs) -> MutexGuard<'_, Vec<PathBuf>> {
    dirs.lock().unwrap_or_else(PoisonError::into_inner)
}

impl ToolHost for SocketToolHost {
    fn open(&self) -> Result<Box<dyn ToolListener>, String> {
        let running =
            std::env::current_exe().map_err(|err| format!("cannot find the afkd binary: {err}"))?;
        open_in(&std::env::temp_dir(), running, &self.open)
    }

    fn holds(&self, dir: &Path) -> bool {
        locked(&self.open).iter().any(|open| open == dir)
    }
}

/// A server whose socket is in a fresh directory under `base`, bridged by `running`, the
/// path the kernel reports for this process's own binary, its directory recorded in `open`
/// until the server drops.
fn open_in(
    base: &Path,
    running: PathBuf,
    open: &OpenDirs,
) -> Result<Box<dyn ToolListener>, String> {
    let command = daemon_binary(running);
    // Only this process's user reaches the socket, and so its tools.
    let dir = tempfile::Builder::new()
        .prefix("afkd-tools-")
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in(base)
        .map_err(|err| format!("cannot make a directory for its socket: {err}"))?;
    let socket = dir.path().join("s");
    // `bind` would fail on a longer path, with an error that does not say why.
    if socket.as_os_str().len() > SOCKET_PATH_MAX {
        return Err(format!(
            "the socket path {} is longer than a socket address holds",
            socket.display()
        ));
    }
    // The `0700` `afkd-tools-*` directory is what keeps other users out of the socket; the
    // `0600` matches the control socket's. The bridge runs as this same user inside the
    // directory a sandbox binds, so the `0600` leaves it able to connect.
    let listener = UnixListener::bind(&socket)
        .and_then(|listener| {
            std::fs::set_permissions(&socket, Permissions::from_mode(0o600)).map(|()| listener)
        })
        .and_then(|listener| listener.set_nonblocking(true).map(|()| listener))
        .map_err(|err| format!("cannot listen at {}: {err}", socket.display()))?;
    locked(open).push(dir.path().to_path_buf());
    Ok(Box::new(SocketListener {
        listener,
        socket,
        command,
        dir,
        open: Arc::clone(open),
    }))
}

/// The afkd binary this process re-executes, as [`daemon_binary`] reads the path the kernel
/// reports for it: what a sandbox starts through (ADR-0084) and a confined agent's bridge runs.
/// `None` when the kernel reports no path.
#[must_use]
pub fn afkd_binary() -> Option<PathBuf> {
    std::env::current_exe().ok().map(daemon_binary)
}

/// The binary a jail or an agent's bridge starts, given `running`, the path the kernel reports
/// for this process's own binary: [`bridge_binary`] of it, and when that file is `afk`, the
/// `afkd` beside it, since only the daemon serves the helper modes (`jail-net`, `jail-eval`,
/// `tool-proxy`). The ` (deleted)` suffix of a replaced or removed `afk` is no part of its name.
#[must_use]
pub fn daemon_binary(running: PathBuf) -> PathBuf {
    let binary = bridge_binary(running);
    let name = binary.file_name().map(OsStrExt::as_bytes);
    let name = name.map(|name| name.strip_suffix(b" (deleted)").unwrap_or(name));
    if name == Some(b"afk".as_slice()) {
        binary.with_file_name("afkd")
    } else {
        binary
    }
}

/// The afkd binary the bridge runs, given `running`, the path the kernel reports for this
/// process's own binary. Once a rename has put another file at that path, as an install does,
/// the kernel reports it as `<path> (deleted)`, which names no file; the binary now at `<path>`
/// serves the bridge as well, since the bridge only moves bytes. A binary removed with nothing
/// in its place is named as reported.
fn bridge_binary(running: PathBuf) -> PathBuf {
    if running.exists() {
        return running;
    }
    match running.as_os_str().as_bytes().strip_suffix(b" (deleted)") {
        Some(path) if Path::new(OsStr::from_bytes(path)).is_file() => {
            PathBuf::from(OsStr::from_bytes(path))
        }
        _ => running,
    }
}

/// One send's server: its socket, in a directory removed when it drops.
#[derive(Debug)]
struct SocketListener {
    listener: UnixListener,
    socket: PathBuf,
    command: PathBuf,
    dir: tempfile::TempDir,
    /// The host's record of the directories it has open, which this one leaves on drop.
    open: OpenDirs,
}

impl Drop for SocketListener {
    fn drop(&mut self) {
        let dir = self.dir.path();
        locked(&self.open).retain(|open| open != dir);
    }
}

impl ToolListener for SocketListener {
    fn mount(&self) -> ToolMount {
        ToolMount {
            command: self.command.clone(),
            args: vec![
                PROXY_COMMAND.to_owned(),
                self.socket.to_string_lossy().into_owned(),
            ],
            dir: self.dir.path().to_path_buf(),
            read_only: vec![self.command.clone()],
        }
    }

    fn accept(&self, wait: Duration) -> io::Result<Option<ToolConnection>> {
        let stream = match self.listener.accept() {
            Ok((stream, _)) => stream,
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(wait);
                return Ok(None);
            }
            Err(err) => return Err(err),
        };
        // The listener's non-blocking mode is not the connection's.
        stream.set_nonblocking(false)?;
        let answers = stream.try_clone()?;
        let closer = stream.try_clone()?;
        Ok(Some(ToolConnection {
            lines: Box::new(BufReader::new(stream)),
            answers: Box::new(Answers(answers)),
            close: Box::new(move || {
                let _ = closer.shutdown(Shutdown::Both);
            }),
        }))
    }
}

/// The write side of a connection, which tells the bridge the server is done when it drops:
/// the connection's other handles stay open until the send ends.
struct Answers(UnixStream);

impl Write for Answers {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl Drop for Answers {
    fn drop(&mut self) {
        let _ = self.0.shutdown(Shutdown::Write);
    }
}

/// The bridge an agent's CLI starts as its MCP server: connects to the tool server at
/// `socket` and moves bytes both ways, `input` to the server and the server's answers to
/// `output`, and returns when the server closes. At the end of `input` it tells the server
/// so, then passes on what the server still answers. The input is read on a thread of its
/// own, which a read that never ends leaves behind: the process exits once this returns.
///
/// # Errors
///
/// The server cannot be reached, or a copy fails.
pub fn proxy(
    socket: &Path,
    mut input: impl Read + Send + 'static,
    mut output: impl Write,
) -> io::Result<()> {
    let stream = UnixStream::connect(socket)?;
    let mut upstream = stream.try_clone()?;
    thread::spawn(move || {
        // A server gone before the end of the input is the copy below's to report.
        if io::copy(&mut input, &mut upstream).is_ok() {
            let _ = upstream.shutdown(Shutdown::Write);
        }
    });
    let mut downstream = &stream;
    io::copy(&mut downstream, &mut output).and_then(|_| output.flush())
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, Cursor};

    use super::*;

    #[test]
    fn a_server_is_a_socket_in_a_private_directory_removed_when_it_closes() {
        let listener = SocketToolHost::default().open().expect("a server opens");
        let mount = listener.mount();
        let socket = PathBuf::from(&mount.args[1]);
        assert_eq!(mount.args[0], "tool-proxy");
        assert_eq!(socket, mount.dir.join("s"));
        assert_eq!(
            mount.command,
            std::env::current_exe().expect("this test binary")
        );
        assert_eq!(mount.read_only, std::slice::from_ref(&mount.command));
        let name = mount.dir.file_name().expect("a name").to_string_lossy();
        assert!(name.starts_with("afkd-tools-"), "{name}");
        let mode = std::fs::metadata(&mount.dir)
            .expect("the dir")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700, "only its owner reaches the socket");
        let socket_mode = std::fs::metadata(&socket)
            .expect("the socket")
            .permissions()
            .mode();
        assert_eq!(socket_mode & 0o777, 0o600, "the socket is owner-only too");
        assert!(
            listener.accept(Duration::ZERO).expect("no error").is_none(),
            "nothing has connected"
        );
        let other = SocketToolHost::default()
            .open()
            .expect("a second server opens");
        assert_ne!(
            other.mount().dir,
            mount.dir,
            "each send has a server of its own"
        );
        drop(listener);
        assert!(!mount.dir.exists(), "the directory goes with the server");
    }

    #[test]
    fn the_proxy_moves_lines_both_ways_and_ends_when_the_server_closes() {
        let listener = SocketToolHost::default().open().expect("a server opens");
        let socket = PathBuf::from(&listener.mount().args[1]);
        let sent = "{\"id\":1,\"method\":\"ping\"}\n{\"id\":2,\"text\":\"日本 — ✓\"}\n";
        thread::scope(|scope| {
            let proxied = scope.spawn(|| {
                let mut output = Vec::new();
                proxy(&socket, Cursor::new(sent), &mut output).map(|()| output)
            });
            let connection = loop {
                if let Some(connection) = listener.accept(Duration::from_millis(10)).expect("ok") {
                    break connection;
                }
            };
            let ToolConnection {
                lines,
                mut answers,
                close,
            } = connection;
            // Echo each line back, numbered; the proxy shuts its write side at the end of
            // its input, so the lines end.
            let mut n = 0;
            for line in lines.lines() {
                n += 1;
                writeln!(answers, "{n}: {}", line.expect("a line")).expect("written");
            }
            writeln!(answers, "after the input ended").expect("written");
            // The server's answers end when its writer drops, though the connection's
            // closer is still held.
            drop(answers);
            let output = proxied.join().expect("no panic").expect("the proxy ran");
            close();
            assert_eq!(
                String::from_utf8(output).expect("UTF-8"),
                "1: {\"id\":1,\"method\":\"ping\"}\n2: {\"id\":2,\"text\":\"日本 — ✓\"}\nafter the input ended\n"
            );
        });
    }

    #[test]
    fn the_proxy_ends_when_the_server_closes_while_its_input_stays_open() {
        let listener = SocketToolHost::default().open().expect("a server opens");
        let socket = PathBuf::from(&listener.mount().args[1]);
        let (reader, _writer) = io::pipe().expect("a pipe");
        thread::scope(|scope| {
            let proxied = scope.spawn(|| {
                let mut output = Vec::new();
                proxy(&socket, reader, &mut output).map(|()| output)
            });
            let connection = loop {
                if let Some(connection) = listener.accept(Duration::from_millis(10)).expect("ok") {
                    break connection;
                }
            };
            let mut answers = connection.answers;
            writeln!(answers, "bye").expect("written");
            (connection.close)();
            let output = proxied.join().expect("no panic").expect("the proxy ran");
            assert_eq!(output, b"bye\n");
        });
    }

    #[test]
    fn a_proxy_with_no_server_says_so() {
        let dir = tempfile::tempdir().expect("a dir");
        let err = proxy(&dir.path().join("s"), Cursor::new(""), Vec::new())
            .expect_err("nothing listens there");
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }

    /// Writes the executable `from` to `to` by a rename over it, as an install does, so
    /// this process holds no write handle on the file a child runs.
    fn plant(from: &Path, to: &Path) {
        let source = std::fs::File::open(from).expect("the executable to plant");
        let status = std::process::Command::new("/bin/sh")
            .args([
                "-c",
                r#"cat > "$1.part" && chmod 755 "$1.part" && mv -f "$1.part" "$1""#,
                "sh",
            ])
            .arg(to)
            .stdin(source)
            .status()
            .expect("sh runs");
        assert!(
            status.success(),
            "planting {} failed: {status}",
            to.display()
        );
    }

    #[test]
    fn a_binary_replaced_by_a_rename_is_mounted_from_the_file_now_at_its_path() {
        use std::os::unix::fs::MetadataExt;
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};

        let root = tempfile::tempdir().expect("a dir");
        let base = root.path().join("tools");
        std::fs::create_dir(&base).expect("the base dir");
        let bin = root.path().join("bin — 日本 ✓");
        std::fs::create_dir(&bin).expect("the bin dir");
        let binary = bin
            .canonicalize()
            .expect("the dir's real path")
            .join("afkd");
        plant(Path::new("/bin/sh"), &binary);
        // A multicall shell runs as `sh` by its arg0, and `read` is a builtin, so the
        // process keeps running the planted image until its stdin closes.
        let mut child = Command::new(&binary)
            .arg0("sh")
            .args(["-c", "read -r line"])
            .stdin(Stdio::piped())
            .spawn()
            .expect("the planted sh starts");
        let exe = PathBuf::from(format!("/proc/{}/exe", child.id()));
        let before = std::fs::read_link(&exe).expect("the running binary");
        assert_eq!(before, binary);
        let open = OpenDirs::default();
        let mount = open_in(&base, before, &open)
            .expect("a server opens")
            .mount();
        assert_eq!(
            mount.command, binary,
            "an unreplaced binary is its own path"
        );
        assert_eq!(mount.read_only, std::slice::from_ref(&binary));

        plant(Path::new("/bin/sh"), &binary);
        let after = std::fs::read_link(&exe).expect("the running binary");
        let mut deleted = binary.clone().into_os_string();
        deleted.push(" (deleted)");
        assert_eq!(
            after,
            PathBuf::from(deleted),
            "the kernel names the replaced image by its old path and a suffix"
        );
        let mount = open_in(&base, after, &open)
            .expect("a server opens")
            .mount();
        assert_eq!(mount.command, binary);
        assert_eq!(mount.read_only, std::slice::from_ref(&binary));
        assert!(mount.command.is_file(), "{}", mount.command.display());
        let running = std::fs::metadata(&exe).expect("the old image").ino();
        let mounted = std::fs::metadata(&mount.command)
            .expect("the new file")
            .ino();
        assert_ne!(
            mounted, running,
            "the replacement is mounted, not the old image"
        );

        drop(child.stdin.take());
        child.wait().expect("the sh ends");
    }

    #[test]
    fn a_binary_removed_with_nothing_in_its_place_is_mounted_as_reported() {
        let root = tempfile::tempdir().expect("a dir");
        let running = root.path().join("afkd (deleted)");
        let mount = open_in(root.path(), running.clone(), &OpenDirs::default())
            .expect("a server opens")
            .mount();
        assert_eq!(mount.command, running);
        assert_eq!(mount.read_only, [running]);
    }

    #[test]
    fn a_host_holds_the_directory_of_a_server_it_has_open_and_no_other() {
        let host = SocketToolHost::default();
        let listener = host.open().expect("a server opens");
        let dir = listener.mount().dir;
        assert!(host.holds(&dir), "an open server's directory");
        assert!(
            host.clone().holds(&dir),
            "a clone shares the record of the host it came from"
        );
        assert!(
            !SocketToolHost::default().holds(&dir),
            "another host opened none"
        );

        // A directory made by hand, named as a server's is, is not one the host opened.
        let by_hand = tempfile::Builder::new()
            .prefix("afkd-tools-")
            .tempdir()
            .expect("a dir");
        assert!(!host.holds(by_hand.path()));
        assert!(!host.holds(&dir.join("s")), "a path inside it is not it");

        drop(listener);
        assert!(!host.holds(&dir), "closed with its server");
    }

    #[test]
    fn the_binary_a_jail_starts_is_afkd_whenever_the_running_file_is_afk() {
        let dir = tempfile::tempdir().expect("a dir");
        let (afk, afkd) = (dir.path().join("afk"), dir.path().join("afkd"));
        std::fs::write(&afk, "afk").expect("afk");
        std::fs::write(&afkd, "afkd").expect("afkd");
        let deleted = dir.path().join("afk (deleted)");
        // `afk`, and an `afk` a rename has replaced, which the kernel reports as deleted.
        assert_eq!(daemon_binary(afk.clone()), afkd);
        assert_eq!(daemon_binary(deleted.clone()), afkd, "replaced");
        // An `afk` removed with nothing in its place is still `afk`: the sibling stands.
        std::fs::remove_file(&afk).expect("remove afk");
        assert_eq!(daemon_binary(deleted), afkd, "removed");
        // `afkd` and any other binary are as they are, the test binary included.
        assert_eq!(daemon_binary(afkd.clone()), afkd);
        let running = std::env::current_exe().expect("this test binary");
        assert_eq!(daemon_binary(running.clone()), running);
    }

    #[test]
    fn a_server_opened_from_afk_mounts_afkd() {
        let dir = tempfile::tempdir().expect("a dir");
        let (afk, afkd) = (dir.path().join("afk"), dir.path().join("afkd"));
        std::fs::write(&afk, "afk").expect("afk");
        std::fs::write(&afkd, "afkd").expect("afkd");
        let listener = open_in(dir.path(), afk, &OpenDirs::default()).expect("a server opens");
        let mount = listener.mount();
        assert_eq!(mount.command, afkd);
        assert_eq!(mount.read_only, [afkd]);
    }

    #[test]
    fn a_socket_path_too_long_for_an_address_is_an_error_naming_it() {
        let root = tempfile::tempdir().expect("a dir");
        let base = root.path().join("ディレクトリ".repeat(6));
        std::fs::create_dir(&base).expect("the long dir");
        let running = std::env::current_exe().expect("this test binary");
        let err = open_in(&base, running, &OpenDirs::default())
            .map(|_| ())
            .expect_err("too long to bind");
        assert!(
            err.starts_with(&format!("the socket path {}", base.display())),
            "{err}"
        );
        assert!(
            err.ends_with("/s is longer than a socket address holds"),
            "{err}"
        );
    }
}

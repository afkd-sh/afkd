//! Nested jails under one supervisor (ADR-0084 §4, amended 2026-11-27): the kernel allows one
//! seccomp listener per process, so a listed `afkd jail-net --nest` gives its confined child a
//! control socket, and a listed launcher inside that child registers on it instead of raising
//! a filter of its own. The outer launcher then holds that launcher's subtree to the meet of
//! the two lists, on a proxy port of its own.
//!
//! - [`Nest`] is one list the supervisor decides by: its network, its proxy's port and the
//!   connections to that proxy the supervisor made.
//! - [`Nests`] is the outer one and every registered root beneath it. [`Nests::governing`]
//!   names the nest a thread falls under: the deepest registered root among its ancestors.
//! - [`serve_control`] takes registrations off the control socket one by one. Each comes on
//!   a fresh socketpair the registrant sends over it, so a reply goes to the one that asked;
//!   it holds the registrant's pidfd and its network, and is taken only when the pidfd is the
//!   sender's own process, so a process nests only itself. [`watch`] ends the nest when its
//!   root does.
//!
//! What a hostile child can make the launcher hold is bounded: at most [`MAX_NESTS`] nests,
//! a request of at most [`REQUEST_MAX`] bytes, and [`HANDSHAKE`] for the whole of one
//! registration.

use std::collections::HashMap;
use std::io::{self, BufRead as _, Read as _, Write as _};
use std::mem::{size_of, zeroed};
use std::net::{Ipv4Addr, TcpListener};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use afkd_sandbox::Network;
use afkd_system::jailchannel::{recv_fd, send_fd};

use crate::admit::Admitted;
use crate::proxy::{system_resolve, Proxy, ProxyCloser};

/// The most nests one launcher holds.
pub(crate) const MAX_NESTS: usize = 64;

/// The longest request a registrant sends: its network, as arguments joined by newlines.
const REQUEST_MAX: usize = 64 * 1024;

/// How long one whole registration may take, the registrant's sends and the reply included.
const HANDSHAKE: Duration = Duration::from_secs(2);

/// How long a registrant waits for its reply: the registrations ahead of it, each at most
/// [`HANDSHAKE`], come first.
const REPLY_WAIT: Duration = Duration::from_secs(30);

/// The most parents one walk follows, so a table that loops ends.
const WALK_MAX: usize = 4096;

/// One list the supervisor decides a call by.
#[derive(Debug)]
pub(crate) struct Nest {
    /// What the processes under it may reach.
    pub(crate) network: Network,
    /// The port of its proxy, on `127.0.0.1`.
    pub(crate) proxy_port: u16,
    /// Where the supervisor notes each connection to that proxy it made.
    pub(crate) admitted: Arc<Admitted>,
}

/// The jail's outer nest and the roots registered under it.
#[derive(Debug)]
pub(crate) struct Nests {
    /// The nest of the launcher's own list, for everything not under a registered root.
    outer: Arc<Nest>,
    /// The pid of the launcher's child, where the walk up from a thread ends.
    tree_root: libc::pid_t,
    /// The most roots it holds.
    cap: usize,
    /// The registered roots, by pid.
    roots: Mutex<HashMap<libc::pid_t, Arc<Nest>>>,
}

/// A registered root, until it ends.
#[derive(Debug)]
pub(crate) struct Root {
    /// Its pid, the one the nest is under.
    pub(crate) pid: libc::pid_t,
    /// Its pidfd, readable once it ends.
    pub(crate) pidfd: OwnedFd,
    /// Its nest.
    pub(crate) nest: Arc<Nest>,
    /// Ends its proxy.
    pub(crate) closer: ProxyCloser,
}

/// What a walk up from a thread found.
#[derive(Debug)]
struct Walk {
    /// The deepest registered root among its ancestors, itself included.
    nest: Option<Arc<Nest>>,
    /// Whether the walk ended at a root or at the tree's root, not outside the tree.
    inside: bool,
}

impl Nests {
    /// The outer launcher's nest `outer`, for a tree whose root is the process `tree_root`,
    /// holding at most `cap` registered roots.
    pub(crate) fn new(outer: Arc<Nest>, tree_root: libc::pid_t, cap: usize) -> Self {
        Self {
            outer,
            tree_root,
            cap,
            roots: Mutex::new(HashMap::new()),
        }
    }

    /// The nest thread `tid` falls under: the deepest registered root among its ancestors,
    /// else the outer one.
    ///
    /// # Errors
    ///
    /// `ESRCH` when a parent cannot be read, or the walk does not end: the thread is gone,
    /// or the table is not one.
    pub(crate) fn governing(&self, tid: libc::pid_t) -> Result<Arc<Nest>, i32> {
        let roots = lock(&self.roots).clone();
        if roots.is_empty() {
            return Ok(Arc::clone(&self.outer));
        }
        let walk = deepest(tid, proc_parent, &roots, self.tree_root)?;
        Ok(walk.nest.unwrap_or_else(|| Arc::clone(&self.outer)))
    }

    /// Makes `pid` a root asking for `requested`: its nest is the meet of that and the list
    /// it falls under now, with a proxy of its own, served on a thread.
    ///
    /// # Errors
    ///
    /// Why not, as a message: the cap is reached, the pid is a root already, it is outside
    /// the tree, or its proxy cannot open.
    pub(crate) fn admit(
        &self,
        pid: libc::pid_t,
        requested: &Network,
    ) -> Result<(Arc<Nest>, ProxyCloser), String> {
        let mut roots = lock(&self.roots);
        if roots.len() >= self.cap {
            return Err(format!("the jail holds {} nests already", self.cap));
        }
        if roots.contains_key(&pid) {
            return Err("this process is a nest already".to_owned());
        }
        let walk = deepest(pid, proc_parent, &roots, self.tree_root).map_err(|errno| {
            format!(
                "cannot tell where the process stands: {}",
                io::Error::from_raw_os_error(errno)
            )
        })?;
        if !walk.inside {
            return Err("the process is not inside the jail".to_owned());
        }
        let under = walk.nest.as_ref().unwrap_or(&self.outer);
        let mut lists = under.network.lists.clone();
        lists.extend(requested.lists.iter().cloned());
        let network = Network::of(lists);

        let own = |err: io::Error| format!("cannot open its proxy: {err}");
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(own)?;
        let proxy_port = listener.local_addr().map_err(own)?.port();
        let admitted = Arc::new(Admitted::default());
        let proxy = Proxy::new(
            listener,
            network.clone(),
            Arc::clone(&admitted),
            system_resolve,
        );
        let closer = proxy.closer().map_err(own)?;
        thread::spawn(move || proxy.serve());
        let nest = Arc::new(Nest {
            network,
            proxy_port,
            admitted,
        });
        roots.insert(pid, Arc::clone(&nest));
        Ok((nest, closer))
    }

    /// Forgets the root `pid`.
    pub(crate) fn remove(&self, pid: libc::pid_t) {
        lock(&self.roots).remove(&pid);
    }
}

/// The deepest root of `roots` among `start`'s ancestors, itself included, walking up with
/// `parent_of`, which gives a thread's `(Tgid, PPid)`. The walk ends at `tree_root`, or at a
/// pid of 1 or less, which is outside the tree.
///
/// # Errors
///
/// `ESRCH` when `parent_of` fails, or after [`WALK_MAX`] parents.
fn deepest(
    start: libc::pid_t,
    parent_of: impl Fn(libc::pid_t) -> Option<(libc::pid_t, libc::pid_t)>,
    roots: &HashMap<libc::pid_t, Arc<Nest>>,
    tree_root: libc::pid_t,
) -> Result<Walk, i32> {
    let mut at = start;
    for _ in 0..WALK_MAX {
        let (tgid, parent) = parent_of(at).ok_or(libc::ESRCH)?;
        if let Some(nest) = roots.get(&tgid) {
            return Ok(Walk {
                nest: Some(Arc::clone(nest)),
                inside: true,
            });
        }
        if tgid == tree_root {
            return Ok(Walk {
                nest: None,
                inside: true,
            });
        }
        if parent <= 1 {
            return Ok(Walk {
                nest: None,
                inside: false,
            });
        }
        at = parent;
    }
    Err(libc::ESRCH)
}

/// The thread group and the parent of process or thread `pid`, from `/proc/<pid>/status`.
fn proc_parent(pid: libc::pid_t) -> Option<(libc::pid_t, libc::pid_t)> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let field = |name: &str| -> Option<libc::pid_t> {
        status
            .lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix(':'))?
            .trim()
            .parse()
            .ok()
    };
    Some((field("Tgid")?, field("PPid")?))
}

/// The lock on `roots`, whatever a panic left in it.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Takes registrations from `control` until it ends, one at a time, and starts a [`watch`] on
/// each nest it admits.
pub(crate) fn serve_control(control: &UnixStream, nests: &Arc<Nests>) {
    loop {
        let private = match recv_fd(control) {
            Ok(fd) => UnixStream::from(fd),
            // A byte with no fd: nothing to register, and the next one may be.
            Err(err) if err.raw_os_error().is_none() && err.kind() == io::ErrorKind::Other => {
                continue;
            }
            Err(_) => return,
        };
        if let Ok(root) = register(nests, &private) {
            let nests = Arc::clone(nests);
            thread::spawn(move || watch(&nests, &root));
        }
    }
}

/// One registration on `private`, answered there: `ok <port>` and the root, or `refused <why>`
/// and the reason.
///
/// A descriptor that takes no timeouts is not a socket the registrant made for this, and a
/// write to it need not end: a pipe it filled, say. It gets no reply and the registration is
/// dropped at once, so a registrant cannot make the launcher wait on it.
pub(crate) fn register(nests: &Nests, private: &UnixStream) -> Result<Root, String> {
    let deadline = Instant::now() + HANDSHAKE;
    private
        .set_write_timeout(Some(HANDSHAKE))
        .and_then(|()| private.set_read_timeout(Some(HANDSHAKE)))
        .map_err(|err| format!("cannot reach the registrant: {err}"))?;
    let outcome = request(nests, private, deadline);
    let reply = match &outcome {
        Ok(root) => format!("ok {}\n", root.nest.proxy_port),
        Err(why) => format!("refused {}\n", why.replace('\n', " ")),
    };
    let _ = (&*private).write_all(reply.as_bytes());
    outcome
}

/// Reads one request from `private`, all of it before `deadline`, and admits it.
fn request(nests: &Nests, private: &UnixStream, deadline: Instant) -> Result<Root, String> {
    let pidfd = recv_fd(private).map_err(|err| format!("no pidfd came: {err}"))?;

    let mut length = [0u8; 4];
    read_by(private, &mut length, deadline)?;
    let length = u32::from_be_bytes(length) as usize;
    if length > REQUEST_MAX {
        return Err(format!("the request is over {REQUEST_MAX} bytes"));
    }
    let mut body = vec![0u8; length];
    read_by(private, &mut body, deadline)?;
    let body = String::from_utf8(body).map_err(|_| "the request is not text".to_owned())?;
    let args: Vec<String> = if body.is_empty() {
        Vec::new()
    } else {
        body.split('\n').map(str::to_owned).collect()
    };
    let requested =
        Network::from_args(&args).map_err(|why| format!("the network is bad: {why}"))?;

    let pid = pidfd_pid(&pidfd)?;
    if peer_pid(private)? != pid {
        return Err("the pidfd is not the sender's own".to_owned());
    }
    let (nest, closer) = nests.admit(pid, &requested)?;
    Ok(Root {
        pid,
        pidfd,
        nest,
        closer,
    })
}

/// Fills `buffer` from `stream`, all of it before `deadline`.
fn read_by(stream: &UnixStream, buffer: &mut [u8], deadline: Instant) -> Result<(), String> {
    let mut stream = stream;
    let mut done = 0;
    while done < buffer.len() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err("the request did not come in time".to_owned());
        }
        stream
            .set_read_timeout(Some(left))
            .map_err(|err| format!("cannot reach the registrant: {err}"))?;
        match stream.read(&mut buffer[done..]) {
            Ok(0) => return Err("the request ended short".to_owned()),
            Ok(read) => done += read,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(format!("the request did not come: {err}")),
        }
    }
    Ok(())
}

/// The pid `pidfd` names, as this process sees it.
fn pidfd_pid(pidfd: &OwnedFd) -> Result<libc::pid_t, String> {
    let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", pidfd.as_raw_fd()))
        .map_err(|err| format!("cannot read the pidfd: {err}"))?;
    info.lines()
        .find_map(|line| line.strip_prefix("Pid:"))
        .and_then(|pid| pid.trim().parse().ok())
        .filter(|pid| *pid > 0)
        .ok_or_else(|| "the descriptor is not a pidfd of a live process".to_owned())
}

/// The pid of the process that made the other end of `socket`.
fn peer_pid(socket: &UnixStream) -> Result<libc::pid_t, String> {
    // SAFETY: an all-zero `ucred` is a valid buffer for `SO_PEERCRED`.
    let mut cred: libc::ucred = unsafe { zeroed() };
    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: the buffer is `len` bytes, and the call writes at most that.
    let got = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &raw mut len,
        )
    };
    if got != 0 {
        return Err(format!(
            "cannot tell who registers: {}",
            io::Error::last_os_error()
        ));
    }
    Ok(cred.pid)
}

/// The registrant's side of [`register`]: asks the jail around it, over its control socket
/// `control`, to hold this process and what it starts to the meet of the jail's list and
/// `network`, and gives the port of the proxy that nest has.
///
/// # Errors
///
/// A message: the refusal as the jail gave it, or why the request did not go through.
pub(crate) fn enroll(control: RawFd, network: &Network) -> Result<u16, String> {
    let unreached = |err: io::Error| format!("cannot reach the jail around it: {err}");
    let request = network.to_args().join("\n");
    if request.len() > REQUEST_MAX {
        return Err(format!("its network list is over {REQUEST_MAX} bytes"));
    }
    let (ours, theirs) = UnixStream::pair().map_err(unreached)?;
    send_fd(control, theirs.as_raw_fd()).map_err(unreached)?;
    drop(theirs);
    // SAFETY: `pidfd_open` of this process makes a new fd or fails.
    let pidfd = unsafe { libc::syscall(libc::SYS_pidfd_open, libc::getpid(), 0u32) };
    if pidfd < 0 {
        return Err(unreached(io::Error::last_os_error()));
    }
    // SAFETY: the syscall returned a new fd, owned from here on.
    let pidfd = unsafe { OwnedFd::from_raw_fd(pidfd as RawFd) };
    ours.set_write_timeout(Some(HANDSHAKE)).map_err(unreached)?;
    ours.set_read_timeout(Some(REPLY_WAIT)).map_err(unreached)?;
    send_fd(ours.as_raw_fd(), pidfd.as_raw_fd()).map_err(unreached)?;
    let length = u32::try_from(request.len()).map_err(|_| "its network list is too long")?;
    (&ours)
        .write_all(&length.to_be_bytes())
        .and_then(|()| (&ours).write_all(request.as_bytes()))
        .map_err(unreached)?;
    let mut reply = String::new();
    io::BufReader::new(&ours)
        .read_line(&mut reply)
        .map_err(unreached)?;
    match reply.trim_end().split_once(' ') {
        Some(("ok", port)) => port
            .parse()
            .map_err(|_| format!("the jail around it gave a port that is not one: {port}")),
        Some(("refused", why)) => Err(format!("the jail around it refused the nest: {why}")),
        _ => Err("the jail around it gave no answer to its registration".to_owned()),
    }
}

/// Waits until `root`'s process ends, then forgets its nest and closes its proxy. The meet
/// holds until then, for the whole subtree: the program a nested launcher runs is `bwrap`
/// with its own pid namespace, so the root's death takes everything under it with it.
pub(crate) fn watch(nests: &Nests, root: &Root) {
    let mut poll = libc::pollfd {
        fd: root.pidfd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        // SAFETY: one live `pollfd`, polled with no timeout.
        let ready = unsafe { libc::poll(&raw mut poll, 1, -1) };
        if ready > 0 {
            break;
        }
        if ready < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            // Not ended: the nest stays, rather than its subtree falling back to the outer list.
            thread::sleep(Duration::from_millis(100));
        }
    }
    nests.remove(root.pid);
    root.closer.close();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decide::{decide, Address, Call, Verdict};
    use std::process::Command;

    type Pid = libc::pid_t;

    fn network(lists: &[&[&str]]) -> Network {
        let mut args = Vec::new();
        for list in lists {
            args.push("--list".to_owned());
            args.extend(list.iter().map(ToString::to_string));
        }
        Network::from_args(&args).unwrap()
    }

    fn outer(lists: &[&[&str]]) -> Arc<Nest> {
        Arc::new(Nest {
            network: network(lists),
            proxy_port: 1111,
            admitted: Arc::new(Admitted::default()),
        })
    }

    fn own_pid() -> Pid {
        Pid::try_from(std::process::id()).unwrap()
    }

    fn own_tid() -> Pid {
        // SAFETY: `gettid` takes nothing and cannot fail.
        Pid::try_from(unsafe { libc::syscall(libc::SYS_gettid) }).unwrap()
    }

    fn pidfd_of(pid: Pid) -> OwnedFd {
        // SAFETY: `pidfd_open` makes a new fd or fails.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0u32) };
        assert!(fd >= 0, "{}", io::Error::last_os_error());
        // SAFETY: the syscall returned a new fd, owned from here on.
        unsafe { OwnedFd::from_raw_fd(RawFd::try_from(fd).unwrap()) }
    }

    /// A `Nests` for a tree rooted at this test process.
    fn nests(cap: usize) -> Nests {
        Nests::new(
            outer(&[&["a.localhost:80", "b.localhost:80"]]),
            own_pid(),
            cap,
        )
    }

    /// A fake table of `(pid, tgid, ppid)`.
    fn table(rows: &[(Pid, Pid, Pid)]) -> impl Fn(Pid) -> Option<(Pid, Pid)> + '_ {
        move |pid| {
            rows.iter()
                .find(|row| row.0 == pid)
                .map(|row| (row.1, row.2))
        }
    }

    fn roots_of(pids: &[Pid]) -> HashMap<Pid, Arc<Nest>> {
        pids.iter()
            .map(|pid| (*pid, outer(&[&["a.localhost:80"]])))
            .collect()
    }

    #[test]
    fn the_walk_finds_the_deepest_root_and_stops_at_the_tree() {
        // 100 is the tree's root; 200 a root under it, 300 a root under that; 400 a thread
        // of 300's child 350; 500 and 900 stand outside.
        let rows = [
            (100, 100, 1),
            (200, 200, 100),
            (300, 300, 200),
            (350, 350, 300),
            (400, 350, 300),
            (250, 250, 200),
            (500, 500, 1),
            (900, 900, 500),
        ];
        let both = roots_of(&[200, 300]);
        let walk = deepest(400, table(&rows), &both, 100).unwrap();
        assert!(Arc::ptr_eq(walk.nest.as_ref().unwrap(), &both[&300]));
        assert!(walk.inside);

        let walk = deepest(250, table(&rows), &both, 100).unwrap();
        assert!(Arc::ptr_eq(walk.nest.as_ref().unwrap(), &both[&200]));

        // A root's own thread group counts: the walk asks the thread's Tgid first.
        let walk = deepest(300, table(&rows), &both, 100).unwrap();
        assert!(Arc::ptr_eq(walk.nest.as_ref().unwrap(), &both[&300]));

        // Under no root it stops at the tree's root, inside it.
        let walk = deepest(250, table(&rows), &roots_of(&[300]), 100).unwrap();
        assert!(walk.nest.is_none() && walk.inside);

        // Outside the tree the walk ends at pid 1 and says so.
        let walk = deepest(900, table(&rows), &both, 100).unwrap();
        assert!(walk.nest.is_none() && !walk.inside);
    }

    #[test]
    fn a_broken_read_and_a_loop_fail_with_esrch() {
        let rows = [(100, 100, 1), (200, 200, 100)];
        let roots = roots_of(&[7]);
        // 300 has no row.
        assert_eq!(
            deepest(300, table(&rows), &roots, 100).map(|_| ()),
            Err(libc::ESRCH)
        );
        // A parent that is gone halfway fails the walk, not ends it at the outer list.
        assert_eq!(
            deepest(200, |pid| (pid == 200).then_some((200, 250)), &roots, 100).map(|_| ()),
            Err(libc::ESRCH)
        );
        // 5 and 6 are each other's parent: the walk is bounded.
        let steps = std::cell::Cell::new(0usize);
        let looped = |pid: Pid| {
            steps.set(steps.get() + 1);
            Some((pid, if pid == 5 { 6 } else { 5 }))
        };
        assert_eq!(
            deepest(5, looped, &roots, 100).map(|_| ()),
            Err(libc::ESRCH)
        );
        assert_eq!(steps.get(), WALK_MAX);
    }

    /// Sends a registration of `pidfd` and `body`, with a declared length of `declared`, on a
    /// fresh socketpair; what `register` returns and what it replied.
    fn ask(
        nests: &Nests,
        pidfd: Option<&OwnedFd>,
        body: &[u8],
        declared: usize,
    ) -> (Result<Root, String>, String) {
        let (ours, theirs) = UnixStream::pair().unwrap();
        if let Some(pidfd) = pidfd {
            send_fd(ours.as_raw_fd(), pidfd.as_raw_fd()).unwrap();
        }
        (&ours)
            .write_all(&u32::try_from(declared).unwrap().to_be_bytes())
            .unwrap();
        (&ours).write_all(body).unwrap();
        let outcome = register(nests, &theirs);
        ours.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut reply = String::new();
        io::BufReader::new(&ours).read_line(&mut reply).unwrap();
        (outcome, reply)
    }

    fn list_body(entries: &[&str]) -> Vec<u8> {
        let mut args = vec!["--list"];
        args.extend(entries);
        args.join("\n").into_bytes()
    }

    #[test]
    fn a_registration_of_oneself_is_answered_with_the_nests_port() {
        let nests = nests(4);
        let body = list_body(&["a.localhost:80"]);
        let own = pidfd_of(own_pid());
        let (outcome, reply) = ask(&nests, Some(&own), &body, body.len());
        let root = outcome.unwrap();
        assert_eq!(root.pid, own_pid());
        assert_eq!(reply, format!("ok {}\n", root.nest.proxy_port));

        let meet = network(&[&["a.localhost:80", "b.localhost:80"], &["a.localhost:80"]]);
        let governing = nests.governing(own_tid()).unwrap();
        assert_eq!(governing.network, meet);
        assert_eq!(governing.proxy_port, root.nest.proxy_port);
        assert_ne!(governing.proxy_port, 1111);

        // Its own port is its proxy, and the supervisor's verdict on that port is the nest's.
        let to_proxy = Address::Inet(([127, 0, 0, 1], governing.proxy_port).into());
        assert!(matches!(
            decide(
                Call::Connect,
                &to_proxy,
                &governing.network,
                governing.proxy_port
            ),
            Verdict::Perform
        ));
    }

    #[test]
    fn a_registration_that_must_be_refused_is_refused_with_its_own_reply() {
        let body = list_body(&["a.localhost:80"]);
        let own = pidfd_of(own_pid());

        // A second registration of the same pid.
        let nests_a = nests(4);
        ask(&nests_a, Some(&own), &body, body.len()).0.unwrap();
        let (outcome, reply) = ask(&nests_a, Some(&own), &body, body.len());
        assert!(outcome.is_err());
        assert_eq!(reply, "refused this process is a nest already\n");

        // A pidfd of another process.
        let parent = pidfd_of(Pid::try_from(std::os::unix::process::parent_id()).unwrap());
        let (outcome, reply) = ask(&nests(4), Some(&parent), &body, body.len());
        assert!(outcome.is_err());
        assert_eq!(reply, "refused the pidfd is not the sender's own\n");

        // A request past the bound, declared and never sent.
        let (outcome, reply) = ask(&nests(4), Some(&own), b"", REQUEST_MAX + 1);
        assert!(outcome.is_err());
        assert_eq!(
            reply,
            format!("refused the request is over {REQUEST_MAX} bytes\n")
        );

        // An entry before any list.
        let (outcome, reply) = ask(&nests(4), Some(&own), b"github.com:443", 14);
        assert!(outcome.is_err());
        assert!(reply.starts_with("refused the network is bad: "), "{reply}");

        // No pidfd, only bytes.
        let (outcome, reply) = ask(&nests(4), None, b"", 0);
        assert!(outcome.is_err());
        assert!(reply.starts_with("refused no pidfd came: "), "{reply}");

        // The cap: a child admitted directly holds the only place.
        let capped = nests(1);
        let mut child = Command::new("sleep").arg("5").spawn().unwrap();
        capped
            .admit(
                Pid::try_from(child.id()).unwrap(),
                &network(&[&["a.localhost:80"]]),
            )
            .unwrap();
        let (outcome, reply) = ask(&capped, Some(&own), &body, body.len());
        assert!(outcome.is_err());
        assert_eq!(reply, "refused the jail holds 1 nests already\n");
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn a_registrant_enrolls_over_the_control_socket() {
        let nests = Arc::new(nests(4));
        let (control, far) = UnixStream::pair().unwrap();
        let serving = Arc::clone(&nests);
        thread::spawn(move || serve_control(&far, &serving));
        let port = enroll(control.as_raw_fd(), &network(&[&["a.localhost:80"]])).unwrap();
        let governing = nests.governing(own_tid()).unwrap();
        assert_eq!(governing.proxy_port, port);
        // The same process again is a nest already, and the refusal is its own to read.
        let err = enroll(control.as_raw_fd(), &network(&[&["a.localhost:80"]])).unwrap_err();
        assert_eq!(
            err,
            "the jail around it refused the nest: this process is a nest already"
        );
    }

    /// The write end of a pipe with no room left, which is no socket.
    fn full_pipe() -> (OwnedFd, OwnedFd) {
        let mut ends: [RawFd; 2] = [0; 2];
        // SAFETY: `ends` holds the two descriptors `pipe` writes.
        assert_eq!(unsafe { libc::pipe(ends.as_mut_ptr()) }, 0);
        // SAFETY: both are new descriptors, owned from here on.
        let (read, write) =
            unsafe { (OwnedFd::from_raw_fd(ends[0]), OwnedFd::from_raw_fd(ends[1])) };
        let fd = write.as_raw_fd();
        // SAFETY: plain flag and write calls on a descriptor this function owns.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
            let chunk = [0u8; 4096];
            while libc::write(fd, chunk.as_ptr().cast(), chunk.len()) > 0 {}
            libc::fcntl(fd, libc::F_SETFL, flags);
        }
        // The read end stays open, so a write blocks rather than fails.
        (read, write)
    }

    #[test]
    fn a_full_pipe_in_place_of_a_socket_holds_no_registration() {
        let nests = Arc::new(nests(4));
        let (_read, write) = full_pipe();
        let started = Instant::now();
        let outcome = register(&nests, &UnixStream::from(write));
        assert!(outcome.is_err());
        assert!(started.elapsed() < HANDSHAKE, "{:?}", started.elapsed());

        // Through the control socket: the pipe is dropped and the next one is answered.
        let (control, far) = UnixStream::pair().unwrap();
        let serving = Arc::clone(&nests);
        thread::spawn(move || serve_control(&far, &serving));
        let (_read, write) = full_pipe();
        send_fd(control.as_raw_fd(), write.as_raw_fd()).unwrap();
        let started = Instant::now();
        let port = enroll(control.as_raw_fd(), &network(&[&["a.localhost:80"]])).unwrap();
        assert!(started.elapsed() < 2 * HANDSHAKE, "{:?}", started.elapsed());
        assert_eq!(nests.governing(own_tid()).unwrap().proxy_port, port);
    }

    #[test]
    fn a_process_outside_the_tree_is_refused() {
        // The tree is rooted at a process that is not this one's ancestor.
        let mut other = Command::new("sleep").arg("5").spawn().unwrap();
        let nests = Nests::new(
            outer(&[&["a.localhost:80"]]),
            Pid::try_from(other.id()).unwrap(),
            4,
        );
        let err = nests.admit(own_pid(), &Network::default()).unwrap_err();
        assert_eq!(err, "the process is not inside the jail");
        other.kill().unwrap();
        other.wait().unwrap();
    }

    #[test]
    fn a_watch_ends_the_nest_with_its_root() {
        let nests = nests(4);
        let mut child = Command::new("sleep").arg("0.3").spawn().unwrap();
        let pid = Pid::try_from(child.id()).unwrap();
        let (nest, closer) = nests.admit(pid, &network(&[&["a.localhost:80"]])).unwrap();
        let port = nest.proxy_port;
        let root = Root {
            pid,
            pidfd: pidfd_of(pid),
            nest,
            closer,
        };
        assert_eq!(lock(&nests.roots).len(), 1);
        assert!(std::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_ok());

        watch(&nests, &root);
        assert!(lock(&nests.roots).is_empty());
        assert!(
            std::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_err(),
            "the nest's proxy still accepts"
        );
        child.wait().unwrap();
    }
}

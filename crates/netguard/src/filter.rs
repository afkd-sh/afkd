//! The seccomp filter every process in a sandbox runs under (ADR-0084 §3). It refuses every
//! socket but a Unix, a netlink and, under a network list, a TCP one, so no UDP, raw or other
//! protocol leaves; it refuses TCP Fast Open's `sendto`, which would connect past `connect`,
//! and `io_uring`, whose operations no filter sees. Under a list it hands `connect`, `bind`
//! and `listen` to afkd's supervisor ([`crate::supervise`]), which checks and performs them.
//!
//! A classic BPF program reads the syscall's number, its architecture and the low 32 bits of
//! its arguments, never memory, which is why the address check is the supervisor's.

/// What the filter does with a syscall it has decided: one of the kernel's `SECCOMP_RET_*`
/// values, the errno in the low 16 bits of an `ERRNO` one.
type Action = u32;

/// Lets the syscall run.
const ALLOW: Action = libc::SECCOMP_RET_ALLOW;
/// Stops the syscall and hands it to the process holding the filter's listener.
const NOTIFY: Action = libc::SECCOMP_RET_USER_NOTIF;
/// Kills the whole process: a syscall of an architecture the filter was not written for.
const KILL: Action = libc::SECCOMP_RET_KILL_PROCESS;

/// The kernel's `AUDIT_ARCH_*` for the architecture afkd was built for, the only one whose
/// syscall numbers the filter knows.
#[cfg(target_arch = "x86_64")]
const AUDIT_ARCH: u32 = 0xC000_003E;
#[cfg(target_arch = "aarch64")]
const AUDIT_ARCH: u32 = 0xC000_00B7;

/// The bit an x32 syscall's number carries on `x86_64`: another table of syscalls, refused
/// whole.
#[cfg(target_arch = "x86_64")]
const X32_SYSCALL_BIT: u32 = 0x4000_0000;

/// Where `seccomp_data` holds the syscall number, the architecture, and the low half of each
/// argument, little-endian on both architectures afkd builds for.
const NR: u32 = 0;
/// The offset of `seccomp_data`'s architecture.
const ARCH: u32 = 4;

/// `SOCK_NONBLOCK` and `SOCK_CLOEXEC` share `socket`'s type argument, below this mask.
const SOCK_TYPE_MASK: u32 = 0xf;

/// The offset of the low 32 bits of argument `index` in `seccomp_data`.
const fn arg(index: u32) -> u32 {
    16 + 8 * index
}

/// An `ERRNO` action that fails the syscall with `errno`.
const fn errno(errno: i32) -> Action {
    libc::SECCOMP_RET_ERRNO | (errno as u32 & libc::SECCOMP_RET_DATA)
}

/// Which filter a sandbox gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    /// `network []`: no TCP socket at all, and no supervisor.
    Nothing,
    /// A network list: TCP sockets, whose `connect`, `bind` and `listen` the supervisor
    /// decides.
    Listed,
}

/// Where a jump goes: the next instruction, or a label's.
#[derive(Debug, Clone, Copy)]
enum Jump {
    Next,
    To(&'static str),
}

/// One instruction of the program as it is written, before its labels are resolved.
#[derive(Debug, Clone, Copy)]
enum Ins {
    /// Loads the 32-bit word at this offset of `seccomp_data`.
    Load(u32),
    /// Ands the loaded word with a constant.
    And(u32),
    /// Jumps on the loaded word equal to a constant.
    Eq(u32, Jump, Jump),
    /// Jumps on the loaded word sharing a bit with a constant.
    Set(u32, Jump, Jump),
    /// Jumps on the loaded word at least a constant.
    #[cfg_attr(
        not(target_arch = "x86_64"),
        expect(dead_code, reason = "x86_64's x32 check")
    )]
    AtLeast(u32, Jump, Jump),
    /// Returns an action.
    Ret(Action),
    /// Names the next instruction.
    Label(&'static str),
}

/// The classic BPF opcodes the program is made of.
const BPF_LD_W_ABS: u16 = 0x20;
const BPF_ALU_AND_K: u16 = 0x54;
const BPF_JMP_JEQ_K: u16 = 0x15;
const BPF_JMP_JSET_K: u16 = 0x45;
const BPF_JMP_JGE_K: u16 = 0x35;
const BPF_RET_K: u16 = 0x06;

/// The program for `mode`, ready for `seccomp(SECCOMP_SET_MODE_FILTER)`.
pub(crate) fn program(mode: Mode) -> Vec<libc::sock_filter> {
    assemble(&source(mode))
}

/// The program for `mode` as written.
fn source(mode: Mode) -> Vec<Ins> {
    use Ins::{And, Eq, Label, Load, Ret, Set};
    use Jump::{Next, To};
    let mut ins = vec![Load(ARCH), Eq(AUDIT_ARCH, Next, To("kill")), Load(NR)];
    #[cfg(target_arch = "x86_64")]
    ins.push(Ins::AtLeast(X32_SYSCALL_BIT, To("enosys"), Next));
    let calls: [(libc::c_long, &'static str); 10] = [
        (libc::SYS_socket, "socket"),
        (libc::SYS_connect, "decide"),
        (libc::SYS_bind, "decide"),
        (libc::SYS_listen, "decide"),
        (libc::SYS_sendto, "flags_in_3"),
        (libc::SYS_sendmsg, "flags_in_2"),
        (libc::SYS_sendmmsg, "flags_in_3"),
        (libc::SYS_io_uring_setup, "enosys"),
        (libc::SYS_io_uring_enter, "enosys"),
        (libc::SYS_io_uring_register, "enosys"),
    ];
    for (nr, label) in calls {
        ins.push(Eq(nr as u32, To(label), Next));
    }
    ins.extend([
        Ret(ALLOW),
        Label("socket"),
        Load(arg(0)),
        Eq(libc::AF_UNIX as u32, To("allow"), Next),
        Eq(libc::AF_NETLINK as u32, To("allow"), Next),
        Eq(libc::AF_INET as u32, To("inet"), Next),
        Eq(libc::AF_INET6 as u32, To("inet"), Next),
        Ret(errno(libc::EAFNOSUPPORT)),
        Label("inet"),
    ]);
    match mode {
        Mode::Nothing => ins.push(Ret(errno(libc::EACCES))),
        Mode::Listed => ins.extend([
            Load(arg(1)),
            And(SOCK_TYPE_MASK),
            Eq(libc::SOCK_STREAM as u32, Next, To("eacces")),
            Load(arg(2)),
            Eq(0, To("allow"), Next),
            Eq(libc::IPPROTO_TCP as u32, To("allow"), To("eacces")),
        ]),
    }
    ins.extend([
        Label("flags_in_3"),
        Load(arg(3)),
        Set(libc::MSG_FASTOPEN as u32, To("eacces"), To("allow")),
        Label("flags_in_2"),
        Load(arg(2)),
        Set(libc::MSG_FASTOPEN as u32, To("eacces"), To("allow")),
        Label("decide"),
        Ret(match mode {
            Mode::Nothing => ALLOW,
            Mode::Listed => NOTIFY,
        }),
        Label("allow"),
        Ret(ALLOW),
        Label("eacces"),
        Ret(errno(libc::EACCES)),
        Label("enosys"),
        Ret(errno(libc::ENOSYS)),
        Label("kill"),
        Ret(KILL),
    ]);
    ins
}

/// `source` as BPF, each jump made relative to the instruction after it.
///
/// # Panics
///
/// On a label written twice or never, or a jump further than 255 instructions: a fault in
/// [`source`], which the tests run for every mode.
fn assemble(source: &[Ins]) -> Vec<libc::sock_filter> {
    let mut labels = std::collections::BTreeMap::new();
    let mut at = 0;
    for ins in source {
        match ins {
            Ins::Label(name) => {
                assert!(labels.insert(*name, at).is_none(), "label {name} twice");
            }
            _ => at += 1,
        }
    }
    let mut out = Vec::with_capacity(at);
    for ins in source {
        let here = out.len();
        let jump = |jump: Jump| -> u8 {
            match jump {
                Jump::Next => 0,
                Jump::To(name) => {
                    let to = *labels
                        .get(name)
                        .unwrap_or_else(|| panic!("no label {name}"));
                    u8::try_from(to - here - 1).unwrap_or_else(|_| panic!("{name} too far"))
                }
            }
        };
        let (code, jt, jf, k) = match *ins {
            Ins::Label(_) => continue,
            Ins::Load(offset) => (BPF_LD_W_ABS, 0, 0, offset),
            Ins::And(k) => (BPF_ALU_AND_K, 0, 0, k),
            Ins::Eq(k, t, f) => (BPF_JMP_JEQ_K, jump(t), jump(f), k),
            Ins::Set(k, t, f) => (BPF_JMP_JSET_K, jump(t), jump(f), k),
            Ins::AtLeast(k, t, f) => (BPF_JMP_JGE_K, jump(t), jump(f), k),
            Ins::Ret(action) => (BPF_RET_K, 0, 0, action),
        };
        out.push(libc::sock_filter { code, jt, jf, k });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `program` returns for a syscall `nr` of `arch` with `args`: a classic BPF
    /// interpreter for the instructions [`assemble`] writes.
    fn run(program: &[libc::sock_filter], arch: u32, nr: libc::c_long, args: [u64; 6]) -> u32 {
        let word = |offset: u32| -> u32 {
            match offset {
                NR => nr as u32,
                ARCH => arch,
                _ => {
                    let index = ((offset - 16) / 8) as usize;
                    args[index] as u32
                }
            }
        };
        let (mut pc, mut acc) = (0usize, 0u32);
        loop {
            let ins = program[pc];
            pc += 1;
            let k = ins.k;
            let jump = |taken: bool| usize::from(if taken { ins.jt } else { ins.jf });
            match ins.code {
                BPF_LD_W_ABS => acc = word(k),
                BPF_ALU_AND_K => acc &= k,
                BPF_JMP_JEQ_K => pc += jump(acc == k),
                BPF_JMP_JSET_K => pc += jump(acc & k != 0),
                BPF_JMP_JGE_K => pc += jump(acc >= k),
                BPF_RET_K => return k,
                other => panic!("unknown opcode {other:#x}"),
            }
        }
    }

    fn socket(domain: i32, kind: i32, protocol: i32) -> [u64; 6] {
        [domain as u64, kind as u64, protocol as u64, 0, 0, 0]
    }

    #[test]
    fn a_listed_sandbox_gets_tcp_and_local_sockets_and_nothing_else() {
        let listed = program(Mode::Listed);
        let nothing = program(Mode::Nothing);
        let stream = libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC;
        // (label, socket's arguments, listed, nothing).
        let cases = [
            (
                "tcp",
                socket(libc::AF_INET, stream, 0),
                ALLOW,
                errno(libc::EACCES),
            ),
            (
                "tcp6 by protocol",
                socket(libc::AF_INET6, libc::SOCK_STREAM, libc::IPPROTO_TCP),
                ALLOW,
                errno(libc::EACCES),
            ),
            (
                "udp",
                socket(libc::AF_INET, libc::SOCK_DGRAM, 0),
                errno(libc::EACCES),
                errno(libc::EACCES),
            ),
            (
                "udp6 non-blocking",
                socket(libc::AF_INET6, libc::SOCK_DGRAM | libc::SOCK_NONBLOCK, 0),
                errno(libc::EACCES),
                errno(libc::EACCES),
            ),
            (
                "raw",
                socket(libc::AF_INET, libc::SOCK_RAW, libc::IPPROTO_ICMP),
                errno(libc::EACCES),
                errno(libc::EACCES),
            ),
            (
                "sctp as a stream",
                socket(libc::AF_INET, libc::SOCK_STREAM, libc::IPPROTO_SCTP),
                errno(libc::EACCES),
                errno(libc::EACCES),
            ),
            (
                "mptcp",
                socket(libc::AF_INET, libc::SOCK_STREAM, 262),
                errno(libc::EACCES),
                errno(libc::EACCES),
            ),
            (
                "unix",
                socket(libc::AF_UNIX, libc::SOCK_DGRAM, 0),
                ALLOW,
                ALLOW,
            ),
            (
                "netlink",
                socket(libc::AF_NETLINK, libc::SOCK_RAW, 0),
                ALLOW,
                ALLOW,
            ),
            (
                "packet",
                socket(libc::AF_PACKET, libc::SOCK_RAW, 0),
                errno(libc::EAFNOSUPPORT),
                errno(libc::EAFNOSUPPORT),
            ),
            (
                "vsock",
                socket(libc::AF_VSOCK, libc::SOCK_STREAM, 0),
                errno(libc::EAFNOSUPPORT),
                errno(libc::EAFNOSUPPORT),
            ),
        ];
        for (label, args, under_list, under_nothing) in cases {
            assert_eq!(
                run(&listed, AUDIT_ARCH, libc::SYS_socket, args),
                under_list,
                "{label} under a list"
            );
            assert_eq!(
                run(&nothing, AUDIT_ARCH, libc::SYS_socket, args),
                under_nothing,
                "{label} under network []"
            );
        }
    }

    #[test]
    fn connect_bind_and_listen_go_to_the_supervisor_under_a_list() {
        let listed = program(Mode::Listed);
        let nothing = program(Mode::Nothing);
        for nr in [libc::SYS_connect, libc::SYS_bind, libc::SYS_listen] {
            assert_eq!(
                run(&listed, AUDIT_ARCH, nr, [3, 0, 16, 0, 0, 0]),
                NOTIFY,
                "{nr}"
            );
            assert_eq!(
                run(&nothing, AUDIT_ARCH, nr, [3, 0, 16, 0, 0, 0]),
                ALLOW,
                "{nr}"
            );
        }
    }

    #[test]
    fn fast_open_io_uring_and_a_foreign_architecture_are_refused() {
        for mode in [Mode::Listed, Mode::Nothing] {
            let program = program(mode);
            let fast_open = libc::MSG_FASTOPEN as u64 | libc::MSG_NOSIGNAL as u64;
            assert_eq!(
                run(
                    &program,
                    AUDIT_ARCH,
                    libc::SYS_sendto,
                    [3, 0, 9, fast_open, 0, 0]
                ),
                errno(libc::EACCES)
            );
            assert_eq!(
                run(
                    &program,
                    AUDIT_ARCH,
                    libc::SYS_sendmmsg,
                    [3, 0, 2, fast_open, 0, 0]
                ),
                errno(libc::EACCES)
            );
            assert_eq!(
                run(
                    &program,
                    AUDIT_ARCH,
                    libc::SYS_sendmsg,
                    [3, 0, fast_open, 0, 0, 0]
                ),
                errno(libc::EACCES)
            );
            let plain = libc::MSG_NOSIGNAL as u64;
            assert_eq!(
                run(
                    &program,
                    AUDIT_ARCH,
                    libc::SYS_sendto,
                    [3, 0, 9, plain, 0, 0]
                ),
                ALLOW
            );
            assert_eq!(
                run(
                    &program,
                    AUDIT_ARCH,
                    libc::SYS_sendmsg,
                    [3, 0, plain, 0, 0, 0]
                ),
                ALLOW
            );
            for nr in [
                libc::SYS_io_uring_setup,
                libc::SYS_io_uring_enter,
                libc::SYS_io_uring_register,
            ] {
                assert_eq!(run(&program, AUDIT_ARCH, nr, [0; 6]), errno(libc::ENOSYS));
            }
            assert_eq!(run(&program, AUDIT_ARCH, libc::SYS_openat, [0; 6]), ALLOW);
            assert_eq!(run(&program, 0x4000_0003, libc::SYS_socket, [0; 6]), KILL);
            #[cfg(target_arch = "x86_64")]
            assert_eq!(
                run(
                    &program,
                    AUDIT_ARCH,
                    libc::SYS_socket | libc::c_long::from(X32_SYSCALL_BIT),
                    socket(libc::AF_INET, libc::SOCK_DGRAM, 0)
                ),
                errno(libc::ENOSYS)
            );
        }
    }
}

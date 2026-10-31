//! The host-load sampler (ADR-0080): whole-machine CPU, memory and network read off
//! `/proc` once a second on the daemon, since `afkd top` is always a client and may be
//! attached from another machine. Pure parsers and delta math, plus a thin effectful
//! [`HostLoadSampler`]. Every reading is the instantaneous one-second delta, unsmoothed,
//! and any fault yields no sample rather than a wrong one.
//!
//! The network rate sums the physical interfaces, those the kernel gives a `device` link
//! under `/sys/class/net`, since every byte that enters or leaves the host crosses one of
//! them exactly once, while a tunnel, a bridge or a `veth` pair would count it again. A
//! host with no physical interface, such as a container whose `eth0` is a `veth`, sums
//! every interface but `lo` instead.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

/// One host-load reading for the whole machine, each field over the interval since the
/// previous sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostLoad {
    /// Whole-host CPU busy share since the previous sample, `0..=100`.
    pub cpu_pct: u8,
    /// `MemTotal − MemAvailable`, bytes.
    pub mem_used: u64,
    /// `MemTotal`, bytes.
    pub mem_total: u64,
    /// Receive rate summed over the physical interfaces, bytes/second.
    pub rx_bps: u64,
    /// Transmit rate, same basis.
    pub tx_bps: u64,
}

/// The raw counters one pass over `/proc` yields. `at` is the measured read instant, so a
/// rate divides by the real elapsed time rather than the nominal tick.
#[derive(Debug, Clone, Copy)]
struct Counters {
    /// The `cpu` line's busy jiffies (`total − idle − iowait`).
    busy: u64,
    /// The `cpu` line's total jiffies over its first eight fields.
    total: u64,
    /// `rx_bytes` summed over the physical interfaces.
    rx: u64,
    /// `tx_bytes`, same basis.
    tx: u64,
    /// When this pass was read.
    at: Instant,
}

/// The busy and total jiffies on `/proc/stat`'s aggregate `cpu` line, or `None`. The total
/// sums only the first eight fields, since `guest` and `guest_nice` are already inside
/// `user` and `nice`; busy is the total less `idle` and `iowait`. A short or unparseable
/// line is a fault rather than a share computed off an unread zero.
fn parse_cpu(stat: &str) -> Option<(u64, u64)> {
    let line = stat
        .lines()
        .find(|l| l.split_whitespace().next() == Some("cpu"))?;
    let fields: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .take(8)
        .map(|f| f.parse::<u64>().ok())
        .collect::<Option<Vec<u64>>>()?;
    if fields.len() < 8 {
        return None;
    }
    let total: u64 = fields.iter().sum();
    let busy = total.saturating_sub(fields[3]).saturating_sub(fields[4]);
    Some((busy, total))
}

/// `MemTotal` and `MemAvailable` from `/proc/meminfo`, in bytes, or `None`. A kernel with
/// no `MemAvailable` yields no sample: `MemFree` excludes the reclaimable page cache and
/// would show a healthy box as nearly out of memory.
fn parse_meminfo(meminfo: &str) -> Option<(u64, u64)> {
    let field = |key: &str| -> Option<u64> {
        meminfo
            .lines()
            .find_map(|line| line.strip_prefix(key)?.trim().strip_suffix(" kB"))?
            .trim()
            .parse::<u64>()
            .ok()?
            .checked_mul(1024)
    };
    Some((field("MemTotal:")?, field("MemAvailable:")?))
}

/// The `rx_bytes`/`tx_bytes` sums over `/proc/net/dev`'s rows for the `physical`
/// interfaces, or over every row but `lo` when `physical` is empty: after two header rows,
/// the 1st and 9th counters of each row. A short or unparseable row is skipped, never
/// counted as zero; an unreadable file is the caller's `None`.
fn parse_net_dev(net_dev: &str, physical: &BTreeSet<String>) -> (u64, u64) {
    let counted = |name: &str| {
        if physical.is_empty() {
            name != "lo"
        } else {
            physical.contains(name)
        }
    };
    let mut rx = 0u64;
    let mut tx = 0u64;
    for line in net_dev.lines().skip(2) {
        let Some((name, counters)) = line.split_once(':') else {
            continue;
        };
        if !counted(name.trim()) {
            continue;
        }
        let fields: Vec<&str> = counters.split_whitespace().collect();
        let (Some(row_rx), Some(row_tx)) = (fields.first(), fields.get(8)) else {
            continue;
        };
        let (Ok(row_rx), Ok(row_tx)) = (row_rx.parse::<u64>(), row_tx.parse::<u64>()) else {
            continue;
        };
        rx = rx.saturating_add(row_rx);
        tx = tx.saturating_add(row_tx);
    }
    (rx, tx)
}

/// The names under `class_net` (the kernel's `/sys/class/net`) that have a `device` entry,
/// which the kernel gives a physical NIC (ethernet, wifi, wwan, a VM's virtio NIC) and not
/// `lo`, a tunnel, a bridge, a `veth` pair, a bond, a VLAN or a dummy. An unreadable
/// directory names none.
fn physical_interfaces(class_net: &Path) -> BTreeSet<String> {
    let Ok(entries) = fs::read_dir(class_net) else {
        return BTreeSet::new();
    };
    entries
        .filter_map(Result::ok)
        .filter(|entry| entry.path().join("device").exists())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect()
}

/// The busy share between two jiffy readings, `0..=100`, rounded half up. No jiffies moved
/// or a counter that went backwards, as after a hot-unplugged CPU, reads an honest zero
/// rather than a spike.
fn cpu_pct(prev: (u64, u64), now: (u64, u64)) -> u8 {
    let (Some(busy), Some(total)) = (now.0.checked_sub(prev.0), now.1.checked_sub(prev.1)) else {
        return 0;
    };
    if total == 0 {
        return 0;
    }
    ((100 * busy + total / 2) / total).min(100) as u8
}

/// A byte counter's rate over the measured `elapsed`; a shrinking counter or a zero-length
/// interval reads `0` rather than a spike or a division by zero.
fn rate(prev: u64, now: u64, elapsed: Duration) -> u64 {
    let secs = elapsed.as_secs_f64();
    if secs <= 0.0 {
        return 0;
    }
    match now.checked_sub(prev) {
        Some(delta) => (delta as f64 / secs) as u64,
        None => 0,
    }
}

/// The daemon's `/proc` reader. The first call primes the counters and returns `None`,
/// since an uptime average would be the one reading that is not "now". A fault returns
/// `None` and keeps the previous counters, so the next sample just spans a longer
/// interval.
#[derive(Debug, Default)]
pub struct HostLoadSampler {
    /// The previous pass, or `None` before the first one.
    prev: Option<Counters>,
}

impl HostLoadSampler {
    /// Reads `/proc` once and returns the load since the previous read, or `None` on the
    /// priming call and on any fault.
    pub fn sample(&mut self) -> Option<HostLoad> {
        // coverage: reads the live `/proc`, which cannot be fixtured; every decision is a
        // pure fn above, tested against real file text.
        let stat = fs::read_to_string("/proc/stat").ok()?;
        let meminfo = fs::read_to_string("/proc/meminfo").ok()?;
        let net_dev = fs::read_to_string("/proc/net/dev").ok()?;
        let (busy, total) = parse_cpu(&stat)?;
        let (mem_total, mem_available) = parse_meminfo(&meminfo)?;
        let physical = physical_interfaces(Path::new("/sys/class/net"));
        let (rx, tx) = parse_net_dev(&net_dev, &physical);
        let now = Counters {
            busy,
            total,
            rx,
            tx,
            at: Instant::now(),
        };
        let load = self.prev.map(|prev| {
            let elapsed = now.at.saturating_duration_since(prev.at);
            HostLoad {
                cpu_pct: cpu_pct((prev.busy, prev.total), (now.busy, now.total)),
                mem_used: mem_total.saturating_sub(mem_available),
                mem_total,
                rx_bps: rate(prev.rx, now.rx, elapsed),
                tx_bps: rate(prev.tx, now.tx, elapsed),
            }
        });
        self.prev = Some(now);
        load
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write as _;

    /// A real `/proc/stat` head: the aggregate line, two per-core lines, and the
    /// non-`cpu` counters that follow them.
    const STAT: &str = "\
cpu  2255 34 2290 22625563 6290 127 456 0 0 0
cpu0 1132 34 1441 11311718 3675 127 438 0 0 0
cpu1 1123 0 849 11313845 2614 0 18 0 0 0
intr 114930548 113199788 3 0 0 0 0 0 0 1 0 0 0
ctxt 1990473
btime 1759000000
processes 2915
procs_running 1
procs_blocked 0
";

    /// The same host one second later: +100 busy jiffies (user+system), +900 idle.
    const STAT_LATER: &str = "\
cpu  2305 34 2340 22626463 6290 127 456 0 0 0
cpu0 1157 34 1466 11312168 3675 127 438 0 0 0
";

    /// A `/proc/meminfo` head, in the kernel's field order and padding.
    const MEMINFO: &str = "\
MemTotal:       16311236 kB
MemFree:          254892 kB
MemAvailable:   10173548 kB
Buffers:          109228 kB
Cached:          8654216 kB
SwapCached:            0 kB
Active:          6320120 kB
Inactive:        7452988 kB
Dirty:               624 kB
Writeback:             0 kB
AnonPages:       5010444 kB
Mapped:          1290844 kB
Shmem:            412208 kB
Slab:             702116 kB
SwapTotal:       4194300 kB
SwapFree:        4194300 kB
";

    /// `/proc/net/dev` with both header rows, `lo`, and two real interfaces —
    /// including names carrying a digit, which the `':'` split must not confuse
    /// with a counter.
    const NET_DEV: &str = "\
Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
    lo: 9876543   12345    0    0    0     0          0         0  9876543   12345    0    0    0     0       0          0
  eth0: 1000000    9001    0    0    0     0          0        12   250000    4500    0    0    0     0       0          0
 wlan0:  500000    3000    1    2    0     0          0         3    75000    1200    0    0    0     0       0          0
";

    #[test]
    fn cpu_share_per_delta() {
        // The fixture reads the aggregate line only — the per-core lines below it must
        // not be summed in — as (busy, total) jiffies.
        let prev = parse_cpu(STAT).unwrap();
        let later = parse_cpu(STAT_LATER).unwrap();
        let total = 2255 + 34 + 2290 + 22_625_563 + 6290 + 127 + 456;
        assert_eq!(prev, (total - 22_625_563 - 6290, total));
        let cases = [
            // 100 busy jiffies out of the 1000 that moved: exactly 10%.
            (prev, later, 10),
            // 62.5% rounds half up, not down to 62.
            ((0, 0), (5, 8), 63),
            // A busy delta past the total (counters sampled a hair apart) clamps at 100
            // rather than overshooting.
            ((0, 0), (12, 10), 100),
            // No jiffies moved: 0, and nothing divides by zero.
            (prev, prev, 0),
            // A counter reset reads 0 rather than a spike.
            (later, prev, 0),
        ];
        for (from, to, expected) in cases {
            assert_eq!(cpu_pct(from, to), expected, "{from:?} -> {to:?}");
        }
    }

    #[test]
    fn rate_per_delta() {
        let cases = [
            // 600 kB over a measured half second is 1.2 MB/s, not 600 kB/s.
            (1_000_000, 1_600_000, Duration::from_millis(500), 1_200_000),
            // A zero-length interval reads 0 rather than dividing by zero.
            (0, 1_000, Duration::ZERO, 0),
            // A counter reset reads 0 rather than a spike.
            (4_000_000_000, 12_345, Duration::from_secs(1), 0),
        ];
        for (prev, now, elapsed, expected) in cases {
            assert_eq!(rate(prev, now, elapsed), expected, "{prev} -> {now}");
        }
    }

    #[test]
    fn proc_parsers_read_a_whole_file_or_nothing() {
        // A short read, per-core lines with no aggregate, and a line cut mid-number:
        // no sample, never a share off half a line or a zero the kernel never wrote.
        for stat in [
            "cpu  2255 34 2290\n",
            "cpu0 1132 34 1441 11311718 3675 127 438 0\n",
            "cpu  2255 34 22\u{fffd}0 226 6290 127 456 0\n",
        ] {
            assert_eq!(parse_cpu(stat), None, "{stat:?}");
        }
        // The full file parses to bytes (it is in kB); a kernel too old to publish
        // MemAvailable gives no sample rather than one built out of MemFree.
        assert_eq!(
            parse_meminfo(MEMINFO),
            Some((16_311_236 * 1024, 10_173_548 * 1024))
        );
        let older: String = MEMINFO
            .lines()
            .filter(|l| !l.starts_with("MemAvailable:"))
            .fold(String::new(), |mut out, l| {
                let _ = writeln!(out, "{l}");
                out
            });
        assert_eq!(parse_meminfo(&older), None);
        // eth0 + wlan0 both ways; `lo`'s 9.8M is excluded, and the distinct tx values
        // prove the 9th-field offset. A row cut short carries no tx counter and a
        // full-width garbled row reported nothing, so both are skipped whole; a
        // `lo`-only host moves no external traffic.
        let partial = format!("{NET_DEV}  eth1: 42 1 0 0\n");
        let garbled = format!("{NET_DEV}  eth1: 4\u{fffd}2 1 0 0 0 0 0 0 99 1 0 0 0 0 0 0\n");
        let lo_only: String = NET_DEV.lines().take(3).fold(String::new(), |mut out, l| {
            let _ = writeln!(out, "{l}");
            out
        });
        for (net_dev, expected) in [
            (NET_DEV.to_owned(), (1_500_000, 325_000)),
            (partial, (1_500_000, 325_000)),
            (garbled, (1_500_000, 325_000)),
            (lo_only, (0, 0)),
        ] {
            assert_eq!(
                parse_net_dev(&net_dev, &BTreeSet::new()),
                expected,
                "{net_dev}"
            );
        }
    }

    /// `/proc/net/dev` on a host whose one download comes in over a `WireGuard` tunnel, read
    /// beside a Docker bridge and its veth: the tunnel's bytes arrive on the NIC encrypted
    /// and again on `wg0-example` decrypted.
    const NET_DEV_TUNNEL: &str = "\
Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
    lo: 9876543   12345    0    0    0     0          0         0  9876543   12345    0    0    0     0       0          0
enp0s31f6: 1447000    1100    0    0    0     0          0         4    61000     700    0    0    0     0       0          0
br-9667a1b582c2:    3000      30    0    0    0     0          0         0     2000      20    0    0    0     0       0          0
docker0:       0       0    0    0    0     0          0         0        0       0    0    0    0     0       0          0
veth223028a:    3000      30    0    0    0     0          0         0     2000      20    0    0    0     0       0          0
wg0-example: 1348000    1000    0    0    0     0          0         0    40000     500    0    0    0     0       0          0
";

    #[test]
    fn only_physical_interfaces_are_counted_when_the_host_has_any() {
        // The NIC alone carries every byte that enters or leaves the host once, so the
        // tunnel, the bridge and its veth add nothing on top of it.
        let physical = BTreeSet::from(["enp0s31f6".to_owned()]);
        assert_eq!(
            parse_net_dev(NET_DEV_TUNNEL, &physical),
            (1_447_000, 61_000)
        );
        // A physical name with no row, as a NIC unplugged between the two reads, counts
        // nothing rather than failing the sample.
        let gone = BTreeSet::from(["enp0s31f6".to_owned(), "wlan0".to_owned()]);
        assert_eq!(parse_net_dev(NET_DEV_TUNNEL, &gone), (1_447_000, 61_000));
        // A container has no physical NIC, its `eth0` being a veth, so every interface
        // but `lo` is summed rather than reading zero.
        assert_eq!(
            parse_net_dev(NET_DEV_TUNNEL, &BTreeSet::new()),
            (
                1_447_000 + 3000 + 3000 + 1_348_000,
                61_000 + 2000 + 2000 + 40_000
            )
        );
    }

    #[test]
    fn a_physical_interface_is_one_with_a_device_link() {
        // Lay out `/sys/class/net` as the kernel does: a NIC has a `device` entry, while
        // `lo`, a tunnel and a bridge do not.
        let root = std::env::temp_dir().join(format!("afkd-hostload-{}", std::process::id()));
        for name in ["lo", "enp0s31f6", "wg0-example", "docker0", "wlp2s0"] {
            fs::create_dir_all(root.join(name)).unwrap();
        }
        fs::create_dir_all(root.join("enp0s31f6/device")).unwrap();
        fs::create_dir_all(root.join("wlp2s0/device")).unwrap();
        let found = physical_interfaces(&root);
        let missing = physical_interfaces(&root.join("absent"));
        fs::remove_dir_all(&root).unwrap();
        assert_eq!(
            found,
            BTreeSet::from(["enp0s31f6".to_owned(), "wlp2s0".to_owned()])
        );
        // An unreadable directory names no NIC, so the sum falls back to all but `lo`.
        assert_eq!(missing, BTreeSet::new());
    }

    #[test]
    fn the_first_sample_primes_and_returns_nothing() {
        // The priming call has no previous pass to delta against, so it reports
        // nothing rather than an uptime average. (The second call reads the live
        // host, so only its shape is assertable.)
        let mut sampler = HostLoadSampler::default();
        assert_eq!(sampler.sample(), None);
        if let Some(load) = sampler.sample() {
            assert!(load.cpu_pct <= 100, "the share is a percentage");
            assert!(load.mem_total > 0, "a live host reports its memory");
            assert!(load.mem_used <= load.mem_total, "used never exceeds total");
        }
    }
}

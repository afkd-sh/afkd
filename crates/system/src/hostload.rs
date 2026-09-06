//! The **host load** sampler (ADR-0080): whole-machine CPU, memory and network
//! read off `/proc`, once a second, on the daemon.
//!
//! `afkd top` is always a *client* (ADR-0060 [D3] retired the in-process
//! dashboard), so a dashboard that read its own `/proc` would report the wrong
//! machine the moment anyone attached over TCP. The numbers are therefore sampled
//! **here**, on the daemon, and shipped over the control wire as telemetry; the
//! client only renders them. This module is constructed in exactly one place, the
//! daemon's `run_headless`.
//!
//! The split is `cgroup.rs`'s: pure parsers + delta math over text, unit-tested
//! against fixture strings, plus a thin effectful [`HostLoadSampler`] that reads
//! the three files and threads the previous counters. Every reading is the
//! **instantaneous** one-second delta — no smoothing, no moving average, no decay
//! — so a busy box looks busy on the tick it is busy, exactly as `top -d 1` shows
//! it. Any read or parse fault yields no sample at all rather than a wrong one.
//!
//! ## The interface sum double-counts bridges and veth pairs
//!
//! The network rate sums **every** interface but `lo`, because afkd has no
//! interface picker (a deliberate non-goal) and no way to know which of a host's
//! NICs an operator considers "the uplink". On a host running containers a packet
//! crossing a `veth` pair and then a bridge is counted on each of them, so the
//! rate reads high. That is the visible cost of having no picker, and it is
//! recorded here rather than papered over with a heuristic that would be wrong on
//! some other host.
//!
//! afkd is Linux-only, so nothing here is `cfg`-gated: `/proc` is simply there.

use std::fs;
use std::time::{Duration, Instant};

/// One host-load reading — the whole machine, not per core and not per process.
/// Every field is an instantaneous value over the interval since the previous
/// sample; the wire carries exactly these five numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostLoad {
    /// Whole-host CPU busy share since the previous sample, `0..=100`.
    pub cpu_pct: u8,
    /// `MemTotal − MemAvailable`, bytes.
    pub mem_used: u64,
    /// `MemTotal`, bytes.
    pub mem_total: u64,
    /// Receive rate summed over every interface but `lo`, bytes/second.
    pub rx_bps: u64,
    /// Transmit rate, same basis.
    pub tx_bps: u64,
}

/// The raw counters one pass over `/proc` yields — the state a delta is taken
/// against. `at` is the *measured* read instant, so a rate is divided by the real
/// elapsed time between two passes rather than by the nominal tick.
#[derive(Debug, Clone, Copy)]
struct Counters {
    /// The `cpu` line's busy jiffies (`total − idle − iowait`).
    busy: u64,
    /// The `cpu` line's total jiffies over its first eight fields.
    total: u64,
    /// `rx_bytes` summed over every interface but `lo`.
    rx: u64,
    /// `tx_bytes`, same basis.
    tx: u64,
    /// When this pass was read.
    at: Instant,
}

/// The busy and total jiffies on `/proc/stat`'s aggregate `cpu` line, or `None`
/// when the file carries no such line (or a short one).
///
/// Only the leading `cpu` line counts — a per-core `cpu0` is skipped, since the
/// strip reports the whole host. The total sums the **first eight** fields
/// (`user nice system idle iowait irq softirq steal`) and stops there: `guest` and
/// `guest_nice` are already counted inside `user`/`nice`, so summing all ten would
/// double-count them. `busy` is the total less `idle` (field 4) and `iowait`
/// (field 5). Fewer than eight fields — or one that does not parse — is a fault, and a
/// fault yields no sample rather than a share computed off a zero that was never read.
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

/// `MemTotal` and `MemAvailable` from `/proc/meminfo`, **in bytes** (the file is
/// kB), or `None` when either is missing.
///
/// A kernel too old to publish `MemAvailable` yields no sample rather than a wrong
/// one: `MemFree` is not the same number (it excludes the reclaimable page cache),
/// and reporting it as "available" would show a healthy box as nearly out of
/// memory.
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

/// The `rx_bytes`/`tx_bytes` sums over `/proc/net/dev`, excluding `lo`.
///
/// The file leads with **two** header rows, which are skipped; each row after them
/// is `<iface>: <16 counters>`, of which the 1st after the colon is `rx_bytes` and
/// the 9th is `tx_bytes`. A row carrying fewer than nine counters, or one whose counters
/// do not parse (a partial read), is **skipped** — never counted as a zero it did not
/// report. A host with only `lo` legitimately moves no external traffic and sums to
/// `(0, 0)` — there is no failure case here, so this is total; an unreadable *file* is the
/// caller's `None`.
fn parse_net_dev(net_dev: &str) -> (u64, u64) {
    let mut rx = 0u64;
    let mut tx = 0u64;
    for line in net_dev.lines().skip(2) {
        let Some((name, counters)) = line.split_once(':') else {
            continue;
        };
        if name.trim() == "lo" {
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

/// The busy share between two `(busy, total)` jiffy readings, `0..=100`, rounded
/// half up.
///
/// Reads `0` when the interval moved no jiffies at all (a sub-tick gap: no
/// division by zero) and when either counter went *backwards* — a counter reset
/// (a hot-unplugged CPU, a rebooted container host) must read as an honest zero
/// rather than as a spike off a nonsense delta.
fn cpu_pct(prev: (u64, u64), now: (u64, u64)) -> u8 {
    let (Some(busy), Some(total)) = (now.0.checked_sub(prev.0), now.1.checked_sub(prev.1)) else {
        return 0;
    };
    if total == 0 {
        return 0;
    }
    ((100 * busy + total / 2) / total).min(100) as u8
}

/// A byte counter's rate in bytes/second over the **measured** `elapsed`.
///
/// A shrinking counter (a 32-bit wrap, an interface that went away between passes)
/// contributes `0` for that tick instead of a spike, and a zero-length interval
/// reads `0` rather than dividing by zero.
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

/// The daemon's `/proc` reader: one [`sample`](HostLoadSampler::sample) per tick,
/// each returning the delta against the previous pass.
///
/// The **first** call primes the counters and returns `None` — there is no
/// previous pass to delta against, and an uptime-average first reading would be
/// the one number on the board that is not "now". A read or parse fault likewise
/// returns `None` and leaves the previous counters untouched, so the next good
/// sample simply spans a longer interval — harmless, since both the CPU share and
/// the rates are computed against the measured elapsed and the counters themselves
/// are monotonic.
#[derive(Debug, Default)]
pub struct HostLoadSampler {
    /// The previous pass, or `None` before the first one.
    prev: Option<Counters>,
}

impl HostLoadSampler {
    /// A sampler with no previous pass — the next `sample` primes it.
    pub fn new() -> Self {
        Self::default()
    }

    /// Read `/proc` once and return the load since the previous read, or `None` on
    /// the priming call and on any read/parse fault.
    pub fn sample(&mut self) -> Option<HostLoad> {
        // coverage: Category-A effectful body — it reads the live `/proc`
        // pseudo-filesystem, whose numbers are the host's and cannot be fixtured.
        // Every liftable decision (the three parsers, the share and the rate math)
        // is a pure fn above, unit-tested against real file text.
        let stat = fs::read_to_string("/proc/stat").ok()?;
        let meminfo = fs::read_to_string("/proc/meminfo").ok()?;
        let net_dev = fs::read_to_string("/proc/net/dev").ok()?;
        let (busy, total) = parse_cpu(&stat)?;
        let (mem_total, mem_available) = parse_meminfo(&meminfo)?;
        let (rx, tx) = parse_net_dev(&net_dev);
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
    fn a_normal_delta_yields_a_rounded_busy_share() {
        // 100 busy jiffies out of 1000 moved: exactly 10%, read off the aggregate
        // line only (the per-core lines below it must not be summed in).
        let prev = parse_cpu(STAT).unwrap();
        let now = parse_cpu(STAT_LATER).unwrap();
        let total = 2255 + 34 + 2290 + 22625563 + 6290 + 127 + 456;
        assert_eq!(prev, (total - 22625563 - 6290, total));
        assert_eq!(now.1 - prev.1, 1000, "the fixture moves 1000 jiffies");
        assert_eq!(cpu_pct(prev, now), 10);
    }

    #[test]
    fn the_share_rounds_half_up() {
        // 5 of 8 jiffies is 62.5% — half up, so 63 rather than a floored 62.
        assert_eq!(cpu_pct((0, 0), (5, 8)), 63);
        // …and a fully-pegged interval clamps at 100 rather than overshooting.
        assert_eq!(cpu_pct((10, 10), (110, 110)), 100);
    }

    #[test]
    fn a_zero_length_delta_reads_zero() {
        // Two identical passes: no jiffies moved at all, so the share is 0 and
        // nothing divides by zero.
        let same = parse_cpu(STAT).unwrap();
        assert_eq!(cpu_pct(same, same), 0);
    }

    #[test]
    fn a_counter_reset_reads_zero_rather_than_a_spike() {
        // The second pass sits *below* the first (a counter reset), on both the
        // jiffy share and the byte rate.
        let high = parse_cpu(STAT_LATER).unwrap();
        let low = parse_cpu(STAT).unwrap();
        assert_eq!(cpu_pct(high, low), 0);
        assert_eq!(rate(4_000_000_000, 12_345, Duration::from_secs(1)), 0);
    }

    #[test]
    fn a_rate_divides_by_the_measured_elapsed() {
        // Half a second of gap over 600 kB is 1.2 MB/s, not 600 kB/s: the tick is
        // measured, never assumed.
        assert_eq!(
            rate(1_000_000, 1_600_000, Duration::from_millis(500)),
            1_200_000
        );
        // A zero-length interval reads 0 rather than dividing by zero.
        assert_eq!(rate(0, 1_000, Duration::ZERO), 0);
    }

    #[test]
    fn a_meminfo_without_mem_available_yields_no_sample() {
        // A kernel too old to publish MemAvailable: no sample rather than a wrong
        // one built out of MemFree.
        let older: String = MEMINFO
            .lines()
            .filter(|l| !l.starts_with("MemAvailable:"))
            .map(|l| format!("{l}\n"))
            .collect();
        assert_eq!(parse_meminfo(&older), None);
        // The full file parses to bytes (the file is kB).
        assert_eq!(
            parse_meminfo(MEMINFO),
            Some((16_311_236 * 1024, 10_173_548 * 1024))
        );
    }

    #[test]
    fn net_dev_sums_every_interface_but_lo() {
        // eth0 + wlan0 on both directions; `lo`'s 9.8M is excluded, and the
        // distinct tx values prove the 9th-field offset (a 1st-field read would
        // report the rx sum on both).
        assert_eq!(parse_net_dev(NET_DEV), (1_500_000, 325_000));
    }

    #[test]
    fn net_dev_skips_a_partial_row_and_a_lo_only_host() {
        // A row cut short mid-read carries no tx counter: skipped, not counted as
        // a rx-only interface.
        let partial = format!("{NET_DEV}  eth1: 42 1 0 0\n");
        assert_eq!(parse_net_dev(&partial), (1_500_000, 325_000));
        // …and a full-width row whose counters are garbled is skipped whole rather than
        // contributing the zero it never reported.
        let garbled = format!("{NET_DEV}  eth1: 4\u{fffd}2 1 0 0 0 0 0 0 99 1 0 0 0 0 0 0\n");
        assert_eq!(parse_net_dev(&garbled), (1_500_000, 325_000));
        // A host with only `lo` moves no external traffic — (0, 0), not a fault.
        let lo_only: String = NET_DEV.lines().take(3).map(|l| format!("{l}\n")).collect();
        assert_eq!(parse_net_dev(&lo_only), (0, 0));
    }

    #[test]
    fn a_partial_stat_line_yields_no_sample() {
        // A short read leaves fewer than the eight fields the total needs: None,
        // rather than a share computed off half a line.
        assert_eq!(parse_cpu("cpu  2255 34 2290\n"), None);
        // …as does a file with per-core lines but no aggregate one.
        assert_eq!(
            parse_cpu("cpu0 1132 34 1441 11311718 3675 127 438 0\n"),
            None
        );
        // …and so does a line cut mid-number, which `str::parse` rejects: a garbled field
        // is a fault, never a zero the kernel never reported.
        assert_eq!(
            parse_cpu("cpu  2255 34 22\u{fffd}0 226 6290 127 456 0\n"),
            None
        );
    }

    #[test]
    fn the_first_sample_primes_and_returns_nothing() {
        // The priming call has no previous pass to delta against, so it reports
        // nothing rather than an uptime average. (The second call reads the live
        // host, so only its shape is assertable.)
        let mut sampler = HostLoadSampler::new();
        assert_eq!(sampler.sample(), None);
        if let Some(load) = sampler.sample() {
            assert!(load.cpu_pct <= 100, "the share is a percentage");
            assert!(load.mem_total > 0, "a live host reports its memory");
            assert!(load.mem_used <= load.mem_total, "used never exceeds total");
        }
    }
}

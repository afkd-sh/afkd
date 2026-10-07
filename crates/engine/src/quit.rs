//! The order a graceful quit stops services in (ADR-0026's 2026-10-07 amendment).
//!
//! A quit may only change the **order** services stop in, never what any of them shows:
//! every state stays true. So the quit looks up how long each service typically runs,
//! sorts the services into run-time bands, slowest first, and stops one band at a time
//! with the ordinary per-service stop, waiting for every service in a band to settle
//! `stopped` before it stops the next. A service in a later band works exactly as if no
//! quit were pending until its band is reached. A service that keeps a detached process
//! alive (ADR-0040, a bot launched with `detached=true`) is taken out of the bands and
//! stopped only after all of them, whatever its run time.
//!
//! This module is the pure part: the run-time lookup over the [`RunTimes`] seam, the
//! bands, and the [`QuitOrder`] the supervisor's drain walks. Nothing new is stored —
//! the times are the run records already on disk and the last run time the daemon
//! already holds in memory.

use std::collections::BTreeMap;
use std::time::Duration;

use afkd_config::{fold_name, instance_base};

/// Where a quit reads the run times it orders services by. Satisfied by the daemon over
/// what it already has; the [`NoRunTimes`] default knows nothing, so every service lands
/// in the slowest band and the quit stops them all at once.
pub trait RunTimes: Send + Sync {
    /// The elapsed times of up to `n` of `service`'s newest **finished** runs recorded
    /// on disk (the run dirs `afkd runs` reads), newest first. Empty when it has none.
    fn recorded(&self, service: &str, n: usize) -> Vec<Duration>;

    /// The time `service`'s last run took, as the daemon holds it in memory (the
    /// `run 36s` `afkd status` shows), or `None` when it has not run since the daemon
    /// started.
    fn last(&self, service: &str) -> Option<Duration>;
}

/// The [`RunTimes`] that knows no time at all: every service is unknown, so a quit puts
/// them all in the slowest band and stops them together.
pub struct NoRunTimes;

impl RunTimes for NoRunTimes {
    fn recorded(&self, _service: &str, _n: usize) -> Vec<Duration> {
        Vec::new()
    }

    fn last(&self, _service: &str) -> Option<Duration> {
        None
    }
}

/// How many of a service's newest finished runs its typical time is the median of.
pub const TYPICAL_RUNS: usize = 10;

const MINUTE: Duration = Duration::from_secs(60);

/// The run-time bands a quit stops services in, slowest first, by their labels. The
/// bands grow toward the slow end because every band adds one more wait, while the short
/// services can all go together at the end:
///
/// | band | typical run time                     | label       |
/// |------|--------------------------------------|-------------|
/// | 0    | over 2 h, or no time known at all    | `over 2h`   |
/// | 1    | 30 min to 2 h, both ends included    | `30m to 2h` |
/// | 2    | 5 min up to, not including, 30 min   | `5m to 30m` |
/// | 3    | under 5 min                          | `under 5m`  |
///
/// An empty band is skipped: it adds no wait.
pub(crate) const BANDS: [&str; 4] = ["over 2h", "30m to 2h", "5m to 30m", "under 5m"];

/// The label of the final stage: the services that keep a detached process alive.
pub(crate) const LAST: &str = "last (keeps a detached process)";

/// The [`BANDS`] index `time` falls in. No time counts as the slowest: a service that has
/// never run since the daemon started could be anything.
pub(crate) fn band(time: Option<Duration>) -> usize {
    match time {
        None => 0,
        Some(t) if t > 120 * MINUTE => 0,
        Some(t) if t >= 30 * MINUTE => 1,
        Some(t) if t >= 5 * MINUTE => 2,
        Some(_) => 3,
    }
}

/// `service`'s typical run time. A service that keeps its run records on disk
/// (`keep_runs always`) uses the median of its newest [`TYPICAL_RUNS`] finished runs —
/// a median, so one three-hour build or a crash after three seconds does not drag it —
/// and falls back to its last run in memory when the disk holds none. A service that
/// keeps only its failures (`keep_runs on_fail`) would give a median of failures, so it
/// uses its last run in memory alone. `None` when neither knows a time.
pub(crate) fn typical(times: &dyn RunTimes, service: &str, keeps_runs: bool) -> Option<Duration> {
    if !keeps_runs {
        return times.last(service);
    }
    median(times.recorded(service, TYPICAL_RUNS)).or_else(|| times.last(service))
}

/// The median of `times`: the middle one, or the mean of the two middle ones for an even
/// count. `None` for no times.
fn median(mut times: Vec<Duration>) -> Option<Duration> {
    times.sort_unstable();
    let mid = times.len() / 2;
    match times.len() {
        0 => None,
        n if n % 2 == 1 => Some(times[mid]),
        _ => Some((times[mid - 1] + times[mid]) / 2),
    }
}

/// The key a service is ordered under: its instance family's folded base, so every copy
/// of an `instances N`/`auto` pool stops in the same stage — a family-addressed control
/// is then served or refused for the whole family at once. An ordinary service is its
/// own family.
pub(crate) fn family_key(name: &str) -> String {
    fold_name(instance_base(name).unwrap_or(name))
}

/// One service still running at the quit, as the quit orders it.
pub(crate) struct Member {
    /// The service's name.
    pub(crate) name: String,
    /// Its typical run time ([`typical`]), `None` when unknown.
    pub(crate) time: Option<Duration>,
    /// Whether it keeps a detached process alive right now.
    pub(crate) keeps_detached: bool,
}

/// One stage of a quit: the families it stops together.
pub(crate) struct Stage {
    /// What the stage is, for the daemon log: a [`BANDS`] label or [`LAST`].
    pub(crate) label: &'static str,
    /// The [`family_key`]s it stops, sorted.
    pub(crate) keys: Vec<String>,
}

/// The stages a quit walks, in order, and how far it has got.
pub(crate) struct QuitOrder {
    stages: Vec<Stage>,
    /// How many stages have begun.
    begun: usize,
}

impl QuitOrder {
    /// Order the services still running at the quit. A family is one unit: its time is
    /// the slowest its members know — a freshly minted copy with no time does not drag a
    /// known pool into the slowest band — and unknown only when no member knows one; it
    /// goes last when any member keeps a detached process alive. The units fill the
    /// bands slowest first, empty bands are skipped, and the detached keepers form a
    /// final stage after every band.
    pub(crate) fn plan(members: impl IntoIterator<Item = Member>) -> Self {
        // Per family: the slowest known time, and whether any member keeps a detached
        // process. A `BTreeMap` so each stage's keys come out sorted.
        let mut families: BTreeMap<String, (Option<Duration>, bool)> = BTreeMap::new();
        for member in members {
            let (time, keeps_detached) = families.entry(family_key(&member.name)).or_default();
            *time = (*time).max(member.time);
            *keeps_detached |= member.keeps_detached;
        }
        let mut bands: [Vec<String>; BANDS.len()] = Default::default();
        let mut last = Vec::new();
        for (key, (time, keeps_detached)) in families {
            if keeps_detached {
                last.push(key);
            } else {
                bands[band(time)].push(key);
            }
        }
        let stages = BANDS
            .iter()
            .zip(bands)
            .map(|(label, keys)| Stage { label, keys })
            .chain(std::iter::once(Stage {
                label: LAST,
                keys: last,
            }))
            .filter(|stage| !stage.keys.is_empty())
            .collect();
        Self { stages, begun: 0 }
    }

    /// Whether the family `key` is in a stage that has not begun yet: it still works as
    /// if no quit were pending. `false` for a family in no stage at all — one that was
    /// not running at the quit.
    pub(crate) fn pending(&self, key: &str) -> bool {
        self.stages
            .iter()
            .position(|stage| stage.keys.iter().any(|k| k == key))
            .is_some_and(|index| index >= self.begun)
    }

    /// Whether every stage has begun.
    pub(crate) fn begun_all(&self) -> bool {
        self.begun == self.stages.len()
    }

    /// The stage begun last — the one the quit is waiting on — or `None` before the
    /// first.
    pub(crate) fn current(&self) -> Option<&Stage> {
        self.begun.checked_sub(1).map(|index| &self.stages[index])
    }

    /// Begin the next stage and return it, or `None` once every stage has begun.
    pub(crate) fn next_stage(&mut self) -> Option<&Stage> {
        let stage = self.stages.get(self.begun)?;
        self.begun += 1;
        Some(stage)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    const HOUR: Duration = Duration::from_secs(3600);

    /// A [`RunTimes`] over fixed tables, recording the `n` every `recorded` call asked
    /// for.
    #[derive(Default)]
    struct FakeTimes {
        recorded: HashMap<String, Vec<Duration>>,
        last: HashMap<String, Duration>,
        asked: Mutex<Vec<usize>>,
    }

    impl FakeTimes {
        fn recorded(mut self, service: &str, times: &[Duration]) -> Self {
            self.recorded.insert(service.to_string(), times.to_vec());
            self
        }

        fn last(mut self, service: &str, time: Duration) -> Self {
            self.last.insert(service.to_string(), time);
            self
        }
    }

    impl RunTimes for FakeTimes {
        fn recorded(&self, service: &str, n: usize) -> Vec<Duration> {
            self.asked.lock().unwrap().push(n);
            let times = self.recorded.get(service).cloned().unwrap_or_default();
            times.into_iter().take(n).collect()
        }

        fn last(&self, service: &str) -> Option<Duration> {
            self.last.get(service).copied()
        }
    }

    fn member(name: &str, time: Option<Duration>) -> Member {
        Member {
            name: name.to_string(),
            time,
            keeps_detached: false,
        }
    }

    fn stages(order: &mut QuitOrder) -> Vec<(&'static str, Vec<String>)> {
        let mut out = Vec::new();
        while let Some(stage) = order.next_stage() {
            out.push((stage.label, stage.keys.clone()));
        }
        out
    }

    #[test]
    fn typical_is_the_median_of_the_last_ten_recorded_runs() {
        // Ten builds of about an hour, one of which ran three hours and one crashed after
        // three seconds: the median stays near an hour, which a mean would not.
        let mut builds = vec![
            Duration::from_secs(3 * 3600),
            Duration::from_secs(3),
            Duration::from_secs(3500),
            Duration::from_secs(3550),
            Duration::from_secs(3600),
            Duration::from_secs(3620),
            Duration::from_secs(3700),
            Duration::from_secs(3580),
            Duration::from_secs(3640),
            Duration::from_secs(3660),
        ];
        // An eleventh, older record is beyond the ten the median reads.
        builds.push(Duration::from_secs(9 * 3600));
        let times = FakeTimes::default()
            .recorded("develop", &builds)
            .recorded("odd", &[HOUR, 3 * HOUR, Duration::from_secs(60)]);
        assert_eq!(
            typical(&times, "develop", true),
            Some(Duration::from_secs((3600 + 3620) / 2)),
            "an even count takes the mean of the two middle runs",
        );
        assert_eq!(
            typical(&times, "odd", true),
            Some(HOUR),
            "an odd count, the middle"
        );
        assert!(
            times
                .asked
                .lock()
                .unwrap()
                .iter()
                .all(|&n| n == TYPICAL_RUNS),
            "the lookup asks for the newest {TYPICAL_RUNS} runs",
        );
    }

    #[test]
    fn a_service_without_records_uses_its_last_run_in_memory() {
        let times = FakeTimes::default()
            .last("brownout", Duration::from_secs(36))
            .recorded("invoice_watch", &[Duration::from_secs(5)])
            .last("invoice_watch", Duration::from_secs(201));
        // `keep_runs always` with nothing on disk falls back to memory.
        assert_eq!(
            typical(&times, "brownout", true),
            Some(Duration::from_secs(36))
        );
        // `keep_runs on_fail` keeps only its failures on disk, so it never reads them.
        assert_eq!(
            typical(&times, "invoice_watch", false),
            Some(Duration::from_secs(201)),
        );
        assert_eq!(
            typical(&times, "invoice_watch", true),
            Some(Duration::from_secs(5)),
            "a service that keeps every run prefers its records",
        );
    }

    #[test]
    fn a_service_with_no_time_lands_in_the_slowest_bucket() {
        let times = FakeTimes::default().last("fast", Duration::from_secs(36));
        assert_eq!(typical(&times, "new", true), None);
        assert_eq!(typical(&times, "new", false), None);
        assert_eq!(band(None), 0);
        let mut order = QuitOrder::plan([
            member("fast", typical(&times, "fast", false)),
            member("new", typical(&times, "new", true)),
        ]);
        assert_eq!(
            stages(&mut order),
            [
                ("over 2h", vec!["new".to_string()]),
                ("under 5m", vec!["fast".to_string()]),
            ],
        );
    }

    #[test]
    fn bands_order_slowest_first_and_skip_empty_buckets() {
        let min = |m: u64| Duration::from_secs(60 * m);
        let cases = [
            (min(180), 0),
            (min(120) + Duration::from_secs(1), 0),
            (min(120), 1),
            (min(30), 1),
            (min(29), 2),
            (min(5), 2),
            (min(5) - Duration::from_secs(1), 3),
            (Duration::from_secs(36), 3),
            (Duration::ZERO, 3),
        ];
        for (time, expected) in cases {
            assert_eq!(band(Some(time)), expected, "{time:?}");
        }
        // Nothing between 5 and 30 minutes: that band adds no stage.
        let mut order = QuitOrder::plan([
            member("Brownout", Some(Duration::from_secs(36))),
            member("develop", Some(min(70))),
            member("deploy", Some(min(200))),
            member("keep_alive", Some(Duration::from_secs(2))),
        ]);
        assert_eq!(
            stages(&mut order),
            [
                ("over 2h", vec!["deploy".to_string()]),
                ("30m to 2h", vec!["develop".to_string()]),
                (
                    "under 5m",
                    vec!["brownout".to_string(), "keep_alive".to_string()]
                ),
            ],
        );
    }

    #[test]
    fn a_family_buckets_as_one_by_its_slowest_known_copy() {
        // A minted copy with no time yet does not drag the pool into the slowest band.
        let mut order = QuitOrder::plan([
            member("pool.0", Some(Duration::from_secs(60))),
            member("pool.1", None),
            member("pool.2", Some(Duration::from_secs(40 * 60))),
            member("solo", None),
        ]);
        assert!(order.pending("pool"));
        assert!(!order.pending("pool.1"), "a copy is ordered by its family");
        assert_eq!(
            stages(&mut order),
            [
                ("over 2h", vec!["solo".to_string()]),
                ("30m to 2h", vec!["pool".to_string()]),
            ],
        );
        assert_eq!(family_key("Pool.1"), "pool");
        assert_eq!(family_key("ops::worker.3"), "ops::worker");
        assert_eq!(family_key("v1.2.x"), "v1.2.x", "not instance-shaped");
    }

    #[test]
    fn a_detached_keeper_goes_last_whatever_its_time() {
        let mut order = QuitOrder::plan([
            Member {
                name: "brain".to_string(),
                time: Some(3 * HOUR),
                keeps_detached: true,
            },
            member("develop", Some(3 * HOUR)),
            member("brownout", Some(Duration::from_secs(36))),
        ]);
        assert_eq!(
            stages(&mut order),
            [
                ("over 2h", vec!["develop".to_string()]),
                ("under 5m", vec!["brownout".to_string()]),
                (LAST, vec!["brain".to_string()]),
            ],
        );
    }

    #[test]
    fn a_stage_is_pending_until_it_begins() {
        let mut order = QuitOrder::plan([
            member("slow", Some(3 * HOUR)),
            member("fast", Some(Duration::from_secs(1))),
        ]);
        assert!(order.current().is_none());
        assert!(order.pending("slow") && order.pending("fast"));
        assert!(!order.pending("stopped_before_the_quit"));
        assert_eq!(order.next_stage().map(|s| s.label), Some("over 2h"));
        assert!(!order.pending("slow"), "its stage has begun");
        assert!(order.pending("fast"));
        assert!(!order.begun_all());
        assert_eq!(order.next_stage().map(|s| s.label), Some("under 5m"));
        assert!(!order.pending("fast"));
        assert!(order.begun_all());
        assert_eq!(order.current().map(|s| s.label), Some("under 5m"));
        assert!(order.next_stage().is_none());
        assert!(
            QuitOrder::plan([]).begun_all(),
            "nothing running, nothing to stop"
        );
    }
}

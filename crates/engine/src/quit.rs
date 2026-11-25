//! The order a graceful quit stops services in (ADR-0026). A quit may only change the
//! order services stop in, never what any of them shows: it sorts them into run-time
//! bands, slowest first, and stops one band at a time with the ordinary per-service stop,
//! so a later band keeps working until its turn. A service keeping a detached process
//! alive stops after every band. Nothing new is stored: the times are the run records on
//! disk and the last run time in memory.

use std::collections::BTreeMap;
use std::time::Duration;

use afkd_lang::{fold_name, instance_base};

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
#[derive(Debug)]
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

/// `service`'s typical run time: with `keep_runs Always`, the median of its newest
/// [`TYPICAL_RUNS`] finished runs, so one outlier does not drag it, else its last run in
/// memory. A failures-only record would give a median of failures, so it uses the last
/// run alone.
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

/// The key a service is ordered under, its instance family's folded base, so every copy
/// of a pool stops in one stage and a family-addressed control is decided for all.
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
    /// Orders the services still running at the quit. A family's time is the slowest its
    /// members know, so a fresh copy with no time does not drag a known pool into the slowest
    /// band; it goes last when any member keeps a detached process alive.
    pub(crate) fn plan(members: impl IntoIterator<Item = Member>) -> Self {
        // A `BTreeMap` so each stage's keys come out sorted.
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

    /// Whether the family `key` is in a stage that has not begun yet; `false` for one in no
    /// stage, which was not running at the quit.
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

    /// The stage the quit is waiting on, or `None` before the first.
    pub(crate) fn current(&self) -> Option<&Stage> {
        self.begun.checked_sub(1).map(|index| &self.stages[index])
    }

    /// Begins the next stage and returns it, or `None` once every stage has begun.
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
            self.recorded.insert(service.to_owned(), times.to_vec());
            self
        }

        fn last(mut self, service: &str, time: Duration) -> Self {
            self.last.insert(service.to_owned(), time);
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
            name: name.to_owned(),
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

    /// A service's typical time, one row per source. Records win when the service keeps
    /// every run: the median of the newest ten (robust to a three-hour outlier and a
    /// three-second crash, which a mean is not; an even count takes the mean of the two
    /// middle runs). With no records, or under `keep_runs On_Fail` (whose records are only
    /// failures), the last run in memory stands in. With neither there is no time.
    #[test]
    fn a_services_typical_time() {
        let mut builds = vec![
            Duration::from_hours(3),
            Duration::from_secs(3),
            Duration::from_secs(3500),
            Duration::from_secs(3550),
            Duration::from_secs(3600),
            Duration::from_secs(3620),
            Duration::from_secs(3700),
            Duration::from_secs(3580),
            Duration::from_secs(3640),
            Duration::from_mins(61),
        ];
        // An eleventh, older record is beyond the ten the median reads.
        builds.push(Duration::from_hours(9));
        let times = FakeTimes::default()
            .recorded("develop", &builds)
            .recorded("odd", &[HOUR, 3 * HOUR, Duration::from_secs(60)])
            .last("brownout", Duration::from_secs(36))
            .recorded("invoice_watch", &[Duration::from_secs(5)])
            .last("invoice_watch", Duration::from_secs(201));
        let secs = |s| Some(Duration::from_secs(s));
        let rows = [
            ("develop", true, secs(u64::midpoint(3600, 3620))),
            ("odd", true, Some(HOUR)),
            ("brownout", true, secs(36)),
            ("invoice_watch", false, secs(201)),
            ("invoice_watch", true, secs(5)),
            ("new", true, None),
            ("new", false, None),
        ];
        for (service, keeps_all, expected) in rows {
            assert_eq!(
                typical(&times, service, keeps_all),
                expected,
                "{service} keeps_all={keeps_all}"
            );
        }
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

    /// The quit plan: four bands, slowest first, an empty band adding no stage, a
    /// service with no time in the slowest band, a family bucketed as one by its slowest
    /// known copy, and a detached keeper last whatever its time. A stage's members are
    /// pending until it begins.
    #[test]
    fn the_quit_plan_bands_slowest_first_and_the_keeper_last() {
        let min = |m: u64| Duration::from_secs(60 * m);
        let bands = [
            (min(180), 0),
            (min(120) + Duration::from_secs(1), 0),
            (min(120), 1),
            (min(30), 1),
            (min(29), 2),
            (min(5), 2),
            (min(5).checked_sub(Duration::from_secs(1)).unwrap(), 3),
            (Duration::from_secs(36), 3),
            (Duration::ZERO, 3),
        ];
        for (time, expected) in bands {
            assert_eq!(band(Some(time)), expected, "{time:?}");
        }
        assert_eq!(band(None), 0);

        let keeper = Member {
            name: "brain".to_owned(),
            time: Some(3 * HOUR),
            keeps_detached: true,
        };
        let mut order = QuitOrder::plan([
            member("Brownout", Some(Duration::from_secs(36))),
            member("develop", Some(min(70))),
            member("deploy", Some(min(200))),
            member("keep_alive", Some(Duration::from_secs(2))),
            member("new", None),
            // A minted copy with no time yet does not drag the pool into the slowest band.
            member("pool.0", Some(Duration::from_secs(60))),
            member("pool.1", None),
            member("pool.2", Some(min(40))),
            keeper,
        ]);
        assert!(order.current().is_none());
        assert!(order.pending("pool") && order.pending("brain"));
        assert!(!order.pending("pool.1"), "a copy is ordered by its family");
        assert!(!order.pending("stopped_before_the_quit"));
        assert_eq!(order.next_stage().map(|s| s.label), Some("over 2h"));
        assert!(!order.pending("deploy"), "its stage has begun");
        assert!(order.pending("develop"));
        assert!(!order.begun_all());
        // Nothing between 5 and 30 minutes: that band adds no stage.
        assert_eq!(
            stages(&mut order),
            [
                ("30m to 2h", vec!["develop".to_owned(), "pool".to_owned()]),
                (
                    "under 5m",
                    vec!["brownout".to_owned(), "keep_alive".to_owned()]
                ),
                (LAST, vec!["brain".to_owned()]),
            ],
        );
        assert!(order.begun_all());
        assert_eq!(order.current().map(|s| s.label), Some(LAST));
        assert!(
            QuitOrder::plan([]).begun_all(),
            "nothing running, nothing to stop"
        );
        assert_eq!(family_key("Pool.1"), "pool");
        assert_eq!(family_key("ops.worker.3"), "ops.worker");
        assert_eq!(family_key("v1.2.x"), "v1.2.x", "not instance-shaped");
    }
}
